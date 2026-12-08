//! Box activity seen by this node's worker.
//!
//! The lease in the box description is the record that survives restarts,
//! but the worker writes it at most once a minute per box. The reaper uses
//! this in-memory view as well, so a box used since the last write, or with
//! an exec still running, is never reaped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::worker::unix_now;

#[derive(Default)]
pub struct Activity {
    boxes: Mutex<HashMap<u32, Use>>,
}

#[derive(Clone, Copy)]
struct Use {
    /// Unix seconds of the last start or end of a call.
    last: i64,
    /// Calls still running, such as an exec.
    open: usize,
}

/// What the reaper needs to know about one box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// No call since this worker started.
    Never,
    /// Last used at this Unix time; nothing is running.
    IdleSince(i64),
    /// A call is running now.
    Busy,
}

/// Marks a box busy until dropped.
pub struct Hold {
    activity: Arc<Activity>,
    vmid: u32,
}

impl Activity {
    /// Marks `vmid` busy until the returned value is dropped.
    pub fn hold(self: &Arc<Self>, vmid: u32) -> Hold {
        let mut boxes = self.lock();
        let entry = boxes.entry(vmid).or_insert(Use { last: 0, open: 0 });
        entry.last = unix_now();
        entry.open += 1;
        Hold { activity: self.clone(), vmid }
    }

    pub fn seen(&self, vmid: u32) -> Seen {
        match self.lock().get(&vmid) {
            None => Seen::Never,
            Some(u) if u.open > 0 => Seen::Busy,
            Some(u) => Seen::IdleSince(u.last),
        }
    }

    /// Drops a box that no longer exists.
    pub fn forget(&self, vmid: u32) {
        self.lock().remove(&vmid);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Use>> {
        self.boxes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut boxes = self.activity.lock();
        if let Some(entry) = boxes.get_mut(&self.vmid) {
            entry.last = unix_now();
            entry.open = entry.open.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Ways activity tracking could fail, written before these tests:
    //! 1. a box with one of two execs finished looks idle;
    //! 2. a box whose exec just ended keeps its old idle time, so the reaper
    //!    counts the exec's run time as idle time;
    //! 3. a forgotten box keeps old state that a reused VMID inherits.

    use super::*;

    #[test]
    fn busy_until_every_hold_ends() {
        let activity = Arc::new(Activity::default());
        assert_eq!(activity.seen(100), Seen::Never);
        let first = activity.hold(100);
        let second = activity.hold(100);
        drop(first);
        assert_eq!(activity.seen(100), Seen::Busy);
        drop(second);
        assert!(matches!(activity.seen(100), Seen::IdleSince(t) if t >= unix_now() - 1));
    }

    #[test]
    fn forget_clears_a_reused_vmid() {
        let activity = Arc::new(Activity::default());
        drop(activity.hold(100));
        activity.forget(100);
        assert_eq!(activity.seen(100), Seen::Never);
    }
}
