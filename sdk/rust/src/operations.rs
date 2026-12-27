//! Operations this subsystem provides: long work that a caller starts, follows
//! through feedback, result and state events, and can cancel.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::error::{Error, Result};
use crate::library::clock_now_ns;
use crate::operation_event::{EventKind, EventPayload, OperationEvent, EVENT_BYTES};
use crate::prepared_codec::PreparedRegistry;
use crate::runtime::Runtime;
use crate::sender::Caller;
use crate::serving::{run_handler, to_json, Plane, NO_OPERATION_SERVER};
use crate::sync::lock;
use crate::timing::{TimedRequest, TimingSupport};

const LOG_ID: &str = "Operation";
/// How long a stop waits for running Operations before it cancels them, then
/// for the canceled ones, and how long it takes at most with the worker.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const CANCEL_GRACE: Duration = Duration::from_millis(250);
const STOP_GRACE: Duration = Duration::from_millis(1500);
/// Finished Operations that can still be queried.
const KEPT_RESULTS: usize = 1024;

const CANCEL_REQUESTED: &str = "cancel_requested";
pub(crate) const CANCELED: &str = "canceled";

pub(crate) fn is_terminal(state: &str) -> bool {
    matches!(state, "succeeded" | "failed" | "canceled")
}

/// Runs one Operation and returns its encoded result.
pub(crate) type OperationHandler = Arc<dyn Fn(&Arc<Runtime>, &Arc<Record>) -> Result<Vec<u8>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct OperationEndpoint {
    pub handler: OperationHandler,
    /// Refuses a request that cannot be read before it is accepted.
    pub check: fn(&PreparedRegistry, &[u8]) -> Result<()>,
    pub request_type: String,
    pub feedback_type: String,
    pub result_type: String,
    pub state_type: String,
    pub timing: TimingSupport,
}

impl OperationEndpoint {
    pub fn check_request(&self, registry: &PreparedRegistry, payload: &[u8]) -> Result<()> {
        (self.check)(registry, payload)
    }

    fn payload_type(&self, kind: EventKind) -> &str {
        match kind {
            EventKind::Feedback => &self.feedback_type,
            EventKind::Result => &self.result_type,
            EventKind::State => &self.state_type,
        }
    }
}

/// One accepted Operation.
pub(crate) struct Record {
    pub id: String,
    pub name: String,
    pub endpoint: Arc<OperationEndpoint>,
    pub registry: Arc<PreparedRegistry>,
    pub request: Vec<u8>,
    pub caller: Caller,
    pub timing: Option<TimedRequest>,
    pub accepted_at_sync_ns: i64,
    /// Held from a change of the state until its event is published, so that
    /// observers get the events in the order of the changes. Taken before
    /// `progress`, which the handler reads at any time.
    events: Mutex<()>,
    progress: Mutex<Progress>,
}

struct Progress {
    state: String,
    cancel_requested: bool,
    updated_ns: i64,
    feedback_count: u64,
    result: Option<Vec<u8>>,
    error: Option<(String, String)>,
    state_payload: Option<Vec<u8>>,
}

impl Record {
    pub fn is_cancel_requested(&self) -> bool {
        lock(&self.progress).cancel_requested
    }

    fn is_finished(&self) -> bool {
        is_terminal(&lock(&self.progress).state)
    }

    /// The reply of a query, without the fields of the request.
    fn describe(&self) -> JsonValue {
        let progress = lock(&self.progress);
        let mut reply = json!({
            "operation_id": self.id, "operation": self.name, "state": progress.state,
            "cancel_requested": progress.cancel_requested, "updated_ts": progress.updated_ns,
            "created_ts": self.accepted_at_sync_ns, "feedback_count": progress.feedback_count,
            "timed": self.timing.is_some(),
        });
        let payload = |kind: EventKind, bytes: &[u8]| {
            to_json(&self.registry, &self.name, self.endpoint.payload_type(kind), bytes)
                .unwrap_or_else(|error| JsonValue::String(format!("undecodable: {error}")))
        };
        if let Some(result) = &progress.result {
            reply["result"] = payload(EventKind::Result, result);
        }
        if let Some((code, message)) = &progress.error {
            reply["error_code"] = json!(code);
            reply["error_message"] = json!(message);
        }
        if let Some(state_payload) = &progress.state_payload {
            reply["state_payload"] = payload(EventKind::State, state_payload);
        }
        reply
    }
}

