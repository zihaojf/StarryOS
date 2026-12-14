use core::arch::asm;

// CSRXCHG forbids r0/r1 as its mask register. Under register pressure
// LLVM can select ra (r1) for a generic input. Use t0 for both operations.
const IE_MASK: usize = 1 << 2;

#[inline]
pub fn local_irq_save_and_disable() -> usize {
    let mut flags: usize = 0;
    // clear the `IE` bit, and return the old CSR
    unsafe { asm!("csrxchg {}, $r12, 0x0", inout(reg) flags, in("$r12") IE_MASK) };
    flags & IE_MASK
}

#[inline]
pub fn local_irq_restore(flags: usize) {
    // restore the `IE` bit
    unsafe { asm!("csrxchg {}, $r12, 0x0", inout(reg) flags => _, in("$r12") IE_MASK) };
}
