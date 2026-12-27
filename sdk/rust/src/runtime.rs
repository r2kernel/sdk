//! The running part of one subsystem: its registration with Control, its
//! endpoints and the threads that serve them.
//!
//! Everything is reached through `&self`, because hooks, handlers and SDK
//! threads use it at the same time. No lock is held while code of the author
//! runs. Threads hold a weak reference, so an ended subsystem frees itself.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::calls::Calls;
use crate::config::Config;
use crate::control::{ControlClient, ControlConfig, RegistrationInfo};
use crate::control_registration::ControlRegistrationKeeper;
use crate::declared::DeclaredSubsystem;
use crate::error::{Error, Result};
use crate::event_stream::{EventBuffer, EventStream};
use crate::events::{EventHandler, EventThread};
use crate::frames::Frames;
use crate::lifecycle::{DeviceState, Hook, Hooks, Lifecycle, TransitionRequest};
use crate::logger::Logger;
use crate::manifest::RuntimeEndpoints;
use crate::notify::{NotifyEndpoint, NotifyThread};
use crate::operations::Operations;
use crate::package::Package;
use crate::prepared_codec::{CodecMetadata, PreparedRegistry};
use crate::serving::{Endpoints, Servers};
use crate::sync::{catch_panic, lock, read, write};
use crate::upkeep::{Periods, Upkeep};
use crate::ClientResult;

const LOG_ID: &str = "Lifecycle";

/// What the author declared in `on_initialize`.
pub(crate) struct Declarations {
    /// `on_initialize` is running. Later endpoints would escape the checks.
    pub is_open: bool,
    pub contracts: DeclaredSubsystem,
    /// Topic to the reserved bytes.
    pub publications: BTreeMap<String, EventBuffer>,
    pub subscriptions: BTreeMap<String, usize>,
    pub endpoints: Endpoints,
    /// Generated message types in use, each with the comparison of its definition.
    pub generated: BTreeMap<&'static str, fn(&PreparedRegistry) -> Result<()>>,
}

/// The messages this subsystem can read and write, as Control tells callers.
#[derive(Clone, Default)]
pub(crate) struct CodecIdentity {
    messages: BTreeMap<String, CodecMetadata>,
    contracts: BTreeMap<String, BTreeMap<String, CodecMetadata>>,
}

impl Declarations {
    fn new(package: &Package) -> Self {
        let manifest = &package.manifest;
        Self {
            is_open: false,
            contracts: DeclaredSubsystem::default()
                .with_contracts(manifest.declared_apis(), manifest.declared_components()),
            publications: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            endpoints: Endpoints::default(),
            generated: BTreeMap::new(),
        }
    }
}

impl Declarations {
    /// The endpoints to compare with the manifest. Events of Operations that
    /// this subsystem follows belong to their provider.
    fn registered(&self, package: &Package) -> RuntimeEndpoints {
        let declared = package.endpoints("subscribes");
        RuntimeEndpoints {
            procedures: self.endpoints.procedures.keys().cloned().collect(),
            operations: self.endpoints.operations.keys().cloned().collect(),
            controls: self.endpoints.controls.keys().cloned().collect(),
            publishes: self.publications.keys().cloned().collect(),
            subscribes: self.subscriptions.keys().filter(|topic| declared.contains(topic)).cloned().collect(),
        }
    }
}

/// What happens to a type name that is neither a message nor a basic type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ContractPolicy {
    Strict,
    Warn,
    Off,
}

impl ContractPolicy {
    fn from_env() -> Self {
        match std::env::var("R2KERNEL_CONTRACT_POLICY").unwrap_or_default().trim().to_lowercase().as_str() {
            "warn" => Self::Warn,
            "off" => Self::Off,
            _ => Self::Strict,
        }
    }
}

impl CodecIdentity {
    fn of(registry: &PreparedRegistry) -> Self {
        Self { messages: registry.metadata(), contracts: registry.contract_codecs.clone() }
    }
}

/// The registration with Control. Its lock orders every status of this
/// subsystem, so an older one never arrives after a newer one.
#[derive(Default)]
pub(crate) struct Registration {
    pub keeper: ControlRegistrationKeeper,
    pub info: Option<RegistrationInfo>,
    /// The Event pool this process mapped.
    pub pool: Option<(u64, u64)>,
    pub notify_endpoint: String,
    /// The identity that Control accepted last.
    identity: CodecIdentity,
}

