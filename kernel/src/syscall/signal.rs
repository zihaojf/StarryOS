use core::{future::poll_fn, task::Poll};

use axerrno::{AxError, AxResult, LinuxError};
use axhal::uspace::UserContext;
use axtask::{
    current,
    future::{self, block_on},
};
use linux_raw_sys::general::{
    MINSIGSTKSZ, SI_TKILL, SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK, kernel_sigaction, siginfo,
    timespec,
};
use starry_process::Pid;
use starry_signal::{SignalInfo, SignalSet, SignalStack, Signo};
use starry_vm::{VmMutPtr, VmPtr};

use crate::{
    task::{
        AsThread, check_signals, get_task, processes, send_signal_to_process,
        get_process_data, get_process_group, send_signal_to_thread,
    },
    time::TimeValueLike,
};

pub(crate) fn check_sigset_size(size: usize) -> AxResult<()> {
    if size != size_of::<SignalSet>() && size != 0 {
        return Err(AxError::InvalidInput);
    }
    Ok(())
}

fn parse_signo(signo: u32) -> AxResult<Signo> {
    Signo::from_repr(signo as u8).ok_or(AxError::InvalidInput)
}

pub fn sys_rt_sigprocmask(
    how: i32,
    set: *const SignalSet,
    oldset: *mut SignalSet,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let curr = current();
    let sig = &curr.as_thread().signal;
    let old = sig.blocked();

    // Input and output may overlap. Snapshot the input before copying
    // out, including when an unaligned word took the fault-capable path.
    let next = if let Some(set) = set.nullable() {
        let bytes = set.cast::<[u8; 8]>().vm_read()?;
        let set = SignalSet::from_u64(u64::from_ne_bytes(bytes));
        Some(match how as u32 {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(AxError::InvalidInput),
        })
    } else {
        None
    };
    if let Some(oldset) = oldset.nullable() {
        oldset.cast::<[u8; 8]>().vm_write(old.as_u64().to_ne_bytes())?;
    }
    if let Some(set) = next && set != old {
        debug!("sys_rt_sigprocmask <= {set:?}");
        sig.set_blocked(set);
    }

    Ok(0)
}

pub fn sys_rt_sigaction(
    signo: u32,
    act: *const kernel_sigaction,
    oldact: *mut kernel_sigaction,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let signo = parse_signo(signo)?;
    if matches!(signo, Signo::SIGKILL | Signo::SIGSTOP) {
        return Err(AxError::InvalidInput);
    }

    let curr = current();
    let table = curr.as_thread().proc_data.signal.actions();
    let mut actions = table.lock();
    if let Some(oldact) = oldact.nullable() {
        oldact.vm_write(actions[signo].clone().into())?;
    }
    if let Some(act) = act.nullable() {
        let act = unsafe { act.vm_read_uninit()?.assume_init() }.into();
        debug!("sys_rt_sigaction <= signo: {signo:?}, act: {act:?}");
        actions[signo] = act;
    }
    Ok(0)
}

pub(crate) fn try_rt_sigprocmask_irq_off(
    uctx: &axhal::uspace::UserContext,
    thr: &crate::task::Thread,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    if check_sigset_size(uctx.arg3()).is_err() {
        return Some(Err(AxError::InvalidInput));
    }
    let sig = &thr.signal;
    let old = sig.blocked();
    let set_ptr = uctx.arg1() as *const SignalSet;
    let new_set = if let Some(set_ptr) = set_ptr.nullable() {
        let mut bytes = [0u8; core::mem::size_of::<SignalSet>()];
        if !crate::mm::read_resident_words(set_ptr.cast(), &mut bytes, guard) {
            return None;
        }
        let set: SignalSet = unsafe { core::mem::transmute(bytes) };
        match uctx.arg0() as u32 {
            SIG_BLOCK => Some(old | set),
            SIG_UNBLOCK => Some(old & !set),
            SIG_SETMASK => Some(set),
            _ => return Some(Err(AxError::InvalidInput)),
        }
    } else {
        None
    };
    let oldset_ptr = uctx.arg2() as *mut SignalSet;
    if let Some(oldset_ptr) = oldset_ptr.nullable() {
        let bytes: [u8; core::mem::size_of::<SignalSet>()] = unsafe { core::mem::transmute(old) };
        if !crate::mm::write_resident_words(oldset_ptr.cast(), &bytes, guard) {
            return None;
        }
    }
    if let Some(set) = new_set
        && set != old
    {
        sig.set_blocked(set);
    }
    Some(Ok(0))
}

