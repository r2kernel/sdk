//! The states of a subsystem and the transitions between them.
use std::cell::RefCell;
use std::sync::{Condvar, Mutex, PoisonError};

use serde_json::Value as JsonValue;

use crate::error::{Error, Result};
use crate::runtime::Runtime;
use crate::sync::lock;

const LOG_ID: &str = "Lifecycle";

/// What a subsystem is doing, as Control and the other SDKs name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DeviceState {
    /// The program starts.
    #[default]
    Booting,
    /// It registers with Control.
    Registering,
    /// A required binding is missing or invalid.
    WaitingBinding,
    /// The bound provider cannot be reached yet.
    WaitingTarget,
    /// Initialized; it can start.
    Ready,
    /// It works.
    Operating,
    /// A pause was requested.
    Pausing,
    /// Alive, with its outputs held safe.
    Paused,
    /// A resume was requested.
    Resuming,
    /// A stop was requested.
    Stopping,
    /// Alive, but it does not work. It can start again.
    Stopped,
    /// A reset was requested.
    Resetting,
    /// It works with limited abilities.
    Degraded,
    /// It must not work until it is reset.
    Faulted,
    /// Its initialization or start failed.
    Error,
}

impl DeviceState {
    /// The name in status messages, such as `WaitingBinding`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Booting => "Booting",
            Self::Registering => "Registering",
            Self::WaitingBinding => "WaitingBinding",
            Self::WaitingTarget => "WaitingTarget",
            Self::Ready => "Ready",
            Self::Operating => "Operating",
            Self::Pausing => "Pausing",
            Self::Paused => "Paused",
            Self::Resuming => "Resuming",
            Self::Stopping => "Stopping",
            Self::Stopped => "Stopped",
            Self::Resetting => "Resetting",
            Self::Degraded => "Degraded",
            Self::Faulted => "Faulted",
            Self::Error => "Error",
        }
    }
}

impl std::fmt::Display for DeviceState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One call into the author's subsystem.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Hook<'a> {
    Initialize,
    Start,
    Pause,
    Resume,
    Stop,
    Reset,
    Fault(Option<&'a str>),
    Degraded(Option<&'a str>),
    Terminate,
    StateChanged(DeviceState),
}

pub(crate) type Hooks = Box<dyn Fn(Hook<'_>) -> Result<()> + Send + Sync>;

/// A transition that an operator or the program can request while running.
struct Transition {
    label: &'static str,
    entering: DeviceState,
    success: DeviceState,
    /// The state after a hook declined; `None` restores the previous one.
    declined: Option<DeviceState>,
    /// The state after a hook failed.
    failed: DeviceState,
}

impl Transition {
    fn find(name: &str) -> Option<Self> {
        use DeviceState::*;
        let (label, entering, success, declined) = match name {
            "reset" => ("reset", Resetting, Ready, Some(Faulted)),
            "pause" => ("pause", Pausing, Paused, None),
            "resume" => ("resume", Resuming, Operating, None),
            "stop" => ("stop", Stopping, Stopped, None),
            "fault" => ("fault", Faulted, Faulted, Some(Faulted)),
            "degrade" => ("degrade", Degraded, Degraded, None),
            _ => return None,
        };
        Some(Self { label, entering, success, declined, failed: Faulted })
    }

    fn starts_from(&self, state: DeviceState) -> bool {
        use DeviceState::*;
        match self.label {
            "reset" => matches!(state, Faulted | Error | Degraded | Paused | Stopped),
            "pause" => matches!(state, Ready | Operating | Degraded),
            "resume" => state == Paused,
            "stop" => matches!(state, Booting | Registering | WaitingBinding | WaitingTarget | Ready | Operating
                | Paused | Degraded | Faulted | Error),
            "fault" => !matches!(state, Stopped | Stopping),
            "degrade" => matches!(state, Ready | Operating | Paused),
            _ => false,
        }
    }

    fn hook<'a>(&self, reason: Option<&'a str>) -> Hook<'a> {
        match self.label {
            "reset" => Hook::Reset,
            "pause" => Hook::Pause,
            "resume" => Hook::Resume,
            "stop" => Hook::Stop,
            "fault" => Hook::Fault(reason),
            _ => Hook::Degraded(reason),
        }
    }
}

/// How far the subsystem is on its way through `initialize` and `terminate`.
#[derive(Default)]
struct Progress {
    initialized: bool,
    /// A thread ends the subsystem.
    terminating: bool,
    terminated: bool,
}

#[derive(Default)]
pub(crate) struct Lifecycle {
    state: Mutex<DeviceState>,
    progress: Mutex<Progress>,
    terminated: Condvar,
    /// Held while a hook runs. Hooks may request transitions themselves.
    transition: Mutex<()>,
}

thread_local! {
    /// The lifecycles whose hooks this thread is running.
    static ACTIVE: RefCell<Vec<*const Lifecycle>> = const { RefCell::new(Vec::new()) };
}

/// Lets this thread pass its own transition lock.
struct Entered;

impl Entered {
    fn new(lifecycle: &Lifecycle) -> Self {
        ACTIVE.with(|active| active.borrow_mut().push(lifecycle));
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.borrow_mut().pop());
    }
}

