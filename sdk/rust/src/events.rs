//! Delivers received Events to the handlers of the author.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::error::Result;
use crate::Event;
use crate::runtime::Runtime;
use crate::serving::run_handler;
use crate::sync::{join_within, lock, read, write};

const LOG_ID: &str = "EventMessage";
/// Longest delay before a stop is noticed.
const WAIT_MS: i64 = 200;
/// How long a stop waits for the running handler.
const STOP_GRACE: Duration = Duration::from_secs(1);

pub(crate) type EventHandler = Arc<dyn Fn(&Arc<Runtime>, &Event<Vec<u8>>) -> Result<()> + Send + Sync>;

/// The thread that receives. Dropping it lets it end on its own.
pub(crate) struct EventThread {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl EventThread {
    fn start(name: &str, runtime: Weak<Runtime>) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name(format!("r2k-events-{name}")).spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let Some(runtime) = runtime.upgrade() else { return };
                runtime.receive_event();
            }
        })?;
        Ok(Self { stop, thread })
    }

    /// Returns whether the running handler ended.
    fn stop(self) -> bool {
        self.stop.store(true, Ordering::Release);
        self.thread.thread().id() == std::thread::current().id() || join_within(self.thread, STOP_GRACE)
    }
}

impl Runtime {
    /// Starts the delivery when something is subscribed.
    pub(crate) fn start_events(&self) -> Result<()> {
        let mut events = lock(&self.events);
        if events.is_none() && !read(&self.subscribers).is_empty() {
            *events = Some(EventThread::start(&self.name, self.this.clone())?);
        }
        Ok(())
    }

    pub(crate) fn stop_events(&self) {
        let thread = lock(&self.events).take();
        // Without the lock above, which a running handler may need.
        if thread.is_some_and(|thread| !thread.stop()) {
            self.log.warning(LOG_ID, "An Event handler still runs after the delivery stopped; it does not end");
        }
        write(&self.subscribers).clear();
    }

    /// Waits a moment for one Event and hands it over.
    fn receive_event(self: &Arc<Self>) {
        let received = match self.attached_stream() {
            Some(stream) => stream.recv(WAIT_MS),
            None => {
                std::thread::sleep(Duration::from_millis(WAIT_MS as u64));
                return;
            }
        };
        match received {
            Ok(None) => {}
            Ok(Some(event)) => {
                let handler = read(&self.subscribers).get(&event.topic).cloned();
                let Some(handler) = handler else { return };
                if let Err(error) = run_handler(|| handler(self, &event)) {
                    self.log.error(LOG_ID, format!("Failed to handle broker payload for {}: {error}", event.topic));
                }
            }
            Err(error) => {
                self.log.error(LOG_ID, format!("Events could not be received: {error}"));
                std::thread::sleep(Duration::from_millis(WAIT_MS as u64));
            }
        }
    }
}
