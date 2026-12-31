//! One persistent release reader per lane. A single slot transfers exclusive IO
//! ownership of the stream and memory together; no application request queue.
use super::*;
use std::net::Shutdown;
use std::sync::{Condvar, Mutex};

pub(crate) struct ChannelIo {
    pub(super) stream: UnixStream,
    pub(super) memory: ConnectionMemory,
    pub(super) next_response_ticket: u64,
    pub(super) request_buffer: Vec<u8>,
    pub(super) receive_buffer: FrameBuffer,
}

struct ReleaseJob {
    io: ChannelIo,
    ticket: u64,
    deadline: Instant,
}

#[derive(Default)]
struct ReleaseState {
    pending: bool,
    job: Option<ReleaseJob>,
    completed: Option<ChannelIo>,
    failure: Option<String>,
    shutdown: Option<UnixStream>,
}

/// The original contract of a prepared lane; it bounds and parameterizes the
/// automatic re-preparation after one late or peer-closed exchange.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparationContract {
    pub(crate) request_capacity: usize,
    pub(crate) response_capacity: usize,
    pub(crate) timeout_ms: i32,
}

pub(crate) struct Channel {
    pub(super) prepared: bool,
    pub(super) result_ready: bool,
    pub(super) wire_topic: String,
    pub(super) route: ControlRoute,
    pub(super) failure: Option<String>,
    pub(super) preparation: Option<PreparationContract>,
    io: Option<ChannelIo>,
    state: Arc<(Mutex<ReleaseState>, Condvar)>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Channel {
    pub(crate) fn new(
        stream: UnixStream,
        memory: ConnectionMemory,
        metrics: Arc<Metrics>,
        route: ControlRoute,
        wire_topic: String,
        result_ready: bool,
        prepared: bool,
    ) -> ClientResult<Self> {
        let receive_buffer = FrameBuffer::new(
            if prepared { 8192 } else { MAX_FRAME_BYTES }, prepared)?;
        let shutdown = stream.try_clone()?;
        let state = Arc::new((Mutex::new(ReleaseState {
            shutdown: Some(shutdown), ..ReleaseState::default()
        }), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = Arc::clone(&state);
        let worker_stop = Arc::clone(&stop);
        let worker = if result_ready {
            Some(thread::Builder::new().name("control-release".into()).spawn(move || {
            let (lock, changed) = &*worker_state;
            loop {
                let job = {
                    let mut state = lock.lock().expect("Control release state poisoned");
                    while state.job.is_none() && !worker_stop.load(Ordering::Acquire) {
                        state = changed.wait(state).expect("Control release state poisoned");
                    }
                    if worker_stop.load(Ordering::Acquire) {
                        return;
                    }
                    state.job.take().expect("pending release job")
                };
                let mut io = job.io;
                let result = await_response_release_into(
                    &mut io.stream, &mut io.receive_buffer, &metrics, job.ticket, job.deadline, &worker_stop,
                );
                let mut state = lock.lock().expect("Control release state poisoned");
                state.pending = false;
                match result {
                    Ok(()) => {
                        io.next_response_ticket += 1;
                        state.completed = Some(io);
                    }
                    Err(error) => {
                        if !worker_stop.load(Ordering::Acquire) {
                            metrics.record_error(error.as_ref());
                        }
                        state.failure = Some(format!("Control v5 response reclamation failed: {error}"));
                        let _ = io.stream.shutdown(Shutdown::Both);
                        state.shutdown = None;
                        // Drops stream and both memory regions on this owner thread.
                        drop(io);
                    }
                }
                changed.notify_all();
            }
            })?)
        } else {
            None
        };
        Ok(Self {
            io: Some(ChannelIo { stream, memory, next_response_ticket: 1,
                request_buffer: Vec::with_capacity(MAX_FRAME_BYTES), receive_buffer }),
            prepared, result_ready, wire_topic, route,
            failure: None, preparation: None,
            state, stop, worker,
        })
    }

    /// Cold: a prepared lane that owns no socket, memory or worker and only
    /// reports its retained failure until an explicit preparation or rebind.
    pub(crate) fn tombstone(
        result_ready: bool, wire_topic: String, route: ControlRoute, failure: String,
    ) -> Self {
        Self {
            prepared: true, result_ready, wire_topic, route, failure: Some(failure),
            preparation: None, io: None, state: Arc::default(),
            stop: Arc::new(AtomicBool::new(false)), worker: None,
        }
    }

    pub(crate) fn leads_to(&self, route: &ControlRoute) -> bool {
        self.route == *route
    }

    /// Whether the lane was prepared and still works.
    pub(crate) fn is_prepared(&self) -> bool {
        self.prepared && self.failure.is_none()
    }

    pub(crate) fn io_mut(&mut self) -> ClientResult<&mut ChannelIo> {
        self.io.as_mut().ok_or_else(|| "Control lane has not been reclaimed".into())
    }
    /// Cold: a second handle of an idle lane's socket. The lane is dropped
    /// without shutting the socket down, so that the read side still shows
    /// when Control closes its end.
    pub(super) fn retire_socket(&mut self) -> Option<UnixStream> {
        self.state.0.lock().ok()?.shutdown.take()
    }
    pub(super) fn transaction_parts(&mut self) -> ClientResult<(&mut ChannelIo, &str, &ControlRoute)> {
        let io = self.io.as_mut().ok_or("Control lane has not been reclaimed")?;
        Ok((io, &self.wire_topic, &self.route))
    }

    pub(crate) fn defer_release(&mut self, ticket: u64, deadline: Instant) -> ClientResult<()> {
        let (lock, changed) = &*self.state;
        let mut state = lock.lock().map_err(|_| "Control release state poisoned")?;
        if state.pending || state.failure.is_some() || state.completed.is_some() {
            return Err("Control lane already has a pending or failed release".into());
        }
        let io = self.io.take().ok_or("Control lane IO is unavailable")?;
        state.pending = true;
        state.job = Some(ReleaseJob { io, ticket, deadline });
        changed.notify_one();
        Ok(())
    }

    pub(crate) fn wait_reclaimed(&mut self, deadline: Instant) -> ClientResult<()> {
        let (lock, changed) = &*self.state;
        let mut state = lock.lock().map_err(|_| "Control release state poisoned")?;
        while state.pending {
            let remaining = deadline.checked_duration_since(Instant::now())
                .ok_or("Control lane reclamation barrier timed out")?;
            let (updated, _) = changed.wait_timeout(state, remaining)
                .map_err(|_| "Control release state poisoned")?;
            state = updated;
        }
        if let Some(error) = &state.failure {
            return Err(error.clone().into());
        }
        if Instant::now() >= deadline {
            return Err("Control lane reclamation barrier timed out".into());
        }
        if let Some(io) = state.completed.take() {
            self.io = Some(io);
        }
        Ok(())
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        {
            let mut state = self.state.0.lock().expect("Control release state poisoned");
            self.stop.store(true, Ordering::Release);
            if let Some(stream) = state.shutdown.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            self.state.1.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
