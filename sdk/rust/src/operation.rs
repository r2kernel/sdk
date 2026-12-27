//! Operations as an author sees them: the running call on the side of the
//! provider, the started Operation and its updates on the side of the caller.
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as JsonValue;

use crate::calls::{id_of, Target};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::message::Message;
use crate::operation_event::{EventKind, EventPayload, OperationEvent, EVENT_BYTES};
use crate::operations::{OperationEndpoint, OperationHandler, Record};
use crate::role::{Communicates, Role};
use crate::prepared_codec::PreparedRegistry;
use crate::sender::HostAuthority;
use crate::serving::Plane;
use crate::timing::{CallOptions, TimedRequest, TimingSupport};

/// The content of the state events of an Operation: `()` when a state is only
/// a word, or a message.
pub trait OperationState: Sized + 'static {
    #[doc(hidden)]
    const TYPE: &'static str;
    #[doc(hidden)]
    fn read(decoder: Decoder<'_>, payload: &[u8]) -> Result<Self>;
}

/// Reads messages with the dictionary of the running subsystem.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Decoder<'a>(&'a PreparedRegistry);

impl OperationState for () {
    const TYPE: &'static str = "string";
    fn read(_: Decoder<'_>, _: &[u8]) -> Result<Self> {
        Ok(())
    }
}

impl<M: Message> OperationState for M {
    const TYPE: &'static str = M::REF;
    fn read(decoder: Decoder<'_>, payload: &[u8]) -> Result<Self> {
        decoder.0.decode(payload)
    }
}

/// An Operation while its handler runs, with feedback `F` and states `S`.
pub struct OperationCall<R: Role, F, S = ()> {
    context: Context<R>,
    record: Arc<Record>,
    content: PhantomData<fn(F, S)>,
}

impl<R: Role, F: Message, S: OperationState> OperationCall<R, F, S> {
    /// The context of this subsystem.
    pub fn context(&self) -> &Context<R> {
        &self.context
    }

    /// Identifies this run of the Operation.
    pub fn id(&self) -> &str {
        &self.record.id
    }

    /// The name of the Operation, such as `navigate`.
    pub fn name(&self) -> &str {
        &self.record.name
    }

    /// The subsystem that started the Operation, as in
    /// [`Call::source_subsystem`](crate::Call::source_subsystem).
    pub fn source_subsystem(&self) -> &str {
        &self.record.caller.name
    }

    /// The other host the request came from, when Control proved it.
    pub fn host_authority(&self) -> Option<&HostAuthority> {
        self.record.caller.host.as_ref()
    }

    /// The timing the caller sent with the request.
    pub fn timing(&self) -> Option<&TimedRequest> {
        self.record.timing.as_ref()
    }

    /// When this subsystem accepted the request.
    pub fn accepted_at_sync_ns(&self) -> i64 {
        self.record.accepted_at_sync_ns
    }

    /// Whether the caller, or the end of this subsystem, asks the Operation to
    /// stop. A handler checks this regularly and returns soon after.
    pub fn is_cancel_requested(&self) -> bool {
        self.record.is_cancel_requested()
    }

    /// The error of a handler that stopped because of a cancel request and has
    /// no result. The Operation ends as `canceled`, not as `failed`.
    pub fn canceled(&self) -> Error {
        Error::refused(crate::operations::CANCELED, "the Operation was canceled")
    }

    /// Sends progress to everyone who subscribed to this Operation.
    pub fn publish_feedback(&self, feedback: &F) -> Result<()> {
        let payload = self.record.registry.encode(feedback)?;
        self.context.runtime.publish_operation_feedback(&self.record, payload)
    }

    /// Publishes a state of this Operation, such as `approaching`. The words
    /// `succeeded`, `failed` and `canceled` end the Operation. After a cancel
    /// request only those are published.
    pub fn publish_state(&self, state: &str) -> Result<()> {
        self.context.runtime.publish_operation_state(&self.record, state, None)
    }

    /// Ends the Operation as failed, with a result that says how far it came.
    /// The value that the handler returns afterwards is ignored.
    pub fn fail_with<A: Message>(&self, code: &str, message: &str, result: &A) -> Result<()> {
        if A::REF != self.record.endpoint.result_type {
            return Err(Error::Contract(format!(
                "the result of Operation '{}' is {}, not {}", self.name(), self.record.endpoint.result_type, A::REF)));
        }
        let result = self.record.registry.encode(result)?;
        self.context.runtime.complete_operation(&self.record, "failed", Some(result), Some((code.into(), message.into())));
        Ok(())
    }
}

impl<R: Role, F: Message, S: Message> OperationCall<R, F, S> {
    /// Like [`publish_state`](Self::publish_state) with the content of the state.
    pub fn publish_state_with(&self, state: &str, content: &S) -> Result<()> {
        let payload = self.record.registry.encode(content)?;
        self.context.runtime.publish_operation_state(&self.record, state, Some(payload))
    }
}

