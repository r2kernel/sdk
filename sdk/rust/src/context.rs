//! What a subsystem uses to work with the rest of the robot.
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as JsonValue;

use crate::calls::{id_of, read_answer, MessageId, Preparation, RawAnswer, Target};
use crate::clock::ClockSnapshot;
use crate::error::{Error, Result};
use crate::event_stream::{EventBuffer, DEFAULT_TOPIC_BYTES};
use crate::events::EventHandler;
use crate::frames::{FrameLookup, FrameTransform};
use crate::lifecycle::DeviceState;
use crate::logger::Logger;
use crate::message::Message;
use crate::prepared_codec::PreparedRegistry;
use crate::role::{CallsControl, Communicates, Role, ServesControl};
use crate::runtime::{Declarations, Runtime};
use crate::sender::{Caller, HostAuthority, SourceAuthority};
use crate::serving::{is_protocol_topic, Endpoint, Handler, Plane, Reply, Request};
use crate::sync::lock;
use crate::timing::{CallOptions, TimedRequest, Timing, TimingSupport};
use crate::worker::{WorkerPolicy, WorkerStatus};

/// The connection of one subsystem to the robot, for a subsystem with the role
/// `R`. Clones are cheap and may be used by any thread.
///
/// Endpoints are registered in [`Subsystem::on_initialize`](crate::Subsystem::on_initialize),
/// because R2Kernel compares them with the manifest right after it.
pub struct Context<R: Role> {
    pub(crate) runtime: Arc<Runtime>,
    role: PhantomData<fn() -> R>,
}

impl<R: Role> Clone for Context<R> {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.runtime))
    }
}

/// One request that a handler answers.
pub struct Call<R: Role> {
    context: Context<R>,
    name: String,
    caller: Caller,
    timing: Option<TimedRequest>,
    received_at_sync_ns: i64,
    period_ms: f32,
    deadline_ms: f32,
}

impl<R: Role> Call<R> {
    fn new(request: &Request<'_>) -> Self {
        Self {
            context: Context::new(Arc::clone(request.runtime)),
            name: request.name.to_string(),
            caller: request.caller.clone(),
            timing: request.timing.cloned(),
            received_at_sync_ns: request.received_at_sync_ns,
            period_ms: request.period_ms,
            deadline_ms: request.deadline_ms,
        }
    }

    /// The context of this subsystem.
    pub fn context(&self) -> &Context<R> {
        &self.context
    }

    /// The Control topic or the Procedure.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The subsystem that sent the request, `host:<name>` for a request from
    /// another host, or empty when the request did not name its sender. Only
    /// [`source_authority`](Self::source_authority) is proven by R2Kernel.
    pub fn source_subsystem(&self) -> &str {
        &self.caller.name
    }

    /// The registration and the binding of the caller, when Control proved them.
    pub fn source_authority(&self) -> Option<&SourceAuthority> {
        self.caller.source.as_ref()
    }

    /// The other host the request came from, when Control proved it.
    pub fn host_authority(&self) -> Option<&HostAuthority> {
        self.caller.host.as_ref()
    }

    /// The timing the caller sent with the request.
    pub fn timing(&self) -> Option<&TimedRequest> {
        self.timing.as_ref()
    }

    /// When this subsystem received the request.
    pub fn received_at_sync_ns(&self) -> i64 {
        self.received_at_sync_ns
    }

    /// Time between two calls of this Control cycle; zero for a single call.
    pub fn period(&self) -> Duration {
        Duration::try_from_secs_f64(f64::from(self.period_ms) / 1000.0).unwrap_or_default()
    }

    /// The time limit that a Control caller set.
    pub fn deadline(&self) -> Duration {
        Duration::try_from_secs_f64(f64::from(self.deadline_ms) / 1000.0).unwrap_or_default()
    }
}

/// Converts one message between JSON and its encoded bytes.
#[derive(Clone)]
pub struct Codec {
    registry: Arc<PreparedRegistry>,
    reference: String,
}

impl Codec {
    /// The codec of a message that the dictionary has.
    pub(crate) fn new(registry: Arc<PreparedRegistry>, reference: &str) -> Result<Self> {
        registry.with_codec(reference, |_| Ok(()))?;
        Ok(Self { registry, reference: reference.into() })
    }

    /// The name of the message, such as `component.odometry.v2.State`.
    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// Identifies the definition of the message, as in
    /// [`Message::FINGERPRINT`](crate::Message::FINGERPRINT).
    pub fn fingerprint(&self) -> Result<String> {
        self.registry.with_codec(&self.reference, |codec| Ok(codec.metadata().fingerprint.clone()))
    }

