//! Tasks that an App gives to a platform, such as moving a workpiece.
//!
//! Requests and replies are signed with a key that the application shares with
//! the platform. A lost reply is not a failed Task: the same request key asks
//! for it again and never starts it twice.
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::calls::id_of;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::library::clock_now_ns;
use crate::message::{Bytes, Message};
use crate::msg::material::transfer::v1::{TransferProgress, TransferRequest, TransferResult};
use crate::msg::platform::v1::{Item, Reply, Request};
use crate::prepared_codec::PreparedRegistry;
use crate::role::Communicates;
use crate::{hex, CallOptions, Target};

const API: &str = "api.platform.v1";
/// What a packet has in place of its signature while it is signed.
const UNSIGNED: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const MAX_KEY_BYTES: usize = 256;

/// The Action of a Task that the deployment approved, with its messages: `I`
/// starts it, `F` tells its progress and `O` its result.
pub struct PlatformTask<I, F, O> {
    action_id: String,
    definition_hash: String,
    messages: PhantomData<fn(I) -> (F, O)>,
}

impl<I: Message, F: Message, O: Message> PlatformTask<I, F, O> {
    /// `definition_hash` is the one of the approved Action. Do not take it
    /// from the platform, which it is compared with.
    pub fn new(action_id: impl Into<String>, definition_hash: impl Into<String>) -> Self {
        Self { action_id: action_id.into(), definition_hash: definition_hash.into(), messages: PhantomData }
    }
}

impl PlatformTask<TransferRequest, TransferProgress, TransferResult> {
    /// The standard Action `action.material.transfer.v1`.
    pub fn material_transfer() -> Self {
        Self::new("action.material.transfer.v1", "c0d0902c4625fd2ad14aa08d6d5fd14d32d448b55d84f6e3c492d6561f3e8e14")
    }
}

/// Which platform a client talks to, and within which limits.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlatformOptions {
    /// The name of the platform, which its answers must carry.
    pub platform_id: String,
    /// The name of the key that signs.
    pub key_id: String,
    /// The list of Tasks this client continues; empty to accept the one of the
    /// platform. Keep [`PlatformTaskClient::ledger_id`] over a restart.
    pub ledger_id: String,
    /// The longest encoded input, progress and result.
    pub inner_bytes: usize,
    /// The longest request and reply.
    pub outer_bytes: usize,
    /// How long one request may take; three seconds by default.
    pub request_timeout: Duration,
}

impl PlatformOptions {
    /// Limits of 8 KiB for messages and 16 KiB for packets.
    pub fn new(platform_id: impl Into<String>, key_id: impl Into<String>) -> Self {
        Self {
            platform_id: platform_id.into(),
            key_id: key_id.into(),
            ledger_id: String::new(),
            inner_bytes: 8192,
            outer_bytes: 16384,
            request_timeout: Duration::from_secs(3),
        }
    }
}

/// A Task as the platform reported it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PlatformTaskStatus<F, O> {
    /// The name that the platform gave the Task.
    pub task_id: String,
    /// The name that the client gave the Task.
    pub request_key: String,
    /// Such as `queued`, `running`, `succeeded` or `failed`.
    pub state: String,
    /// Why the Task failed, or empty.
    pub error: String,
    /// Grows with every change of the Task.
    pub revision: i64,
    /// Someone asked the Task to stop.
    pub cancel_requested: bool,
    /// The last progress.
    pub progress: Option<F>,
    /// The result, once the Task succeeded.
    pub result: Option<O>,
}

type Sign = Box<dyn Fn(&[u8]) -> Result<String> + Send>;
type Exchange = Box<dyn Fn(&str, &[u8]) -> Result<Vec<u8>> + Send>;

/// The way to the platform and the values that differ in every request.
struct Link {
    exchange: Exchange,
    nonce: Box<dyn Fn() -> Result<String> + Send>,
    now_ns: Box<dyn Fn() -> i64 + Send>,
}

/// Gives one kind of Task to one platform.
pub struct PlatformTaskClient<I, F, O> {
    options: PlatformOptions,
    task: PlatformTask<I, F, O>,
    registry: Arc<PreparedRegistry>,
    link: Link,
    sign: Sign,
}

