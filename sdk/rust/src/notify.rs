//! The socket on which Control announces Event peers and lifecycle requests to
//! this process, and the thread that reads it.
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{chown, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::Value as JsonValue;

use crate::logger::Logger;
use crate::ClientResult;

const LOG_ID: &str = "NotifyEndpoint";
const PREFIX: &str = "r2kernel-notify-";
/// Longest wait for the rest of one announcement.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

/// The bound socket. Its file is removed on drop.
pub(crate) struct NotifyEndpoint {
    listener: UnixListener,
    path: PathBuf,
}

impl NotifyEndpoint {
    /// Binds in `R2KERNEL_CONTROL_NOTIFY_DIR`, else beside Control's socket,
    /// else in the temporary directory when that one cannot be written.
    pub fn bind(control_socket: &Path, log: &Logger) -> ClientResult<Self> {
        let temporary = std::env::temp_dir();
        let wanted = std::env::var_os("R2KERNEL_CONTROL_NOTIFY_DIR").filter(|value| !value.is_empty()).map(PathBuf::from)
            .or_else(|| control_socket.parent().map(Path::to_path_buf));
        let directory = wanted.filter(|directory| is_writable(directory)).unwrap_or_else(|| temporary.clone());
        fs::create_dir_all(&directory)?;
        remove_stale(&directory, log);
        let path = directory.join(format!("{PREFIX}{}-{}.sock", std::process::id(), &crate::hex::random()?[..12]));
        let listener = UnixListener::bind(&path)?;
        let endpoint = Self { listener, path };
        endpoint.apply_access(directory == temporary)
            .map_err(|error| format!("Failed to publish notification socket with configured IPC permissions: {error}"))?;
        endpoint.listener.set_nonblocking(true)?;
        Ok(endpoint)
    }

    fn apply_access(&self, in_temporary: bool) -> ClientResult<()> {
        let group = std::env::var("R2KERNEL_RUNTIME_IPC_GROUP").ok();
        if let Some(group) = &group {
            let group = group.trim();
            if group.is_empty() {
                return Err("Configured runtime IPC group must not be empty".into());
            }
            let id = match group.parse::<u32>() {
                Ok(id) => id,
                Err(_) => crate::control_runtime::lookup_group_id(group)?
                    .ok_or_else(|| format!("Configured runtime IPC group does not exist: {group}"))?,
            };
            chown(&self.path, None, Some(id))?;
        }
        let mode = if group.is_some() || !in_temporary { 0o660 } else { 0o666 };
        Ok(fs::set_permissions(&self.path, fs::Permissions::from_mode(mode))?)
    }

    pub fn path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// Waits up to `timeout` for one announcement. A connection without a
    /// complete JSON message is an error.
    fn receive(&self, timeout: Duration) -> ClientResult<Option<JsonValue>> {
        let mut descriptor = libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid descriptor for the duration of the call.
        if unsafe { libc::poll(&mut descriptor, 1, timeout.as_millis() as libc::c_int) } <= 0 {
            return Ok(None);
        }
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        let mut message = Vec::new();
        stream.take(MAX_MESSAGE_BYTES).read_to_end(&mut message)?;
        // `stop` and the stale check connect without sending anything.
        if message.is_empty() { Ok(None) } else { Ok(Some(serde_json::from_slice(&message)?)) }
    }
}

impl Drop for NotifyEndpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Reads the endpoint on its own thread until dropped. Dropping waits for the
/// message being handled.
pub(crate) struct NotifyThread {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NotifyThread {
    pub fn start(
        name: &str, endpoint: NotifyEndpoint, log: Arc<Logger>, handle: impl Fn(JsonValue) + Send + 'static,
    ) -> ClientResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (path, stopped) = (endpoint.path.clone(), Arc::clone(&stop));
        let thread = std::thread::Builder::new().name(format!("r2k-notify-{name}")).spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                match endpoint.receive(Duration::from_millis(500)) {
                    Ok(Some(message)) => handle(message),
                    Ok(None) => {}
                    Err(error) => {
                        log.error(LOG_ID, format!("An announcement of Control could not be read: {error}"));
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        })?;
        Ok(Self { path, stop, thread: Some(thread) })
    }
}

impl Drop for NotifyThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Ends the wait in `receive`; without it the thread ends within 0.5 s.
        let _ = UnixStream::connect(&self.path);
        if let Some(thread) = self.thread.take() {
            // A handler that ends the subsystem runs on this thread itself.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

fn is_writable(directory: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(directory.as_os_str().as_bytes()) else { return false };
    // SAFETY: a valid C string.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// Removes the endpoints of processes that ended without removing them.
fn remove_stale(directory: &Path, log: &Logger) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            return log.warning(LOG_ID, format!("Could not list {} for stale notify endpoints: {error}", directory.display()));
        }
    };
    let (mut removed, mut kept) = (0, Vec::new());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(owner_of) else { continue };
        if process_exists(pid) || accepts_connections(&entry.path()) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => kept.push(format!("{} ({error})", name.to_string_lossy())),
        }
    }
    if removed > 0 {
        log.info(LOG_ID, format!("Removed {removed} stale notify endpoint(s) of ended processes from {}", directory.display()));
    }
    if !kept.is_empty() {
        log.warning(LOG_ID, format!("Could not remove stale notify endpoint(s) in {}: {}", directory.display(), kept.join(", ")));
    }
}

