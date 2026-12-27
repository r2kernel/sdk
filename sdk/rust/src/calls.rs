//! Requests to other subsystems: finds the target, checks that it serves the
//! request with the same messages, and exchanges it on a shared-memory lane.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value as JsonValue};

use crate::control::ControlRoute;
use crate::control_runtime::{ControlResponse, ManagedControlClient};
use crate::error::{Error, Result};
use crate::library::clock_now_ns;
use crate::message::Message;
use crate::prepared_codec::PreparedRegistry;
use crate::runtime::Runtime;
use crate::serving::{Plane, OPERATION_CANCEL_TYPED, OPERATION_QUERY_TYPED, OPERATION_START_TYPED, PROCEDURE_CALL_TYPED,
    STRING_VALUE};
use crate::sync::{lock, Slot};
use crate::timing::{CallOptions, ExecutionReport, RequestTiming, Timing};

/// How long an answer about a target is used again.
const ROUTE_LIFETIME: Duration = Duration::from_secs(1);

/// The subsystem that answers a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Target<'a> {
    /// A subsystem by its name.
    Subsystem(&'a str),
    /// Whatever the operator connected to this requirement of the manifest.
    Binding(&'a str),
}

/// An answer as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RawAnswer {
    /// 0 when the request was served; the provider defines other values.
    pub status: u16,
    /// The encoded answer.
    pub payload: Vec<u8>,
    /// When the provider received the request.
    pub timestamp_ns: i64,
    /// How a timed request was executed.
    pub execution: Option<ExecutionReport>,
}

/// The size of the longest messages on a lane that is prepared before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Preparation {
    /// The longest encoded request.
    pub request_bytes: usize,
    /// The longest encoded answer.
    pub response_bytes: usize,
    /// How long the preparation may take; one second by default.
    pub timeout: Duration,
    /// Return the answer before the provider confirmed the release of its
    /// buffer. The next call on the lane waits for that confirmation.
    pub result_ready: bool,
}

impl Preparation {
    /// A lane for messages up to these encoded sizes.
    pub fn new(request_bytes: usize, response_bytes: usize) -> Self {
        Self { request_bytes, response_bytes, timeout: Duration::from_secs(1), result_ready: false }
    }

    /// Sets how long the preparation may take.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets [`result_ready`](Self#structfield.result_ready).
    pub fn result_ready(mut self) -> Self {
        self.result_ready = true;
        self
    }
}

/// The name and fingerprint of a message on both ends of a call.
#[derive(Clone, Copy)]
pub(crate) struct MessageId<'a>(pub &'a str, pub &'a str);

pub(crate) fn id_of<M: Message>() -> MessageId<'static> {
    MessageId(M::REF, M::FINGERPRINT)
}

/// One request to `target`.
pub(crate) struct Exchange<'a> {
    pub target: &'a str,
    pub topic: &'a str,
    /// The endpoint the target must advertise. `None` for the requests about
    /// an Operation that already runs.
    pub endpoint: Option<(Plane, &'a str)>,
    pub messages: &'a [MessageId<'a>],
    pub payload: &'a [u8],
    pub period: Duration,
    pub priority: Option<u8>,
    pub timing: Option<&'a RequestTiming>,
    pub deadline: Instant,
    /// What the provider is told about the deadline.
    pub limit: Duration,
}

struct Lane {
    client: ManagedControlClient,
    result_ready: bool,
    /// The messages compared with the target when the lane was prepared.
    checked: Vec<String>,
}

type LaneKey = (String, String);

#[derive(Default)]
pub(crate) struct Calls {
    /// One lane per target and topic.
    lanes: Mutex<BTreeMap<LaneKey, Arc<Slot<Lane>>>>,
    routes: Mutex<BTreeMap<String, (Instant, Arc<JsonValue>)>>,
    /// Answers of one-way requests that were not collected yet.
    pending: Mutex<BTreeMap<String, Result<RawAnswer>>>,
}

impl Calls {
    /// Forgets every lane. A call in progress ends first and drops its own.
    pub fn close(&self) {
        lock(&self.lanes).clear();
        lock(&self.routes).clear();
        lock(&self.pending).clear();
    }

    fn forget_target(&self, target: &str) {
        lock(&self.routes).remove(target);
    }
}

fn milliseconds(duration: Duration) -> f32 {
    duration.as_secs_f32() * 1000.0
}

