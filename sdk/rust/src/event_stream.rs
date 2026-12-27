//! The Event endpoints of one registered subsystem: what it publishes, and the
//! reader of what it subscribed.
//!
//! Publishing holds one short lock. A receive waits without any lock that
//! publishing, a new subscription or the registration upkeep needs.
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use crate::control::{ControlClient, PublisherInfo, RegistrationInfo, SubscriberInfo};
use crate::library::{clock_now_ns, EventReader, NamedLock, SharedPool};
use crate::Event;
use crate::logger::Logger;
use crate::ClientResult;

const LOG_ID: &str = "SHM";

/// Bytes reserved for one message when the program names no size.
pub(crate) const DEFAULT_TOPIC_BYTES: usize = 1024 * 1024;

/// Control's reply to a publication request: slot index, queue depth, entry
/// slot count, subscribers and the Event startup barrier.
type PublishAllocation = (usize, usize, usize, Vec<SubscriberInfo>, i64);

/// The shared memory that Control reserves for a published Event topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventBuffer {
    /// The longest encoded message.
    pub bytes: usize,
    /// How many messages stay readable for a slow subscriber. Without it, and
    /// for 0, `R2KERNEL_EVENT_QUEUE_DEPTH` or the size decides: 64 up to 4 KiB, 16 up
    /// to 64 KiB, otherwise 4.
    pub queue_depth: Option<usize>,
}

impl EventBuffer {
    /// Room for messages up to this encoded size.
    pub const fn new(bytes: usize) -> Self {
        Self { bytes, queue_depth: None }
    }

    /// Sets how many messages stay readable.
    pub const fn queue_depth(mut self, messages: usize) -> Self {
        self.queue_depth = Some(messages);
        self
    }

    fn depth(self) -> usize {
        self.queue_depth.filter(|depth| *depth > 0).unwrap_or_else(|| queue_depth_for_size(self.bytes))
    }
}

impl From<usize> for EventBuffer {
    fn from(bytes: usize) -> Self {
        Self::new(bytes)
    }
}

fn queue_depth_for_size(size: usize) -> usize {
    if let Some(depth) = std::env::var("R2KERNEL_EVENT_QUEUE_DEPTH").ok().and_then(|raw| raw.parse::<usize>().ok()) {
        return depth.max(1);
    }
    match size {
        0..=0x1000 => 64,
        0x1001..=0x1_0000 => 16,
        _ => 4,
    }
}

/// Topic to buffer or size of every endpoint registered with Control.
#[derive(Clone, Default)]
struct EndpointSizes {
    publications: BTreeMap<String, EventBuffer>,
    subscriptions: BTreeMap<String, usize>,
}

struct PublishedTopic {
    size: usize,
    base_slot: usize,
    queue_depth: usize,
    entry_slots: usize,
    next_generation: u64,
    /// The first publication already waited for its subscribers.
    barrier_done: bool,
    subscribers: Subscribers,
}

/// Lock name to the lock that wakes one subscriber, with the number of its join.
type Subscribers = BTreeMap<String, (u64, NamedLock)>;

struct Publisher {
    pool: SharedPool,
    topics: BTreeMap<String, PublishedTopic>,
    startup_barrier: Duration,
    /// Number of `notify_subscriber` messages applied.
    joins: u64,
    /// Joins of topics whose publication reply is not applied yet.
    early: BTreeMap<String, Subscribers>,
}

pub(crate) struct EventStream {
    name: String,
    orch: ControlClient,
    log: Arc<Logger>,
    publisher: Mutex<Publisher>,
    /// Signalled when a subscriber joins; first publications wait for it.
    subscriber_joined: Condvar,
    reader: EventReader,
    endpoints: Mutex<EndpointSizes>,
    /// `R2KERNEL_EVENT_STARTUP_BARRIER_MS` replaces the value Control sends.
    barrier_override: Option<Duration>,
}

