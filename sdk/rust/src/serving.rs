//! Answers the requests that Control forwards: Control endpoints, Procedures
//! and Operations.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value as JsonValue};

use crate::admission::Admission;
use crate::control_runtime::{ControlRequest, ControlResponse, HandlerRegistration, ManagedControlServer};
use crate::error::{Error, Result};
use crate::library::clock_now_ns;
use crate::operations::OperationEndpoint;
use crate::prepared_codec::{managed_decode, managed_encode, PreparedRegistry};
use crate::runtime::Runtime;
use crate::sender::Caller;
use crate::declared::DeclaredSubsystem;
use crate::sync::{catch_panic, lock, read, write};
use crate::timing::{TimedRequest, TimingSupport};
use crate::worker::Workers;

const LOG_ID: &str = "Procedure";
/// How long the end of the subsystem waits for running Control and Procedure
/// handlers. `on_terminate` runs afterwards in any case: Control kills a
/// managed program 3 s after it asked it to end.
const HANDLER_GRACE: Duration = Duration::from_secs(1);
/// The same refusal as in the other SDKs.
const NO_PROCEDURE_SERVER: &str = "procedure server is not running";
pub(crate) const NO_OPERATION_SERVER: &str = "operation server is not running";
pub(crate) const PROCEDURE_CALL: &str = "procedure.call";
pub(crate) const PROCEDURE_CALL_TYPED: &str = "procedure.call_typed/";
pub(crate) const OPERATION_START: &str = "operation.start";
pub(crate) const OPERATION_START_TYPED: &str = "operation.start_typed/";
pub(crate) const OPERATION_CANCEL_TYPED: &str = "operation.cancel_typed";
pub(crate) const OPERATION_QUERY_TYPED: &str = "operation.query_typed";
pub(crate) const STRING_VALUE: &str = "msg.core.common.primitive.v1/StringValue";

/// Whether a topic belongs to the Procedure and Operation protocols.
pub(crate) fn is_protocol_topic(topic: &str) -> bool {
    topic.starts_with("procedure.") || topic.starts_with("operation.")
}

/// The three kinds of requests a subsystem can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plane {
    Control,
    Procedure,
    Operation,
}

impl Plane {
    pub const ALL: [Self; 3] = [Self::Control, Self::Procedure, Self::Operation];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Procedure => "procedure",
            Self::Operation => "operation",
        }
    }
}

/// One request as its handler gets it. `payload` has no timing envelope.
pub(crate) struct Request<'a> {
    pub runtime: &'a Arc<Runtime>,
    pub registry: &'a Arc<PreparedRegistry>,
    pub name: &'a str,
    pub caller: &'a Caller,
    pub payload: &'a [u8],
    pub timing: Option<&'a TimedRequest>,
    pub received_at_sync_ns: i64,
    pub period_ms: f32,
    pub deadline_ms: f32,
}

pub(crate) struct Reply {
    /// 0 when the request was served. Only raw Control endpoints use others.
    pub status: u16,
    pub payload: Vec<u8>,
}

impl From<Vec<u8>> for Reply {
    fn from(payload: Vec<u8>) -> Self {
        Self { status: 0, payload }
    }
}

pub(crate) type Handler = Arc<dyn Fn(&Request<'_>) -> Result<Reply> + Send + Sync>;

/// A registered Control endpoint or Procedure.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub handler: Handler,
    pub request_type: String,
    pub response_type: String,
    pub timing: TimingSupport,
    /// The handler gets the bytes as they arrived, with any envelope.
    pub is_transparent: bool,
}

/// What this subsystem serves, fixed when it was initialized.
#[derive(Clone, Default)]
pub(crate) struct Endpoints {
    pub controls: BTreeMap<String, Endpoint>,
    pub procedures: BTreeMap<String, Endpoint>,
    pub operations: BTreeMap<String, Arc<OperationEndpoint>>,
}

