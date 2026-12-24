use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    array,
    ops::{Index, IndexMut},
    sync::atomic::{AtomicBool, Ordering},
};

use kspin::SpinNoIrq;

use crate::{
    DefaultSignalAction, PendingSignals, SignalAction, SignalActionFlags, SignalDisposition,
    SignalInfo, SignalSet, Signo, api::ThreadSignalManager,
};

static DEFAULT_ACTION: SignalAction = SignalAction {
    flags: SignalActionFlags::empty(),
    mask: SignalSet::from_u64(0),
    disposition: SignalDisposition::Default,
    restorer: None,
};

/// Signal actions for a process.
/// Stored behind `Option<Arc<_>>` so default and forked processes share the
/// 2 KiB table copy-on-write without allocating or copying on `fork`/`execve`.
#[derive(Clone, Default)]
pub struct SignalActions(Option<Arc<[SignalAction; 64]>>);

impl Index<Signo> for SignalActions {
    type Output = SignalAction;

    #[inline]
    fn index(&self, signo: Signo) -> &SignalAction {
        match &self.0 {
            Some(table) => &table[signo as usize - 1],
            None => &DEFAULT_ACTION,
        }
    }
}

impl IndexMut<Signo> for SignalActions {
    #[inline]
    fn index_mut(&mut self, signo: Signo) -> &mut SignalAction {
        let table = self
            .0
            .get_or_insert_with(|| Arc::new(array::from_fn(|_| SignalAction::default())));
        &mut Arc::make_mut(table)[signo as usize - 1]
    }
}

/// Process-level signal manager.
pub struct ProcessSignalManager {
    /// The process-level shared pending signals
    pending: SpinNoIrq<PendingSignals>,

    // CLONE_SIGHAND shares the inner table, not the process's reference
    // to it. A successful exec can therefore detach one process.
    actions: SpinNoIrq<Arc<SpinNoIrq<SignalActions>>>,

    /// The default restorer function.
    pub(crate) default_restorer: usize,

    /// Thread-level signal managers.
    pub(crate) children: SpinNoIrq<Vec<(u32, Weak<ThreadSignalManager>)>>,

    pub(crate) possibly_has_signal: AtomicBool,
}

impl ProcessSignalManager {
    /// Creates a new process signal manager.
    pub fn new(actions: Arc<SpinNoIrq<SignalActions>>, default_restorer: usize) -> Self {
        Self {
            pending: SpinNoIrq::new(PendingSignals::default()),
            actions: SpinNoIrq::new(actions),
            default_restorer,
            children: SpinNoIrq::new(Vec::new()),
            possibly_has_signal: AtomicBool::new(false),
        }
    }

    /// Pin this process's current signal table.
    pub fn actions(&self) -> Arc<SpinNoIrq<SignalActions>> {
        self.actions.lock().clone()
    }

    pub(super) fn try_action(&self, signo: Signo) -> Option<SignalAction> {
        let table = self.actions.try_lock()?;
        let actions = table.try_lock()?;
        Some(actions[signo].clone())
    }

    #[inline]
    pub fn with_actions<R>(&self, f: impl FnOnce(&SignalActions) -> R) -> R {
        let table = self.actions.lock();
        let actions = table.lock();
        f(&actions)
    }

    /// Borrow the current table for a nonblocking edit. Keep the outer
    /// lock pinned across the edit so exec cannot detach it halfway.
    #[inline]
    pub fn try_with_actions_mut<R>(&self, f: impl FnOnce(&mut SignalActions) -> R) -> Option<R> {
        let table = self.actions.try_lock()?;
        let mut actions = table.try_lock()?;
        Some(f(&mut actions))
    }

    /// Borrow mutable signal actions without re-saving IRQ state.
    ///
    /// # Safety
    /// Caller must run on a single CPU with preemption and IRQs disabled.
    #[inline(always)]
    pub unsafe fn try_with_actions_mut_irq_off<R>(
        &self,
        f: impl FnOnce(&mut SignalActions) -> R,
    ) -> Option<R> {
        if self.actions.is_locked() {
            return None;
        }
        // SAFETY: UP with IRQs and preemption disabled and lock is unheld.
        let table = unsafe { &*self.actions.as_mut_ptr() };
        if table.is_locked() {
            return None;
        }
        let actions = unsafe { &mut *table.as_mut_ptr() };
        Some(f(actions))
    }