fn deadline_after(limit: Duration) -> Result<Instant> {
    if limit.is_zero() || limit.as_millis() > u128::from(u32::MAX) {
        return Err(Error::Contract("the time limit of a call must be positive and below 49 days".into()));
    }
    Ok(Instant::now() + limit)
}

/// Whether a list of the route names endpoints, but not this one.
fn is_missing(route: &JsonValue, list: &str, name: &str) -> bool {
    route[list].as_array().is_some_and(|names| !names.is_empty() && !names.iter().any(|known| known == name))
}

fn check_endpoint(route: &JsonValue, target: &str, plane: Plane, name: &str, period: Duration) -> Result<()> {
    let contract = |text: String| Err(Error::Contract(text));
    match plane {
        Plane::Control => {
            if is_missing(route, "controls", name) {
                return contract(format!("Control endpoint is not advertised by target: {name}"));
            }
            if route["control_contracts"][name]["timing_support"] == "required" && period.is_zero() {
                return contract(format!(
                    "Control endpoint '{name}' on target '{target}' requires positive period_ms and deadline_ms"));
            }
        }
        Plane::Procedure => {
            if route["controls"].as_array().is_some_and(|controls| controls.iter().any(|known| known == name)) {
                return contract(format!(
                    "'{name}' is advertised as a Control endpoint by target '{target}'; use the Control plane"));
            }
            if is_missing(route, "procedures", name) {
                return contract(format!("procedure is not advertised by target: {name}"));
            }
        }
        Plane::Operation if is_missing(route, "operations", name) => {
            return contract(format!("operation is not advertised by target: {name}"));
        }
        Plane::Operation => {}
    }
    Ok(())
}