impl EventStream {
    pub fn attach(
        name: &str, orch: ControlClient, registration: &RegistrationInfo, log: Arc<Logger>,
    ) -> ClientResult<Self> {
        let (pool, slot_size, slot_count) = (
            &registration.topic_buffer_pool_name,
            registration.topic_buffer_pool_slot_size,
            registration.topic_buffer_pool_slot_count,
        );
        let barrier_override = std::env::var("R2KERNEL_EVENT_STARTUP_BARRIER_MS").ok()
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .map(milliseconds);
        Ok(Self {
            name: name.to_string(),
            orch,
            log,
            publisher: Mutex::new(Publisher {
                pool: SharedPool::open(pool, slot_size, slot_count)?,
                topics: BTreeMap::new(),
                startup_barrier: barrier_override.unwrap_or_default(),
                joins: 0,
                early: BTreeMap::new(),
            }),
            subscriber_joined: Condvar::new(),
            reader: EventReader::create(pool, slot_size, slot_count)?,
            endpoints: Mutex::default(),
            barrier_override,
        })
    }

    fn publisher(&self) -> ClientResult<MutexGuard<'_, Publisher>> {
        Ok(self.publisher.lock().map_err(|_| "failed to lock the Event publisher")?)
    }

    fn endpoints(&self) -> ClientResult<MutexGuard<'_, EndpointSizes>> {
        Ok(self.endpoints.lock().map_err(|_| "failed to lock the Event endpoint registrations")?)
    }

    /// Whether any Event publication or subscription is registered.
    pub fn has_registrations(&self) -> ClientResult<bool> {
        let endpoints = self.endpoints()?;
        Ok(!endpoints.publications.is_empty() || !endpoints.subscriptions.is_empty())
    }

    /// Forgets the topics of an earlier initialization, so that a restored
    /// registration asks only for the present ones.
    pub fn forget_registrations(&self) -> ClientResult<()> {
        *self.endpoints()? = EndpointSizes::default();
        let mut publisher = self.publisher()?;
        publisher.topics.clear();
        publisher.early.clear();
        Ok(())
    }

    pub fn register_publish(&self, topic: &str, buffer: EventBuffer) -> ClientResult<()> {
        self.at_start(|| self.request_publication(topic, buffer))
    }

    fn at_start<T>(&self, attempt: impl FnMut() -> ClientResult<T>) -> ClientResult<T> {
        self.orch.at_start(attempt, |message| self.log.info(LOG_ID, message))
    }

    fn request_publication(&self, topic: &str, buffer: EventBuffer) -> ClientResult<()> {
        // Control may announce a subscriber before its reply is applied here.
        let joins = self.publisher()?.joins;
        let allocation = self.orch.request_publish_slots(&self.name, topic, buffer.bytes, "event", buffer.depth())?;
        self.apply_publication(topic, buffer, allocation, joins)
    }

    pub fn subscribe(&self, topic: &str, size: usize) -> ClientResult<()> {
        self.endpoints()?.subscriptions.insert(topic.to_string(), size);
        self.at_start(|| self.request_subscription(topic, size))
    }

    fn request_subscription(&self, topic: &str, size: usize) -> ClientResult<()> {
        let (publishers, barrier_ms) = self.orch.register_subscription(&self.name, topic, size, "event")?;
        self.apply_subscription(topic, publishers, barrier_ms)
    }

    /// Requests every publication and subscription again after Control lost
    /// the registration. No Control request runs under a lock, so other
    /// threads keep publishing and receiving. Stops at the first refusal.
    pub fn restore_registrations(&self) -> ClientResult<()> {
        let endpoints = self.endpoints()?.clone();
        for (topic, &buffer) in &endpoints.publications {
            self.request_publication(topic, buffer)?;
        }
        for (topic, &size) in &endpoints.subscriptions {
            self.request_subscription(topic, size)?;
        }
        Ok(())
    }

    /// Writes one Event and wakes its subscribers. The first Event of a topic
    /// waits up to the startup barrier for a subscriber, without holding the
    /// lock.
    pub fn publish(&self, topic: &str, payload: &[u8], timestamp_ns: i64) -> ClientResult<()> {
        let mut publisher = self.publisher()?;
        let unknown = || format!("publish topic not registered: {topic}");
        let barrier = publisher.startup_barrier;
        let registered = publisher.topics.get(topic).ok_or_else(unknown)?;
        if payload.len() > registered.size {
            return Err(format!("Payload too large for {topic}: {} > {}", payload.len(), registered.size).into());
        }
        if !registered.barrier_done {
            let deadline = Instant::now() + barrier;
            while publisher.topics.get(topic).is_some_and(|topic| topic.subscribers.is_empty()) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                publisher = self.subscriber_joined.wait_timeout(publisher, remaining)
                    .map_err(|_| "failed to lock the Event publisher")?.0;
            }
        }
        let Publisher { pool, topics, .. } = &mut *publisher;
        let entry = topics.get_mut(topic).ok_or_else(unknown)?;
        entry.barrier_done = true;
        let slot = entry.base_slot + (entry.next_generation as usize % entry.queue_depth) * entry.entry_slots;
        pool.publish(slot, payload, entry.next_generation, timestamp_ns, clock_now_ns())?;
        entry.next_generation += 1;
        for (name, (_, lock)) in &entry.subscribers {
            // The Event is written; one unreachable subscriber must not fail it.
            if let Err(error) = lock.post() {
                self.log.error(LOG_ID, format!("Failed to wake a subscriber of {topic} ({name}): {error}"));
            }
        }
        Ok(())
    }

    /// Waits up to `timeout_ms` for the next Event of any subscribed topic.
    pub fn recv(&self, timeout_ms: i64) -> ClientResult<Option<Event<Vec<u8>>>> {
        Ok(self.reader.recv(timeout_ms)?)
    }

    fn apply_barrier(&self, publisher: &mut Publisher, barrier_ms: i64) {
        if self.barrier_override.is_none() {
            publisher.startup_barrier = publisher.startup_barrier.max(milliseconds(barrier_ms));
        }
    }

    /// `joins`: the joins applied before the request; Control's reply names
    /// those subscribers, and the later ones are kept.
    fn apply_publication(&self, topic: &str, buffer: EventBuffer, allocation: PublishAllocation, joins: u64) -> ClientResult<()> {
        let (base_slot, queue_depth, entry_slots, subscribers, barrier_ms) = allocation;
        let mut locks = Subscribers::new();
        for subscriber in subscribers {
            locks.insert(subscriber.lock_name.clone(), (joins, NamedLock::ensure(&subscriber.lock_name)?));
        }
        let mut publisher = self.publisher()?;
        self.apply_barrier(&mut publisher, barrier_ms);
        // A repeated registration continues the generations of this process.
        let known = publisher.topics.remove(topic);
        let (next_generation, barrier_done) =
            known.as_ref().map_or((0, false), |known| (known.next_generation, known.barrier_done));
        let later = known.map(|known| known.subscribers).into_iter().chain(publisher.early.remove(topic)).flatten();
        locks.extend(later.filter(|(_, (join, _))| *join > joins));
        if next_generation > 0 {
            // An Event written since a subscriber read the slots did not wake it.
            for (name, (_, lock)) in &locks {
                if let Err(error) = lock.post() {
                    self.log.error(LOG_ID, format!("Failed to wake a subscriber of {topic} ({name}): {error}"));
                }
            }
        }
        publisher.topics.insert(topic.to_string(), PublishedTopic {
            size: buffer.bytes,
            base_slot,
            queue_depth: queue_depth.max(1),
            entry_slots: entry_slots.max(1),
            next_generation,
            barrier_done,
            subscribers: locks,
        });
        drop(publisher);
        self.endpoints()?.publications.insert(topic.to_string(), buffer);
        Ok(())
    }

    fn apply_subscription(&self, topic: &str, publishers: Vec<PublisherInfo>, barrier_ms: i64) -> ClientResult<()> {
        self.apply_barrier(&mut *self.publisher()?, barrier_ms);
        for publisher in publishers {
            self.follow(PublisherOffer {
                topic: topic.to_string(),
                publisher: publisher.publisher,
                slot_index: publisher.publish_slot_index,
                queue_depth: publisher.queue_depth,
                entry_slot_count: publisher.entry_slot_count,
                lock_name: publisher.lock_name,
                replay_existing: false,
            })?;
        }
        Ok(())
    }

    /// Subscribes to one publisher's slots. Every offer goes to the library:
    /// it keeps an unchanged subscription and replaces one whose slot, depth
    /// or lock changed, so the reader follows a restarted publisher. Only a
    /// subscription Control confirms preceded this publisher
    /// (`replay_existing`) reads its bounded initial buffer; a late join
    /// starts at the latest Event.
    fn follow(&self, offer: PublisherOffer) -> ClientResult<()> {
        let Some(lock_name) = offer.lock_name.as_deref() else {
            self.log.error(LOG_ID, format!(
                "Native Event subscription for topic {} from publisher {} arrived without a notification lock; \
                 Events of this subscription are not received", offer.topic, offer.publisher));
            return Ok(());
        };
        self.reader.subscribe(&offer.topic, &offer.publisher, offer.slot_index, offer.queue_depth.max(1),
            offer.entry_slot_count.max(1), lock_name, offer.replay_existing)?;
        Ok(())
    }

    /// Applies a `notify_publisher` or `notify_subscriber` message of Control.
    /// Returns whether the message was one of them.
    pub fn apply_notification(&self, message: &JsonValue) -> ClientResult<bool> {
        match message.get("cmd").and_then(JsonValue::as_str) {
            Some("notify_publisher") => {
                if let Some(offer) = PublisherOffer::from_notification(message) {
                    // An offer of a topic this process does not read is stale.
                    if self.endpoints()?.subscriptions.contains_key(&offer.topic) {
                        self.follow(offer)?;
                    }
                }
                Ok(true)
            }
            Some("notify_subscriber") => {
                let text = |key: &str| message.get(key).and_then(JsonValue::as_str).unwrap_or("");
                let (topic, lock_name) = (text("topic"), text("lock_name"));
                if !topic.is_empty() && !lock_name.is_empty() {
                    let lock = NamedLock::ensure(lock_name)?;
                    let mut publisher = self.publisher()?;
                    publisher.joins += 1;
                    let join = publisher.joins;
                    match publisher.topics.get_mut(topic) {
                        Some(registered) => {
                            // An Event written since the subscriber read the
                            // slots did not wake it.
                            if registered.next_generation > 0 {
                                lock.post()?;
                            }
                            registered.subscribers.insert(lock_name.to_string(), (join, lock));
                        }
                        None => {
                            publisher.early.entry(topic.to_string()).or_default().insert(lock_name.to_string(), (join, lock));
                        }
                    }
                    drop(publisher);
                    self.subscriber_joined.notify_all();
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn milliseconds(value: i64) -> Duration {
    Duration::from_millis(value.max(0) as u64)
}

/// A `notify_publisher` message (sdk/testdata/wire/notify-publisher*.json).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublisherOffer {
    pub(crate) topic: String,
    pub(crate) publisher: String,
    pub(crate) slot_index: usize,
    pub(crate) queue_depth: usize,
    pub(crate) entry_slot_count: usize,
    pub(crate) lock_name: Option<String>,
    /// Control confirms the subscription preceded this publisher: the
    /// subscriber consumes the publisher's bounded initial buffer.
    pub(crate) replay_existing: bool,
}

impl PublisherOffer {
    pub(crate) fn from_notification(payload: &JsonValue) -> Option<Self> {
        let text = |key: &str| payload.get(key).and_then(JsonValue::as_str).filter(|value| !value.is_empty());
        let count = |key: &str, default: u64| payload.get(key).and_then(JsonValue::as_u64).unwrap_or(default) as usize;
        Some(Self {
            topic: text("topic")?.to_string(),
            publisher: text("publisher")?.to_string(),
            slot_index: count("publish_slot_index", 0),
            queue_depth: count("queue_depth", 1),
            entry_slot_count: count("entry_slot_count", 1),
            lock_name: text("lock_name").map(str::to_string),
            replay_existing: payload.get("replay_existing").and_then(JsonValue::as_bool).unwrap_or(false),
        })
    }
}
