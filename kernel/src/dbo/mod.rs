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
#[cfg(target_arch = "riscv64")]
mod rv_sum;
mod trace;
mod ir;
pub(crate) use ir::Plans;
#[cfg(target_arch = "loongarch64")]
mod ir_la;
#[cfg(target_arch = "riscv64")]
mod ir_rv;

// SAFETY: on UP, IRQs disabled and the address space locked, validate
// all current code and data mappings afresh before replaying a trace.
unsafe impl ir::Pages for Memory<'_> {
    fn text(&self, base: usize) -> Option<&[u8; PAGE]> {
        self.rx_page(base)
    }
    fn data(&self, base: usize, write: bool) -> Option<usize> {
        if base & (PAGE - 1) != 0 {
            return None;
        }
        let need = if write {
            Perm::READ | Perm::WRITE
        } else {
            Perm::READ
        };
        if self.region(base, need)? < PAGE {
            return None;
        }
        let area = self.space.find_area(VirtAddr::from(base))?;
        if !matches!(area.backend(), Backend::Cow(_)) {
            return None;
        }
        self.page(base, need)
    }
}
mod reduce;
mod read;
mod prefix;
pub(crate) use read::{Reads, try_read};
mod cache;
pub(crate) use cache::Cache;
mod scan;
#[cfg(target_arch = "riscv64")]
mod runs;
pub(crate) use scan::Proof;

const PAGE: usize = 4096;
const LIMIT: usize = 128 * 1024;
const SCAN_LIMIT: usize = 4 * LIMIT;
const MAX_FRAMES: usize = LIMIT / PAGE + 1;
struct Memory<'a> {
    space: &'a mut AddrSpace,
    exclusive: bool,
    scanned: bool,
    fault: Option<usize>,
    code_frame: usize,
    // Verified only for this IRQ-off visit. Used to reconstruct the
    // scratch sum of the last block, never across user execution.
    snapshot_span: Option<(usize, usize)>,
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

    fn rx_page(&self, addr: usize) -> Option<&[u8; PAGE]> {
        let need = Perm::READ | Perm::EXECUTE;
        if addr & (PAGE - 1) != 0 || self.region(addr, need)? < PAGE {
            return None;
        }
        let pa = self.page(addr, need)?;
        // SAFETY: the current address space and immutable RX mapping
        // cannot change before this interrupt returns on UP.
        Some(unsafe { &*(pa as *const [u8; PAGE]) })
    }

    fn apply_reduction(
        &mut self,
        block: reduce::Block,
        index: usize,
        regs: &mut [usize; 32],
    ) -> Option<usize> {
        self.space.loop_cache = Cache::capture(block, self);
        self.execute_reduction(block, index, regs)
    }

    fn execute_reduction(
        &mut self,
        block: reduce::Block,
        index: usize,
        regs: &mut [usize; 32],
    ) -> Option<usize> {
        if self.exclusive {
            self.space.reads.hint = regs[block.ptr].saturating_sub(8);
        }
        block.execute(index, regs, self)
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
        if let Some(fault) = self.fault
            && (addr != fault || fault & (PAGE - 1) != 0 || len < PAGE * 10)
        {
            return 0;
        }
        // Never coalesce a partial page, a non-ordinary mapping or a
        // stride that would prevent an exact restart after a short run.
        if self.exclusive
            && addr & 7 == 0
            && len >= PAGE * 10
            && PAGE % step == 0
            && addr % step == 0
        {
            let n = len
                .min(self.region(addr, Perm::WRITE).unwrap_or(0))
                .min(SCAN_LIMIT);
            let front = addr.wrapping_neg() & (PAGE - 1);
            let pages = n.saturating_sub(front) / PAGE;
            if pages >= 8 {
                let first = if front == 0 {
                    0
                } else {
                    self.store_prefix(addr, front, b, step)
                };
                if first != front {
                    return first;
                }
                let mapped = self.space.fill_private_pages(addr + front, pages, b);
                let done = front + mapped * PAGE;
                if mapped != 0 {
                    self.space.fill_window = Some((addr + front, addr + done));
                }
                if mapped != pages && done != 0 {
                    return done;
                }
                if mapped == pages {
                    let rest = (n - done) / step * step;
                    let tail = if rest == 0 {
                        0
                    } else {
                        self.store_prefix(addr + done, rest, b, step)
                    };
                    return done + tail;
                }
            }
        }
        if self.fault.is_some() {
            return 0;
        }
        self.store_prefix(addr, len, b, step)
    }

    fn store_prefix(&self, addr: usize, len: usize, b: u8, step: usize) -> usize {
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
        if let Some((start, end)) = self.snapshot_span
            && addr >= start
            && end.saturating_sub(addr) >= 8
        {
            return self.space.reads.word(addr);
        }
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

    fn sum64(&mut self, addr: usize, len: usize) -> (usize, usize) {
        #[cfg(target_arch = "loongarch64")]
        if !self.vector {
            return (0, 0);
        }
        if addr & 7 != 0 {
            return (0, 0);
        }
        if len >= 2 * PAGE {
            if let Some(prefix) = self.sum_mapping(addr, len) {
                return prefix;
            }
            // Scalar reduction cannot amortize the decoder without reuse.
            #[cfg(target_arch = "riscv64")]
            return (0, 0);
        }
        if let Some((start, end)) = self.snapshot_span
            && addr >= start
            && addr <= end
            && len <= end - addr
            && let Some(value) = self.space.reads.page_sum(addr, len)
        {
            return (len, value);
        }
        self.sum_prefix(addr, len)
    }

    #[inline]
    fn sum_prefix(&self, addr: usize, len: usize) -> (usize, usize) {
        let mut sum = 0usize;
        let n = self.walk(addr, len, |words| {
            sum = sum.wrapping_add(sum_words(words));
            words.len() * 8
        });
        (n, sum)
    }

    // Reuse complete, unmodified file pages only. Both the current user
    // translations and the actual cache frames are checked on each visit.
    // Cold pages are bounded separately from the fast path for hot pages.
    fn sum_mapping(&mut self, addr: usize, len: usize) -> Option<(usize, usize)> {
        let n = len.min(self.region(addr, Perm::READ)?).min(SCAN_LIMIT) & !7;
        if n < PAGE * 2 {
            return None;
        }
        // The active destination could have been remapped. Trust the
        // captured bytes only after a fresh validation of the whole span.
        if self.space.reads.active.is_some()
            && let Some(sum) = self.sum_snapshot(addr, n)
        {
            return Some(sum);
        }
        let area = self.space.find_area(VirtAddr::from(addr))?;
        let Backend::File(file) = area.backend() else {
            return None;
        };
        let lead = addr.wrapping_neg() & (PAGE - 1);
        let first = addr + lead;
        let mut frames = [0usize; SCAN_LIMIT / PAGE];
        let count = (n - lead) / PAGE;
        let ready = self.space.page_table().user_data_frames(
            VirtAddr::from(first),
            Perm::READ,
            &mut frames[..count],
        );
        if ready == 0 {
            return None;
        }
        for f in &mut frames[..ready] {
            *f = phys_to_virt((*f).into()).as_usize();
        }
        let (head, front) = if lead == 0 {
            (0, 0)
        } else {
            self.sum_prefix(addr, lead)
        };
        if head != lead {
            return None;
        }
        let cold = if cfg!(target_arch = "riscv64") {
            12
        } else {
            28
        };
        let (pages, value) = file.try_sum_readonly(first, &frames[..ready], cold, sum_words);
        if pages == 0 {
            return None;
        }
        let used = lead + pages * PAGE;
        let (tail, back) = if pages == count && n > used {
            self.sum_prefix(addr + used, n - used)
        } else {
            (0, 0)
        };
        Some((used + tail, front.wrapping_add(value).wrapping_add(back)))
    }
}