impl Lifecycle {
    pub fn new(state: DeviceState) -> Self {
        Self { state: Mutex::new(state), ..Self::default() }
    }

    fn is_entered(&self) -> bool {
        ACTIVE.with(|active| active.borrow().contains(&(self as *const _)))
    }

    /// Runs `action` while no other thread changes the state.
    fn exclusively<T>(&self, action: impl FnOnce() -> T) -> T {
        let _guard = (!self.is_entered()).then(|| lock(&self.transition));
        let _entered = Entered::new(self);
        action()
    }
}

impl Runtime {
    pub fn state(&self) -> DeviceState {
        *lock(&self.lifecycle.state)
    }

    pub(crate) fn is_initialized(&self) -> bool {
        lock(&self.lifecycle.progress).initialized
    }

    /// Whether the subsystem ends or has ended.
    pub(crate) fn is_ending(&self) -> bool {
        let progress = lock(&self.lifecycle.progress);
        progress.terminating || progress.terminated
    }

    pub(crate) fn change_state(&self, state: DeviceState) {
        if std::mem::replace(&mut *lock(&self.lifecycle.state), state) == state {
            return;
        }
        self.log.debug(LOG_ID, format!("State changed to ['{state}']"));
        if let Err(error) = self.run_hook(Hook::StateChanged(state)) {
            self.log.error(LOG_ID, format!("on_state_changed failed: {error}"));
        }
        self.send_lifecycle_status();
    }

    /// Registers with Control, lets the author declare the endpoints, checks
    /// them and makes them known.
    pub fn initialize(&self) -> Result<()> {
        self.lifecycle.exclusively(|| {
            if matches!(self.state(), DeviceState::Operating | DeviceState::Degraded) {
                return Err(Error::Contract("Stop the subsystem before preparing a new schema context".into()));
            }
            if self.is_ending() {
                return Err(Error::Contract("the subsystem was terminated; create a new one".into()));
            }
            lock(&self.lifecycle.progress).initialized = false;
            self.change_state(DeviceState::Registering);
            let result = self.register()
                .and_then(|()| self.collect_declarations(|| self.run_phase("initialize", Hook::Initialize)))
                .and_then(|()| self.prepare())
                .and_then(|()| self.activate());
            match &result {
                Ok(()) => {
                    lock(&self.lifecycle.progress).initialized = true;
                    self.log.info(LOG_ID, "Initialize succeeded");
                    self.change_state(DeviceState::Ready);
                }
                Err(error) => {
                    self.log.error(LOG_ID, format!("Codec initialization failed: {error}"));
                    self.forget_registry();
                    self.change_state(DeviceState::Error);
                }
            }
            result
        })
    }

    /// Runs `on_start`, then answers requests. A start that the state does not
    /// allow changes nothing.
    pub fn start(&self) -> Result<()> {
        self.lifecycle.exclusively(|| {
            let (is_ready, state) = (self.is_initialized() && !self.is_ending(), self.state());
            if !is_ready || !matches!(state, DeviceState::Ready | DeviceState::Stopped) {
                self.log.warning(LOG_ID, format!("Lifecycle transition start rejected from {state}"));
                return Err(Error::Contract("Start requires successful initialization and Ready or Stopped state".into()));
            }
            let result = self.start_events()
                .and_then(|()| self.run_phase("start", Hook::Start))
                .and_then(|()| self.start_servers());
            match &result {
                Ok(()) => {
                    self.log.info(LOG_ID, "Start succeeded");
                    self.change_state(DeviceState::Operating);
                }
                Err(error) => {
                    self.log.error(LOG_ID, error.to_string());
                    self.change_state(DeviceState::Error);
                }
            }
            result
        })
    }