/// The threads of a registered subsystem.
struct Session {
    upkeep: Upkeep,
    notify: NotifyThread,
    /// After `notify`, which holds a sender of its requests.
    transitions: TransitionWorker,
}

/// Runs the transitions that Control requests, away from the thread that
/// receives them: a hook may need the announcements that thread reads.
struct TransitionWorker {
    requests: Option<Sender<TransitionRequest>>,
    thread: Option<JoinHandle<()>>,
}

impl TransitionWorker {
    fn start(name: &str, runtime: Weak<Runtime>) -> std::io::Result<Self> {
        let (requests, received) = channel::<TransitionRequest>();
        let thread = std::thread::Builder::new().name(format!("r2k-lifecycle-{name}")).spawn(move || {
            while let Ok(request) = received.recv() {
                let Some(runtime) = runtime.upgrade() else { return };
                runtime.apply_transition_request(&request);
            }
        })?;
        Ok(Self { requests: Some(requests), thread: Some(thread) })
    }
}

impl Drop for TransitionWorker {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(thread) = self.thread.take().filter(|thread| thread.thread().id() != std::thread::current().id()) {
            let _ = thread.join();
        }
    }
}

/// What a subsystem is before it starts.
pub(crate) struct Setup {
    pub package: Package,
    pub control: ControlConfig,
    pub log: Arc<Logger>,
    pub config: Config,
    pub user_data_path: PathBuf,
    /// Spec directories instead of the installed ones.
    pub schema_roots: Option<Vec<PathBuf>>,
}

pub(crate) struct Runtime {
    pub this: Weak<Runtime>,
    pub name: String,
    pub orch: ControlClient,
    pub log: Arc<Logger>,
    pub package: Package,
    pub lifecycle: Lifecycle,
    /// Spec directories instead of the installed ones.
    schema_roots: Option<Vec<PathBuf>>,
    hooks: RwLock<Option<Arc<Hooks>>>,
    declarations: Mutex<Declarations>,
    registry: RwLock<Option<Arc<PreparedRegistry>>>,
    pub registration: Mutex<Registration>,
    session: Mutex<Option<Session>>,
    pub route_checked: Mutex<Option<Instant>>,
    pub clock_refreshed: Mutex<Option<Instant>>,
    pub periods: Periods,
    stream: RwLock<Option<Arc<EventStream>>>,
    pub subscribers: RwLock<BTreeMap<String, EventHandler>>,
    pub events: Mutex<Option<EventThread>>,
    pub servers: Servers,
    pub operations: Operations,
    pub calls: Calls,
    pub frames: Frames,
    pub config: Mutex<Config>,
    pub user_data_path: PathBuf,
    shutdown: (Mutex<bool>, Condvar),
}

