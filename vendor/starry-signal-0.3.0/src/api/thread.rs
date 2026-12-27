use alloc::sync::Arc;
use core::{
    alloc::Layout,
    mem::offset_of,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use axcpu::uspace::UserContext;
use kspin::SpinNoIrq;
use starry_vm::VmMutPtr;

use super::ProcessSignalManager;
use crate::{
    DefaultSignalAction, PendingSignals, SignalAction, SignalActionFlags, SignalDisposition,
    SignalInfo, SignalOSAction, SignalSet, SignalStack, Signo, arch::UContext,
};

// RV64 and LA64 carry the PC and GPRs in the handler-visible mcontext.
// Keep supervisor return state in the live kernel trap frame.
#[cfg_attr(any(target_arch = "riscv64", target_arch = "loongarch64"), repr(C))]
struct SignalFrame {
    siginfo: SignalInfo,
    ucontext: UContext,
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
    uctx: UserContext,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
// SAFETY: each successful read must initialize the whole output slice.
#[inline]
unsafe fn restore_frame_with(
    uctx: &mut UserContext,
    mut read: impl FnMut(*const u8, &mut [core::mem::MaybeUninit<u8>]) -> bool,
) -> Option<u64> {
    // Read the same three editable regions as write_compact_frame. Skip the
    // ABI reservation between uc_sigmask and mcontext, never any registers.
    const MASK: usize = offset_of!(UContext, sigmask);
    const PC: usize = offset_of!(UContext, mcontext) - MASK;
    const _: () = assert!(size_of::<SignalSet>() == size_of::<u64>());

    let sp = uctx.sp();
    if sp & (align_of::<SignalFrame>() - 1) != 0 {
        return None;
    }
    let addr = sp.checked_add(offset_of!(SignalFrame, ucontext) + MASK)?;
    let pc_addr = addr.checked_add(PC)?;
    let regs_addr = pc_addr.checked_add(size_of::<usize>())?;
    #[inline(always)]
    fn bytes<T>(value: &mut core::mem::MaybeUninit<T>) -> &mut [core::mem::MaybeUninit<u8>] {
        // SAFETY: byte-sized MaybeUninit elements can cover the entire object,
        // including any bytes not yet initialized, for this exclusive borrow.
        unsafe { core::slice::from_raw_parts_mut(value.as_mut_ptr().cast(), size_of::<T>()) }
    }
    let mut mask = core::mem::MaybeUninit::<u64>::uninit();
    let mut pc = core::mem::MaybeUninit::<usize>::uninit();
    let mut regs = core::mem::MaybeUninit::<axcpu::GeneralRegisters>::uninit();
    // SAFETY: the three reads fill disjoint scratch buffers of integer words.
    // Do not update the trap frame on a partial read or a userspace fault.
    unsafe {
        if !read(addr as *const u8, bytes(&mut mask))
            || !read(pc_addr as *const u8, bytes(&mut pc))
            || !read(regs_addr as *const u8, bytes(&mut regs))
        {
            return None;
        }
        let trap: &mut axcpu::TrapFrame = uctx;
        trap.set_ip(pc.assume_init());
        trap.regs = regs.assume_init();
        Some(mask.assume_init())
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline]
fn write_compact_frame(
    uctx: &UserContext,
    aligned_sp: usize,
    restore_blocked: SignalSet,
    mut write: impl FnMut(*mut u8, &[u8]) -> bool,
) -> bool {
    let mask_addr = aligned_sp + offset_of!(SignalFrame, ucontext) + offset_of!(UContext, sigmask);
    let mctx_addr = aligned_sp + offset_of!(SignalFrame, ucontext) + offset_of!(UContext, mcontext);
    // The two architecture modules assert PC and GPR offsets. Copy the
    // live integer registers directly, excluding supervisor return state.
    let mask = restore_blocked.as_u64().to_ne_bytes();
    let pc = uctx.ip().to_ne_bytes();
    const _: () = assert!(size_of::<axcpu::GeneralRegisters>() == 32 * size_of::<usize>());
    // SAFETY: both architectures use 32 contiguous integer registers.
    let regs = unsafe {
        core::slice::from_raw_parts(
            core::ptr::addr_of!(uctx.regs).cast::<u8>(),
            size_of::<axcpu::GeneralRegisters>(),
        )
    };
    write(mask_addr as *mut u8, &mask)
        && write(mctx_addr as *mut u8, &pc)
        && write((mctx_addr + size_of::<usize>()) as *mut u8, regs)
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn restore_frame(uctx: &mut UserContext) -> starry_vm::VmResult<u64> {
    use starry_vm::{VmError, vm_read_slice};

    let mut err = None;
    // SAFETY: vm_read_slice initializes all bytes on success.
    let mask = unsafe {
        restore_frame_with(uctx, |addr, dst| {
            if let Err(e) = vm_read_slice(addr, dst) {
                err = Some(e);
                false
            } else {
                true
            }
        })
    };
    match (mask, err) {
        (Some(m), _) => Ok(m),
        (None, Some(e)) => Err(e),
        (None, None) => Err(VmError::BadAddress),
    }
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
    // Only set_stack installs a non-default stack. A retired worker that
    // never called it has no stack state to inspect when being reused.
    stack_touched: AtomicBool,

    has_pending_local: AtomicBool,
    possibly_has_signal: AtomicBool,
    child_idx: AtomicUsize,
}

/// Exclusively owned, empty allocation. No signal masks, queued signals,
/// alternate stack, process reference or weak target survives retirement.
pub struct SignalSlot(Arc<core::mem::MaybeUninit<ThreadSignalManager>>);

impl ThreadSignalManager {
    pub fn new(tid: u32, proc: Arc<ProcessSignalManager>) -> Arc<Self> {
        Self::new_in(tid, proc, None)
    }

    /// Detach before checking uniqueness. A concurrent sender may still
    /// own the manager. In that case normal Arc destruction takes over.
    pub fn retire(mut this: Arc<Self>) -> Option<SignalSlot> {
        {
            let mut children = this.proc.children.lock();
            let idx = this.child_idx.load(Ordering::Relaxed);
            let pos = if idx < children.len() && children[idx].1.as_ptr() == Arc::as_ptr(&this) {
                Some(idx)
            } else {
                children.iter().rposition(|(_, w)| w.as_ptr() == Arc::as_ptr(&this))
            };
            if let Some(i) = pos {
                children.swap_remove(i);
                if let Some((_, moved)) = children.get(i)
                    && let Some(moved) = moved.upgrade()
                {
                    moved.child_idx.store(i, Ordering::Relaxed);
                }
            }
        }
        Arc::get_mut(&mut this)?;
        // SAFETY: no outstanding strong or weak references. MaybeUninit
        // has the same size and alignment, and ownership moves exactly once.
        let mut slot = unsafe {
            Arc::from_raw(Arc::into_raw(this).cast::<core::mem::MaybeUninit<Self>>())
        };
        // SAFETY: the allocation still contains its original manager.
        unsafe { Arc::get_mut(&mut slot).unwrap().assume_init_drop() };
        Some(SignalSlot(slot))
    }

    /// Initialize all state before making the new thread visible.
    pub fn new_in(tid: u32, proc: Arc<ProcessSignalManager>, slot: Option<SignalSlot>) -> Arc<Self> {
        let mut storage = slot.map_or_else(Arc::new_uninit, |slot| slot.0);
        Arc::get_mut(&mut storage).unwrap().write(Self {
            proc: proc.clone(),

            pending: SpinNoIrq::new(PendingSignals::default()),
            blocked: AtomicU64::new(0),
            stack: SpinNoIrq::new(SignalStack::default()),
            stack_touched: AtomicBool::new(false),

            has_pending_local: AtomicBool::new(false),
            possibly_has_signal: AtomicBool::new(false),
            child_idx: AtomicUsize::new(usize::MAX),
        });
        // SAFETY: all fields were written above, and no weak handle has
        // been handed out to the new incarnation yet.
        let this = unsafe { storage.assume_init() };
        let mut children = proc.children.lock();
        if children.len() >= 16 && children.len() == children.capacity() {
            let mut i = 0;
            while i < children.len() {
                if children[i].1.strong_count() == 0 {
                    children.swap_remove(i);
                } else {
                    if let Some(t) = children[i].1.upgrade() {
                        t.child_idx.store(i, Ordering::Relaxed);
                    }
                    i += 1;
                }
            }
        }
        let idx = children.len();
        this.child_idx.store(idx, Ordering::Relaxed);
        children.push((tid, Arc::downgrade(&this)));
        this
    }

    /// Reset a retired worker's signal state in place for a new TID in the same process.
    /// Caller must ensure the task was removed from the thread table before reuse.
    pub fn reset_for_reuse(&self, tid: u32) {
        if self.has_pending_local.load(Ordering::Relaxed) {
            let mut pending = self.pending.lock();
            *pending = PendingSignals::default();
            self.has_pending_local.store(false, Ordering::Relaxed);
        }
        self.blocked.store(0, Ordering::Relaxed);
        if self.stack_touched.load(Ordering::Acquire) {
            let mut stack = self.stack.lock();
            if !stack.disabled() {
                *stack = SignalStack::default();
            }
            self.stack_touched.store(false, Ordering::Release);
        }
        self.possibly_has_signal.store(false, Ordering::Relaxed);
        let idx = self.child_idx.load(Ordering::Relaxed);
        if idx != usize::MAX {
            let mut children = self.proc.children.lock();
            if let Some(entry) = children.get_mut(idx) {
                entry.0 = tid;
            }
        }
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
                    if stack.disabled() || uctx.sp().wrapping_sub(stack.sp) < stack.size {
                        // Nested delivery must not overwrite an outer handler's frame.
                        uctx.sp()
                    } else if let Some(top) = stack.sp.checked_add(stack.size) {
                        top
                    } else {
                        return Some(SignalOSAction::CoreDump);
                    }
                };

                let Some(base) = sp.checked_sub(layout.size()) else {
                    return Some(SignalOSAction::CoreDump);
                };
                let aligned_sp = base & !(layout.align() - 1);

                let frame_ptr = aligned_sp as *mut SignalFrame;
                #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
                let write_res = if !action.flags.contains(SignalActionFlags::SIGINFO) {
                    // When SA_SIGINFO is unset, handlers only receive `signo` in a0
                    // and `sigreturn` only reads `[uc_sigmask .. mcontext.{pc, regs}]`.
                    let mut err = None;
                    let ok = write_compact_frame(uctx, aligned_sp, restore_blocked, |dst, src| {
                        match starry_vm::vm_write_slice(dst, src) {
                            Ok(()) => true,
                            Err(e) => {
                                err = Some(e);
                                false
                            }
                        }
                    });
                    if ok { Ok(()) } else { Err(err.unwrap()) }
                } else {
                    frame_ptr.vm_write(SignalFrame {
                        ucontext: UContext::new(uctx, restore_blocked),
                        siginfo: sig.clone(),
                    })
                };
                #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
                let write_res = frame_ptr.vm_write(SignalFrame {
                    ucontext: UContext::new(uctx, restore_blocked),
                    siginfo: sig.clone(),
                    uctx: *uctx,
                });
                if write_res.is_err() {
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
                    self.proc.with_actions_mut(|actions| actions[signo] = SignalAction::default());
                }
                self.blocked.fetch_or(add_blocked.as_u64(), Ordering::AcqRel);
                Some(SignalOSAction::Handler)
            }
        }
    }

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
            let action = self.proc.with_actions(|actions| actions[sig.signo()].clone());

            if let Some(os_action) = self.handle_signal(uctx, restore_blocked, &sig, &action) {
                break Some((sig, os_action));
            }
        }
    }

    /// A conservative hint. The dequeue path takes the signal lock.
    #[inline]
    pub fn has_signal_work(&self) -> bool {
        self.possibly_has_signal.load(Ordering::Relaxed)
            || self.proc.possibly_has_signal.load(Ordering::Relaxed)
    }

    /// Checks pending signals and handle them.
    ///
    /// Returns the signal number and the action the OS should take, if any.
    pub fn check_signals(
        &self,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
    ) -> Option<(SignalInfo, SignalOSAction)> {
        if !self.has_signal_work() {
            return None;
        }
        self.check_signals_slow(uctx, restore_blocked)
    }

    /// Restores the signal frame. Called by `sigreturn`.
    pub fn restore(&self, uctx: &mut UserContext) -> starry_vm::VmResult {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        let mask = restore_frame(uctx)?;
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        let mask = {
            let frame_ptr = uctx.sp() as *const SignalFrame;
            let frame = unsafe { &*frame_ptr };
            *uctx = frame.uctx;
            frame.ucontext.mcontext.restore(uctx);
            frame.ucontext.sigmask.as_u64()
        };

        let old = self.blocked.swap(mask, Ordering::AcqRel);
        if (old & !mask) != 0 && self.has_pending_local.load(Ordering::Acquire) {
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Nonblocking `sigreturn` fast path for resident frames with no newly
    /// unblocked pending signals.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    ///
    /// # Safety
    /// A successful read must have initialized every byte of its output.
    pub unsafe fn restore_irq_off(
        &self,
        uctx: &mut UserContext,
        read: impl FnMut(*const u8, &mut [core::mem::MaybeUninit<u8>]) -> bool,
    ) -> Option<()> {
        if self.has_pending_local.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: forwarded from the caller.
        let mask = unsafe { restore_frame_with(uctx, read) }?;
        self.blocked.store(mask, Ordering::Release);
        Some(())
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    /// Deliver a signal directly from a nonblocking single-CPU syscall.
    ///
    /// # Safety
    /// IRQs and preemption must stay disabled on a uniprocessor. The copy
    /// callback must not sleep, re-enter signal handling or change the mask.
    #[inline]
    pub unsafe fn try_deliver_user_irq_off(
        &self,
        uctx: &mut UserContext,
        signo: Signo,
        write: impl FnMut(*mut u8, &[u8]) -> bool,
    ) -> Option<()> {
        let restore_blocked = self.blocked();
        if self.possibly_has_signal.load(Ordering::Acquire)
            || self.proc.possibly_has_signal.load(Ordering::Acquire)
            || restore_blocked.has(signo)
        {
            return None;
        }
        // SAFETY: caller excludes concurrent access. The helper also rejects
        // either lock already held. Only copy out the action, before user I/O.
        let action = unsafe {
            self.proc.try_with_actions_mut_irq_off(|actions| actions[signo].clone())
        }?;
        let SignalDisposition::Handler(handler) = action.disposition else {
            return None;
        };
        if action.flags.intersects(
            SignalActionFlags::SIGINFO | SignalActionFlags::ONSTACK | SignalActionFlags::RESETHAND,
        ) {
            return None;
        }
        let layout = Layout::new::<SignalFrame>();
        let base = uctx.sp().checked_sub(layout.size())?;
        let aligned_sp = base & !(layout.align() - 1);

        // The saved result is zero. On a miss restore the only modified
        // register before the caller retries via normal signal delivery.
        let original = uctx.retval();
        uctx.set_retval(0);
        if !write_compact_frame(uctx, aligned_sp, restore_blocked, write) {
            uctx.set_retval(original);
            return None;
        }

        uctx.set_ip(handler as usize);
        uctx.set_sp(aligned_sp);
        uctx.set_arg0(signo as _);
        uctx.set_arg1(aligned_sp + offset_of!(SignalFrame, siginfo));
        uctx.set_arg2(aligned_sp + offset_of!(SignalFrame, ucontext));
        let restorer = action
            .restorer
            .map_or(self.proc.default_restorer, |f| f as _);
        uctx.set_ra(restorer);

        let mut add_blocked = action.mask;
        if !action.flags.contains(SignalActionFlags::NODEFER) {
            add_blocked.add(signo);
        }
        // The interrupted task still owns the mask throughout this operation.
        self.blocked.store((restore_blocked | add_blocked).as_u64(), Ordering::Release);
        Some(())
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

    /// Raw pointers for the single-CPU in-assembly `rt_sigprocmask` fast path.
    /// The running thread owns this manager, which pins the process manager
    /// via Arc. All three pointers stay valid until switch-out or disarm.
    #[inline(always)]
    pub fn blocked_and_pending_ptrs(&self) -> (*mut u64, *const bool, *const bool) {
        (
            self.blocked.as_ptr(),
            self.has_pending_local.as_ptr() as *const bool,
            self.proc.possibly_has_signal.as_ptr() as *const bool,
        )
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
        let mut current = self.stack.lock();
        *current = stack;
        self.stack_touched.store(true, Ordering::Release);
    }

    /// Gets current pending signals.
    pub fn pending(&self) -> SignalSet {
        self.pending.lock().set | self.proc.pending()
    }
}