/// Both ends must have the same definition of every message, and Control must
/// know it from both: it refuses a caller that never announced the message.
fn check_messages(registry: &PreparedRegistry, route: &JsonValue, target: &str, messages: &[MessageId<'_>]) -> Result<()> {
    if let Some(MessageId(reference, _)) = messages.iter().find(|message| !registry.codecs.contains_key(message.0)) {
        return Err(Error::Contract(format!(
            "Message type was not prepared before Ready: {reference}; no contract in the manifest names it, \
             so announce it with register_message in on_initialize")));
    }
    if route["codec_context_available"] == false {
        return Err(Error::Contract(format!("Prepared codec context unavailable for {target}")));
    }
    for MessageId(reference, fingerprint) in messages {
        let received = &route["codec_metadata"][reference]["fingerprint"];
        if received != fingerprint {
            return Err(Error::Contract(format!(
                "Prepared schema mismatch for {target}: {reference}; expected {fingerprint}, received {}",
                received.as_str().unwrap_or("missing codec identity"))));
        }
    }
    Ok(())
}

impl Runtime {
    fn lane(&self, target: &str, topic: &str) -> Arc<Slot<Lane>> {
        let mut lanes = lock(&self.calls.lanes);
        let lane = lanes.entry((target.to_string(), topic.to_string())).or_insert_with(|| {
            Arc::new(Slot::new(Lane {
                client: ManagedControlClient::new(self.orch.clone(), self.name.clone()),
                result_ready: false,
                checked: Vec::new(),
            }))
        });
        Arc::clone(lane)
    }

    /// What Control knows about `target`.
    pub(crate) fn route(&self, target: &str, deadline: Instant) -> Result<Arc<JsonValue>> {
        if let Some((resolved, route)) = lock(&self.calls.routes).get(target) {
            if resolved.elapsed() < ROUTE_LIFETIME {
                return Ok(Arc::clone(route));
            }
        }
        let route = self.ask_for_route(target, deadline)?;
        if route["res"] != "ok" {
            self.calls.forget_target(target);
            let reason = route["error"].as_str().map(|reason| format!(" ({reason})")).unwrap_or_default();
            return Err(Error::Runtime(format!("failed to resolve target subsystem: {target}{reason}")));
        }
        let route = Arc::new(route);
        lock(&self.calls.routes).insert(target.to_string(), (Instant::now(), Arc::clone(&route)));
        Ok(route)
    }

    fn ask_for_route(&self, target: &str, deadline: Instant) -> Result<JsonValue> {
        Ok(self.orch.exchange_until(&json!({"cmd": "resolve_control_target", "subsystem": target}), deadline)?)
    }

    /// Checks the target and points the lane at it.
    fn aim(&self, lane: &mut Lane, exchange: &Exchange<'_>) -> Result<()> {
        let route = self.route(exchange.target, exchange.deadline)?;
        let address = ControlRoute::from_reply(&route)
            .ok_or_else(|| Error::Runtime(format!("target subsystem has no Control endpoint: {}", exchange.target)))?;
        if let Some((plane, name)) = exchange.endpoint {
            check_endpoint(&route, exchange.target, plane, name, exchange.period)?;
        }
        check_messages(&*self.registry()?, &route, exchange.target, exchange.messages)?;
        lane.client.set_route(exchange.target, address);
        lane.checked = exchange.messages.iter().map(|message| message.0.to_string()).collect();
        Ok(())
    }

    /// One request and its answer. Nothing is sent twice: an error after the
    /// request left does not say whether the provider executed it.
    pub(crate) fn exchange(&self, exchange: &Exchange<'_>) -> Result<ControlResponse> {
        let slot = self.lane(exchange.target, exchange.topic);
        let mut lane = slot.take_until(exchange.deadline)
            .ok_or_else(|| Error::Busy("local Control v5 channel is busy past the exchange deadline".into()))?;
        // A prepared lane was checked before and does not ask Control again.
        let is_checked = lane.client.is_prepared(exchange.target, exchange.topic)
            && exchange.messages.iter().all(|message| lane.checked.iter().any(|known| known == message.0));
        if !is_checked {
            self.aim(&mut lane, exchange)?;
        }
        let payload;
        let payload = match exchange.timing {
            Some(timing) => {
                payload = timing.wrap(exchange.topic, exchange.payload)?;
                &payload
            }
            None => exchange.payload,
        };
        let result_ready = lane.result_ready;
        let answer = lane.client.transact_until(exchange.target, exchange.topic, payload, clock_now_ns(),
            milliseconds(exchange.period), milliseconds(exchange.limit), exchange.priority.map(i32::from), result_ready,
            exchange.deadline);
        match answer {
            Ok(answer) => Ok(answer),
            Err(error) => {
                self.calls.forget_target(exchange.target);
                Err(error.into())
            }
        }
    }

    /// Opens the lane of an endpoint and its buffers before the first call.
    pub(crate) fn prepare_lane(
        &self, target: Target<'_>, plane: Plane, name: &str, messages: &[MessageId<'_>], preparation: Preparation,
    ) -> Result<()> {
        let deadline = deadline_after(preparation.timeout)?;
        let target = self.resolve(target, deadline)?;
        let topic = match plane {
            Plane::Control => name.to_string(),
            Plane::Procedure => format!("{PROCEDURE_CALL_TYPED}{name}"),
            Plane::Operation => format!("{OPERATION_START_TYPED}{name}"),
        };
        let slot = self.lane(&target, &topic);
        let mut lane = slot.take_until(deadline)
            .ok_or_else(|| Error::Busy("local Control v5 channel is busy past the exchange deadline".into()))?;
        self.calls.forget_target(&target);
        // A Control lane may be prepared before its period is known.
        self.aim(&mut lane, &Exchange {
            target: &target, topic: &topic, endpoint: Some((plane, name)), messages, payload: &[],
            period: Duration::from_millis(1), priority: None, timing: None, deadline, limit: preparation.timeout,
        })?;
        lane.result_ready = preparation.result_ready;
        lane.client.prepare_until(&target, &topic, preparation.request_bytes, preparation.response_bytes,
            preparation.timeout, preparation.result_ready, deadline)?;
        Ok(())
    }

    /// Waits until the last answer of a result-ready lane is released.
    pub(crate) fn wait_reclaimed(&self, target: Target<'_>, topic: &str, limit: Duration) -> Result<()> {
        let deadline = deadline_after(limit)?;
        let target = self.resolve(target, deadline)?;
        let slot = self.lane(&target, topic);
        let mut lane = slot.take_until(deadline)
            .ok_or_else(|| Error::Busy("local Control v5 channel is busy past the exchange deadline".into()))?;
        Ok(lane.client.wait_reclaimed_until(&target, topic, deadline)?)
    }

    /// Drops the lanes and everything known about a target.
    pub(crate) fn reconnect(&self, target: Target<'_>, limit: Duration) -> Result<()> {
        let deadline = deadline_after(limit)?;
        let target = self.resolve(target, deadline)?;
        lock(&self.calls.lanes).retain(|(known, _), _| *known != target);
        self.calls.forget_target(&target);
        let route = self.route(&target, deadline)?;
        ControlRoute::from_reply(&route).map(|_| ())
            .ok_or_else(|| Error::Runtime(format!("target subsystem has no Control endpoint: {target}")))
    }

    pub(crate) fn describe_target(&self, target: Target<'_>, limit: Duration) -> Result<Option<Map<String, JsonValue>>> {
        let deadline = deadline_after(limit)?;
        let target = self.resolve(target, deadline)?;
        Ok(match self.ask_for_route(&target, deadline)? {
            JsonValue::Object(route) if route.get("res").is_some_and(|result| result == "ok") => Some(route),
            _ => None,
        })
    }

    /// A Control request with encoded content.
    pub(crate) fn call_control(
        &self, target: Target<'_>, topic: &str, messages: &[MessageId<'_>], payload: &[u8], timing: &Timing,
    ) -> Result<RawAnswer> {
        let deadline = deadline_after(timing.deadline)?;
        let target = self.resolve(target, deadline)?;
        let answer = self.exchange(&Exchange {
            target: &target, topic, endpoint: Some((Plane::Control, topic)), messages, payload, period: timing.period,
            priority: timing.priority, timing: timing.request.as_ref(), deadline, limit: timing.deadline,
        })?;
        open(answer, timing.request.is_some())
    }

    /// A Procedure call with encoded content.
    pub(crate) fn call_procedure(
        &self, target: Target<'_>, name: &str, messages: &[MessageId<'_>], payload: &[u8], options: &CallOptions,
    ) -> Result<RawAnswer> {
        let deadline = deadline_after(options.timeout)?;
        let target = self.resolve(target, deadline)?;
        let answer = self.exchange(&Exchange {
            target: &target, topic: &format!("{PROCEDURE_CALL_TYPED}{name}"), endpoint: Some((Plane::Procedure, name)),
            messages, payload, period: Duration::ZERO, priority: None, timing: options.request.as_ref(), deadline,
            limit: options.timeout,
        })?;
        open(answer, options.request.is_some())
    }

    /// Starts an Operation. Returns the target and the ID of the Operation.
    pub(crate) fn start_operation(
        &self, target: Target<'_>, name: &str, messages: &[MessageId<'_>], payload: &[u8], options: &CallOptions,
    ) -> Result<(String, String)> {
        let deadline = deadline_after(options.timeout)?;
        let target = self.resolve(target, deadline)?;
        let reply = self.operation_exchange(&Exchange {
            target: &target, topic: &format!("{OPERATION_START_TYPED}{name}"), endpoint: Some((Plane::Operation, name)),
            messages, payload, period: Duration::ZERO, priority: None, timing: options.request.as_ref(), deadline,
            limit: options.timeout,
        })?;
        if reply["ok"] != true || reply["accepted"] == false {
            return Err(refusal(&reply, "operation start rejected"));
        }
        match reply["operation_id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => Ok((target, id.to_string())),
            None => Err(Error::Runtime("operation start response did not include an operation_id".into())),
        }
    }

    /// Asks about an Operation, or for its end.
    pub(crate) fn ask_operation(&self, target: Target<'_>, id: &str, cancel: bool, limit: Duration) -> Result<JsonValue> {
        if id.trim().is_empty() {
            return Err(Error::Contract("operation_id is required".into()));
        }
        let deadline = deadline_after(limit)?;
        let target = self.resolve(target, deadline)?;
        let registry = self.registry()?;
        let payload = crate::prepared_codec::managed_encode(&registry, "operation", STRING_VALUE, &json!({"value": id}))?;
        let fingerprint = registry.with_codec(STRING_VALUE, |codec| Ok(codec.metadata().fingerprint.clone()))?;
        let reply = self.operation_exchange(&Exchange {
            target: &target, topic: if cancel { OPERATION_CANCEL_TYPED } else { OPERATION_QUERY_TYPED }, endpoint: None,
            messages: &[MessageId(STRING_VALUE, &fingerprint)], payload: &payload, period: Duration::ZERO, priority: None,
            timing: None, deadline, limit,
        })?;
        if reply["ok"] != true {
            return Err(refusal(&reply, "operation request rejected"));
        }
        Ok(reply)
    }

    fn operation_exchange(&self, exchange: &Exchange<'_>) -> Result<JsonValue> {
        let answer = self.exchange(exchange)?;
        if answer.status != 0 {
            return Err(Error::from_wire(&served_text(&answer.payload, "operation transport failed")));
        }
        serde_json::from_slice(&answer.payload)
            .map_err(|error| Error::Codec(format!("failed to decode operation response: {error}")))
    }

    /// Sends a Control request and keeps its answer for `receive_control`.
    pub(crate) fn send_control(
        &self, target: Target<'_>, topic: &str, messages: &[MessageId<'_>], payload: &[u8], timing: &Timing,
    ) -> Result<()> {
        let name = self.resolve(target, deadline_after(timing.deadline)?)?;
        if lock(&self.calls.pending).contains_key(&name) {
            return Err(Error::Busy(format!("a local Control v5 response for target {name} is still pending")));
        }
        let answer = self.call_control(Target::Subsystem(&name), topic, messages, payload, timing)?;
        lock(&self.calls.pending).insert(name, Ok(answer));
        Ok(())
    }

    pub(crate) fn receive_control(&self, target: Target<'_>) -> Result<Option<RawAnswer>> {
        let name = self.resolve(target, Instant::now() + Duration::from_secs(1))?;
        let answer = lock(&self.calls.pending).remove(&name);
        answer.transpose()
    }

    /// The subsystem behind a target.
    pub(crate) fn resolve(&self, target: Target<'_>, deadline: Instant) -> Result<String> {
        match target {
            Target::Subsystem(name) if name.trim().is_empty() => Err(Error::Contract("the target has no name".into())),
            Target::Subsystem(name) => Ok(name.to_string()),
            Target::Binding(requirement) => self.callable_binding(requirement, deadline).map(|bound| bound.target_subsystem),
        }
    }
}