#[derive(Default)]
struct Table {
    by_id: BTreeMap<String, Arc<Record>>,
    /// Oldest first.
    finished: VecDeque<String>,
}

/// The thread that runs Operations one after the other.
struct Worker {
    queue: Sender<Arc<Record>>,
    ended: Arc<(Mutex<bool>, Condvar)>,
}

#[derive(Default)]
pub(crate) struct Operations {
    table: Mutex<Table>,
    /// Signalled when an Operation finishes.
    finished: Condvar,
    worker: Mutex<Option<Worker>>,
    /// Operations whose event topics exist.
    pub published: Mutex<BTreeSet<String>>,
    /// Gets a copy of every published event.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub observer: Mutex<Option<Sender<(String, Vec<u8>)>>>,
}

impl Runtime {
    /// Refuses the Operation when its event topics cannot be allocated, or when
    /// the server stopped while Control was still allocating them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accept_operation(
        &self, name: &str, endpoint: Arc<OperationEndpoint>, registry: Arc<PreparedRegistry>, request: Vec<u8>,
        caller: Caller, timing: Option<TimedRequest>, received: i64,
    ) -> Result<String> {
        // Only here. An event, and above all the cancel request of a subsystem
        // that ends, must never wait for Control.
        self.prepare_operation_topics(name).map_err(|error| Error::Refused {
            code: "resource_exhausted".into(), message: format!("failed to allocate operation topics: {error}"),
        })?;
        let id = crate::hex::random()?;
        let record = Arc::new(Record {
            id: id.clone(), name: name.to_string(), endpoint, registry, request, caller, timing,
            accepted_at_sync_ns: received,
            events: Mutex::new(()),
            progress: Mutex::new(Progress {
                state: "queued".into(), cancel_requested: false, updated_ns: received, feedback_count: 0,
                result: None, error: None, state_payload: None,
            }),
        });
        // `stop_operations` reads the table after the admission ended. So it
        // finds this Operation there, or the Operation is refused here.
        let mut table = lock(&self.operations.table);
        if !self.servers.admission.admits(Plane::Operation) {
            return Err(Error::Refused { code: "unavailable".into(), message: NO_OPERATION_SERVER.into() });
        }
        let mut worker = lock(&self.operations.worker);
        let queue = match &*worker {
            Some(worker) => worker.queue.clone(),
            None => {
                let started = Worker::start(&self.name, self.this.clone())?;
                worker.insert(started).queue.clone()
            }
        };
        table.by_id.insert(id.clone(), Arc::clone(&record));
        queue.send(record).map_err(|_| Error::Runtime("the Operation worker has ended".into()))?;
        Ok(id)
    }

    fn operation(&self, id: &str) -> Option<Arc<Record>> {
        lock(&self.operations.table).by_id.get(id).cloned()
    }

    pub(crate) fn describe_operation(&self, id: &str) -> Option<JsonValue> {
        self.operation(id).map(|record| record.describe())
    }

    /// Asks an Operation to end. Its handler decides when it does.
    pub(crate) fn cancel_operation(&self, id: &str) -> Option<JsonValue> {
        let record = self.operation(id)?;
        Some(self.request_cancel(&record, false))
    }

    /// The handler may end as soon as it sees the request. Its last events wait
    /// until the request itself is published. With `only_queued` an Operation
    /// whose handler started goes on.
    fn request_cancel(&self, record: &Record, only_queued: bool) -> JsonValue {
        let _in_order = lock(&record.events);
        let reply = {
            let mut progress = lock(&record.progress);
            if !is_terminal(&progress.state) && (!only_queued || progress.state == "queued") {
                progress.cancel_requested = true;
                progress.updated_ns = clock_now_ns();
            }
            json!({"operation_id": record.id, "state": progress.state, "cancel_requested": progress.cancel_requested})
        };
        if reply["cancel_requested"] == true {
            if let Err(error) = self.change_operation_state(record, CANCEL_REQUESTED, None) {
                self.log.error(LOG_ID, format!("The cancel request of Operation '{}' was not published: {error}", record.name));
            }
        }
        reply
    }

    pub(crate) fn publish_operation_feedback(&self, record: &Record, payload: Vec<u8>) -> Result<()> {
        let _in_order = lock(&record.events);
        let updated = {
            let mut progress = lock(&record.progress);
            progress.feedback_count += 1;
            progress.updated_ns = clock_now_ns();
            progress.updated_ns
        };
        self.publish_operation_event(record, EventKind::Feedback, None, false, Some(payload), updated)
    }

    /// Publishes a state. After the end, and after a cancel request, only the
    /// states that belong there are published.
    pub(crate) fn publish_operation_state(&self, record: &Record, state: &str, payload: Option<Vec<u8>>) -> Result<()> {
        let _in_order = lock(&record.events);
        self.change_operation_state(record, state, payload)
    }

    /// The caller holds `record.events`.
    fn change_operation_state(&self, record: &Record, state: &str, payload: Option<Vec<u8>>) -> Result<()> {
        let (cancel_requested, updated) = {
            let mut progress = lock(&record.progress);
            let ended = is_terminal(&progress.state) && progress.state != state;
            if ended || (progress.cancel_requested && !is_terminal(state) && state != CANCEL_REQUESTED) {
                return Ok(());
            }
            progress.state = state.to_string();
            progress.updated_ns = clock_now_ns();
            progress.state_payload.clone_from(&payload);
            (progress.cancel_requested, progress.updated_ns)
        };
        self.publish_operation_event(record, EventKind::State, Some(state), cancel_requested, payload, updated)
    }

    fn publish_operation_event(
        &self, record: &Record, kind: EventKind, state: Option<&str>, cancel_requested: bool,
        payload: Option<Vec<u8>>, timestamp_ns: i64,
    ) -> Result<()> {
        let payload_type = record.endpoint.payload_type(kind);
        let event = OperationEvent {
            operation_id: record.id.clone(),
            operation: record.name.clone(),
            target: self.name.clone(),
            kind,
            state: state.map(str::to_string),
            cancel_requested,
            payload_type: payload_type.to_string(),
            payload: match payload {
                None => EventPayload::None,
                Some(bytes) if payload_type.contains('/') => EventPayload::Typed(bytes),
                Some(bytes) if payload_type == "bytes" => EventPayload::Raw(bytes),
                Some(bytes) => EventPayload::Json(bytes),
            },
            timestamp_ns,
        };
        let (topic, wire) = (kind.topic(&self.name, &record.name), event.encode()?);
        #[cfg(test)]
        if let Some(observer) = &*lock(&self.operations.observer) {
            let _ = observer.send((topic.clone(), wire.clone()));
        }
        Ok(self.event_stream()?.publish(&topic, &wire, timestamp_ns)?)
    }

    /// Allocates the event topics of an Operation when it is requested first.
    fn prepare_operation_topics(&self, name: &str) -> Result<()> {
        let mut published = lock(&self.operations.published);
        if published.contains(name) {
            return Ok(());
        }
        self.publish_later(&EventKind::ALL.map(|kind| kind.topic(&self.name, name)), "bytes", EVENT_BYTES.into())?;
        published.insert(name.to_string());
        Ok(())
    }

    /// Ends an Operation that did not end yet, and tells its observers.
    pub(crate) fn complete_operation(&self, record: &Record, state: &str, result: Option<Vec<u8>>, error: Option<(String, String)>) {
        let _in_order = lock(&record.events);
        {
            let mut progress = lock(&record.progress);
            if is_terminal(&progress.state) {
                return;
            }
            progress.state = state.to_string();
            progress.updated_ns = clock_now_ns();
            progress.result.clone_from(&result);
            progress.error = error;
        }
        let published = self.change_operation_state(record, state, None).and_then(|()| match result {
            Some(result) => {
                self.publish_operation_event(record, EventKind::Result, None, false, Some(result), clock_now_ns())
            }
            None => Ok(()),
        });
        if let Err(error) = published {
            self.log.error(LOG_ID, format!("The end of Operation '{}' was not published: {error}", record.name));
        }
    }

    /// Runs an Operation to its end, then forgets the oldest finished ones.
    fn run_operation(self: &Arc<Self>, record: &Arc<Record>) {
        self.call_operation(record);
        let mut table = lock(&self.operations.table);
        table.finished.push_back(record.id.clone());
        if table.finished.len() > KEPT_RESULTS {
            if let Some(oldest) = table.finished.pop_front() {
                table.by_id.remove(&oldest);
            }
        }
        drop(table);
        self.operations.finished.notify_all();
    }

    fn call_operation(self: &Arc<Self>, record: &Arc<Record>) {
        let is_canceled = {
            let mut progress = lock(&record.progress);
            if !progress.cancel_requested {
                progress.state = "running".into();
            }
            progress.updated_ns = clock_now_ns();
            progress.cancel_requested
        };
        // Decided once: a request that arrives from here on is for the handler.
        if is_canceled {
            return self.complete_operation(record, CANCELED, None, None);
        }
        match run_handler(|| (record.endpoint.handler)(self, record)) {
            Ok(result) => {
                let state = if record.is_cancel_requested() { CANCELED } else { "succeeded" };
                self.complete_operation(record, state, Some(result), None);
            }
            Err(error) if error.code() == Some(CANCELED) && record.is_cancel_requested() => {
                self.complete_operation(record, CANCELED, None, None);
            }
            Err(error) => {
                self.log.error(LOG_ID, format!("Operation '{}' failed: {error}", record.name));
                let (code, message) = match error {
                    Error::Refused { code, message } if !code.is_empty() => (code, message),
                    error => ("execution_failed".to_string(), error.to_wire()),
                };
                self.complete_operation(record, "failed", None, Some((code, message)));
            }
        }
    }

    /// Waits until every Operation ended. Returns whether they did.
    pub(crate) fn wait_for_operations(&self, longest: Duration) -> bool {
        let deadline = Instant::now() + longest;
        let mut table = lock(&self.operations.table);
        loop {
            // Few Operations run at the same time; the finished ones are bounded.
            if table.by_id.values().all(|record| record.is_finished()) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            table = self.operations.finished.wait_timeout(table, remaining).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Lets the running Operation end, then cancels it. Those that still wait
    /// for it are canceled at once, so their handlers never start. Call it only
    /// after the admission of Operations ended. It takes `STOP_GRACE` at most
    /// and asks Control for nothing.
    pub(crate) fn stop_operations(&self) {
        let deadline = Instant::now() + STOP_GRACE;
        let cancel = |only_queued| {
            let records: Vec<_> = lock(&self.operations.table).by_id.values().cloned().collect();
            for record in records.iter().filter(|record| !record.is_finished() && !record.is_cancel_requested()) {
                self.request_cancel(record, only_queued);
            }
        };
        cancel(true);
        if !self.wait_for_operations(SHUTDOWN_GRACE) {
            cancel(false);
            self.wait_for_operations(CANCEL_GRACE);
        }
        if let Some(worker) = lock(&self.operations.worker).take() {
            if !worker.join(deadline.saturating_duration_since(Instant::now())) {
                self.log.warning(LOG_ID, "An Operation is still running after its cancel request; its handler does not end");
            }
        }
    }
}

impl Worker {
    fn start(name: &str, runtime: Weak<Runtime>) -> Result<Self> {
        let (queue, records): (Sender<Arc<Record>>, Receiver<Arc<Record>>) = channel();
        let ended = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = Arc::clone(&ended);
        std::thread::Builder::new().name(format!("r2k-operation-{name}")).spawn(move || {
            // Ends when the queue is dropped.
            while let Ok(record) = records.recv() {
                let Some(runtime) = runtime.upgrade() else { break };
                runtime.run_operation(&record);
            }
            *lock(&signal.0) = true;
            signal.1.notify_all();
        })?;
        Ok(Self { queue, ended })
    }

    /// Waits for the Operations in the queue. Returns whether they ended.
    fn join(self, longest: Duration) -> bool {
        let Self { queue, ended } = self;
        drop(queue);
        let (flag, signal) = &*ended;
        let waited = signal.wait_timeout_while(lock(flag), longest, |ended| !*ended).unwrap_or_else(PoisonError::into_inner);
        *waited.0
    }
}
