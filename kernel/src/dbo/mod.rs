//! Bounded dynamic loop substitution at a user interrupt. The instruction
//! stream is the sole dispatch key. No binary patches or persistent translations.
//! See docs/dbo.md for the safety envelope and experimental status.
use axhal::{mem::phys_to_virt, paging::MappingFlags as Perm, uspace::UserContext};
use kernel_guard::NoPreemptIrqSave;
use memory_addr::VirtAddr;

use crate::{
    mm::{AddrSpace, Backend},
    task::Thread,
};

#[cfg(target_arch = "loongarch64")]
mod la;
#[cfg(target_arch = "loongarch64")]
mod la_fill;
#[cfg(target_arch = "loongarch64")]
mod la_scan;
#[cfg(target_arch = "loongarch64")]
mod la_sum;
#[cfg(target_arch = "riscv64")]
mod rv_fill;
#[cfg(target_arch = "riscv64")]
mod rv_scan;
mod scan;
pub(crate) use scan::Proof;

const PAGE: usize = 4096;
const LIMIT: usize = 128 * 1024;
const SCAN_LIMIT: usize = 4 * LIMIT;
const MAX_FRAMES: usize = LIMIT / PAGE + 1;
struct Memory<'a> {
    space: &'a mut AddrSpace,
    exclusive: bool,
    scanned: bool,
    code_frame: usize,
    #[cfg(target_arch = "loongarch64")]
    vector: bool,
}

// Direct-map only. A user VA is never used as a privileged pointer. Check
// the VMA AND the live PTE (including post-fork write protection). Only
// private writable anonymous memory can be a destination. Exclude MMIO.
impl Memory<'_> {
    fn region(&self, addr: usize, need: Perm) -> Option<usize> {
        let va = VirtAddr::from(addr);
        if va < self.space.base() || va >= self.space.end() {
            return None;
        }
        let a = self.space.find_area(va)?;
        let flags = a.flags();
        if !flags.contains(Perm::USER | need) {
            return None;
        }
        if need.contains(Perm::EXECUTE) {
            if flags.contains(Perm::WRITE) || !matches!(a.backend(), Backend::Cow(_)) {
                return None;
            }
        } else {
            if flags.contains(Perm::EXECUTE) {
                return None;
            }
            match a.backend() {
                Backend::Cow(c) if !need.contains(Perm::WRITE) || c.is_anonymous() => (),
                Backend::File(_) if need == Perm::READ && !flags.contains(Perm::WRITE) => (),
                _ => return None,
            }
        }
        Some(a.end().as_usize() - addr)
    }

    #[inline]
    fn page(&self, addr: usize, need: Perm) -> Option<usize> {
        let (pa, flags, _) = self.space.page_table().query(VirtAddr::from(addr)).ok()?;
        if !flags.contains(Perm::USER | need)
            || flags.intersects(Perm::DEVICE | Perm::UNCACHED)
            || (need.contains(Perm::EXECUTE) && flags.contains(Perm::WRITE))
            || (need.contains(Perm::WRITE) && flags.contains(Perm::EXECUTE))
        {
            return None;
        }
        Some(phys_to_virt(pa).as_usize())
    }

    // Pin the translations for one visit to a VMA. Never retain them
    // across a return to the guest. Bound both memory and IRQ exclusion.
    fn frames(&self, addr: usize, len: usize, need: Perm, out: &mut [usize; MAX_FRAMES]) -> usize {
        if addr & 7 != 0 {
            return 0;
        }
        let n = len.min(LIMIT).min(self.region(addr, need).unwrap_or(0)) & !7;
        if n == 0 {
            return 0;
        }
        let offset = addr & (PAGE - 1);
        let count = (n + offset).div_ceil(PAGE);
        let pages = self.space.page_table().user_data_frames(
            VirtAddr::from(addr - offset),
            need,
            &mut out[..count],
        );
        for (i, frame) in out[..pages].iter_mut().enumerate() {
            *frame = phys_to_virt((*frame).into()).as_usize();
            if need == Perm::WRITE && *frame == self.code_frame {
                return 0;
            }
            if i == 0 {
                *frame += offset;
            }
        }
        n.min((pages * PAGE).saturating_sub(offset))
    }

    // Collect the permitted prefix before committing any stores. Even a
    // non-page-dividing stride must finish on an exact instruction boundary.
    fn fill(&mut self, addr: usize, len: usize, b: u8, step: usize) -> usize {
        if step == 0 || step & 7 != 0 {
            return 0;
        }
        let mut frames = [0usize; MAX_FRAMES];
        let bytes = self.frames(addr, len, Perm::WRITE, &mut frames);
        let done = bytes / step * step;
        let mut left = done;
        for &pa in &frames {
            if left == 0 {
                break;
            }
            let amount = left.min(PAGE - (pa & (PAGE - 1)));
            // SAFETY: private writable ordinary memory under the address
            // space lock on UP. Only resident, whole 8-byte stores.
            unsafe {
                #[cfg(target_arch = "loongarch64")]
                la::fill(pa, amount, b, self.vector);
                #[cfg(target_arch = "riscv64")]
                rv_store(pa, amount, b);
            }
            left -= amount;
        }
        done
    }

    fn read_word(&self, addr: usize) -> Option<usize> {
        if addr & 7 != 0 || self.region(addr, Perm::READ)? < 8 {
            return None;
        }
        let pa = self.page(addr, Perm::READ)?;
        // SAFETY: one aligned word in a checked resident, readable frame.
        Some(unsafe { (pa as *const usize).read() })
    }

    fn walk(&self, addr: usize, len: usize, mut visit: impl FnMut(&[usize]) -> usize) -> usize {
        let mut frames = [0usize; MAX_FRAMES];
        let n = self.frames(addr, len, Perm::READ, &mut frames);
        let mut done = 0;
        for &pa in &frames {
            if done == n {
                break;
            }
            let amount = (n - done).min(PAGE - (pa & (PAGE - 1)));
            // SAFETY: the checked ordinary mapping stays resident under the
            // address space lock with IRQs off. No guest runs in parallel.
            let words = unsafe { core::slice::from_raw_parts(pa as *const usize, amount / 8) };
            let used = visit(words);
            done += used;
            if used != amount {
                break;
            }
        }
        done
    }

    #[cfg(target_arch = "loongarch64")]
    fn sum64(&self, addr: usize, len: usize) -> (usize, usize) {
        if !self.vector {
            return (0, 0);
        }
        let mut sum = 0usize;
        let n = self.walk(addr, len, |words| {
            sum = sum.wrapping_add(la::sum(words));
            words.len() * 8
        });
        (n, sum)
    }
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_store(mut dst: usize, len: usize, b: u8) {
    let value = usize::from_ne_bytes([b; 8]);
    let end = dst + len;
    let stop = dst + (len & !255);
    if dst != stop {
        unsafe {
            core::arch::asm!(
                "2:", ".irp off,0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120,128,136,144,152,160,168,176,184,192,200,208,216,224,232,240,248",
                "sd {word}, \\off({ptr})", ".endr", "addi {ptr}, {ptr}, 256", "bne {ptr}, {stop}, 2b",
                ptr=inout(reg) dst, stop=in(reg) stop, word=in(reg) value, options(nostack)
            )
        };
    }
    while dst < end {
        unsafe { (dst as *mut usize).write(value) };
        dst += 8;
    }
}