impl Endpoints {
    /// Takes the timing rules, some of which come from the contracts.
    pub fn apply_timing(&mut self, contracts: &DeclaredSubsystem) -> Result<()> {
        for (topic, endpoint) in &mut self.controls {
            if let Some(contract) = contracts.control_contracts().get(topic) {
                endpoint.timing = TimingSupport::parse(&contract.timing_support)?;
            }
        }
        for (name, endpoint) in &mut self.procedures {
            if let Some(contract) = contracts.procedure_contracts().get(name) {
                endpoint.timing = TimingSupport::parse(&contract.timing_support)?;
            }
        }
        for (name, endpoint) in &mut self.operations {
            if let Some(contract) = contracts.operation_contracts().get(name) {
                Arc::make_mut(endpoint).timing = TimingSupport::parse(&contract.timing_support)?;
            }
        }
        Ok(())
    }
}

struct Serving {
    registry: Arc<PreparedRegistry>,
    endpoints: Endpoints,
}

pub(crate) struct Servers {
    serving: RwLock<Option<Arc<Serving>>>,
    pub admission: Admission,
    server: Mutex<Option<ManagedControlServer>>,
    /// The registration of `server`, readable while a server starts or stops.
    registration: Mutex<Option<HandlerRegistration>>,
    pub bind: Mutex<(String, u16)>,
    pub workers: Arc<Workers>,
}

impl Default for Servers {
    fn default() -> Self {
        Self {
            serving: RwLock::default(),
            admission: Admission::default(),
            server: Mutex::default(),
            registration: Mutex::default(),
            bind: Mutex::new(("0.0.0.0".into(), 0)),
            workers: Arc::default(),
        }
    }
}

thread_local! {
    static HANDLING: Cell<usize> = const { Cell::new(0) };
}

/// Whether this thread runs a handler of a request, an Event or an Operation.
pub(crate) fn is_handling() -> bool {
    HANDLING.get() > 0
}

/// Runs a handler of the author. A panic becomes an error: one bad request
/// must not end the subsystem.
pub(crate) fn run_handler<T>(handler: impl FnOnce() -> Result<T>) -> Result<T> {
    HANDLING.set(HANDLING.get() + 1);
    let result = catch_panic(handler);
    HANDLING.set(HANDLING.get() - 1);
    result
}

fn answer(received: i64, status: u16, payload: impl Into<Vec<u8>>) -> ControlResponse {
    ControlResponse { timestamp_ns: received, status, payload: payload.into() }
}

fn json_answer(received: i64, value: JsonValue) -> ControlResponse {
    answer(received, 0, value.to_string())
}

/// The refusal of a JSON request, with the ID of the request when it had one.
fn refusal(kind: Plane, request_id: Option<&str>, code: &str, message: impl Into<String>) -> JsonValue {
    let mut reply = json!({"ok": false, "error_code": code, "error_message": message.into()});
    if kind == Plane::Operation {
        reply["accepted"] = json!(false);
    }
    if let Some(id) = request_id {
        reply["request_id"] = json!(id);
    }
    reply
}

/// The code and the text of a failed handler for a JSON reply.
fn failure_fields(error: &Error) -> (&str, String) {
    match error {
        Error::Refused { code, message } if !code.is_empty() => (code, message.clone()),
        _ => ("execution_failed", error.to_wire()),
    }
}

/// A JSON request. An empty payload counts as an empty request.
struct JsonRequest {
    fields: Map<String, JsonValue>,
    id: String,
}

impl JsonRequest {
    fn parse(payload: &[u8]) -> Result<Self> {
        let fields = if payload.is_empty() { Map::new() } else {
            match serde_json::from_slice(payload) {
                Ok(JsonValue::Object(fields)) => fields,
                Ok(_) => return Err(Error::Codec("the request is not a JSON object".into())),
                Err(error) => return Err(Error::Codec(error.to_string())),
            }
        };
        let id = text(fields.get("request_id"));
        Ok(Self { fields, id })
    }