/// The process of an endpoint name `r2kernel-notify-<pid>-<hex>.sock`.
fn owner_of(name: &str) -> Option<i32> {
    let (pid, token) = name.strip_prefix(PREFIX)?.strip_suffix(".sock")?.split_once('-')?;
    let valid = !token.is_empty() && token.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if valid && pid.bytes().all(|byte| byte.is_ascii_digit()) { pid.parse().ok().filter(|pid| *pid > 0) } else { None }
}

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks the process.
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) }
}

fn accepts_connections(path: &Path) -> bool {
    match UnixStream::connect(path) {
        Ok(_) => true,
        Err(error) => !matches!(error.raw_os_error(), Some(libc::ECONNREFUSED | libc::ENOENT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::LogLevel;
    use std::io::Write;

    #[test]
    fn only_endpoints_of_ended_processes_are_removed() {
        let directory = std::env::temp_dir().join(format!("r2kernel-rust-notify-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        // The largest PID Linux can assign is far below this one.
        let (ended, own) = (format!("{PREFIX}2147483000-0abc.sock"), format!("{PREFIX}{}-0abc.sock", std::process::id()));
        let others = ["r2kernel-notify-12.sock", "r2kernel-notify-2147483000-XYZ.sock", "control.sock"];
        for name in [ended.as_str(), &own].into_iter().chain(others) {
            fs::write(directory.join(name), "").unwrap();
        }
        remove_stale(&directory, &Logger::console(LogLevel::Error));
        assert!(!directory.join(&ended).exists());
        for name in [own.as_str()].into_iter().chain(others) {
            assert!(directory.join(name).exists(), "{name}");
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn announcements_reach_the_handler_until_the_thread_is_dropped() {
        let directory = std::env::temp_dir().join(format!("r2kernel-rust-announce-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let log = Arc::new(Logger::console(LogLevel::Error));
        let endpoint = NotifyEndpoint::bind(&directory.join("control.sock"), &log).unwrap();
        let path = endpoint.path();
        assert!(path.starts_with(directory.to_str().unwrap()), "{path}");
        let (sender, received) = std::sync::mpsc::channel();
        let thread = NotifyThread::start("test", endpoint, log, move |message| sender.send(message).unwrap()).unwrap();
        for text in ["not json", "{\"cmd\":\"x\"}"] {
            UnixStream::connect(&path).unwrap().write_all(text.as_bytes()).unwrap();
        }
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap()["cmd"], "x");
        let started = std::time::Instant::now();
        drop(thread);
        assert!(started.elapsed() < Duration::from_millis(400), "{:?}", started.elapsed());
        assert!(!Path::new(&path).exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
