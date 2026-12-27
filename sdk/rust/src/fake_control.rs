//! A Control for tests: a real Unix socket that answers like the backend and
//! forgets every registration when it restarts.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::control::ControlConfig;
use crate::library::SharedPool;
use crate::role::Role;
use crate::{role, Context, LogLevel, Options, Result, Running, Subsystem};

const MISSING: &str = "status requires an existing authenticated registration";

/// What the fake Control offers besides registrations.
#[derive(Default)]
pub(crate) struct Offers {
    /// One publisher of every subscribed topic: (slot index, lock name).
    pub publisher: Mutex<Option<(usize, String)>>,
    /// Delay before each status reply.
    pub status_delay_ms: AtomicU64,
    /// Refusal replies answered, in order, to the next registrations.
    pub registration_refusals: Mutex<VecDeque<JsonValue>>,
    /// Replies answered, in order, to the next status updates with codecs.
    pub codec_status_refusals: Mutex<VecDeque<JsonValue>>,
    /// The Event pool named in registrations; the real one when empty.
    pub pool: Mutex<String>,
    /// The reply to every request with this command.
    pub replies: Mutex<BTreeMap<&'static str, JsonValue>>,
    /// Requests are neither read nor answered, as when Control hangs.
    pub is_frozen: AtomicBool,
}