    fn name(&self, key: &str) -> String {
        text(self.fields.get(key)).trim().to_string()
    }

    /// The parameters as the bytes of `reference`.
    fn parameters(&self, registry: &PreparedRegistry, topic: &str, reference: &str) -> Result<Vec<u8>> {
        let parameters = self.fields.get("params").unwrap_or(&JsonValue::Null);
        if parameters.get("request_header").is_some() && parameters.get("payload_ref").is_some() {
            return Err(Error::Codec("a JSON request with a timing envelope is not supported; use the typed request".into()));
        }
        if !reference.contains('/') {
            return Ok(parameters.to_string().into_bytes());
        }
        let empty = JsonValue::Object(Map::new());
        let value = if parameters.is_null() { &empty } else { parameters };
        Ok(managed_encode(registry, topic, reference, value)?)
    }
}

fn text(value: Option<&JsonValue>) -> String {
    match value {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Bytes of the type `reference` as JSON; raw types that are not JSON as hex.
pub(crate) fn to_json(registry: &PreparedRegistry, topic: &str, reference: &str, payload: &[u8]) -> Result<JsonValue> {
    if reference.contains('/') {
        return Ok(managed_decode(registry, topic, reference, payload)?);
    }
    Ok(serde_json::from_slice(payload).unwrap_or_else(|_| JsonValue::String(crate::hex::encode(payload))))
}

impl Runtime {
    pub(crate) fn serve(&self, registry: Arc<PreparedRegistry>, endpoints: Endpoints) {
        *write(&self.servers.serving) = Some(Arc::new(Serving { registry, endpoints }));
    }

    pub(crate) fn is_serving(&self, plane: Plane) -> bool {
        self.servers.admission.is_open(plane)
    }

    pub(crate) fn handler_registration(&self) -> Option<HandlerRegistration> {
        lock(&self.servers.registration).clone()
    }

    pub(crate) fn control_port(&self) -> Option<u16> {
        lock(&self.servers.registration).as_ref().map(HandlerRegistration::port)
    }

    /// Starts to answer every kind of request that has an endpoint.
    pub(crate) fn start_servers(&self) -> Result<()> {
        let Some(serving) = read(&self.servers.serving).clone() else { return Ok(()) };
        for plane in Plane::ALL {
            let has_endpoints = match plane {
                Plane::Control => !serving.endpoints.controls.is_empty(),
                Plane::Procedure => !serving.endpoints.procedures.is_empty(),
                Plane::Operation => !serving.endpoints.operations.is_empty(),
            };
            if has_endpoints {
                self.start_server(plane)?;
            }
        }
        Ok(())
    }

    /// Answers requests of `plane` from now on. Has no effect when it does already.
    pub(crate) fn start_server(&self, plane: Plane) -> Result<()> {
        if read(&self.servers.serving).is_none() {
            return Err(Error::Contract(format!("the {} server needs an initialized subsystem", plane.as_str())));
        }
        {
            let mut server = lock(&self.servers.server);
            self.servers.admission.set_open(plane, true);
            if server.is_some() {
                return Ok(());
            }
            let (host, port) = lock(&self.servers.bind).clone();
            let runtime = self.this.clone();
            let started = ManagedControlServer::start(&self.name, self.orch.clone(), &host, port, Arc::clone(&self.log),
                Arc::clone(&self.servers.workers), Arc::new(move |request| match runtime.upgrade() {
                    Some(runtime) => runtime.dispatch(request),
                    None => answer(request.timestamp_ns, 1, "the subsystem has ended"),
                }));
            match started {
                Ok(started) => {
                    *lock(&self.servers.registration) = Some(started.handler_registration());
                    *server = Some(started);
                }
                Err(error) => {
                    self.servers.admission.set_open(plane, false);
                    return Err(error.into());
                }
            }
        }
        self.send_lifecycle_status();
        Ok(())
    }

    /// Admits no more requests of `plane`. When it was the last one, this waits
    /// a limited time for the handlers that still run.
    pub(crate) fn stop_server(&self, plane: Plane) -> Result<()> {
        if is_handling() {
            return Err(Error::Contract("a handler cannot stop the server that runs it".into()));
        }
        if self.servers.admission.set_open(plane, false) && plane == Plane::Operation {
            self.stop_operations();
        }
        if !Plane::ALL.into_iter().any(|plane| self.is_serving(plane)) {
            let server = lock(&self.servers.server).take();
            *lock(&self.servers.registration) = None;
            // Without the lock above, which the handlers may need.
            if server.is_some_and(|server| !server.stop()) {
                self.log.warning(LOG_ID, "A handler still runs after its server stopped; it does not end");
            }
        }
        Ok(())
    }

    /// Lets the handlers that run end, for a limited time. No handler starts any
    /// more, but the server still answers, so that callers learn the refusal.
    pub(crate) fn finish_requests(&self) {
        let (admission, deadline) = (&self.servers.admission, Instant::now() + HANDLER_GRACE);
        self.stop_operations();
        if !admission.wait_idle(&[Plane::Control, Plane::Procedure], deadline) {
            self.log.warning(LOG_ID, "A Control or Procedure handler still runs; the subsystem ends without it");
        }
    }

    fn stop_servers(&self) {
        for plane in Plane::ALL {
            // Only a handler is refused, and `terminate` refused it before.
            let _ = self.stop_server(plane);
        }
    }

    /// Forgets the handlers of the author.
    pub(crate) fn close_servers(&self) {
        self.stop_servers();
        *write(&self.servers.serving) = None;
    }

    /// Answers one request. Every failure is an answer, never a lost request.
    pub(crate) fn dispatch(self: &Arc<Self>, request: ControlRequest) -> ControlResponse {
        let received = clock_now_ns();
        let Some(serving) = read(&self.servers.serving).clone() else {
            return answer(received, 1, "the subsystem is not initialized");
        };
        let caller = match Caller::read(&request.sender, &request.topic, request.manager_verified) {
            Ok(caller) => caller,
            Err(reason) => return answer(received, 1, reason),
        };
        let topic = request.topic.as_str();
        let incoming = Incoming { runtime: self, serving: &serving, caller: &caller, request: &request, received };
        if topic == PROCEDURE_CALL || topic.starts_with(PROCEDURE_CALL_TYPED) {
            let admitted = self.servers.admission.enter(Plane::Procedure);
            return match topic.strip_prefix(PROCEDURE_CALL_TYPED) {
                Some(_) if admitted.is_none() => answer(received, 1, NO_PROCEDURE_SERVER),
                Some(name) => incoming.typed_procedure(name),
                None => incoming.json_procedure(admitted.is_some()),
            };
        }
        match topic {
            OPERATION_START => return incoming.start_operation(None),
            OPERATION_CANCEL_TYPED | "operation.cancel" => return incoming.find_operation(true),
            OPERATION_QUERY_TYPED | "operation.query" => return incoming.find_operation(false),
            _ => {}
        }
        if let Some(name) = topic.strip_prefix(OPERATION_START_TYPED) {
            return incoming.start_operation(Some(name));
        }
        let admitted = self.servers.admission.enter(Plane::Control);
        match serving.endpoints.controls.get(topic) {
            Some(endpoint) if admitted.is_some() => incoming.control(endpoint),
            _ => answer(received, 1, Vec::new()),
        }
    }
}

/// One request on its way to its handler.
struct Incoming<'a> {
    runtime: &'a Arc<Runtime>,
    serving: &'a Serving,
    caller: &'a Caller,
    request: &'a ControlRequest,
    received: i64,
}

impl Incoming<'_> {
    /// Calls the handler and puts the timing report around a timed answer.
    fn call(&self, kind: Plane, name: &str, endpoint: &Endpoint, payload: &[u8]) -> Result<Reply> {
        let timed = if endpoint.is_transparent { None } else { TimedRequest::unwrap(payload)? };
        let (timing, payload) = match &timed {
            Some((timing, content)) => (Some(timing), content.as_slice()),
            None => (None, payload),
        };
        let (period_ms, deadline_ms) = (self.request.period_ms, self.request.deadline_ms);
        endpoint.timing.check(kind.as_str(), name, timing, period_ms, deadline_ms)?;
        let mut reply = run_handler(|| (endpoint.handler)(&Request {
            runtime: self.runtime,
            registry: &self.serving.registry,
            name,
            caller: self.caller,
            payload,
            timing,
            received_at_sync_ns: self.received,
            period_ms,
            deadline_ms,
        }))?;
        if let (Some(timing), 0) = (timing, reply.status) {
            reply.payload = timing.answer(self.received, &reply.payload)?;
        }
        Ok(reply)
    }

    fn control(&self, endpoint: &Endpoint) -> ControlResponse {
        let topic = &self.request.topic;
        match self.call(Plane::Control, topic, endpoint, &self.request.payload) {
            Ok(reply) => answer(self.received, reply.status, reply.payload),
            Err(error) => {
                self.log_failure("Control", &format!("Control endpoint '{topic}' failed"), &error);
                answer(self.received, 1, error.to_wire())
            }
        }
    }

    /// A refusal is an answer of the author; everything else needs attention.
    fn log_failure(&self, subject: &str, what: &str, error: &Error) {
        let text = format!("{what}: {error}");
        match error {
            Error::Refused { .. } => self.runtime.log.debug(subject, text),
            _ => self.runtime.log.error(subject, text),
        }
    }

    fn typed_procedure(&self, name: &str) -> ControlResponse {
        let Some(endpoint) = self.serving.endpoints.procedures.get(name) else {
            return answer(self.received, 1, format!("unknown typed procedure: {name}"));
        };
        match self.call(Plane::Procedure, name, endpoint, &self.request.payload) {
            Ok(reply) => answer(self.received, reply.status, reply.payload),
            Err(error) => {
                self.log_failure(LOG_ID, &format!("Typed procedure request '{name}' failed"), &error);
                answer(self.received, 1, error.to_wire())
            }
        }
    }

    fn json_procedure(&self, is_admitted: bool) -> ControlResponse {
        let message = match JsonRequest::parse(&self.request.payload) {
            Ok(message) => message,
            Err(error) => {
                return json_answer(self.received, refusal(Plane::Procedure, Some(""), "execution_failed", error.to_wire()));
            }
        };
        let name = message.name("procedure");
        let refuse = |code: &str, text: String| {
            json_answer(self.received, refusal(Plane::Procedure, Some(&message.id), code, text))
        };
        if !is_admitted {
            return refuse("unavailable", NO_PROCEDURE_SERVER.into());
        }
        if name.is_empty() {
            return refuse("invalid_argument", "missing procedure name".into());
        }
        let Some(endpoint) = self.serving.endpoints.procedures.get(&name) else {
            return refuse("not_found", format!("unknown procedure: {name}"));
        };
        let registry = &self.serving.registry;
        let result = message.parameters(registry, &name, &endpoint.request_type)
            .and_then(|payload| self.call(Plane::Procedure, &name, endpoint, &payload))
            .and_then(|reply| to_json(registry, &name, &endpoint.response_type, &reply.payload));
        match result {
            Ok(result) => json_answer(self.received, json!({"request_id": message.id, "ok": true, "result": result})),
            Err(error) => {
                self.log_failure(LOG_ID, &format!("Procedure '{name}' failed"), &error);
                let (code, text) = failure_fields(&error);
                refuse(code, text)
            }
        }
    }

    /// Accepts an Operation. `typed_name` is `None` for a JSON request.
    fn start_operation(&self, typed_name: Option<&str>) -> ControlResponse {
        let message = match typed_name {
            Some(_) => None,
            None => match JsonRequest::parse(&self.request.payload) {
                Ok(message) => Some(message),
                Err(error) => {
                    return json_answer(self.received, refusal(Plane::Operation, Some(""), "execution_failed", error.to_wire()));
                }
            },
        };
        let id = message.as_ref().map(|message| message.id.as_str());
        let name = match (&message, typed_name) {
            (Some(message), _) => message.name("operation"),
            (None, name) => name.unwrap_or_default().to_string(),
        };
        let refuse = |code: &str, text: String| json_answer(self.received, refusal(Plane::Operation, id, code, text));
        let Some(_admitted) = self.runtime.servers.admission.enter(Plane::Operation) else {
            return refuse("unavailable", NO_OPERATION_SERVER.into());
        };
        if name.is_empty() {
            return refuse("invalid_argument", "missing operation name".into());
        }
        let Some(endpoint) = self.serving.endpoints.operations.get(&name) else {
            return refuse("not_found", format!("unknown operation: {name}"));
        };
        let registry = &self.serving.registry;
        let accepted = (|| {
            let encoded;
            let payload = match &message {
                Some(message) => {
                    encoded = message.parameters(registry, &name, &endpoint.request_type)?;
                    &encoded
                }
                None => &self.request.payload,
            };
            let (timing, content) = match TimedRequest::unwrap(payload)? {
                Some((timing, content)) => (Some(timing), content),
                None => (None, payload.clone()),
            };
            endpoint.timing.check("operation", &name, timing.as_ref(), self.request.period_ms, self.request.deadline_ms)?;
            endpoint.check_request(registry, &content)?;
            self.runtime.accept_operation(&name, Arc::clone(endpoint), Arc::clone(registry), content,
                self.caller.clone(), timing, self.received)
        })();
        match accepted {
            Ok(operation_id) => {
                let mut reply = json!({"ok": true, "accepted": true, "operation_id": operation_id, "state": "queued"});
                if let Some(id) = id {
                    reply["request_id"] = json!(id);
                }
                json_answer(self.received, reply)
            }
            Err(error) => {
                self.log_failure("Operation", &format!("Operation '{name}' was not started"), &error);
                let (code, text) = failure_fields(&error);
                refuse(code, text)
            }
        }
    }

    /// Answers a cancel or a query request.
    fn find_operation(&self, cancel: bool) -> ControlResponse {
        let parsed = if self.request.topic.ends_with("_typed") {
            managed_decode(&self.serving.registry, &self.request.topic, STRING_VALUE, &self.request.payload)
                .map(|value| (String::new(), text(value.get("value")).trim().to_string()))
                .map_err(Error::from)
        } else {
            JsonRequest::parse(&self.request.payload).map(|message| (message.id.clone(), message.name("operation_id")))
        };
        let (request_id, operation_id) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                return json_answer(self.received, refusal(Plane::Procedure, Some(""), "execution_failed", error.to_wire()));
            }
        };
        let refuse = |code: &str, text: String| {
            json_answer(self.received, refusal(Plane::Procedure, Some(&request_id), code, text))
        };
        if operation_id.is_empty() {
            return refuse("invalid_argument", "missing operation_id".into());
        }
        let found = if cancel { self.runtime.cancel_operation(&operation_id) } else { self.runtime.describe_operation(&operation_id) };
        match found {
            Some(mut reply) => {
                reply["request_id"] = json!(request_id);
                reply["ok"] = json!(true);
                json_answer(self.received, reply)
            }
            None => refuse("not_found", format!("unknown operation: {operation_id}")),
        }
    }
}

#[cfg(test)]
#[path = "serving_tests.rs"]
mod tests;