    /// The bytes that `value` has as this message.
    pub fn encode_json(&self, value: &JsonValue) -> Result<Vec<u8>> {
        self.registry.encode_json(&self.reference, value)
    }

    /// The JSON form of `payload`.
    pub fn decode_json(&self, payload: &[u8]) -> Result<JsonValue> {
        crate::serving::to_json(&self.registry, "codec", &self.reference, payload)
    }
}

/// One received Event. `M` is its message, or `Vec<u8>` for encoded bytes.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Event<M> {
    /// The name the subscriber registered.
    pub topic: String,
    /// The subsystem that published it, also on another host: the name that
    /// `binding_target` returns for it.
    pub publisher: String,
    /// The value.
    pub message: M,
    /// When the publisher observed the value.
    pub timestamp_ns: i64,
    /// When the publisher sent it.
    pub published_at_sync_ns: i64,
    /// When this subsystem received it.
    pub received_at_sync_ns: i64,
}

impl Declarations {
    pub(crate) fn uses<M: Message>(&mut self) {
        self.generated.insert(M::REF, |registry| registry.check::<M>());
    }

    /// One name must not be a Control endpoint and a Procedure or Operation.
    pub(crate) fn check_free(&self, plane: Plane, name: &str) -> Result<()> {
        let taken: Vec<&str> = [
            (Plane::Control, self.endpoints.controls.contains_key(name)),
            (Plane::Procedure, self.endpoints.procedures.contains_key(name)),
            (Plane::Operation, self.endpoints.operations.contains_key(name)),
        ].into_iter().filter(|(_, exists)| *exists).map(|(plane, _)| plane.as_str()).collect();
        if taken.is_empty() {
            return Ok(());
        }
        Err(Error::Contract(format!(
            "{} endpoint '{name}' conflicts with existing {} endpoint", plane.as_str(), taken.join(", "))))
    }
}

/// The handler of the author behind the bytes of a request.
fn typed_handler<R: Role, Q: Message, A: Message>(
    handler: impl Fn(&Call<R>, Q) -> Result<A> + Send + Sync + 'static,
) -> Handler {
    Arc::new(move |request: &Request<'_>| {
        let content = request.registry.decode::<Q>(request.payload)?;
        let answer = handler(&Call::new(request), content)?;
        Ok(request.registry.encode(&answer)?.into())
    })
}

impl<R: Role> Context<R> {
    pub(crate) fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime, role: PhantomData }
    }

    /// The name of this subsystem.
    pub fn name(&self) -> &str {
        &self.runtime.name
    }

    /// The present state of this subsystem.
    pub fn state(&self) -> DeviceState {
        self.runtime.state()
    }

    /// Whether the subsystem was started and works, possibly degraded.
    pub fn is_operating(&self) -> bool {
        matches!(self.state(), DeviceState::Operating | DeviceState::Degraded)
    }

    /// The log of this subsystem.
    pub fn log(&self) -> &Logger {
        &self.runtime.log
    }

    /// The time that all subsystems of the robot share.
    pub fn now_ns(&self) -> i64 {
        crate::library::clock_now_ns()
    }

    /// Requests `start`, `pause`, `resume`, `stop`, `reset`, `fault` or
    /// `degrade`. Returns whether the subsystem is in the requested state.
    pub fn request_transition(&self, name: &str, reason: Option<&str>) -> bool {
        self.runtime.request_transition(name, reason)
    }

    /// Ends the program that [`run`](crate::run) runs, soon after this call.
    pub fn request_shutdown(&self) {
        self.runtime.request_shutdown();
    }

    /// Folder of the log, the settings and the files of this subsystem.
    pub fn user_data_path(&self) -> &Path {
        &self.runtime.user_data_path
    }

    /// The clocks and how well they are synchronized.
    pub fn clock_snapshot(&self) -> Result<ClockSnapshot> {
        ClockSnapshot::read()
    }

    /// Reads and writes `reference` as JSON, for messages that the program
    /// knows only while it runs.
    pub fn codec(&self, reference: &str) -> Result<Codec> {
        Codec::new(self.runtime.registry()?, reference)
    }

    // --- Settings: the file `config` in the user data folder ---

    /// The setting at `path`, such as `device.port`. A missing setting and an
    /// explicit null are `None`.
    pub fn config(&self, path: &str) -> Option<JsonValue> {
        lock(&self.runtime.config).get(path).cloned()
    }

    /// All settings.
    pub fn config_data(&self) -> serde_json::Map<String, JsonValue> {
        lock(&self.runtime.config).data().clone()
    }

    /// Changes a setting in memory; [`save_config`](Self::save_config) writes it.
    pub fn set_config(&self, path: &str, value: impl Into<JsonValue>) {
        lock(&self.runtime.config).set(path, value.into());
    }

    /// Writes the settings to the file in the user data folder.
    pub fn save_config(&self) -> Result<()> {
        lock(&self.runtime.config).save()
    }

    /// Reads the file again and forgets unsaved changes.
    pub fn reload_config(&self) -> Result<()> {
        lock(&self.runtime.config).reload()
    }

    // --- Coordinate frames ---

    /// Reports where a part of this subsystem is. The last report of every
    /// frame is repeated with the status, so a restarted Control knows it.
    pub fn set_frame_transform(&self, transform: FrameTransform) -> Result<()> {
        self.runtime.set_frame_transform(transform)
    }

    /// Withdraws the transform of the frame `child`. Returns whether it existed.
    pub fn clear_frame_transform(&self, child: &str) -> bool {
        self.runtime.clear_frame_transform(child)
    }

    /// The transforms this subsystem reported.
    pub fn frame_transforms(&self) -> Vec<FrameTransform> {
        self.runtime.frames.all()
    }

    /// Asks Control for the way between two frames of the robot, named
    /// `subsystem/frame` or by a name that only one subsystem uses.
    pub fn lookup_frame_transform(&self, source: &str, target: &str) -> Result<FrameLookup> {
        self.runtime.lookup_frame_transform(source, target)
    }

}