pub(crate) struct FakeControl {
    path: PathBuf,
    pool: String,
    requests: Arc<Mutex<Vec<JsonValue>>>,
    registered: Arc<Mutex<BTreeSet<String>>>,
    pub offers: Arc<Offers>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeControl {
    fn new(path: PathBuf, pool: String) -> Self {
        let mut control = Self {
            path, pool, requests: Arc::default(), registered: Arc::default(), offers: Arc::default(),
            stop: Arc::default(), thread: None,
        };
        control.start();
        control
    }

    pub fn start(&mut self) {
        let listener = UnixListener::bind(&self.path).unwrap();
        listener.set_nonblocking(true).unwrap();
        self.stop.store(false, Ordering::SeqCst);
        let (stop, requests, registered, pool, offers) = (self.stop.clone(), self.requests.clone(),
            self.registered.clone(), self.pool.clone(), self.offers.clone());
        self.thread = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let connection = (!offers.is_frozen.load(Ordering::SeqCst)).then(|| listener.accept().ok()).flatten();
                let Some((mut stream, _)) = connection else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut raw = Vec::new();
                stream.read_to_end(&mut raw).unwrap();
                // A connection without a request only asks whether Control runs.
                let Ok(request) = serde_json::from_slice::<JsonValue>(&raw) else { continue };
                if request["cmd"] == "update_subsystem_status" {
                    std::thread::sleep(Duration::from_millis(offers.status_delay_ms.load(Ordering::SeqCst)));
                }
                let reply = Self::reply(&request, &registered, &pool, &offers);
                requests.lock().unwrap().push(request);
                let _ = stream.write_all(reply.to_string().as_bytes());
            }
        }));
    }

    /// Control stops: socket gone, every registration lost.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        let _ = std::fs::remove_file(&self.path);
        self.registered.lock().unwrap().clear();
    }

    fn reply(request: &JsonValue, registered: &Mutex<BTreeSet<String>>, pool: &str, offers: &Offers) -> JsonValue {
        let subsystem = request["subsystem"].as_str().or(request["param"]["subsystem"].as_str()).unwrap_or("");
        let known = registered.lock().unwrap().contains(subsystem);
        if let Some(reply) = offers.replies.lock().unwrap().get(request["cmd"].as_str().unwrap_or("")) {
            return reply.clone();
        }
        match request["cmd"].as_str().unwrap_or("") {
            "register_subsystem" => {
                if let Some(reply) = offers.registration_refusals.lock().unwrap().pop_front() {
                    return reply;
                }
                if !request["session_id"].is_string() || !request["pid"].is_u64() {
                    return json!({"status":"error","error":"subsystem registration must match Unix caller PID and carry a session ID"});
                }
                registered.lock().unwrap().insert(subsystem.to_string());
                let other = offers.pool.lock().unwrap().clone();
                json!({"res":"ok","topic_buffer_pool_name":if other.is_empty() { pool } else { &other },
                       "topic_buffer_pool_slot_size":4096,"topic_buffer_pool_slot_count":8,
                       "control_local_payload_policy":"forwarded_shm_v5",
                       "control_local_protocol":"binary_shm_v5","control_shm_min_region_bytes":4096,
                       "control_shared_buffer_slot_size":1048576,"control_shm_max_channels":8,
                       "control_shm_max_owned_bytes":8388608,"control_shm_max_mapped_bytes":8388608})
            }
            "update_subsystem_status" if known => {
                let has_codecs = request["param"]["codec_metadata"].as_object().is_some_and(|codecs| !codecs.is_empty());
                has_codecs.then(|| offers.codec_status_refusals.lock().unwrap().pop_front()).flatten()
                    .unwrap_or_else(|| json!({"ok":true,"res":"ok"}))
            }
            "update_subsystem_status" => json!({"status":"error","error":MISSING}),
            "request_publish_slots" if known => json!({"res":"ok","publish_slot_index":1,"queue_depth":1,"entry_slot_count":1,"subscribers":[]}),
            "register_subscription" if known => match offers.publisher.lock().unwrap().clone() {
                Some((slot, lock)) => json!({"res":"ok","publishers":[{"publisher":"qa.other",
                    "publish_slot_index":slot,"queue_depth":1,"entry_slot_count":1,"lock_name":lock}]}),
                None => json!({"res":"ok","publishers":[]}),
            },
            "register_control_handler" if known => json!({"res":"ok","control_port":41001}),
            "resolve_control_target" if known => json!({"res":"ok","host":"127.0.0.1","control_port":41001}),
            "clock_status" => json!({"res":"ok"}),
            _ => json!({"status":"error","error":"operation requires an existing authenticated registration"}),
        }
    }

    pub fn requests(&self) -> Vec<JsonValue> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self, cmd: &str) -> usize {
        self.requests().iter().filter(|request| request["cmd"] == cmd).count()
    }

    /// The statuses so far.
    pub fn statuses(&self) -> Vec<JsonValue> {
        self.requests().into_iter().filter(|request| request["cmd"] == "update_subsystem_status")
            .map(|mut request| request["param"].take()).collect()
    }

    /// Requests after `mark` until one has command `cmd`, or `bound` passes.
    pub fn wait_for(&self, mark: usize, cmd: &str, bound: Duration) -> Vec<JsonValue> {
        let started = Instant::now();
        loop {
            let after = self.requests().split_off(mark);
            if after.iter().any(|request| request["cmd"] == cmd) || started.elapsed() > bound {
                return after;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Control restarts after `down`. Returns the mark for `wait_for`.
    pub fn restart_after(&mut self, down: Duration) -> usize {
        self.stop();
        std::thread::sleep(down);
        let mark = self.requests().len();
        self.start();
        mark
    }
}

impl Drop for FakeControl {
    fn drop(&mut self) {
        self.stop();
    }
}

type Step = Box<dyn Fn(&Context<role::Component>) -> Result<()> + Send + Sync>;

/// A subsystem that a test describes with closures.
pub(crate) struct Script {
    pub initialize: Step,
    pub start: Step,
    pub terminate: Step,
}

impl Default for Script {
    fn default() -> Self {
        Self { initialize: Box::new(|_| Ok(())), start: Box::new(|_| Ok(())), terminate: Box::new(|_| Ok(())) }
    }
}

impl Subsystem for Script {
    type Role = role::Component;
    fn on_initialize(&self, ctx: &Context<role::Component>) -> Result<()> {
        (self.initialize)(ctx)
    }
    fn on_start(&self, ctx: &Context<role::Component>) -> Result<()> {
        (self.start)(ctx)
    }
    fn on_terminate(&self, ctx: &Context<role::Component>) -> Result<()> {
        (self.terminate)(ctx)
    }
    fn on_reset(&self, _: &Context<role::Component>) -> Result<()> {
        Ok(())
    }
}

/// A folder and an Event pool of one test, removed on drop.
pub(crate) struct Scene {
    pub root: PathBuf,
    pub pool_name: String,
    /// Threads of a test share the scene; a pool itself is not `Sync`.
    _pool: Mutex<SharedPool>,
}

impl Scene {
    pub fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("r2k-rust-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let pool_name = format!("/r2k-rust-{tag}-{}", std::process::id());
        let pool = SharedPool::create(&pool_name, 4096, 8).unwrap();
        Self { root, pool_name, _pool: Mutex::new(pool) }
    }

    pub fn control(&self) -> FakeControl {
        FakeControl::new(self.root.join("control.sock"), self.pool_name.clone())
    }

    /// Options with a manifest whose interfaces are the YAML text `interfaces`.
    pub fn options<S: Subsystem>(&self, name: &str, interfaces: &str) -> Options {
        let mut options = Options::new(name);
        options.user_data_path = Some(self.root.join(name));
        options.log_level = LogLevel::Debug;
        options.schema_roots = Some(vec![]);
        let manifest = self.root.join(format!("{name}.yaml"));
        std::fs::write(&manifest, format!("kind: r2kernel.subsystem\nversion: 1\n\
            subsystem: {{name: {name}, role: {}}}\n{interfaces}\n", <S::Role as Role>::NAME)).unwrap();
        options.manifest_path = Some(manifest);
        options
    }

    pub fn start<S: Subsystem>(&self, options: Options, subsystem: S) -> Result<Running<S>> {
        Running::with_control(options, ControlConfig::unverified(self.root.join("control.sock")), subsystem)
    }

    pub fn subsystem<S: Subsystem>(&self, name: &str, interfaces: &str, subsystem: S) -> Running<S> {
        self.start(self.options::<S>(name, interfaces), subsystem).unwrap()
    }

    /// A subsystem that only registers what `initialize` says. `endpoints` are
    /// those of its manifest, such as `procedures: [echo]`.
    pub fn component(
        &self, name: &str, endpoints: &str, initialize: impl Fn(&Context<role::Component>) -> Result<()> + Send + Sync + 'static,
    ) -> Running<Script> {
        let script = Script { initialize: Box::new(initialize), ..Script::default() };
        self.subsystem(name, &provides(endpoints), script)
    }
}

/// One private interface with these endpoints.
pub(crate) fn provides(endpoints: &str) -> String {
    if endpoints.is_empty() {
        return String::new();
    }
    format!("provides: {{test: {{visibility: internal, contract: private.test.v1, endpoints: {{{endpoints}}}}}}}")
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = SharedPool::unlink(&self.pool_name);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Runs the ignored test `name` in a process whose handler sockets belong to
/// the group of this user, who may not be in the group `r2kernel`.
pub(crate) fn run_in_own_group(name: &str) {
    // SAFETY: the entry is read before another call can replace it.
    let group = unsafe {
        let entry = libc::getgrgid(libc::getegid());
        assert!(!entry.is_null(), "no group entry for this user");
        std::ffi::CStr::from_ptr((*entry).gr_name).to_string_lossy().into_owned()
    };
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--test-threads=1"])
        .env("R2KERNEL_RUNTIME_IPC_GROUP", group)
        .env("R2KERNEL_RESOURCE_SERVICE_MODE", "disabled")
        .output().unwrap();
    let output = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success() && output.contains("1 passed"),
        "{name} failed:\n{output}\n{}", String::from_utf8_lossy(&child.stderr));
}
