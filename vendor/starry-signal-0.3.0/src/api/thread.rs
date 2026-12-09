use alloc::sync::Arc;
use core::{
    alloc::Layout,
    mem::offset_of,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use axcpu::uspace::UserContext;
use kspin::SpinNoIrq;
use starry_vm::VmMutPtr;

use super::ProcessSignalManager;
use crate::{
    DefaultSignalAction, PendingSignals, SignalAction, SignalActionFlags, SignalDisposition,
    SignalInfo, SignalOSAction, SignalSet, SignalStack, Signo, arch::UContext,
};

struct SignalFrame {
    ucontext: UContext,
    siginfo: SignalInfo,
    uctx: UserContext,
}

/// Thread-level signal manager.
pub struct ThreadSignalManager {
    /// The process-level signal manager
    proc: Arc<ProcessSignalManager>,

    /// The pending signals
    pending: SpinNoIrq<PendingSignals>,
    /// The set of signals currently blocked from delivery.
    blocked: AtomicU64,
    /// The stack used by signal handlers
    stack: SpinNoIrq<SignalStack>,

    has_pending_local: AtomicBool,
    possibly_has_signal: AtomicBool,
}

impl ThreadSignalManager {
    pub fn new(tid: u32, proc: Arc<ProcessSignalManager>) -> Arc<Self> {
        let this = Arc::new(Self {
            proc: proc.clone(),

            pending: SpinNoIrq::new(PendingSignals::default()),
            blocked: AtomicU64::new(0),
            stack: SpinNoIrq::new(SignalStack::default()),

            has_pending_local: AtomicBool::new(false),
            possibly_has_signal: AtomicBool::new(false),
        });
        let mut children = proc.children.lock();
        if children.len() >= 16 && children.len() == children.capacity() {
            children.retain(|(_, w)| w.strong_count() > 0);
        }
        children.push((tid, Arc::downgrade(&this)));
        this
    }

    /// Dequeues a signal from the thread's pending signals.
    #[must_use]
    pub fn dequeue_signal(&self, mask: &SignalSet) -> Option<SignalInfo> {
        let res = {
            let mut guard = self.pending.lock();
            let res = guard.dequeue_signal(mask);
            if guard.set.is_empty() {
                self.has_pending_local.store(false, Ordering::Release);
                self.possibly_has_signal.store(false, Ordering::Release);
            }
            res
        };
        res.or_else(|| self.proc.dequeue_signal(mask))
    }

    pub fn process(&self) -> &Arc<ProcessSignalManager> {
        &self.proc
    }

    pub fn handle_signal(
        &self,
        uctx: &mut UserContext,
        restore_blocked: SignalSet,
        sig: &SignalInfo,
        action: &SignalAction,
    ) -> Option<SignalOSAction> {
        let signo = sig.signo();
        debug!("Handle signal: {signo:?}");
        match action.disposition {
            SignalDisposition::Default => match signo.default_action() {
                DefaultSignalAction::Terminate => Some(SignalOSAction::Terminate),
                DefaultSignalAction::CoreDump => Some(SignalOSAction::CoreDump),
                DefaultSignalAction::Stop => Some(SignalOSAction::Stop),
                DefaultSignalAction::Ignore => None,
                DefaultSignalAction::Continue => Some(SignalOSAction::Continue),
            },
            SignalDisposition::Ignore => None,
            SignalDisposition::Handler(handler) => {
                let layout = Layout::new::<SignalFrame>();
                let sp = if !action.flags.contains(SignalActionFlags::ONSTACK) {
                    uctx.sp()
                } else {
                    let stack = self.stack.lock();
                    if stack.disabled() {
                        uctx.sp()
                    } else {
                        stack.sp + stack.size
                    }
                };

                let aligned_sp = (sp - layout.size()) & !(layout.align() - 1);

                let frame_ptr = aligned_sp as *mut SignalFrame;
                if frame_ptr
                    .vm_write(SignalFrame {
                        ucontext: UContext::new(uctx, restore_blocked),
                        siginfo: sig.clone(),
                        uctx: *uctx,
                    })
                    .is_err()
                {
                    return Some(SignalOSAction::CoreDump);
                }

                uctx.set_ip(handler as usize);
                uctx.set_sp(aligned_sp);
                uctx.set_arg0(signo as _);
                uctx.set_arg1(aligned_sp + offset_of!(SignalFrame, siginfo));
                uctx.set_arg2(aligned_sp + offset_of!(SignalFrame, ucontext));

                let restorer = action
                    .restorer
                    .map_or(self.proc.default_restorer, |f| f as _);
                #[cfg(target_arch = "x86_64")]
                {
                    let new_sp = uctx.sp() - 8;
                    if (new_sp as *mut usize).vm_write(restorer).is_err() {
                        return Some(SignalOSAction::CoreDump);
                    }
                    uctx.set_sp(new_sp);
                }
                #[cfg(not(target_arch = "x86_64"))]
                uctx.set_ra(restorer);

                let mut add_blocked = action.mask;
                if !action.flags.contains(SignalActionFlags::NODEFER) {
                    add_blocked.add(signo);
                }

                if action.flags.contains(SignalActionFlags::RESETHAND) {
                    self.proc.actions.lock()[signo] = SignalAction::default();
                }
                self.blocked.fetch_or(add_blocked.as_u64(), Ordering::AcqRel);
                Some(SignalOSAction::Handler)
            }
        }
    }

    #[cold]
    fn check_signals_slow(
        &self,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
    ) -> Option<(SignalInfo, SignalOSAction)> {
        let blocked = self.blocked();
        let mask = !blocked;
        let restore_blocked = restore_blocked.unwrap_or(blocked);

        loop {
            let sig = if self.has_pending_local.load(Ordering::Acquire) {
                let mut guard = self.pending.lock();
                match guard.dequeue_signal(&mask) {
                    Some(sig) => {
                        if guard.set.is_empty() {
                            self.has_pending_local.store(false, Ordering::Release);
                            self.possibly_has_signal.store(false, Ordering::Release);
                        }
                        Some(sig)
                    }
                    None => {
                        if guard.set.is_empty() {
                            self.has_pending_local.store(false, Ordering::Release);
                        }
                        self.possibly_has_signal.store(false, Ordering::Release);
                        drop(guard);
                        self.proc.dequeue_signal(&mask)
                    }
                }
            } else {
                self.proc.dequeue_signal(&mask)
            }?;
            let action = self.proc.actions.lock()[sig.signo()].clone();

            if let Some(os_action) = self.handle_signal(uctx, restore_blocked, &sig, &action) {
                break Some((sig, os_action));
            }
        }
    }

    /// Checks pending signals and handle them.
    ///
    /// Returns the signal number and the action the OS should take, if any.
    pub fn check_signals(
        &self,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
    ) -> Option<(SignalInfo, SignalOSAction)> {
        // Fast path
        if !self.possibly_has_signal.load(Ordering::Acquire)
            && !self.proc.possibly_has_signal.load(Ordering::Acquire)
        {
            return None;
        }
        self.check_signals_slow(uctx, restore_blocked)
    }

    /// Restores the signal frame. Called by `sigreturn`.
    pub fn restore(&self, uctx: &mut UserContext) {
        let frame_ptr = uctx.sp() as *const SignalFrame;
        // FIXME: remove this `unsafe`
        let frame = unsafe { &*frame_ptr };

        *uctx = frame.uctx;
        frame.ucontext.mcontext.restore(uctx);

        let old = self
            .blocked
            .swap(frame.ucontext.sigmask.as_u64(), Ordering::AcqRel);
        if (old & !frame.ucontext.sigmask.as_u64()) != 0
            && self.has_pending_local.load(Ordering::Acquire)
        {
            self.possibly_has_signal.store(true, Ordering::Release);
        }
    }

    /// Sends a signal to the thread.
    ///
    /// Returns `true` if the task was woken up by the signal (i.e. the signal
    /// was not blocked and not ignored).
    ///
    /// See [`ProcessSignalManager::send_signal`] for the process-level version.
    #[must_use]
    pub fn send_signal(&self, sig: SignalInfo) -> bool {
        let signo = sig.signo();
        if self.proc.signal_ignored(signo) {
            return false;
        }

        if self.pending.lock().put_signal(sig) {
            self.has_pending_local.store(true, Ordering::Release);
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        !self.signal_blocked(signo)
    }

    /// Queue a standard kill from this process, waking a peer if needed.
    pub fn send_user_to_own_process(&self, signo: Signo, pid: u32) -> Option<u32> {
        if self.signal_blocked(signo) {
            return self.proc.send_user(signo, pid);
        }
        self.proc.enqueue_user(signo, pid);
        None
    }

    /// Send a process-directed signal from a thread returning to user mode.
    /// The signal stays on the shared queue. If this thread can take it,
    /// it checks that queue on syscall return without a separate wakeup.
    pub fn send_to_own_process(&self, sig: SignalInfo) -> Option<u32> {
        if self.signal_blocked(sig.signo()) {
            self.proc.send_signal(sig)
        } else {
            self.proc.enqueue_signal(sig);
            None
        }
    }

    /// Gets the blocked signals.
    #[inline]
    pub fn blocked(&self) -> SignalSet {
        SignalSet::from_u64(self.blocked.load(Ordering::Acquire))
    }

    /// Sets the blocked signals. Return the old value.
    #[inline]
    pub fn set_blocked(&self, mut set: SignalSet) -> SignalSet {
        set.remove(Signo::SIGKILL);
        set.remove(Signo::SIGSTOP);
        let old = SignalSet::from_u64(self.blocked.swap(set.as_u64(), Ordering::AcqRel));
        if (old.as_u64() & !set.as_u64()) != 0
            && self.has_pending_local.load(Ordering::Acquire)
        {
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        old
    }

    /// Checks if a signal is blocked.
    #[inline]
    pub fn signal_blocked(&self, signo: Signo) -> bool {
        self.blocked().has(signo)
    }

    /// Gets the signal stack.
    pub fn stack(&self) -> SignalStack {
        self.stack.lock().clone()
    }

    /// Sets the signal stack.
    pub fn set_stack(&self, stack: SignalStack) {
        *self.stack.lock() = stack;
    }

    /// Gets current pending signals.
    pub fn pending(&self) -> SignalSet {
        self.pending.lock().set | self.proc.pending()
    }
}
