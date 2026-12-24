// Host wakeups for sleeping guest cores. Publishers update the interrupt,
// device or stop state before latching a wakeup. The latch and its condition
// variable share a mutex, so publishing before the waiter parks still wakes
// it. Consuming the latch requires the core to poll the published state again.

use std::sync::{Condvar, Mutex};
use std::time::Instant;

// A coalescing notification that belongs to just one core.
#[derive(Default)]
struct WakeSlot {
    pending: Mutex<bool>,
    ready: Condvar,
}

// Wake channels present only in interactive free runs.
pub(crate) struct WakeCores {
    slots: Vec<WakeSlot>,
}

impl WakeCores {
    // Allocate a wake slot for each configured core.
    pub(crate) fn new(cores: usize) -> Self {
        Self {
            slots: (0..cores).map(|_| WakeSlot::default()).collect(),
        }
    }

    // Record work for a core even when it has yet to start waiting.
    pub(crate) fn notify(&self, core: usize) {
        let slot = &self.slots[core];
        *slot.pending.lock().unwrap() = true;
        slot.ready.notify_one();
    }

    // Wake all cores when the shared run stops or its clock divider changes.
    pub(crate) fn notify_all(&self) {
        for core in 0..self.slots.len() {
            self.notify(core);
        }
    }

    // Wait for work or the core-0 timer deadline. Report whether a publisher
    // signaled us. The caller repolls state after either kind of wakeup.
    pub(super) fn wait(&self, core: usize, deadline: Option<Instant>) -> bool {
        let slot = &self.slots[core];
        let pending = slot.pending.lock().unwrap();
        let mut pending = if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            slot.ready
                .wait_timeout_while(pending, remaining, |ready| !*ready)
                .unwrap()
                .0
        } else {
            slot.ready.wait_while(pending, |ready| !*ready).unwrap()
        };
        std::mem::take(&mut *pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pre-park notification must win even when the deadline has passed.
    #[test]
    fn wake_is_latched_before_waiting() {
        let wakes = WakeCores::new(2);
        wakes.notify(1);
        let deadline = Some(Instant::now());
        assert!(
            !wakes.wait(0, deadline),
            "an IPI wakeup belongs only to its target"
        );
        assert!(
            wakes.wait(1, deadline),
            "notification before wait must survive"
        );
        assert!(!wakes.wait(1, deadline), "the wake latch is consumed once");
    }
}
