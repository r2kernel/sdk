//! The log of one subsystem, in the format and files of the Python and C++
//! SDKs: `<user data>/log/<name>.log`, one rotated file, and the console.
//!
//! A line is `YYYY-mm-dd HH:MM:SS.mmm [Subject] message` in local time. The
//! level word is not part of the line.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// Size at which the log file is renamed to `<name>.log.1`.
const MAX_FILE_BYTES: u64 = 50 * 1024;

/// The least severe records a log keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[non_exhaustive]
pub enum LogLevel {
    /// Details for the author of the subsystem.
    Debug,
    /// What a healthy subsystem does.
    #[default]
    Info,
    /// A problem that the subsystem handles.
    Warn,
    /// A failure.
    Error,
}

impl LogLevel {
    /// The level of `text`; an unknown word means `Info`, as in the other SDKs.
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_uppercase().as_str() {
            "TRACE" | "DEBUG" => Self::Debug,
            "WARN" | "WARNING" => Self::Warn,
            "ERROR" | "FATAL" | "CRITICAL" => Self::Error,
            _ => Self::Info,
        }
    }
}

struct LogFile {
    path: PathBuf,
    file: File,
    bytes: u64,
}

impl LogFile {
    fn open(folder: &Path, name: &str) -> std::io::Result<Self> {
        fs::create_dir_all(folder)?;
        let path = folder.join(format!("{name}.log"));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let bytes = file.metadata()?.len();
        Ok(Self { path, file, bytes })
    }

    fn write(&mut self, line: &str) -> std::io::Result<()> {
        if self.bytes > 0 && self.bytes + line.len() as u64 >= MAX_FILE_BYTES {
            let mut previous = self.path.clone().into_os_string();
            previous.push(".1");
            fs::rename(&self.path, previous)?;
            self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
            self.bytes = 0;
        }
        self.file.write_all(line.as_bytes())?;
        self.bytes += line.len() as u64;
        Ok(())
    }
}

/// What the calling thread logged last as a warning or an error.
#[derive(Default, Clone)]
struct Problems {
    sequence: u64,
    last: String,
}

thread_local! {
    static PROBLEMS: RefCell<HashMap<u64, Problems>> = RefCell::new(HashMap::new());
}

/// Writes the records of one subsystem. Every method may be called from any thread.
pub struct Logger {
    id: u64,
    level: LogLevel,
    console: bool,
    file: Mutex<Option<LogFile>>,
}

impl Logger {
    /// A log below `folder`. When the file cannot be opened the reason is
    /// printed and the console is still used.
    pub(crate) fn new(name: &str, level: LogLevel, folder: &Path) -> Self {
        let file = match LogFile::open(folder, name) {
            Ok(file) => Some(file),
            Err(error) => {
                eprintln!("Failed to open the log file of {name} in {}: {error}", folder.display());
                None
            }
        };
        Self::with(level, true, file)
    }

    /// A log that writes only to the console.
    #[cfg(test)]
    pub(crate) fn console(level: LogLevel) -> Self {
        Self::with(level, true, None)
    }