    #[inline]
    pub fn with_actions_mut<R>(&self, f: impl FnOnce(&mut SignalActions) -> R) -> R {
        let table = self.actions.lock();
        let mut actions = table.lock();
        f(&mut actions)
    }

    /// Reset actions after a successful exec without modifying the table
    /// of a suspended vfork parent or any other CLONE_SIGHAND user.
    pub fn reset_actions_on_exec(&self) {
        let mut table = self.actions.lock();
        if let Some(owned) = Arc::get_mut(&mut *table) {
            let actions = owned.get_mut();
            let Some(arc) = &mut actions.0 else {
                return;
            };
            if !arc
                .iter()
                .any(|a| matches!(a.disposition, SignalDisposition::Handler(_)))
            {
                return;
            }
            if let Some(arr) = Arc::get_mut(arc) {
                for action in arr.iter_mut() {
                    if matches!(action.disposition, SignalDisposition::Handler(_)) {
                        *action = SignalAction::default();
                    }
                }
            } else {
                let mut has_ignore = false;
                let arr = array::from_fn(|i| {
                    let a = &arc[i];
                    if matches!(a.disposition, SignalDisposition::Ignore) {
                        has_ignore = true;
                        a.clone()
                    } else {
                        SignalAction::default()
                    }
                });
                if has_ignore {
                    *arc = Arc::new(arr);
                } else {
                    actions.0 = None;
                }
            }
            return;
        }
        drop(table);
        let private = Arc::new(SpinNoIrq::new(SignalActions::default()));
        *self.actions.lock() = private;
    }

    pub(crate) fn dequeue_signal(&self, mask: &SignalSet) -> Option<SignalInfo> {
        let mut guard = self.pending.lock();
        let result = guard.dequeue_signal(mask);
        if guard.set.is_empty() {
            self.possibly_has_signal.store(false, Ordering::Release);
        }
        result
    }

    /// Checks if a signal is ignored by the process.
    pub fn signal_ignored(&self, signo: Signo) -> bool {
        self.with_actions(|actions| match &actions[signo].disposition {
            SignalDisposition::Ignore => true,
            SignalDisposition::Default => {
                matches!(signo.default_action(), DefaultSignalAction::Ignore)
            }
            _ => false,
        })
    }

    /// Checks if syscalls interrupted by the given signal can be restarted.
    pub fn can_restart(&self, signo: Signo) -> bool {
        self.with_actions(|actions| actions[signo].flags.contains(SignalActionFlags::RESTART))
    }

    pub(crate) fn enqueue_user(&self, signo: Signo, pid: u32) -> bool {
        if signo.is_realtime() {
            return self.enqueue_signal(SignalInfo::new_user(signo, linux_raw_sys::general::SI_USER as _, pid));
        }
        if self.signal_ignored(signo) { return false; }
        if self.pending.lock().put_user(signo, pid) {
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        true
    }

    /// Deliver kill(2) and select a thread eligible for interruption.
    pub fn send_user(&self, signo: Signo, pid: u32) -> Option<u32> {
        if !self.enqueue_user(signo, pid) { return None; }
        self.wake_target(signo)
    }

    pub(crate) fn enqueue_signal(&self, sig: SignalInfo) -> bool {
        if self.signal_ignored(sig.signo()) {
            return false;
        }
        if self.pending.lock().put_signal(sig) {
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        true
    }

    /// Sends a signal to the process.
    ///
    /// Returns `Some(tid)` if the signal wakes up a thread.
    ///
    /// See [`ThreadSignalManager::send_signal`] for the thread-level version.
    #[must_use]
    pub fn send_signal(&self, sig: SignalInfo) -> Option<u32> {
        let signo = sig.signo();
        if !self.enqueue_signal(sig) {
            return None;
        }
        self.wake_target(signo)
    }

    fn wake_target(&self, signo: Signo) -> Option<u32> {
        let mut result = None;
        self.children.lock().retain(|(tid, thread)| {
            if let Some(thread) = thread.upgrade() {
                if result.is_none() && !thread.signal_blocked(signo) {
                    result = Some(*tid);
                }
                true
            } else {
                false
            }
        });
        result
    }

    /// Gets currently pending signals.
    pub fn pending(&self) -> SignalSet {
        self.pending.lock().set
    }
}