impl<R: Communicates> Context<R> {
    // --- Events ---

    /// Announces that this subsystem uses `M` in calls. Only needed for a
    /// message that is in no contract of the manifest and in no endpoint of
    /// this subsystem.
    pub fn register_message<M: Message>(&self) -> Result<()> {
        self.runtime.declare(&format!("message {}", M::REF), |declarations| {
            declarations.uses::<M>();
            Ok(())
        })
    }

    /// Announces that this subsystem publishes `M` on `topic`.
    pub fn register_event_publish<M: Message>(&self, topic: &str) -> Result<()> {
        self.warn_default_size(topic, M::REF);
        self.register_event_publish_sized::<M>(topic, DEFAULT_TOPIC_BYTES)
    }

    /// Reserves another `buffer` than one for messages up to 1 MiB, such as
    /// `64` or `EventBuffer::new(64).queue_depth(8)`.
    pub fn register_event_publish_sized<M: Message>(&self, topic: &str, buffer: impl Into<EventBuffer>) -> Result<()> {
        self.declare_publication(topic, M::REF, buffer.into(), Declarations::uses::<M>)
    }

    /// Like [`register_event_publish_sized`](Self::register_event_publish_sized)
    /// for bytes of the type `type_name`, which the program encodes itself.
    pub fn register_raw_event_publish(&self, topic: &str, type_name: &str, buffer: impl Into<EventBuffer>) -> Result<()> {
        self.declare_publication(topic, type_name, buffer.into(), |_| {})
    }

    fn warn_default_size(&self, topic: &str, type_name: &str) {
        self.log().warning("SHM", format!("Using default topic size {DEFAULT_TOPIC_BYTES} for '{topic}' ({type_name})"));
    }

    fn declare_publication(
        &self, topic: &str, type_name: &str, buffer: EventBuffer, also: impl FnOnce(&mut Declarations),
    ) -> Result<()> {
        self.runtime.declare_endpoint("publishes", topic, |declarations| {
            declarations.contracts.register_event_publish(topic, type_name);
            declarations.publications.insert(topic.into(), buffer);
            also(declarations);
            Ok(())
        })
    }

    /// Publishes `message`, observed now.
    pub fn publish_event<M: Message>(&self, topic: &str, message: &M) -> Result<()> {
        self.publish_event_at(topic, message, self.now_ns())
    }

    /// Publishes `message` with the time it was observed.
    pub fn publish_event_at<M: Message>(&self, topic: &str, message: &M, timestamp_ns: i64) -> Result<()> {
        let declared = self.runtime.published_type(topic);
        if declared.as_deref().is_some_and(|declared| declared != M::REF) {
            return Err(Error::Contract(format!(
                "Event '{topic}' was registered with the type {}, not {}", declared.unwrap_or_default(), M::REF)));
        }
        self.runtime.package.check_frames(topic, message).inspect_err(|error| self.log().error("Event", error.to_string()))?;
        let payload = self.runtime.registry()?.encode(message)?;
        self.publish_raw_event(topic, &payload, timestamp_ns)
    }