#[inline(never)]
pub(crate) fn on_interrupt(thr: &Thread, ctx: &mut UserContext, _irq: &NoPreemptIrqSave) {
    if !axtask::SINGLE_CPU
        || axtask::future::has_realtime_timer()
        || axtask::current().is_realtime()
    {
        return;
    }
    let memory = thr.proc_data.memory.read();
    let Some(mut space) = memory.aspace.try_lock() else {
        return;
    };
    let mut mem = Memory {
        space: &mut space,
        scanned: false,
        // CLONE_THREAD shares ProcessData, CLONE_VM shares ProcessMemory.
        exclusive: alloc::sync::Arc::strong_count(&thr.proc_data) == 1
            && alloc::sync::Arc::strong_count(&*memory) == 1,
        code_frame: 0,
        #[cfg(target_arch = "loongarch64")]
        vector: la::available(),
    };
    let pc = ctx.ip();
    let start = pc & !(PAGE - 1);
    let access = Perm::READ | Perm::EXECUTE;
    if mem.region(start, access).unwrap_or(0) < PAGE {
        return;
    }
    let Some(pa) = mem.page(start, access) else {
        return;
    };
    // SAFETY: a single immutably mapped RX code page with a pinned frame.
    // Register files on both supported targets are repr(C), 32 usize in
    // architectural order. Preserve the trap frame's slot for r0 verbatim.
    mem.code_frame = pa;
    let code = unsafe { &*(pa as *const [u8; PAGE]) };
    let mut r: [usize; 32] = unsafe { core::mem::transmute(ctx.regs) };
    let zero = core::mem::replace(&mut r[0], 0);
    #[cfg(target_arch = "riscv64")]
    let next = rv_fill::run(code, pc, &mut r, &mut mem)
        .or_else(|| rv_scan::run(code, pc, &mut r, &mut mem));
    #[cfg(target_arch = "loongarch64")]
    let next = la_fill::run(code, pc, &mut r, &mut mem)
        .or_else(|| la_scan::run(code, pc, &mut r, &mut mem))
        .or_else(|| la_sum::run(code, pc, &mut r, &mut mem));
    let Some(next) = next else {
        // Idle UP can defer the next periodic tick by 50 ms. While still
        // computing in userspace take a sparse sample after a miss.
        // A boundary can put the next sample just past the loop.
        // Allow a bounded retry, then back off even if a proof remains.
        let delay = if let Some(proof) = mem.space.scan_proof.as_mut()
            && proof.retries > 0
        {
            proof.retries -= 1;
            6_000
        } else {
            1_000_000
        };
        axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + delay);
        return;
    };
    if mem.scanned
        && let Some(proof) = mem.space.scan_proof.as_mut()
    {
        proof.retries = 2;
    }
    r[0] = zero;
    ctx.regs = unsafe { core::mem::transmute(r) };
    ctx.set_ip(next);
    // A matching loop often spans several batches. Re-sample only after a
    // hit, respecting any earlier tick, sleep deadline or preemption.
    axtask::future::request_early_interrupt(
        axhal::time::monotonic_time_nanos() + if mem.scanned { 2400 } else { 1200 },
    );
}
