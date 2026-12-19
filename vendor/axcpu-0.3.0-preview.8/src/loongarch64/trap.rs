use loongArch64::register::{
    badv,
    estat::{self, Exception, Trap},
    ticlr,
};

use super::context::TrapFrame;
use crate::trap::PageFaultFlags;

core::arch::global_asm!(
    include_asm_macros!(),
    include_str!("trap.S"),
    walk_cache = const cfg!(feature = "la-walk-cache") as usize,
    profile_refill = const cfg!(feature = "profile") as usize,
    lazy_fp = const cfg!(feature = "fp-simd") as usize,
    trapframe_size = const (core::mem::size_of::<TrapFrame>()),
);

fn handle_breakpoint(era: &mut usize) {
    debug!("Exception(Breakpoint) @ {era:#x} ");
    *era += 4;
}

fn handle_page_fault(
    tf: &mut TrapFrame,
    access_flags: PageFaultFlags,
    may_have_invalid_tlb: bool,
) {
    let vaddr = va!(badv::read().vaddr());
    if may_have_invalid_tlb {
        let asid = loongArch64::register::asid::read().asid();
        page_table_multiarch::loongarch64::LA64MetaData::flush_invalid_user_page(asid, vaddr);
    }
    // A user-copy vector load/store may have borrowed user registers.
    // Its exception-table fixup restores EUEN and the saved registers,
    // then replays the remaining bytes through the faultable scalar loop.
    #[cfg(feature = "uspace")]
    {
        unsafe extern "C" {
            static __user_vec_begin: u8;
            static __user_vec_end: u8;
        }
        if (core::ptr::addr_of!(__user_vec_begin).addr()..core::ptr::addr_of!(__user_vec_end).addr())
            .contains(&tf.era) && tf.fixup_exception()
        {
            return;
        }
    }
    if handle_trap!(PAGE_FAULT, vaddr, access_flags) {
        return;
    }
    #[cfg(feature = "uspace")]
    if tf.fixup_exception() {
        return;
    }
    panic!(
        "Unhandled PLV0 Page Fault @ {:#x}, fault_vaddr={:#x} ({:?}):\n{:#x?}\n{}",
        tf.era,
        vaddr,
        access_flags,
        tf,
        tf.backtrace()
    );
}

/// Bit of the timer interrupt line in `ESTAT.IS` (`IS.TI`, LoongArch Vol.1).
pub(crate) const TIMER_IS_BIT: usize = 11;

/// Dispatches **every** interrupt line pending in `ESTAT.IS`.
///
/// `ESTAT.IS` reports all pending lines at once, and the timer line is
/// level-triggered: it stays pending until `TICLR` is written. Dispatching
/// only `estat.is().trailing_zeros()` therefore handles the lowest pending
/// line; when a timer interrupt arrives together with any external interrupt
/// (HWI occupies the lower bits) the timer line never reaches the timer
/// handler, is never acknowledged, and the CPU re-enters this trap forever.
/// No task runs again, which reads as a silently hung machine rather than as a
/// failing syscall. So the timer line is dispatched and acknowledged first, and
/// the remaining lines are drained afterwards.
pub(crate) fn dispatch_pending_irqs() {
    let pending = estat::read().is();

    if pending & (1 << TIMER_IS_BIT) != 0 {
        if !handle_trap!(IRQ, TIMER_IS_BIT) {
            // No handler installed (or it reported failure): acknowledge the
            // line here so the level-triggered interrupt cannot storm.
            ticlr::clear_timer_interrupt();
        }
    }

    let mut rest = pending & !(1 << TIMER_IS_BIT);
    while rest != 0 {
        let irq = rest.trailing_zeros() as usize;
        rest &= rest - 1;
        handle_trap!(IRQ, irq);
    }
}

#[unsafe(no_mangle)]
fn loongarch64_trap_handler(tf: &mut TrapFrame) {
    let estat = estat::read();

    match estat.cause() {
        Trap::Exception(Exception::LoadPageFault) => {
            handle_page_fault(tf, PageFaultFlags::READ, true)
        }
        Trap::Exception(Exception::PageNonReadableFault) => {
            handle_page_fault(tf, PageFaultFlags::READ, false)
        }
        Trap::Exception(Exception::StorePageFault) => {
            handle_page_fault(tf, PageFaultFlags::WRITE, true)
        }
        Trap::Exception(Exception::PageModifyFault) => {
            handle_page_fault(tf, PageFaultFlags::WRITE, false)
        }
        Trap::Exception(Exception::FetchPageFault) => {
            handle_page_fault(tf, PageFaultFlags::EXECUTE, true)
        }
        Trap::Exception(Exception::PageNonExecutableFault) => {
            handle_page_fault(tf, PageFaultFlags::EXECUTE, false)
        }
        Trap::Exception(Exception::Breakpoint) => handle_breakpoint(&mut tf.era),
        Trap::Exception(Exception::AddressNotAligned) => unsafe {
            tf.emulate_unaligned().unwrap();
        },
        Trap::Interrupt(_) => {
            unsafe extern "C" {
                static loongarch_idle_pc: u32;
            }
            // An IRQ between setting IE and IDLE has already satisfied
            // the wait. Never sleep again without checking for work.
            if tf.era == (&raw const loongarch_idle_pc).addr() {
                tf.era += 4;
            }
            dispatch_pending_irqs();
        }
        trap => {
            panic!(
                "Unhandled trap {:?} @ {:#x}:\n{:#x?}\n{}",
                trap,
                tf.era,
                tf,
                tf.backtrace()
            );
        }
    }
}