/// Separates the execution report from the answer of a timed request.
fn open(answer: ControlResponse, is_timed: bool) -> Result<RawAnswer> {
    let ControlResponse { timestamp_ns, status, payload } = answer;
    let report = if is_timed && status == 0 { ExecutionReport::unwrap(&payload) } else { None };
    let (execution, payload) = match report {
        Some((report, content)) => (Some(report), content),
        None => (None, payload),
    };
    if let Some(report) = execution.as_ref().filter(|report| report.status_code != 0) {
        return Err(Error::refused("control_response_error", format!("Control response status={}", report.final_status)));
    }
    Ok(RawAnswer { status, payload, timestamp_ns, execution })
}

fn served_text(payload: &[u8], fallback: &str) -> String {
    match std::str::from_utf8(payload) {
        Ok(text) if !text.trim().is_empty() => text.to_string(),
        _ => fallback.to_string(),
    }
}

/// The content of an answer, or the refusal it carries.
pub(crate) fn read_answer<M: Message>(registry: &PreparedRegistry, answer: &RawAnswer) -> Result<M> {
    if answer.status != 0 {
        return Err(Error::from_wire(&served_text(&answer.payload, &format!("the provider answered with status {}", answer.status))));
    }
    registry.decode(&answer.payload)
}

fn refusal(reply: &JsonValue, fallback: &str) -> Error {
    let text = |key: &str| reply[key].as_str().unwrap_or("").to_string();
    let message = Some(text("error_message")).filter(|text| !text.is_empty()).unwrap_or_else(|| fallback.into());
    Error::refused(text("error_code"), message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::core::common::primitive::v1::Int32Value;
    use serde_json::json;

    #[test]
    fn a_call_needs_messages_that_both_ends_announced() {
        let registry = |messages: &[&str]| {
            let messages = messages.iter().map(|name| name.to_string()).collect();
            crate::runtime_codecs::prepare_registry(&mut Default::default(), &messages, &[], Some(vec![])).unwrap().0
        };
        let refusal = |registry: &PreparedRegistry, route: JsonValue| {
            check_messages(registry, &route, "component.motor", &[id_of::<Int32Value>()]).err().map(|error| error.to_string())
        };
        let route = |fingerprint: &str| json!({"codec_metadata": {Int32Value::REF: {"fingerprint": fingerprint}}});
        let (without, with) = (registry(&[]), registry(&[Int32Value::REF]));

        assert_eq!(refusal(&with, route(Int32Value::FINGERPRINT)), None);
        // Control would refuse this call later, with a text that names no remedy.
        let text = refusal(&without, route(Int32Value::FINGERPRINT)).unwrap();
        assert!(text.starts_with(&format!("Message type was not prepared before Ready: {}", Int32Value::REF)), "{text}");
        assert!(text.contains("register_message"), "{text}");
        assert!(refusal(&with, route("another")).unwrap().contains("received another"));
        assert!(refusal(&with, json!({})).unwrap().contains("received missing codec identity"));
        assert_eq!(refusal(&with, json!({"codec_context_available": false})).unwrap(),
            "Prepared codec context unavailable for component.motor");
    }
}