/// An Operation that another subsystem accepted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct OperationHandle {
    /// The subsystem that runs it.
    pub target: String,
    /// The name of the Operation, such as `navigate`.
    pub operation: String,
    /// Identifies this run of the Operation.
    pub operation_id: String,
}

impl OperationHandle {
    /// The handle of an Operation that was started earlier, for example before a
    /// restart of this program.
    pub fn new(target: impl Into<String>, operation: impl Into<String>, operation_id: impl Into<String>) -> Self {
        Self { target: target.into(), operation: operation.into(), operation_id: operation_id.into() }
    }
}

/// What the provider knows about an Operation.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OperationStatus {
    /// `queued`, `running`, `succeeded`, `failed`, `canceled` or a state of the
    /// Operation itself.
    pub state: String,
    /// Someone asked the Operation to stop.
    pub cancel_requested: bool,
    /// How much feedback was published.
    pub feedback_count: u64,
    /// When the request was accepted.
    pub created_ns: i64,
    /// When the status last changed.
    pub updated_ns: i64,
    /// The result as JSON, once there is one.
    pub result: Option<JsonValue>,
    /// Code and text of a failure.
    pub error: Option<(String, String)>,
}

impl OperationStatus {
    /// Whether the Operation ended as `succeeded`, `failed` or `canceled`.
    pub fn is_finished(&self) -> bool {
        crate::operations::is_terminal(&self.state)
    }
}

/// One event of an Operation, with feedback `F`, results `A` and states `S`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OperationUpdate<F, A, S = ()> {
    /// Identifies the run of the Operation.
    pub operation_id: String,
    /// What happened.
    pub content: OperationContent<F, A, S>,
    /// When the provider published it.
    pub timestamp_ns: i64,
}

/// What an [`OperationUpdate`] says.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum OperationContent<F, A, S = ()> {
    /// Progress of the running Operation.
    Feedback(F),
    /// Follows the final state when the Operation has a result.
    Result(A),
    /// The Operation changed its state.
    #[non_exhaustive]
    State {
        /// `cancel_requested`, `succeeded`, `failed`, `canceled` or a state of
        /// the Operation itself. Queuing and starting are not published.
        state: String,
        /// Someone asked the Operation to stop.
        cancel_requested: bool,
        /// The content that the provider published with the state.
        content: Option<S>,
    },
}