    /// Ends the subsystem. Other threads that call it wait for the first one.
    pub fn terminate(&self) -> Result<()> {
        if self.lifecycle.is_entered() || crate::serving::is_handling() {
            return Err(Error::Contract("a hook or a handler cannot end its own subsystem; request the shutdown".into()));
        }
        {
            let mut progress = lock(&self.lifecycle.progress);
            if progress.terminating {
                while !progress.terminated {
                    progress = self.lifecycle.terminated.wait(progress).unwrap_or_else(PoisonError::into_inner);
                }
                return Ok(());
            }
            if progress.terminated {
                return Ok(());
            }
            progress.terminating = true;
        }
        self.servers.admission.end();
        // A transition that already runs ends first.
        drop(lock(&self.lifecycle.transition));
        let result = {
            let _entered = Entered::new(&self.lifecycle);
            self.finish_requests();
            self.run_phase("terminate", Hook::Terminate)
        };
        match &result {
            Ok(()) => self.log.info(LOG_ID, "Terminate succeeded"),
            Err(error) => self.log.error(LOG_ID, error.to_string()),
        }
        self.change_state(if result.is_ok() { DeviceState::Ready } else { DeviceState::Error });
        self.close();
        lock(&self.lifecycle.progress).terminated = true;
        self.lifecycle.terminated.notify_all();
        result
    }

    /// Runs a hook of `initialize`, `start` or `terminate`.
    fn run_phase(&self, label: &str, hook: Hook<'_>) -> Result<()> {
        let before = self.log.problem_sequence();
        self.run_hook(hook).map_err(|error| match error {
            // Its text alone often does not say what went wrong.
            Error::Refused { code, message } => Error::Refused { code, message: self.log.with_last_problem(message, label, before) },
            error => error,
        })
    }

    /// Requests `start`, `pause`, `resume`, `stop`, `reset`, `fault` or
    /// `degrade`. Returns whether the subsystem is in the requested state.
    pub fn request_transition(&self, name: &str, reason: Option<&str>) -> bool {
        let requested = name.trim().to_lowercase().replace('-', "_");
        if requested == "start" {
            return self.start().is_ok();
        }
        let Some(transition) = Transition::find(&requested) else {
            self.log.warning(LOG_ID, format!("Unsupported lifecycle transition requested: {name}"));
            return false;
        };
        self.lifecycle.exclusively(|| {
            let (label, previous) = (transition.label, self.state());
            if self.is_ending() || !transition.starts_from(previous) {
                self.log.warning(LOG_ID, format!("Lifecycle transition {label} rejected from {previous}"));
                return false;
            }
            self.change_state(transition.entering);
            let before = self.log.problem_sequence();
            match self.run_hook(transition.hook(reason)) {
                Ok(()) => {
                    self.log.info(LOG_ID, format!("Lifecycle transition {label} succeeded"));
                    self.change_state(transition.success);
                    true
                }
                Err(Error::Refused { message, .. }) => {
                    let text = format!("Lifecycle transition {label} was not applied: {message}");
                    self.log.warning(LOG_ID, self.log.with_last_problem(text, label, before));
                    self.change_state(transition.declined.unwrap_or(previous));
                    false
                }
                Err(error) => {
                    self.log.error(LOG_ID, error.to_string());
                    self.change_state(transition.failed);
                    false
                }
            }
        })
    }

    pub(crate) fn apply_transition_request(&self, request: &TransitionRequest) {
        let outcome = if self.request_transition(&request.transition, request.reason.as_deref()) { "accepted" } else { "rejected" };
        self.log.info(LOG_ID, format!(
            "Lifecycle transition {outcome}: transition={} request_id={}", request.transition, request.request_id));
    }
}

/// A transition that Control requests (sdk/testdata/wire/lifecycle-transition-notify*.json).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransitionRequest {
    pub transition: String,
    pub request_id: String,
    /// `None` when the operator gave no reason.
    pub reason: Option<String>,
}

impl TransitionRequest {
    /// The request of a `lifecycle_transition` message, `None` for any other message.
    pub fn from_message(message: &JsonValue) -> Option<Self> {
        if message["cmd"] != "lifecycle_transition" {
            return None;
        }
        let text = |key: &str| message[key].as_str().map(str::to_string);
        Some(Self {
            transition: text("transition").unwrap_or_default(),
            request_id: text("request_id").unwrap_or_default(),
            reason: text("reason"),
        })
    }
}