    fn with(level: LogLevel, console: bool, file: Option<LogFile>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), level, console, file: Mutex::new(file) }
    }

    /// Writes a [`LogLevel::Debug`] record. `subject` names the part of the subsystem.
    pub fn debug(&self, subject: &str, message: impl AsRef<str>) {
        self.write(LogLevel::Debug, subject, message.as_ref());
    }

    /// Writes a [`LogLevel::Info`] record.
    pub fn info(&self, subject: &str, message: impl AsRef<str>) {
        self.write(LogLevel::Info, subject, message.as_ref());
    }

    /// Writes a [`LogLevel::Warn`] record.
    pub fn warning(&self, subject: &str, message: impl AsRef<str>) {
        self.record_problem(subject, message.as_ref());
        self.write(LogLevel::Warn, subject, message.as_ref());
    }

    /// Writes a [`LogLevel::Error`] record.
    pub fn error(&self, subject: &str, message: impl AsRef<str>) {
        self.record_problem(subject, message.as_ref());
        self.write(LogLevel::Error, subject, message.as_ref());
    }

    fn write(&self, level: LogLevel, subject: &str, message: &str) {
        if level < self.level {
            return;
        }
        let line = if subject.is_empty() {
            format!("{} {message}\n", local_time())
        } else {
            format!("{} [{subject}] {message}\n", local_time())
        };
        // One lock for both outputs keeps their order equal.
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if self.console {
            let mut output = std::io::stdout().lock();
            // A closed console must not end a robot program.
            let _ = output.write_all(line.as_bytes()).and_then(|()| output.flush());
        }
        if let Some(log) = file.as_mut() {
            if let Err(error) = log.write(&line) {
                eprintln!("Failed to write {}: {error}; this log continues on the console only", log.path.display());
                *file = None;
            }
        }
    }

    fn record_problem(&self, subject: &str, message: &str) {
        let text = if subject.is_empty() { message.to_string() } else { format!("[{subject}] {message}") };
        // Fails only while the thread ends; nothing reads the record then.
        let _ = PROBLEMS.try_with(|problems| {
            let mut problems = problems.borrow_mut();
            let entry = problems.entry(self.id).or_default();
            entry.sequence += 1;
            entry.last = text;
        });
    }

    /// Number of warnings and errors the calling thread logged here.
    pub(crate) fn problem_sequence(&self) -> u64 {
        PROBLEMS.with(|problems| problems.borrow().get(&self.id).map_or(0, |entry| entry.sequence))
    }

    /// `message` and the last problem this thread logged since `before`, if any.
    pub(crate) fn with_last_problem(&self, message: String, label: &str, before: u64) -> String {
        PROBLEMS.with(|problems| match problems.borrow().get(&self.id) {
            Some(entry) if entry.sequence != before => {
                format!("{message}; last warning or error logged during {label}: {}", entry.last)
            }
            _ => message,
        })
    }
}

fn local_time() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let seconds = now.as_secs() as libc::time_t;
    // SAFETY: `tm` holds only integers and a pointer; localtime_r fills it.
    let mut fields: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers for the duration of the call.
    unsafe { libc::localtime_r(&seconds, &mut fields) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        fields.tm_year + 1900, fields.tm_mon + 1, fields.tm_mday, fields.tm_hour, fields.tm_min, fields.tm_sec,
        now.subsec_millis(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(tag: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("r2kernel-rust-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn lines_have_the_shared_format_and_respect_the_level() {
        let folder = folder("format");
        let log = Logger::with(LogLevel::Info, false, Some(LogFile::open(&folder, "gateway.imu").unwrap()));
        log.debug("Hidden", "not written");
        log.info("Lifecycle", "Start succeeded");
        log.info("", "no subject");
        let text = fs::read_to_string(folder.join("gateway.imu.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let (time, rest) = lines[0].split_at(23);
        assert_eq!(rest, " [Lifecycle] Start succeeded");
        let shape: String = time.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
        assert_eq!(shape, "0000-00-00 00:00:00.000");
        assert!(lines[1].ends_with("0 no subject") || lines[1][23..].eq(" no subject"));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_full_file_is_kept_once() {
        let folder = folder("rotate");
        let log = Logger::with(LogLevel::Info, false, Some(LogFile::open(&folder, "a").unwrap()));
        let message = "x".repeat(1000);
        for _ in 0..120 {
            log.info("Fill", &message);
        }
        let size = |name: &str| fs::metadata(folder.join(name)).unwrap().len();
        assert!(size("a.log") < MAX_FILE_BYTES && size("a.log.1") < MAX_FILE_BYTES);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_problem_belongs_to_the_thread_and_log_that_recorded_it() {
        let (log, other) = (Logger::with(LogLevel::Error, false, None), Logger::with(LogLevel::Error, false, None));
        let before = log.problem_sequence();
        std::thread::scope(|scope| {
            scope.spawn(|| log.error("Other", "from another thread"));
        });
        other.error("Other", "from another log");
        assert_eq!(log.with_last_problem("failed".into(), "start", before), "failed");
        log.warning("Bus", "no answer");
        assert_eq!(log.with_last_problem("failed".into(), "start", before),
            "failed; last warning or error logged during start: [Bus] no answer");
    }

    #[test]
    fn level_words_are_those_of_the_other_sdks() {
        for (word, level) in [("trace", LogLevel::Debug), (" Warning ", LogLevel::Warn), ("CRITICAL", LogLevel::Error),
            ("", LogLevel::Info), ("loud", LogLevel::Info)] {
            assert_eq!(LogLevel::parse(word), level, "{word}");
        }
    }
}