fn refused(code: &str, detail: &str) -> Error {
    Error::refused(code, if detail.is_empty() { format!("platform {code}") } else { format!("platform {code}: {detail}") })
}

fn mismatch(detail: &str) -> Error {
    refused("contract_mismatch", detail)
}

fn is_digest(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compares in a time that does not depend on where the texts differ.
fn is_same_digest(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left.bytes().zip(right.bytes()).fold(0, |difference, (left, right)| std::hint::black_box(difference | (left ^ right))) == 0
}

fn check_key(request_key: &str) -> Result<()> {
    if request_key.is_empty() || request_key.len() > MAX_KEY_BYTES {
        return Err(Error::Contract(format!("a request key has 1 to {MAX_KEY_BYTES} bytes")));
    }
    Ok(())
}

fn check_size(payload: &[u8], limit: usize) -> Result<()> {
    if payload.len() > limit {
        return Err(refused("payload_too_large", &format!("{} bytes, limit {limit}", payload.len())));
    }
    Ok(())
}

impl<I: Message, F: Message, O: Message> PlatformTaskClient<I, F, O> {
    /// Connects to the platform behind `binding`, a requirement for
    /// `api.platform.v1`, and checks that it offers exactly this Task.
    ///
    /// `sign` returns the HMAC-SHA256 of its argument with the key
    /// `options.key_id`, in lowercase hexadecimal digits.
    pub fn connect<R: Communicates>(
        ctx: &Context<R>, binding: &str, options: PlatformOptions, task: PlatformTask<I, F, O>,
        sign: impl Fn(&[u8]) -> Result<String> + Send + 'static,
    ) -> Result<Self> {
        let (caller, binding, timeout) = (ctx.clone(), binding.to_string(), options.request_timeout);
        let exchange = move |procedure: &str, request: &[u8]| {
            let answer = caller.runtime.call_procedure(Target::Binding(&binding), procedure,
                &[id_of::<Request>(), id_of::<Reply>()], request, &CallOptions::new(timeout))?;
            if answer.status != 0 {
                return Err(refused("transport_error", &String::from_utf8_lossy(&answer.payload)));
            }
            Ok(answer.payload)
        };
        Self::open(options, task, ctx.runtime.registry()?, Box::new(sign), Link {
            exchange: Box::new(exchange),
            nonce: Box::new(|| hex::random().map_err(|error| Error::Runtime(format!("no random number: {error}")))),
            now_ns: Box::new(clock_now_ns),
        })
    }

    fn open(
        options: PlatformOptions, task: PlatformTask<I, F, O>, registry: Arc<PreparedRegistry>, sign: Sign, link: Link,
    ) -> Result<Self> {
        let is_valid = !options.platform_id.is_empty() && !options.key_id.is_empty() && !options.request_timeout.is_zero()
            && options.inner_bytes > 0 && options.inner_bytes < options.outer_bytes
            && !task.action_id.is_empty() && is_digest(&task.definition_hash, 64);
        if !is_valid {
            return Err(Error::Contract("invalid platform options or Task".into()));
        }
        for reference in [Request::REF, Reply::REF] {
            if registry.with_codec(reference, |codec| Ok(codec.metadata().source != "standard"))? {
                return Err(Error::Contract(format!("{reference} is not the standard message")));
            }
        }
        for check in [PreparedRegistry::check::<I>, PreparedRegistry::check::<F>, PreparedRegistry::check::<O>] {
            check(&registry)?;
        }
        let mut client = Self { options, task, registry, link, sign };
        client.verify_catalog()?;
        Ok(client)
    }

    /// The list of Tasks that this client works on.
    pub fn ledger_id(&self) -> &str {
        &self.options.ledger_id
    }

    /// Starts the Task, or returns the one that already has this `request_key`.
    /// Use a new key for every piece of work and keep it until its result is
    /// known.
    pub fn submit_task(&mut self, request_key: &str, input: &I) -> Result<PlatformTaskStatus<F, O>> {
        check_key(request_key)?;
        let payload = self.registry.encode(input)?;
        check_size(&payload, self.options.inner_bytes)?;
        let request = Request {
            action_id: Some(self.task.action_id.clone()),
            definition_hash: Some(self.task.definition_hash.clone()),
            request_key: Some(request_key.into()),
            payload: Some(Bytes(payload)),
            ..self.request()
        };
        let reply = self.call("submit_task", request)?;
        self.read_task(reply, request_key)
    }

    /// The Task with this `request_key`. `None` when the platform says that it
    /// never received one; no answer is an error.
    pub fn get_task(&mut self, request_key: &str) -> Result<Option<PlatformTaskStatus<F, O>>> {
        check_key(request_key)?;
        let reply = self.call("get_task", Request { request_key: Some(request_key.into()), ..self.request() })?;
        if !reply.ok && reply.code == "not_found" {
            return Ok(None);
        }
        self.read_task(reply, request_key).map(Some)
    }

    /// A request without the fields of its procedure.
    fn request(&self) -> Request {
        Request {
            platform_id: self.options.platform_id.clone(),
            ledger_id: self.options.ledger_id.clone(),
            key_id: self.options.key_id.clone(),
            nonce: String::new(),
            signature: UNSIGNED.into(),
            deadline_ns: 0,
            action_id: None,
            instance_id: None,
            request_key: None,
            task_id: None,
            session_id: None,
            generation: None,
            cursor: None,
            definition_hash: None,
            revision: None,
            sequence: None,
            ttl_ms: None,
            payload: None,
        }
    }

    /// Signs a packet whose signature is [`UNSIGNED`]. `reply_to` is the nonce
    /// that a reply belongs to.
    fn signature<M: Message>(&self, procedure: &str, reply_to: &str, packet: &M) -> Result<String> {
        let body = self.registry.encode(packet)?;
        check_size(&body, self.options.outer_bytes)?;
        let mut frame = Vec::new();
        for part in [API, procedure, M::REF, reply_to] {
            frame.extend_from_slice(part.as_bytes());
            frame.push(0);
        }
        frame.extend_from_slice(&body);
        let digest = (self.sign)(&frame)?;
        if !is_digest(&digest, 64) {
            return Err(Error::Contract("the signature must be 64 lowercase hexadecimal digits".into()));
        }
        Ok(digest)
    }

    fn call(&mut self, procedure: &str, mut request: Request) -> Result<Reply> {
        let nonce = (self.link.nonce)()?;
        let limit = i64::try_from(self.options.request_timeout.as_nanos()).unwrap_or(i64::MAX);
        request.nonce = nonce.clone();
        request.deadline_ns = (self.link.now_ns)().saturating_add(limit);
        request.signature = self.signature(procedure, "", &request)?;
        let packet = (self.link.exchange)(procedure, &self.registry.encode(&request)?)?;
        check_size(&packet, self.options.outer_bytes)?;
        let mut reply: Reply = self.registry.decode(&packet)?;
        // Bytes that no field shows would not be covered by the signature.
        if self.registry.encode(&reply)? != packet {
            return Err(refused("invalid_reply", ""));
        }
        let signature = std::mem::replace(&mut reply.signature, UNSIGNED.into());
        let expected = self.signature(procedure, &nonce, &reply)?;
        if !is_same_digest(&signature, &expected) || reply.platform_id != self.options.platform_id {
            return Err(refused("unauthenticated_reply", ""));
        }
        let known = &mut self.options.ledger_id;
        if reply.ledger_id.is_empty() || (!known.is_empty() && *known != reply.ledger_id) {
            return Err(refused("ledger_changed", ""));
        }
        known.clone_from(&reply.ledger_id);
        Ok(reply)
    }

    /// The platform must offer the Task once, with the approved definition and
    /// the same messages.
    fn verify_catalog(&mut self) -> Result<()> {
        let fingerprints = json!({"feedback": F::FINGERPRINT, "input": I::FINGERPRINT, "result": O::FINGERPRINT}).to_string();
        let mut position: Option<(String, u64)> = None;
        let mut generation: Option<String> = None;
        let mut is_offered = false;
        loop {
            let request = Request {
                cursor: position.as_ref().map(|(cursor, _)| cursor.clone()), generation: generation.clone(), ..self.request()
            };
            let page = self.call("describe_catalog", request)?;
            if !page.ok {
                return Err(refused(&page.code, ""));
            }
            if page.generation.is_empty() || generation.is_some_and(|known| known != page.generation) {
                return Err(refused("generation_changed", ""));
            }
            for item in page.items.iter().flatten().filter(|item| item.action_id == self.task.action_id) {
                let is_approved = item.kind.as_deref() == Some("task")
                    && item.definition_hash.as_deref() == Some(&self.task.definition_hash)
                    && item.fingerprints.as_deref() == Some(&fingerprints);
                if is_offered || !is_approved {
                    return Err(mismatch(&self.task.action_id));
                }
                is_offered = true;
            }
            let Some(cursor) = page.cursor.filter(|cursor| !cursor.is_empty()) else { break };
            // Every page must be later, or the catalog would never end.
            let before = position.map_or(0, |(_, number)| number);
            match cursor.parse::<u64>() {
                Ok(number) if number > before && cursor.bytes().all(|byte| byte.is_ascii_digit()) => {
                    position = Some((cursor, number));
                }
                _ => return Err(refused("invalid_cursor", "")),
            }
            generation = Some(page.generation);
        }
        if is_offered { Ok(()) } else { Err(refused("missing_required", &self.task.action_id)) }
    }

    fn read_task(&self, reply: Reply, request_key: &str) -> Result<PlatformTaskStatus<F, O>> {
        if !reply.ok {
            return Err(refused(&reply.code, ""));
        }
        let Ok([item]) = <[Item; 1]>::try_from(reply.items.unwrap_or_default()) else {
            return Err(mismatch("the reply must have one Task"));
        };
        let is_this = item.action_id == self.task.action_id
            && item.definition_hash.as_deref() == Some(&self.task.definition_hash)
            && item.request_key.as_deref() == Some(request_key);
        let filled = |text: Option<String>| text.filter(|text| !text.is_empty());
        match (filled(item.task_id), filled(item.state), item.revision, item.cancel_requested) {
            (Some(task_id), Some(state), Some(revision), Some(cancel_requested)) if is_this => Ok(PlatformTaskStatus {
                task_id, state, revision, cancel_requested,
                request_key: request_key.into(),
                error: item.error.unwrap_or_default(),
                progress: self.read_content(item.progress)?,
                result: self.read_content(item.payload)?,
            }),
            _ => Err(mismatch("the reply is about another Task")),
        }
    }

    fn read_content<M: Message>(&self, content: Option<Bytes>) -> Result<Option<M>> {
        let Some(Bytes(content)) = content else { return Ok(None) };
        check_size(&content, self.options.inner_bytes)?;
        let message: M = self.registry.decode(&content)?;
        if self.registry.encode(&message)? != content {
            return Err(refused("invalid_reply", M::REF));
        }
        Ok(Some(message))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::Value as JsonValue;

    use super::*;
    use crate::prepared_codec::PreparedSchemaContext;

    /// The packets that all SDKs exchange (sdk/testdata/parity). The signatures
    /// come from the Python SDK with a public test key.
    fn vectors() -> Arc<Vec<JsonValue>> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../testdata/parity/platform-task-v1.json");
        Arc::new(serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
    }

    fn text(vector: &JsonValue, key: &str) -> String {
        vector[key].as_str().unwrap().into()
    }

    fn replace(bytes: &mut [u8], old: &[u8], new: &[u8]) {
        let at = bytes.windows(old.len()).position(|window| window == old).unwrap();
        bytes[at..at + new.len()].copy_from_slice(new);
    }

    /// Runs the exchange of the vectors and checks each signed text.
    fn exercise<F: Message, O: Message>(
        change: impl FnOnce(&mut PlatformOptions, &mut PlatformTask<TransferRequest, F, O>), forge_signature: bool,
    ) -> Result<(Vec<PlatformTaskStatus<F, O>>, bool)> {
        let vectors = vectors();
        let signed = Arc::new(AtomicUsize::new(0));
        let current = {
            let (vectors, signed) = (Arc::clone(&vectors), Arc::clone(&signed));
            move || vectors[signed.load(Ordering::SeqCst) / 2].clone()
        };
        let vector = current.clone();
        let sign = {
            let signed = Arc::clone(&signed);
            move |frame: &[u8]| {
                let vector = vector();
                let is_reply = signed.fetch_add(1, Ordering::SeqCst) % 2 == 1;
                let (packet, message, reply_to) = match is_reply {
                    true => ("reply", Reply::REF, text(&vector, "nonce")),
                    false => ("request", Request::REF, String::new()),
                };
                let digest = text(&vector, &format!("{packet}_signature"));
                let mut body = hex::decode(&text(&vector, packet)).unwrap();
                replace(&mut body, digest.as_bytes(), UNSIGNED.as_bytes());
                let mut expected = [API, &text(&vector, "procedure"), message, &reply_to].map(|part| format!("{part}\0")).concat().into_bytes();
                expected.extend(body);
                assert_eq!(frame, expected);
                Ok(digest)
            }
        };
        let vector = current.clone();
        let exchange = move |procedure: &str, request: &[u8]| {
            let vector = vector();
            assert_eq!((procedure, hex::encode(request)), (text(&vector, "procedure").as_str(), text(&vector, "request")));
            let mut reply = hex::decode(&text(&vector, "reply")).unwrap();
            if forge_signature {
                let digest = text(&vector, "reply_signature");
                let first = if digest.starts_with('0') { b"1" } else { b"0" };
                replace(&mut reply, digest.as_bytes(), first);
            }
            Ok(reply)
        };
        let mut options = PlatformOptions::new("cell", "test");
        let transfer = PlatformTask::material_transfer();
        let mut task = PlatformTask::new(transfer.action_id, transfer.definition_hash);
        change(&mut options, &mut task);
        let registry = Arc::new(PreparedRegistry::new(PreparedSchemaContext::new(Some(vec![])).unwrap()));
        let mut client = PlatformTaskClient::open(options, task, registry, Box::new(sign), Link {
            exchange: Box::new(exchange), nonce: Box::new(move || Ok(text(&current(), "nonce"))),
            now_ns: Box::new(|| 1_800_000_000_000_000_000),
        })?;
        let input = TransferRequest { material_id: "M1".into(), source: "S1".into(), destination: "S2".into() };
        let states = vec![client.submit_task("key-1", &input)?, client.get_task("key-1")?.unwrap()];
        let is_missing = client.get_task("missing")?.is_none();
        assert_eq!((client.ledger_id(), signed.load(Ordering::SeqCst)), ("ledger-1", vectors.len() * 2));
        Ok((states, is_missing))
    }

    #[test]
    fn a_task_follows_the_shared_packets() {
        let (states, is_missing) = exercise::<TransferProgress, TransferResult>(|_, _| {}, false).unwrap();
        let [active, done] = &states[..] else { panic!() };
        assert_eq!((active.task_id.as_str(), active.state.as_str(), active.revision), ("task-1", "running", 1));
        assert_eq!(active.progress, Some(TransferProgress { phase: "moving".into() }));
        assert!(!active.cancel_requested && active.result.is_none() && is_missing);
        assert_eq!((done.state.as_str(), done.revision), ("succeeded", 2));
        assert_eq!(done.result.as_ref().unwrap().location, "S2");
    }

    #[test]
    fn a_platform_that_differs_from_the_contract_is_refused() {
        fn code<T: std::fmt::Debug>(result: Result<T>) -> String {
            result.unwrap_err().code().unwrap().into()
        }
        assert_eq!(code(exercise::<TransferProgress, TransferResult>(|_, _| {}, true)), "unauthenticated_reply");
        assert_eq!(code(exercise::<TransferProgress, TransferResult>(|_, task| task.definition_hash = "0".repeat(64), false)),
            "contract_mismatch");
        assert_eq!(code(exercise::<TransferResult, TransferProgress>(|_, _| {}, false)), "contract_mismatch");
        assert_eq!(code(exercise::<TransferProgress, TransferResult>(|options, _| options.inner_bytes = 1, false)), "payload_too_large");
        assert_eq!(code(exercise::<TransferProgress, TransferResult>(|options, _| {
            (options.inner_bytes, options.outer_bytes) = (1, 2);
        }, false)), "payload_too_large");
        let invalid = exercise::<TransferProgress, TransferResult>(|options, _| options.key_id.clear(), false);
        assert!(matches!(invalid, Err(Error::Contract(_))));
    }
}