// Compare native words in the ABI image. The generic byte-slice comparison
// can generate an out-of-line memcmp even for a single signal action.
#[inline(always)]
fn action_changed(
    a: &[u8; size_of::<kernel_sigaction>()],
    b: &[u8; size_of::<kernel_sigaction>()],
) -> bool {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    {
        let word = |bytes: &[u8]| u64::from_ne_bytes(bytes.try_into().unwrap());
        word(&a[..8]) != word(&b[..8]) || word(&a[8..16]) != word(&b[8..16])
            || word(&a[16..]) != word(&b[16..])
    }
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
    { a != b }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline]
pub(crate) unsafe fn snapshot_sigaction_irq_off(
    thr: &crate::task::Thread,
    sig: u32,
    act_ptr: usize,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<([u8; size_of::<kernel_sigaction>()], [u8; size_of::<kernel_sigaction>()])> {
    let signo = parse_signo(sig).ok()?;
    if matches!(signo, Signo::SIGKILL | Signo::SIGSTOP) {
        return None;
    }
    let out_bytes: [u8; size_of::<kernel_sigaction>()] = unsafe {
        thr.proc_data.signal.try_with_actions_mut_irq_off(|actions| {
            let old: kernel_sigaction = actions[signo].clone().into();
            unsafe { core::mem::transmute(old) }
        })
    }?;
    let in_bytes = if let Some(ptr) = (act_ptr as *const kernel_sigaction).nullable() {
        let mut bytes = [0u8; size_of::<kernel_sigaction>()];
        if crate::mm::read_resident_words(ptr.cast(), &mut bytes, guard) {
            bytes
        } else {
            out_bytes
        }
    } else {
        out_bytes
    };
    Some((in_bytes, out_bytes))
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(crate) fn try_cached_rt_sigaction_irq_off(
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    cached_sig: u32,
    cached_in: &[u8; size_of::<kernel_sigaction>()],
    cached_out: &[u8; size_of::<kernel_sigaction>()],
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    if a0 as u32 != cached_sig || check_sigset_size(a3).is_err() {
        return None;
    }
    let act_ptr = a1 as *const kernel_sigaction;
    if let Some(act_ptr) = act_ptr.nullable() {
        let mut bytes = [0u8; size_of::<kernel_sigaction>()];
        if !crate::mm::read_resident_words(act_ptr.cast(), &mut bytes, guard) {
            return None;
        }
        if action_changed(&bytes, cached_in) && action_changed(&bytes, cached_out) {
            return None;
        }
    }
    let oldact_ptr = a2 as *mut kernel_sigaction;
    if let Some(dst) = oldact_ptr.nullable()
        && !crate::mm::write_resident_words(dst.cast(), cached_out, guard)
    {
        return None;
    }
    Some(Ok(0))
}

pub(crate) fn try_rt_sigaction_irq_off(
    uctx: &axhal::uspace::UserContext,
    thr: &crate::task::Thread,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    if check_sigset_size(uctx.arg3()).is_err() {
        return Some(Err(AxError::InvalidInput));
    }
    let Ok(signo) = parse_signo(uctx.arg0() as u32) else {
        return Some(Err(AxError::InvalidInput));
    };
    if matches!(signo, Signo::SIGKILL | Signo::SIGSTOP) {
        return Some(Err(AxError::InvalidInput));
    }
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    const _: () = assert!(size_of::<kernel_sigaction>() == 3 * size_of::<usize>());
    let act_ptr = uctx.arg1() as *const kernel_sigaction;
    let new_act = if let Some(act_ptr) = act_ptr.nullable() {
        let mut bytes = [0u8; size_of::<kernel_sigaction>()];
        if !crate::mm::read_resident_words(act_ptr.cast(), &mut bytes, guard) {
            return None;
        }
        Some(bytes)
    } else {
        None
    };
    // SAFETY: caller holds UP `NoPreemptIrqSave` guard.
    unsafe { thr.proc_data.signal.try_with_actions_mut_irq_off(|actions| {
        // RV64 and LA64 expose three complete words without padding.
        // Compare the actual ABI image, never user pointers or a cached
        // address. A changed action still takes the usual COW path.
        let old: kernel_sigaction = actions[signo].clone().into();
        let previous: [u8; size_of::<kernel_sigaction>()] = unsafe { core::mem::transmute(old) };
        let oldact_ptr = uctx.arg2() as *mut kernel_sigaction;
        if let Some(dst) = oldact_ptr.nullable()
            && !crate::mm::write_resident_words(dst.cast(), &previous, guard)
        {
            return None;
        }
        if let Some(bytes) = new_act
            && action_changed(&bytes, &previous)
        {
            let act: kernel_sigaction = unsafe { core::mem::transmute(bytes) };
            actions[signo] = act.into();
        }
        Some(Ok(0))
    }) }?
}

pub fn sys_rt_sigpending(set: *mut SignalSet, sigsetsize: usize) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;
    set.vm_write(current().as_thread().signal.pending())?;
    Ok(0)
}

fn make_siginfo(signo: u32, code: i32) -> AxResult<Option<SignalInfo>> {
    if signo == 0 {
        return Ok(None);
    }
    let signo = parse_signo(signo)?;
    Ok(Some(SignalInfo::new_user(
        signo,
        code,
        current().as_thread().proc_data.proc.pid(),
    )))
}

pub fn sys_kill(pid: i32, signo: u32) -> AxResult<isize> {
    debug!("sys_kill: pid = {pid}, signo = {signo}");
    let sig = if signo == 0 { None } else { Some(parse_signo(signo)?) };
    let curr = current();
    let thr = curr.as_thread();
    let sender = thr.proc_data.proc.pid();
    let curr_tid = curr.id().as_u64() as u32;
    let interrupt = |tid: Option<u32>| {
        if let Some(tid) = tid && tid != curr_tid && let Ok(task) = get_task(tid) {
            task.interrupt();
        }
    };
    let deliver = |pid| -> AxResult<()> {
        let process = get_process_data(pid)?;
        if let Some(sig) = sig { interrupt(process.signal.send_user(sig, sender)); }
        Ok(())
    };
    match pid {
        1.. if pid as Pid == sender => {
            if let Some(sig) = sig { interrupt(thr.signal.send_user_to_own_process(sig, sender)); }
        }
        1.. => deliver(pid as Pid)?,
        -1 => {
            if let Some(sig) = sig {
                for process in processes() {
                    if !process.proc.is_init() && process.proc.pid() != sender {
                        interrupt(process.signal.send_user(sig, sender));
                    }
                }
            }
        }
        _ => {
            let pgid = if pid == 0 { thr.proc_data.proc.group().pgid() } else { pid.unsigned_abs() };
            let group = get_process_group(pgid)?;
            if sig.is_some() {
                for process in group.processes() { deliver(process.pid())?; }
            }
        }
    }
    Ok(0)
}

pub fn sys_tkill(tid: Pid, signo: u32) -> AxResult<isize> {
    if tid as i32 <= 0 {
        return Err(AxError::InvalidInput);
    }
    let sig = make_siginfo(signo, SI_TKILL)?;
    send_signal_to_thread(None, tid, sig)?;
    Ok(0)
}

pub fn sys_tgkill(tgid: Pid, tid: Pid, signo: u32) -> AxResult<isize> {
    if tgid as i32 <= 0 || tid as i32 <= 0 {
        return Err(AxError::InvalidInput);
    }
    let sig = make_siginfo(signo, SI_TKILL)?;
    send_signal_to_thread(Some(tgid), tid, sig)?;
    Ok(0)
}

pub(crate) fn make_queue_signal_info(
    tgid: Pid,
    signo: u32,
    sig: *const SignalInfo,
) -> AxResult<Option<SignalInfo>> {
    if signo == 0 {
        return Ok(None);
    }

    let signo = parse_signo(signo)?;
    let mut sig = unsafe { sig.vm_read_uninit()?.assume_init() };
    sig.set_signo(signo);
    if current().as_thread().proc_data.proc.pid() != tgid
        && (sig.code() >= 0 || sig.code() == SI_TKILL)
    {
        return Err(AxError::OperationNotPermitted);
    }
    Ok(Some(sig))
}

pub fn sys_rt_sigqueueinfo(
    tgid: Pid,
    signo: u32,
    sig: *const SignalInfo,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let sig = make_queue_signal_info(tgid, signo, sig)?;
    send_signal_to_process(tgid, sig)?;
    Ok(0)
}

pub fn sys_rt_tgsigqueueinfo(
    tgid: Pid,
    tid: Pid,
    signo: u32,
    sig: *const SignalInfo,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let sig = make_queue_signal_info(tgid, signo, sig)?;
    send_signal_to_thread(Some(tgid), tid, sig)?;
    Ok(0)
}

pub fn sys_rt_sigreturn(uctx: &mut UserContext) -> AxResult<isize> {
    let task = current();
    let thread = task.as_thread();
    if let Err(err) = thread.signal.restore(uctx) {
        crate::task::raise_signal_fatal(thread, SignalInfo::new_kernel(Signo::SIGSEGV));
        return Err(err.into());
    }
    Ok(uctx.retval() as isize)
}

pub fn sys_rt_sigtimedwait(
    uctx: &mut UserContext,
    set: *const SignalSet,
    info: *mut siginfo,
    timeout: *const timespec,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let set = unsafe { set.vm_read_uninit()?.assume_init() };

    let timeout = if let Some(ts) = timeout.nullable() {
        let ts = unsafe { ts.vm_read_uninit()?.assume_init() };
        Some(ts.try_into_time_value()?)
    } else {
        None
    };

    debug!("sys_rt_sigtimedwait => set = {set:?}, timeout = {timeout:?}");

    let curr = current();
    let thr = curr.as_thread();
    let signal = &thr.signal;

    let old_blocked = signal.blocked();
    signal.set_blocked(old_blocked & !set);

    uctx.set_retval(-LinuxError::EINTR.code() as usize);
    let fut = poll_fn(|cx| {
        if let Some(sig) = signal.dequeue_signal(&set) {
            signal.set_blocked(old_blocked);
            Poll::Ready(Some(sig))
        } else if check_signals(thr, uctx, Some(old_blocked)) {
            Poll::Ready(None)
        } else {
            let _ = curr.poll_interrupt(cx);
            Poll::Pending
        }
    });

    let Ok(sig) = block_on(future::timeout(timeout, fut)) else {
        // Timeout
        signal.set_blocked(old_blocked);
        return Err(AxError::WouldBlock);
    };
    let Some(sig) = sig else {
        // A handler is installed in the live context, with -EINTR saved.
        return Ok(uctx.retval() as isize);
    };

    if let Some(info) = info.nullable() {
        info.vm_write(sig.0)?;
    }

    Ok(sig.signo() as _)
}

pub fn sys_rt_sigsuspend(
    uctx: &mut UserContext,
    set: *const SignalSet,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;

    let curr = current();
    let thr = curr.as_thread();

    let set = unsafe { set.vm_read_uninit()?.assume_init() };
    let old_blocked = thr.signal.set_blocked(set);

    // sigsuspend always returns -EINTR when a signal is caught
    // We set this in uctx before check_signals so it's saved in SignalFrame
    uctx.set_retval(-LinuxError::EINTR.code() as usize);

    block_on(poll_fn(|cx| {
        if check_signals(thr, uctx, Some(old_blocked)) {
            return Poll::Ready(());
        }
        let _ = curr.poll_interrupt(cx);
        Poll::Pending
    }));

    // The saved caller context already contains -EINTR. The live register
    // now holds the handler's argument on RISC-V and LoongArch.
    Ok(uctx.retval() as isize)
}

pub fn sys_sigaltstack(ss: *const SignalStack, old_ss: *mut SignalStack) -> AxResult<isize> {
    let curr = current();
    let sig = &curr.as_thread().signal;

    if let Some(old_ss) = old_ss.nullable() {
        old_ss.vm_write(sig.stack())?;
    }

    if let Some(ss) = ss.nullable() {
        let ss = unsafe { ss.vm_read_uninit()?.assume_init() };
        if ss.size <= MINSIGSTKSZ as usize {
            return Err(AxError::NoMemory);
        }
        sig.set_stack(ss);
    }
    Ok(0)
}