#[cfg(target_arch = "loongarch64")]
use la::sum as sum_words;

#[cfg(target_arch = "riscv64")]
fn sum_words(words: &[usize]) -> usize {
    let mut total = 0usize;
    for block in words.chunks_exact(32) {
        // SAFETY: exactly 32 aligned u64s per chunk. Integer addition wraps.
        unsafe {
            core::arch::asm!(
                ".irp i,0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120,128,136,144,152,160,168,176,184,192,200,208,216,224,232,240,248",
                "ld {val}, \\i({base})", "add {sum}, {sum}, {val}", ".endr",
                val=out(reg) _, sum=inout(reg) total, base=in(reg) block.as_ptr(),
                options(nostack, readonly)
            );
        }
    }
    for &w in &words[words.len() & !31..] {
        total = total.wrapping_add(w);
    }
    total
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

// A write fault in a previously collapsed range may itself be the
// next complete overwrite. Require an exact store at the faulting
// address, revalidate code and data just as for an interrupt, and never
// attempt an unrelated operation on a fault.
#[inline(never)]
pub(crate) fn on_cow(
    space: &mut AddrSpace,
    ctx: &mut UserContext,
    addr: usize,
    _irq: &NoPreemptIrqSave,
) -> bool {
    if !axtask::SINGLE_CPU
        || addr & (PAGE - 1) != 0
        || axtask::future::has_realtime_timer()
        || axtask::current().is_realtime()
    {
        return false;
    }
    let mut mem = Memory {
        space,
        exclusive: true,
        scanned: false,
        fault: Some(addr),
        code_frame: 0,
        snapshot_span: None,
        #[cfg(target_arch = "loongarch64")]
        vector: la::available(),
    };
    let pc = ctx.ip();
    let code_va = pc & !(PAGE - 1);
    let access = Perm::READ | Perm::EXECUTE;
    if mem.region(code_va, access).unwrap_or(0) < PAGE {
        return false;
    }
    let Some(pa) = mem.page(code_va, access) else {
        return false;
    };
    mem.code_frame = pa;
    // SAFETY: same UP and read-only code guarantees as on_interrupt.
    let code = unsafe { &*(pa as *const [u8; PAGE]) };
    let mut r: [usize; 32] = unsafe { core::mem::transmute(ctx.regs) };
    let zero = core::mem::replace(&mut r[0], 0);
    #[cfg(target_arch = "riscv64")]
    let next = rv_fill::run(code, pc, &mut r, &mut mem);
    #[cfg(target_arch = "loongarch64")]
    let next = la_fill::run(code, pc, &mut r, &mut mem);
    let Some(next) = next else {
        return false;
    };
    r[0] = zero;
    ctx.regs = unsafe { core::mem::transmute(r) };
    ctx.set_ip(next);
    true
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
        fault: None,
        // CLONE_THREAD shares ProcessData, CLONE_VM shares ProcessMemory.
        exclusive: alloc::sync::Arc::strong_count(&thr.proc_data) == 1
            && alloc::sync::Arc::strong_count(&*memory) == 1,
        code_frame: 0,
        snapshot_span: None,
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
    // Cache::lookup revalidates every code word, and both decoders
    // exclude register zero. Block::execute commits its four outputs only
    // after *all* fallible steps, so a cache hit needs no full register copy.
    if let Some((block, index)) = mem
        .space
        .loop_cache
        .as_ref()
        .and_then(|cache| cache.lookup(pc, &mem, code))
    {
        // SAFETY: both GeneralRegisters types are repr(C), exactly 32
        // consecutive usize fields. Only borrow the file until set_ip.
        let r = unsafe { &mut *core::ptr::addr_of_mut!(ctx.regs).cast::<[usize; 32]>() };
        if let Some(next) = mem.execute_reduction(block, index, r) {
            ctx.set_ip(next);
            if mem.space.reads.active.is_none() {
                axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 4_000);
            }
        } else {
            retry_probe(mem.space);
        }
        return;
    }
    let mut r: [usize; 32] = unsafe { core::mem::transmute(ctx.regs) };
    let zero = core::mem::replace(&mut r[0], 0);
    let next = {
        #[cfg(target_arch = "riscv64")]
        let next = rv_fill::run(code, pc, &mut r, &mut mem)
            .or_else(|| rv_scan::run(code, pc, &mut r, &mut mem))
            .or_else(|| rv_sum::run(code, pc, &mut r, &mut mem));
        #[cfg(target_arch = "loongarch64")]
        let next = la_fill::run(code, pc, &mut r, &mut mem)
            .or_else(|| la_scan::run(code, pc, &mut r, &mut mem))
            .or_else(|| la_sum::run(code, pc, &mut r, &mut mem));
        next
    };
    #[cfg(target_arch = "loongarch64")]
    let (decode, sp): (ir::Decode, u8) = (ir_la::decode, 3);
    #[cfg(target_arch = "riscv64")]
    let (decode, sp): (ir::Decode, u8) = (ir_rv::decode, 2);
    let mut filled_output = false;
    let inline = next.is_none();
    let next = next.or_else(|| {
        if !mem.exclusive || mem.scanned || mem.space.loop_cache.is_some() {
            return None;
        }
        let mut plans = core::mem::take(&mut mem.space.inline_plans);
        let next = plans.1.run(&mut mem, cfg!(target_arch="loongarch64"), pc, &mut r)
            .or_else(||ir::run_sample(&mem, code, pc, &mut r, decode, sp, &mut plans)
                .map(|(next, full)| {
                    filled_output = full;
                    next
                }));
        mem.space.inline_plans = plans;
        next
    });
    let Some(next) = next else {
        retry_probe(mem.space);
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
    if inline {
        mem.space.probe_stream = if filled_output { 4 } else { 2 };
        if filled_output {
            // A full output buffer often means the next user instructions
            // enter write/writev. Keep a single bounded resampling hint for
            // syscall return instead of probing inside the slow path.
            thr.output_probe.store(true, core::sync::atomic::Ordering::Relaxed);
            axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 18_000);
            return;
        }
        axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 3_100);
        return;
    }
    // For a staged read the next read already requests discovery. Do
    // not schedule a redundant sample inside the following syscall.
    if mem.space.reads.active.is_some() && !mem.scanned {
        return;
    }
    // A matching loop often spans several batches. Re-sample only after a
    // hit, respecting any earlier tick, sleep deadline or preemption.
    axtask::future::request_early_interrupt(
        axhal::time::monotonic_time_nanos()
            + if mem.scanned {
                2400
            } else if mem.space.loop_cache.is_some() {
                4_000
            } else {
                1200
            },
    );
}

fn retry_probe(space: &mut AddrSpace) {
    if space.probe_stream > 0 {
        let left = space.probe_stream;
        space.probe_stream = left - 1;
        axtask::future::request_early_interrupt(
            axhal::time::monotonic_time_nanos() + 1_600 + left as u64 * 1_100,
        );
        return;
    }
    // A boundary can put the next sample just past the loop.
    // Retry briefly after a hit. On misses the scheduler owns discovery,
    // so an active syscall batch can run undisturbed.
    if let Some(proof) = space.scan_proof.as_mut()
        && proof.retries > 0
    {
        proof.retries -= 1;
        axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 6_000);
    }
}
