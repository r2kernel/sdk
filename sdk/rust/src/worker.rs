//! Scheduling of the threads that answer requests.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::sync::lock;

/// As many as the Python SDK keeps: its largest number of lanes.
const KEPT_RESULTS: usize = 128;

/// How Linux schedules a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkerPolicy {
    /// Normal scheduling, `SCHED_OTHER`.
    Other,
    /// Real time without time slices, `SCHED_FIFO`.
    Fifo,
    /// Real time with time slices, `SCHED_RR`.
    RoundRobin,
}

impl WorkerPolicy {
    fn code(self) -> libc::c_int {
        match self {
            Self::Other => libc::SCHED_OTHER,
            Self::Fifo => libc::SCHED_FIFO,
            Self::RoundRobin => libc::SCHED_RR,
        }
    }
}

impl std::str::FromStr for WorkerPolicy {
    type Err = Error;

    /// Reads `OTHER`, `FIFO` or `RR`, with or without `SCHED_`.
    fn from_str(text: &str) -> Result<Self> {
        let name = text.to_uppercase();
        match name.strip_prefix("SCHED_").unwrap_or(&name) {
            "OTHER" => Ok(Self::Other),
            "FIFO" => Ok(Self::Fifo),
            "RR" => Ok(Self::RoundRobin),
            _ => Err(Error::Contract("Control worker policy must be OTHER, FIFO or RR".into())),
        }
    }
}

/// One thread that got the requested scheduling, or failed to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkerStatus {
    /// The thread in Linux.
    pub thread_id: i32,
    /// How it is scheduled now.
    pub policy: WorkerPolicy,
    /// Its priority within the policy.
    pub priority: i32,
    /// The CPUs it may run on.
    pub cpus: Vec<usize>,
    /// Why the thread serves nothing.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Profile {
    policy: WorkerPolicy,
    priority: i32,
    cpus: Vec<usize>,
}

#[derive(Default)]
struct State {
    profile: Option<Profile>,
    active: usize,
    results: VecDeque<WorkerStatus>,
}

/// The threads of one provider, one for each connected caller.
#[derive(Default)]
pub(crate) struct Workers(Mutex<State>);

/// A thread that serves a connection. Dropping it allows other settings.
pub(crate) struct ActiveWorker(Arc<Workers>);

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        lock(&self.0 .0).active -= 1;
    }
}

impl Workers {
    pub fn configure(&self, policy: WorkerPolicy, priority: i32, cpus: &[usize]) -> Result<()> {
        // SAFETY: plain values.
        let range = unsafe { libc::sched_get_priority_min(policy.code())..=libc::sched_get_priority_max(policy.code()) };
        if !range.contains(&priority) {
            return Err(Error::Contract("Control worker priority is outside the policy range".into()));
        }
        let mut cpus = cpus.to_vec();
        cpus.sort_unstable();
        cpus.dedup();
        if cpus.last().is_none_or(|last| *last >= libc::CPU_SETSIZE as usize) {
            return Err(Error::Contract("Control worker cpus must be a nonempty list of CPU indices".into()));
        }
        let mut state = lock(&self.0);
        if state.active > 0 {
            return Err(Error::Contract("Control worker profile cannot change while lanes are active".into()));
        }
        state.profile = Some(Profile { policy, priority, cpus });
        state.results.clear();
        Ok(())
    }

    pub fn status(&self) -> Vec<WorkerStatus> {
        lock(&self.0).results.iter().cloned().collect()
    }

    /// Counts this thread and gives it the requested scheduling. A thread that
    /// does not get it must serve nothing.
    pub fn enter(self: &Arc<Self>) -> (ActiveWorker, std::result::Result<(), String>) {
        let profile = {
            let mut state = lock(&self.0);
            state.active += 1;
            state.profile.clone()
        };
        let worker = ActiveWorker(Arc::clone(self));
        let Some(profile) = profile else { return (worker, Ok(())) };
        let applied = apply(&profile);
        let mut state = lock(&self.0);
        if state.results.len() >= KEPT_RESULTS {
            state.results.pop_front();
        }
        let Profile { policy, priority, cpus } = profile;
        // SAFETY: no arguments.
        let thread_id = unsafe { libc::gettid() };
        state.results.push_back(WorkerStatus { thread_id, policy, priority, cpus, error: applied.clone().err() });
        (worker, applied)
    }
}