impl Runtime {
    pub fn new(setup: Setup) -> Arc<Self> {
        let Setup { package, control, log, config, user_data_path, schema_roots } = setup;
        let name = package.manifest.name.clone();
        let state = if package.missing_bindings().is_empty() { DeviceState::Booting } else { DeviceState::WaitingBinding };
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            orch: ControlClient::for_subsystem(control, &name),
            declarations: Mutex::new(Declarations::new(&package)),
            name,
            package,
            log,
            config: Mutex::new(config),
            user_data_path,
            lifecycle: Lifecycle::new(state),
            schema_roots,
            hooks: RwLock::default(),
            registry: RwLock::default(),
            registration: Mutex::default(),
            session: Mutex::default(),
            route_checked: Mutex::default(),
            clock_refreshed: Mutex::default(),
            periods: Periods::from_env(),
            stream: RwLock::default(),
            subscribers: RwLock::default(),
            events: Mutex::default(),
            servers: Servers::default(),
            operations: Operations::default(),
            calls: Calls::default(),
            frames: Frames::default(),
            shutdown: Default::default(),
        })
    }

    pub fn set_hooks(&self, hooks: Hooks) {
        *write(&self.hooks) = Some(Arc::new(hooks));
    }

    /// Calls the subsystem of the author. A panic fails the transition.
    pub fn run_hook(&self, hook: Hook<'_>) -> Result<()> {
        let hooks = read(&self.hooks).clone();
        match hooks {
            Some(hooks) => catch_panic(|| hooks(hook)),
            None => Ok(()),
        }
    }

    /// Adds a declaration, which is possible only in `on_initialize`.
    pub fn declare(&self, what: &str, add: impl FnOnce(&mut Declarations) -> Result<()>) -> Result<()> {
        let mut declarations = lock(&self.declarations);
        if !declarations.is_open {
            return Err(Error::Contract(format!("{what} can be registered only in on_initialize")));
        }
        add(&mut declarations)
    }

    /// Adds an endpoint that the manifest allows. `kind` is its key there.
    pub fn declare_endpoint(&self, kind: &str, name: &str, add: impl FnOnce(&mut Declarations) -> Result<()>) -> Result<()> {
        self.declare(&format!("{kind} endpoint '{name}'"), |declarations| {
            self.package.check_endpoint(kind, name)?;
            add(declarations)
        })
    }

    /// Runs `on_initialize` with the declarations open. Those of an earlier
    /// attempt are forgotten, because it declares all of them again.
    pub(crate) fn collect_declarations(&self, run: impl FnOnce() -> Result<()>) -> Result<()> {
        self.forget_registry();
        self.stop_events();
        if let Some(stream) = self.attached_stream() {
            stream.forget_registrations()?;
        }
        lock(&self.operations.published).clear();
        *lock(&self.declarations) = Declarations { is_open: true, ..Declarations::new(&self.package) };
        let result = run();
        lock(&self.declarations).is_open = false;
        result
    }

    /// Makes this process known to Control and starts the heartbeat, so that
    /// a subsystem whose preparation fails is visible with its state.
    pub(crate) fn register(&self) -> Result<()> {
        let mut session = lock(&self.session);
        let mut registration = lock(&self.registration);
        let is_refused = matches!(registration.keeper, ControlRegistrationKeeper::PermanentlyRefused);
        if session.is_some() && !is_refused {
            return Ok(());
        }
        let endpoint = match session.is_some() {
            true => None,
            false => {
                let endpoint = NotifyEndpoint::bind(self.orch.control_socket_path(), &self.log)?;
                registration.notify_endpoint = endpoint.path();
                Some(endpoint)
            }
        };
        let info = self.orch.at_start(
            || self.orch.register_subsystem(&self.name, Some(&registration.notify_endpoint)),
            |message| self.log.info("Registration", message),
        )?;
        registration.keeper = ControlRegistrationKeeper::Registered;
        registration.pool = pool_identity(&info.topic_buffer_pool_name);
        self.report_clock(&info);
        registration.info = Some(info);
        if let Some(endpoint) = endpoint {
            let transitions = TransitionWorker::start(&self.name, self.this.clone())?;
            let (requests, runtime) = (transitions.requests.clone(), self.this.clone());
            let notify = NotifyThread::start(&self.name, endpoint, Arc::clone(&self.log), move |message| {
                if let Some(request) = TransitionRequest::from_message(&message) {
                    if let Some(requests) = &requests {
                        // Fails only while the subsystem ends.
                        let _ = requests.send(request);
                    }
                } else if let Some(runtime) = runtime.upgrade() {
                    runtime.apply_event_announcement(&message);
                }
            })?;
            *session = Some(Session {
                upkeep: Upkeep::start(&self.name, self.this.clone())?,
                notify,
                transitions,
            });
        }
        Ok(self.send_status(&registration)?)
    }

    pub(crate) fn report_clock(&self, info: &RegistrationInfo) {
        if let Some(failure) = &info.clock_failure {
            self.log.warning("Clock", failure);
        }
    }

    fn apply_event_announcement(&self, message: &JsonValue) {
        let Some(stream) = self.attached_stream() else { return };
        if let Err(error) = stream.apply_notification(message) {
            self.log.error("SHM", format!("An Event announcement could not be applied: {error}"));
        }
    }

    /// Compares the declarations with the manifest and its contracts, and
    /// prepares the codec of every message in use.
    pub(crate) fn prepare(&self) -> Result<()> {
        let mut declarations = lock(&self.declarations);
        self.package.check_registered(&declarations.registered(&self.package))?;
        let Declarations { contracts, generated, endpoints, .. } = &mut *declarations;
        let mut messages: BTreeSet<String> = generated.keys().map(|reference| reference.to_string()).collect();
        messages.extend(self.package.action_messages()?);
        let (registry, report) = crate::runtime_codecs::prepare_registry(
            contracts, &messages, &self.package.message_contracts(), self.schema_roots.clone())?;
        for check in generated.values() {
            check(&registry)?;
        }
        endpoints.apply_timing(contracts)?;
        if let Some(summary) = self.package.binding_summary() {
            self.log.info(LOG_ID, summary);
        }
        if !report.api_contracts.is_empty() || !report.components.is_empty() {
            let join = |ids: Vec<&str>| if ids.is_empty() { "-".to_string() } else { ids.join(", ") };
            self.log.info(LOG_ID, format!("Contract validation passed [components={}; api_contracts={}]",
                join(report.components.iter().map(|component| component.id.as_str()).collect()),
                join(report.api_contracts.iter().map(|api| api.id.as_str()).collect())));
        }
        self.check_type_names(contracts)?;
        *write(&self.registry) = Some(registry);
        Ok(())
    }

    /// Types without a dictionary entry are found by name only.
    fn check_type_names(&self, contracts: &DeclaredSubsystem) -> Result<()> {
        let policy = ContractPolicy::from_env();
        let problems = if policy == ContractPolicy::Off { Vec::new() } else { contracts.unknown_type_names() };
        match (policy, problems.is_empty()) {
            (ContractPolicy::Strict, true) => self.log.info(LOG_ID, "Runtime contract type validation passed [policy=strict]"),
            (_, true) => {}
            (ContractPolicy::Strict, false) => return Err(Error::Contract(problems.join("; "))),
            (_, false) => self.log.warning(LOG_ID,
                format!("Runtime contract type validation warnings: {}", problems.join("; "))),
        }
        Ok(())
    }

    /// Tells Control the message identity, then allocates the Event topics.
    pub(crate) fn activate(&self) -> Result<()> {
        let registry = self.registry()?;
        {
            let mut registration = lock(&self.registration);
            let identity = CodecIdentity::of(&registry);
            self.orch.update_subsystem_status_confirmed(self.compose_status(&registration.notify_endpoint, &identity, false))
                .map_err(|error| Error::Runtime(format!("Codec identity publication failed: {error}")))?;
            registration.identity = identity;
        }
        let (publications, subscriptions, endpoints) = {
            let declarations = lock(&self.declarations);
            (declarations.publications.clone(), declarations.subscriptions.clone(), declarations.endpoints.clone())
        };
        // A subsystem without Events never maps the pool.
        if !publications.is_empty() || !subscriptions.is_empty() {
            let stream = self.event_stream()?;
            for (topic, buffer) in &publications {
                stream.register_publish(topic, *buffer)?;
            }
            for (topic, size) in &subscriptions {
                stream.subscribe(topic, *size)?;
            }
        }
        self.serve(registry, endpoints);
        Ok(())
    }

    pub(crate) fn forget_registry(&self) {
        *write(&self.registry) = None;
    }

    pub fn registry(&self) -> Result<Arc<PreparedRegistry>> {
        read(&self.registry).clone()
            .ok_or_else(|| Error::Contract("this needs an initialized subsystem; no message is prepared yet".into()))
    }

    /// The type that `topic` was registered with.
    pub fn published_type(&self, topic: &str) -> Option<String> {
        let declarations = lock(&self.declarations);
        declarations.contracts.published_events().into_iter().find(|(known, _)| *known == topic)
            .map(|(_, type_name)| type_name.clone())
    }

    pub fn attached_stream(&self) -> Option<Arc<EventStream>> {
        read(&self.stream).clone()
    }

    /// The Event stream, attached at its first use.
    pub fn event_stream(&self) -> Result<Arc<EventStream>> {
        if let Some(stream) = self.attached_stream() {
            return Ok(stream);
        }
        let registration = lock(&self.registration);
        let mut stream = write(&self.stream);
        if let Some(stream) = &*stream {
            return Ok(Arc::clone(stream));
        }
        let info = registration.info.as_ref()
            .ok_or_else(|| Error::Contract("Events need an initialized subsystem".into()))?;
        let attached = Arc::new(EventStream::attach(&self.name, self.orch.clone(), info, Arc::clone(&self.log))?);
        *stream = Some(Arc::clone(&attached));
        Ok(attached)
    }

    /// Publishes topics that only become known while running. All of them have
    /// the same type and buffer.
    pub(crate) fn publish_later(&self, topics: &[String], type_name: &str, buffer: EventBuffer) -> Result<()> {
        {
            let contracts = &mut lock(&self.declarations).contracts;
            for topic in topics {
                contracts.register_event_publish(topic, type_name);
            }
        }
        self.send_status(&lock(&self.registration))?;
        let stream = self.event_stream()?;
        for topic in topics {
            stream.register_publish(topic, buffer).map_err(|error| Error::Runtime(format!("{topic}: {error}")))?;
        }
        Ok(())
    }

    /// Subscribes to a topic at any time.
    pub(crate) fn subscribe(&self, topic: &str, type_name: &str, size: usize, handler: EventHandler) -> Result<()> {
        write(&self.subscribers).insert(topic.to_string(), handler);
        let is_open = {
            let mut declarations = lock(&self.declarations);
            declarations.contracts.register_event_subscribe(topic, type_name);
            if declarations.is_open {
                declarations.subscriptions.insert(topic.to_string(), size);
            }
            declarations.is_open
        };
        if is_open {
            return Ok(());
        }
        self.send_status(&lock(&self.registration))?;
        self.event_stream()?.subscribe(topic, size)?;
        self.start_events()
    }

    pub(crate) fn send_status(&self, registration: &Registration) -> ClientResult<()> {
        let registry = read(&self.registry).clone();
        let is_available = self.is_initialized() && self.state() != DeviceState::Error;
        // Without usable codecs Control keeps the identity it knows: resources
        // of this subsystem still depend on it.
        let status = match registry.filter(|_| is_available) {
            Some(registry) => self.compose_status(&registration.notify_endpoint, &CodecIdentity::of(&registry), true),
            None => self.compose_status(&registration.notify_endpoint, &registration.identity, false),
        };
        self.orch.update_subsystem_status_confirmed(status)
    }

    fn compose_status(&self, notify_endpoint: &str, identity: &CodecIdentity, is_available: bool) -> JsonValue {
        let state = self.state().as_str();
        let declarations = lock(&self.declarations);
        let contracts = &declarations.contracts;
        let mut status = json!({
            "subsystem": self.name,
            "lifecycle": state,
            "reported_lifecycle": state,
            "publishing": contracts.published_events(),
            "subscribing": contracts.subscribed_events(),
            "control_port": self.control_port(),
            "controls": contracts.control_contracts().keys().collect::<Vec<_>>(),
            "procedures": contracts.procedure_contracts().keys().collect::<Vec<_>>(),
            "operations": contracts.operation_contracts().keys().collect::<Vec<_>>(),
            "control_contracts": contracts.control_contracts(),
            "procedure_contracts": contracts.procedure_contracts(),
            "operation_contracts": contracts.operation_contracts(),
            "codec_metadata": identity.messages,
            "contract_codecs": identity.contracts,
            "codec_context_available": is_available,
            "notify_endpoint": notify_endpoint,
            "spatial_runtime": self.frames.status(),
        });
        self.package.complete_status(&mut status);
        status
    }

    pub(crate) fn has_session(&self) -> bool {
        lock(&self.session).is_some()
    }

    pub(crate) fn wake_upkeep(&self) {
        if let Some(session) = &*lock(&self.session) {
            session.upkeep.wake();
        }
    }

    pub fn request_shutdown(&self) {
        *lock(&self.shutdown.0) = true;
        self.shutdown.1.notify_all();
    }

    pub fn is_shutdown_requested(&self) -> bool {
        *lock(&self.shutdown.0)
    }

    /// Returns after `longest`, or earlier when the shutdown is requested.
    pub fn wait_for_shutdown(&self, longest: Duration) {
        let _ = self.shutdown.1.wait_timeout_while(lock(&self.shutdown.0), longest, |requested| !*requested);
    }

    /// Ends every thread, tells Control and forgets the code of the author.
    pub(crate) fn close(&self) {
        self.stop_events();
        self.close_servers();
        // Its threads are joined without the lock, which they need.
        let session = lock(&self.session).take();
        if let Some(Session { upkeep, notify, transitions }) = session {
            drop(upkeep);
            self.orch.inform_down(&self.name, &lock(&self.registration).notify_endpoint);
            // The worker ends once the notify thread sends it no more requests.
            drop(notify);
            drop(transitions);
        }
        self.calls.close();
        *write(&self.stream) = None;
        *write(&self.registry) = None;
        *write(&self.hooks) = None;
        lock(&self.declarations).endpoints = Endpoints::default();
    }
}

/// Device and inode of a shared-memory object.
pub(crate) fn pool_identity(name: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(PathBuf::from("/dev/shm").join(name.trim_start_matches('/'))).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
