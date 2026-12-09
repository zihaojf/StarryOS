use alloc::{boxed::Box, collections::vec_deque::VecDeque, vec::Vec};
use core::array;

use crate::{SignalInfo, SignalSet};

struct PendingSignalsInner {
    /// Signal info of standard signals (1-31).
    info_std: Vec<SignalInfo>,
    user_std: [Option<u32>; 32],
    /// Signal info queue for real-time signals.
    info_rt: [VecDeque<SignalInfo>; 33],
}

impl Default for PendingSignalsInner {
    fn default() -> Self {
        Self {
            info_std: Vec::new(),
            user_std: [None; 32],
            info_rt: array::from_fn(|_| VecDeque::new()),
        }
    }
}

/// Structure to record pending signals.
pub struct PendingSignals {
    /// The pending signals.
    ///
    /// Note that does not correspond to `pending signals` as described in
    /// Linux. `Pending signals` in Linux refers to the signals that are
    /// delivered but blocked from delivery, while `pending` here refers to any
    /// signal that is delivered and not yet handled.
    pub set: SignalSet,

    inner: Option<Box<PendingSignalsInner>>,
}

impl Default for PendingSignals {
    fn default() -> Self {
        Self {
            set: SignalSet::default(),
            inner: None,
        }
    }
}

impl PendingSignals {
    /// Puts a signal into the pending queue.
    ///
    /// Returns `true` if the signal was added, `false` if the signal is
    /// standard and ignored (i.e. already pending).
    pub fn put_signal(&mut self, sig: SignalInfo) -> bool {
        let signo = sig.signo();
        let added = self.set.add(signo);
        let inner = self.inner.get_or_insert_with(Default::default);

        if signo.is_realtime() {
            inner.info_rt[signo as usize - 32].push_back(sig);
        } else {
            if !added {
                // At most one standard signal can be pending.
                return false;
            }
            inner.info_std.push(sig);
        }
        true
    }

    /// Queue a standard SI_USER signal without materializing the ABI payload.
    pub(crate) fn put_user(&mut self, signo: crate::Signo, pid: u32) -> bool {
        if !self.set.add(signo) { return false; }
        self.inner.get_or_insert_with(Default::default).user_std[signo as usize] = Some(pid);
        true
    }

    /// Dequeues the next pending signal contained in `mask`, if any.
    pub fn dequeue_signal(&mut self, mask: &SignalSet) -> Option<SignalInfo> {
        let inner = self.inner.as_mut()?;
        self.set.dequeue(mask).and_then(|signo| {
            if signo.is_realtime() {
                let queue = &mut inner.info_rt[signo as usize - 32];
                let result = queue.pop_front();
                if !queue.is_empty() {
                    self.set.add(signo);
                }
                result
            } else {
                if let Some(pid) = inner.user_std[signo as usize].take() {
                    Some(SignalInfo::new_user(signo, linux_raw_sys::general::SI_USER as _, pid))
                } else {
                    let index = inner.info_std.iter().position(|sig| sig.signo() == signo)?;
                    Some(inner.info_std.swap_remove(index))
                }
            }
        })
    }
}