/// Sets the scheduling of this thread and reads it back.
fn apply(profile: &Profile) -> std::result::Result<(), String> {
    let done = |status: libc::c_int| {
        if status < 0 { Err(std::io::Error::last_os_error().to_string()) } else { Ok(status) }
    };
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: both structures are plain memory of the given size, 0 is this
    // thread, and the CPU numbers were checked against CPU_SETSIZE.
    unsafe {
        let mut wanted: libc::cpu_set_t = std::mem::zeroed();
        for cpu in &profile.cpus {
            libc::CPU_SET(*cpu, &mut wanted);
        }
        done(libc::sched_setaffinity(0, size, &wanted))?;
        let mut parameters: libc::sched_param = std::mem::zeroed();
        parameters.sched_priority = profile.priority;
        done(libc::sched_setscheduler(0, profile.policy.code(), &parameters))?;
        let mut actual: libc::cpu_set_t = std::mem::zeroed();
        done(libc::sched_getaffinity(0, size, &mut actual))?;
        done(libc::sched_getparam(0, &mut parameters))?;
        let policy = done(libc::sched_getscheduler(0))?;
        if !libc::CPU_EQUAL(&wanted, &actual) || policy != profile.policy.code() || parameters.sched_priority != profile.priority {
            return Err("Control worker profile readback does not match the requested profile".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CPU this process may use.
    fn allowed_cpu() -> usize {
        // SAFETY: as in `apply`.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            assert_eq!(libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set), 0);
            (0..libc::CPU_SETSIZE as usize).find(|cpu| libc::CPU_ISSET(*cpu, &set)).unwrap()
        }
    }

    #[test]
    fn impossible_settings_are_refused_with_the_texts_of_python() {
        let workers = Workers::default();
        let text = |result: Result<()>| result.unwrap_err().to_string();
        assert!(text(workers.configure(WorkerPolicy::Other, 1, &[0])).contains("priority is outside the policy range"));
        assert!(text(workers.configure(WorkerPolicy::Fifo, 0, &[0])).contains("priority is outside the policy range"));
        for cpus in [&[][..], &[1 << 20]] {
            assert!(text(workers.configure(WorkerPolicy::Other, 0, cpus)).contains("nonempty list of CPU indices"));
        }
        for (name, policy) in [("fifo", WorkerPolicy::Fifo), ("SCHED_RR", WorkerPolicy::RoundRobin), ("Other", WorkerPolicy::Other)] {
            assert_eq!(name.parse::<WorkerPolicy>().unwrap(), policy);
        }
        assert!("DEADLINE".parse::<WorkerPolicy>().is_err());
    }

    #[test]
    fn a_thread_gets_the_settings_and_blocks_other_ones() {
        let (workers, cpu) = (Arc::new(Workers::default()), allowed_cpu());
        workers.configure(WorkerPolicy::Other, 0, &[cpu, cpu]).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (_active, applied) = workers.enter();
                assert_eq!(applied, Ok(()));
                assert!(workers.configure(WorkerPolicy::Other, 0, &[cpu]).unwrap_err().to_string().contains("while lanes are active"));
                let status = workers.status();
                // SAFETY: no arguments.
                assert_eq!((status[0].thread_id, &status[0].cpus[..]), (unsafe { libc::gettid() }, &[cpu][..]));
            });
        });
        // A CPU that this machine does not have.
        workers.configure(WorkerPolicy::Other, 0, &[1023]).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(workers.enter().1.is_err()));
        });
        assert!(workers.status()[0].error.is_some());
    }
}