impl<R: Communicates> Context<R> {
    /// Runs `handler` for every accepted request, one Operation after the
    /// other. Its result ends the Operation as `succeeded`, or as `canceled`
    /// after a cancel request; an error ends it as `failed`.
    pub fn register_operation<Q: Message, F: Message, A: Message, S: OperationState>(
        &self, name: &str, handler: impl Fn(&OperationCall<R, F, S>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_operation(name, None, handler)
    }

    /// Like [`register_operation`](Self::register_operation) with the rule for
    /// timed requests. Without it the rule of the declared contract is used.
    pub fn register_operation_with<Q: Message, F: Message, A: Message, S: OperationState>(
        &self, name: &str, timing: TimingSupport,
        handler: impl Fn(&OperationCall<R, F, S>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        self.declare_operation(name, Some(timing), handler)
    }

    fn declare_operation<Q: Message, F: Message, A: Message, S: OperationState>(
        &self, name: &str, timing: Option<TimingSupport>,
        handler: impl Fn(&OperationCall<R, F, S>, Q) -> Result<A> + Send + Sync + 'static,
    ) -> Result<()> {
        let handler: OperationHandler = Arc::new(move |runtime, record| {
            let request = record.registry.decode::<Q>(&record.request)?;
            let call = OperationCall {
                context: Context::new(Arc::clone(runtime)), record: Arc::clone(record), content: PhantomData,
            };
            record.registry.encode(&handler(&call, request)?)
        });
        self.runtime.declare_endpoint("operations", name, |declarations| {
            declarations.check_free(Plane::Operation, name)?;
            declarations.contracts.register_operation(name, Q::REF, F::REF, A::REF, S::TYPE, timing);
            declarations.uses::<Q>();
            declarations.uses::<F>();
            declarations.uses::<A>();
            declarations.endpoints.operations.insert(name.into(), Arc::new(OperationEndpoint {
                handler,
                check: |registry, payload| registry.decode::<Q>(payload).map(|_| ()),
                request_type: Q::REF.into(),
                feedback_type: F::REF.into(),
                result_type: A::REF.into(),
                state_type: S::TYPE.into(),
                timing: timing.unwrap_or_default(),
            }));
            Ok(())
        })
    }

    /// Starts an Operation of `target`. Returns once it is accepted.
    pub fn start_operation<Q: Message>(
        &self, target: Target<'_>, operation: &str, request: &Q, options: impl Into<CallOptions>,
    ) -> Result<OperationHandle> {
        let payload = self.runtime.registry()?.encode(request)?;
        let (target, operation_id) =
            self.runtime.start_operation(target, operation, &[id_of::<Q>()], &payload, &options.into())?;
        Ok(OperationHandle { target, operation: operation.into(), operation_id })
    }

    /// Starts an Operation of the subsystem that is connected to `binding`.
    pub fn start_bound_operation<Q: Message>(
        &self, binding: &str, operation: &str, request: &Q, options: impl Into<CallOptions>,
    ) -> Result<OperationHandle> {
        self.start_operation(Target::Binding(binding), operation, request, options)
    }

    /// Opens the connection for an Operation before its first start.
    pub fn prepare_operation<Q: Message>(
        &self, target: Target<'_>, operation: &str, preparation: crate::Preparation,
    ) -> Result<()> {
        self.runtime.prepare_lane(target, Plane::Operation, operation, &[id_of::<Q>()], preparation)
    }

    /// Asks the provider for the present status of an Operation.
    pub fn query_operation(&self, operation: &OperationHandle, timeout: Duration) -> Result<OperationStatus> {
        let reply = self.runtime.ask_operation(
            Target::Subsystem(&operation.target), &operation.operation_id, false, timeout)?;
        let text = |key: &str| reply[key].as_str().unwrap_or("").to_string();
        Ok(OperationStatus {
            state: text("state"),
            cancel_requested: reply["cancel_requested"] == true,
            feedback_count: reply["feedback_count"].as_u64().unwrap_or(0),
            created_ns: reply["created_ts"].as_i64().unwrap_or(0),
            updated_ns: reply["updated_ts"].as_i64().unwrap_or(0),
            result: reply.get("result").filter(|result| !result.is_null()).cloned(),
            error: reply.get("error_code").map(|_| (text("error_code"), text("error_message"))),
        })
    }

    /// Asks the provider to stop an Operation. Returns whether the request
    /// counts; an Operation that already ended is not canceled any more.
    pub fn cancel_operation(&self, operation: &OperationHandle, timeout: Duration) -> Result<bool> {
        let reply = self.runtime.ask_operation(
            Target::Subsystem(&operation.target), &operation.operation_id, true, timeout)?;
        Ok(reply["cancel_requested"] == true)
    }

    /// Calls `handler` for the feedback, the states and the result of every
    /// run of one Operation of the subsystem `target`. May be called at any
    /// time; events published before are not delivered.
    pub fn subscribe_operation<F: Message, A: Message, S: OperationState>(
        &self, target: &str, operation: &str,
        handler: impl Fn(&Context<R>, OperationUpdate<F, A, S>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        if operation.trim().is_empty() {
            return Err(Error::Contract("the Operation has no name".into()));
        }
        let handler = Arc::new(handler);
        for kind in EventKind::ALL {
            let handler = Arc::clone(&handler);
            self.runtime.subscribe(&kind.topic(target, operation), "bytes", EVENT_BYTES, Arc::new(move |runtime, event| {
                let update = runtime.registry().and_then(|registry| read_update(&registry, &event.message))
                    .map_err(|error| Error::Codec(format!("Failed to decode Operation event '{}': {error}", event.topic)))?;
                handler(&Context::new(Arc::clone(runtime)), update)
            }))?;
        }
        Ok(())
    }
}

fn read_update<F: Message, A: Message, S: OperationState>(registry: &PreparedRegistry, wire: &[u8]) -> Result<OperationUpdate<F, A, S>> {
    let event = OperationEvent::decode(wire)?;
    let expected = match event.kind {
        EventKind::Feedback => F::REF,
        EventKind::Result => A::REF,
        EventKind::State => S::TYPE,
    };
    let payload = match event.payload {
        EventPayload::None => None,
        EventPayload::Typed(bytes) if event.payload_type == expected => Some(bytes),
        EventPayload::Json(text) if expected.contains('/') => {
            let value: JsonValue = serde_json::from_slice(&text).map_err(|error| Error::Codec(error.to_string()))?;
            Some(registry.encode_json(expected, &value)?)
        }
        EventPayload::Json(text) => Some(text),
        EventPayload::Typed(_) | EventPayload::Raw(_) => {
            return Err(Error::Codec(format!("its content is {}, not {expected}", event.payload_type)));
        }
    };
    let missing = || Error::Codec(format!("the {} event has no content", event.kind.as_str()));
    let content = match event.kind {
        EventKind::Feedback => OperationContent::Feedback(registry.decode(&payload.ok_or_else(missing)?)?),
        EventKind::Result => OperationContent::Result(registry.decode(&payload.ok_or_else(missing)?)?),
        EventKind::State => OperationContent::State {
            state: event.state.unwrap_or_default(),
            cancel_requested: event.cancel_requested,
            content: payload.map(|payload| S::read(Decoder(registry), &payload)).transpose()?,
        },
    };
    Ok(OperationUpdate { operation_id: event.operation_id, content, timestamp_ns: event.timestamp_ns })
}
