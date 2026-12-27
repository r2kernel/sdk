//! Which requests reach a handler of the author.
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Instant;

use crate::serving::Plane;
use crate::sync::lock;

/// Admits requests and counts those that run. Both happen under one lock: a
/// request is refused, or whoever ends the subsystem waits for it.
#[derive(Default)]
pub(crate) struct Admission {
    state: Mutex<State>,
    left: Condvar,
}

#[derive(Default)]
struct State {
    open: [bool; 3],
    running: [usize; 3],
    is_ending: bool,
}

impl State {
    fn admits(&self, plane: Plane) -> bool {
        self.open[plane as usize] && !self.is_ending
    }
}

/// One admitted request.
pub(crate) struct Admitted<'a> {
    admission: &'a Admission,
    plane: Plane,
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        lock(&self.admission.state).running[self.plane as usize] -= 1;
        self.admission.left.notify_all();
    }
}

impl Admission {
    /// Returns whether requests of `plane` were admitted before.
    pub fn set_open(&self, plane: Plane, open: bool) -> bool {
        std::mem::replace(&mut lock(&self.state).open[plane as usize], open)
    }

    pub fn is_open(&self, plane: Plane) -> bool {
        lock(&self.state).open[plane as usize]
    }

    /// Whether a request of `plane` would be admitted now.
    pub fn admits(&self, plane: Plane) -> bool {
        lock(&self.state).admits(plane)
    }

    /// Admits nothing from now on, also when a server starts later.
    pub fn end(&self) {
        lock(&self.state).is_ending = true;
    }

    pub fn enter(&self, plane: Plane) -> Option<Admitted<'_>> {
        let mut state = lock(&self.state);
        if !state.admits(plane) {
            return None;
        }
        state.running[plane as usize] += 1;
        Some(Admitted { admission: self, plane })
    }

    /// Waits until no request of `planes` runs. Returns whether that is so.
    pub fn wait_idle(&self, planes: &[Plane], deadline: Instant) -> bool {
        let mut state = lock(&self.state);
        while planes.iter().any(|plane| state.running[*plane as usize] > 0) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            state = self.left.wait_timeout(state, remaining).unwrap_or_else(PoisonError::into_inner).0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_request_is_refused_or_waited_for() {
        let admission = Admission::default();
        let soon = || Instant::now() + Duration::from_millis(20);
        assert!(admission.enter(Plane::Control).is_none(), "nothing is open yet");
        assert!(!admission.set_open(Plane::Control, true));
        let running = admission.enter(Plane::Control).unwrap();
        assert!(admission.enter(Plane::Procedure).is_none());
        assert!(admission.wait_idle(&[Plane::Procedure], soon()));
        assert!(!admission.wait_idle(&[Plane::Control], soon()));
        assert!(admission.admits(Plane::Control) && !admission.admits(Plane::Procedure));
        admission.end();
        assert!(admission.enter(Plane::Control).is_none() && !admission.admits(Plane::Control));
        admission.set_open(Plane::Procedure, true);
        assert!(admission.enter(Plane::Procedure).is_none(), "a server that starts late admits nothing");
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| admission.wait_idle(&Plane::ALL, Instant::now() + Duration::from_secs(5)));
            std::thread::sleep(Duration::from_millis(20));
            drop(running);
            assert!(waiting.join().unwrap());
        });
    }
}