    /// Publishes encoded bytes.
    pub fn publish_raw_event(&self, topic: &str, payload: &[u8], timestamp_ns: i64) -> Result<()> {
        Ok(self.runtime.event_stream()?.publish(topic, payload, timestamp_ns)?)
    }

    /// Calls `handler` for every Event `M` on `topic`. All Event handlers of a
    /// subsystem run one after the other on one thread.
    pub fn register_event_subscribe<M: Message>(
        &self, topic: &str, handler: impl Fn(&Context<R>, Event<M>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        self.warn_default_size(topic, M::REF);
        self.register_event_subscribe_sized(topic, DEFAULT_TOPIC_BYTES, handler)
    }

    /// Reserves `bytes` for one encoded message instead of 1 MiB.
    pub fn register_event_subscribe_sized<M: Message>(
        &self, topic: &str, bytes: usize, handler: impl Fn(&Context<R>, Event<M>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_subscription(topic, M::REF, bytes, Declarations::uses::<M>, Arc::new(move |runtime, event| {
            let message = runtime.registry()?.decode::<M>(&event.message)?;
            handler(&Context::new(Arc::clone(runtime)), Event {
                topic: event.topic.clone(),
                publisher: event.publisher.clone(),
                message,
                timestamp_ns: event.timestamp_ns,
                published_at_sync_ns: event.published_at_sync_ns,
                received_at_sync_ns: event.received_at_sync_ns,
            })
        }))
    }

    /// Receives the bytes of Events with the type `type_name`.
    pub fn register_raw_event_subscribe(
        &self, topic: &str, type_name: &str, bytes: usize,
        handler: impl Fn(&Context<R>, &Event<Vec<u8>>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_subscription(topic, type_name, bytes, |_| {},
            Arc::new(move |runtime, event| handler(&Context::new(Arc::clone(runtime)), event)))
    }

    fn declare_subscription(
        &self, topic: &str, type_name: &str, bytes: usize, also: impl FnOnce(&mut Declarations), handler: EventHandler,
    ) -> Result<()> {
        self.runtime.declare_endpoint("subscribes", topic, |declarations| {
            declarations.contracts.register_event_subscribe(topic, type_name);
            also(declarations);
            Ok(())
        })?;
        self.runtime.subscribe(topic, type_name, bytes, handler)
    }

    // --- Procedures ---

    /// Answers calls of the Procedure `name`. Handlers run on several threads
    /// at the same time. An error becomes the answer of the caller.
    pub fn register_procedure<Q: Message, A: Message>(
        &self, name: &str, handler: impl Fn(&Call<R>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_procedure::<Q, A>(name, None, typed_handler(handler))
    }

    /// Like [`register_procedure`](Self::register_procedure) with the rule for
    /// timed requests. Without it the rule of the declared contract is used.
    pub fn register_procedure_with<Q: Message, A: Message>(
        &self, name: &str, timing: TimingSupport, handler: impl Fn(&Call<R>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_procedure::<Q, A>(name, Some(timing), typed_handler(handler))
    }

    /// Answers with encoded bytes. The types are names of messages in the
    /// dictionary, which the handler reads and writes itself.
    pub fn register_raw_procedure(
        &self, name: &str, request_type: &str, response_type: &str,
        handler: impl Fn(&Call<R>, &[u8]) -> Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Result<()> {
        let handler: Handler = Arc::new(move |request: &Request<'_>| Ok(handler(&Call::new(request), request.payload)?.into()));
        self.add_procedure(name, request_type, response_type, None, handler, |_| {})
    }

    fn declare_procedure<Q: Message, A: Message>(
        &self, name: &str, timing: Option<TimingSupport>, handler: Handler,
    ) -> Result<()> {
        self.add_procedure(name, Q::REF, A::REF, timing, handler, |declarations| {
            declarations.uses::<Q>();
            declarations.uses::<A>();
        })
    }

    fn add_procedure(
        &self, name: &str, request_type: &str, response_type: &str, timing: Option<TimingSupport>, handler: Handler,
        also: impl FnOnce(&mut Declarations),
    ) -> Result<()> {
        self.runtime.declare_endpoint("procedures", name, |declarations| {
            declarations.check_free(Plane::Procedure, name)?;
            declarations.contracts.register_procedure(name, request_type, response_type, timing);
            also(declarations);
            declarations.endpoints.procedures.insert(name.into(), Endpoint {
                handler, request_type: request_type.into(), response_type: response_type.into(),
                timing: timing.unwrap_or_default(), is_transparent: false,
            });
            Ok(())
        })
    }

    /// Calls a Procedure of `target`.
    pub fn call_procedure<Q: Message, A: Message>(
        &self, target: Target<'_>, name: &str, request: &Q, options: impl Into<CallOptions>,
    ) -> Result<A> {
        let registry = self.runtime.registry()?;
        let payload = registry.encode(request)?;
        let answer = self.runtime.call_procedure(target, name, &[id_of::<Q>(), id_of::<A>()], &payload, &options.into())?;
        read_answer(&registry, &answer)
    }

    /// Calls a Procedure of the subsystem that is connected to `binding`.
    pub fn call_bound_procedure<Q: Message, A: Message>(
        &self, binding: &str, name: &str, request: &Q, options: impl Into<CallOptions>,
    ) -> Result<A> {
        self.call_procedure(Target::Binding(binding), name, request, options)
    }

    /// Calls a Procedure with encoded bytes.
    pub fn call_raw_procedure(
        &self, target: Target<'_>, name: &str, payload: &[u8], options: impl Into<CallOptions>,
    ) -> Result<RawAnswer> {
        self.runtime.call_procedure(target, name, &[], payload, &options.into())
    }

    /// Opens the connection for a Procedure before its first call.
    pub fn prepare_procedure<Q: Message, A: Message>(
        &self, target: Target<'_>, name: &str, preparation: Preparation,
    ) -> Result<()> {
        self.runtime.prepare_lane(target, Plane::Procedure, name, &[id_of::<Q>(), id_of::<A>()], preparation)
    }

    /// What Control knows about `target` now, such as its `host`, `control_port`,
    /// `controls`, `procedures` and `operations`. `None` when Control has no way to it.
    pub fn resolve_control_target(
        &self, target: Target<'_>, timeout: Duration,
    ) -> Result<Option<serde_json::Map<String, JsonValue>>> {
        self.runtime.describe_target(target, timeout)
    }

    /// Closes the connections to `target` and looks it up again.
    pub fn reconnect(&self, target: Target<'_>, timeout: Duration) -> Result<()> {
        self.runtime.reconnect(target, timeout)
    }
}

impl<R: ServesControl> Context<R> {
    /// Answers Control requests on `topic`. Requests of different callers run
    /// at the same time, each on the thread of its connection.
    pub fn register_control_endpoint<Q: Message, A: Message>(
        &self, topic: &str, handler: impl Fn(&Call<R>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_control(topic, Q::REF, A::REF, None, false, typed_handler(handler), |declarations| {
            declarations.uses::<Q>();
            declarations.uses::<A>();
        })
    }

    /// Like [`register_control_endpoint`](Self::register_control_endpoint) with
    /// the rule for timed requests. Without it the rule of the declared
    /// contract is used.
    pub fn register_control_endpoint_with<Q: Message, A: Message>(
        &self, topic: &str, timing: TimingSupport, handler: impl Fn(&Call<R>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_control(topic, Q::REF, A::REF, Some(timing), false, typed_handler(handler), |declarations| {
            declarations.uses::<Q>();
            declarations.uses::<A>();
        })
    }

    /// Answers with bytes and a status of its own. The handler also gets the
    /// envelope of a timed request; nothing is checked or converted.
    pub fn register_raw_control_endpoint(
        &self, topic: &str, handler: impl Fn(&Call<R>, &[u8]) -> Result<(u16, Vec<u8>)> + Send + Sync + 'static,
    ) -> Result<()> {
        let handler: Handler = Arc::new(move |request: &Request<'_>| {
            handler(&Call::new(request), request.payload).map(|(status, payload)| Reply { status, payload })
        });
        self.declare_control(topic, "bytes", "bytes", Some(TimingSupport::None), true, handler, |_| {})?;
        self.runtime.package.check_raw_control(topic)
    }

    #[allow(clippy::too_many_arguments)]
    fn declare_control(
        &self, topic: &str, request_type: &str, response_type: &str, timing: Option<TimingSupport>,
        is_transparent: bool, handler: Handler, also: impl FnOnce(&mut Declarations),
    ) -> Result<()> {
        if is_protocol_topic(topic) {
            return Err(Error::Contract(format!("Control endpoint conflicts with an SDK Protocol topic: {topic}")));
        }
        self.runtime.declare_endpoint("controls", topic, |declarations| {
            if declarations.endpoints.controls.contains_key(topic) {
                return Err(Error::Contract(format!("Control endpoint '{topic}' is already registered")));
            }
            declarations.check_free(Plane::Control, topic)?;
            declarations.contracts.register_control(topic, request_type, response_type, timing);
            also(declarations);
            declarations.endpoints.controls.insert(topic.into(), Endpoint {
                handler, request_type: request_type.into(), response_type: response_type.into(),
                timing: timing.unwrap_or_default(), is_transparent,
            });
            Ok(())
        })
    }

    /// Address and port for Control requests from other hosts. Port 0 lets
    /// R2Kernel choose one.
    pub fn bind_control(&self, host: &str, port: u16) -> Result<()> {
        self.runtime.declare("the Control address", |_| {
            *lock(&self.runtime.servers.bind) = (host.into(), port);
            Ok(())
        })
    }

    /// Scheduling of the threads that answer requests, one for each connected
    /// caller. A thread that does not get it refuses its caller. Possible only
    /// while no caller is connected.
    pub fn configure_control_worker(&self, policy: WorkerPolicy, priority: i32, cpus: &[usize]) -> Result<()> {
        self.runtime.servers.workers.configure(policy, priority, cpus)
    }

    /// The threads that were configured since the last
    /// [`configure_control_worker`](Self::configure_control_worker).
    pub fn control_worker_status(&self) -> Vec<WorkerStatus> {
        self.runtime.servers.workers.status()
    }
}

impl<R: CallsControl> Context<R> {
    /// One Control request to `target` and its answer. The request is never
    /// sent twice; after [`Error::Timeout`] it is unknown whether it ran.
    pub fn transact_control<Q: Message, A: Message>(
        &self, target: Target<'_>, topic: &str, request: &Q, timing: Timing,
    ) -> Result<A> {
        let registry = self.runtime.registry()?;
        let payload = registry.encode(request)?;
        let answer = self.runtime.call_control(target, topic, &[id_of::<Q>(), id_of::<A>()], &payload, &timing)?;
        read_answer(&registry, &answer)
    }

    /// One Control request to the subsystem that is connected to `binding`.
    pub fn transact_bound_control<Q: Message, A: Message>(
        &self, binding: &str, topic: &str, request: &Q, timing: Timing,
    ) -> Result<A> {
        self.transact_control(Target::Binding(binding), topic, request, timing)
    }

    /// One Control request with encoded bytes. The answer has the status of
    /// the provider, which may be other than 0.
    pub fn transact_raw_control(
        &self, target: Target<'_>, topic: &str, payload: &[u8], timing: Timing,
    ) -> Result<RawAnswer> {
        self.runtime.call_control(target, topic, &[], payload, &timing)
    }

    /// Opens the connection for a Control topic before its first call, so that
    /// no call of the cycle has to do it.
    pub fn prepare_control<Q: Message, A: Message>(
        &self, target: Target<'_>, topic: &str, preparation: Preparation,
    ) -> Result<()> {
        self.runtime.prepare_lane(target, Plane::Control, topic, &[id_of::<Q>(), id_of::<A>()], preparation)
    }

    /// Like [`prepare_control`](Self::prepare_control) for encoded bytes.
    pub fn prepare_raw_control(&self, target: Target<'_>, topic: &str, preparation: Preparation) -> Result<()> {
        self.runtime.prepare_lane(target, Plane::Control, topic, &[] as &[MessageId<'_>], preparation)
    }

    /// Waits until the provider released the last answer of a connection that
    /// was prepared with [`Preparation::result_ready`].
    pub fn wait_control_reclaimed(&self, target: Target<'_>, topic: &str, timeout: Duration) -> Result<()> {
        self.runtime.wait_reclaimed(target, topic, timeout)
    }

    /// Sends a Control request and keeps its answer for
    /// [`receive_control`](Self::receive_control).
    pub fn send_control<Q: Message>(&self, target: Target<'_>, topic: &str, request: &Q, timing: Timing) -> Result<()> {
        let payload = self.runtime.registry()?.encode(request)?;
        self.runtime.send_control(target, topic, &[id_of::<Q>()], &payload, &timing)
    }

    /// The answer of the last [`send_control`](Self::send_control) to `target`.
    pub fn receive_control(&self, target: Target<'_>) -> Result<Option<RawAnswer>> {
        self.runtime.receive_control(target)
    }
}
