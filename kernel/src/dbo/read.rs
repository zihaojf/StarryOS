//! Retain a bounded set of immutable read snapshots for reductions.
//! The next write by an application always takes the normal COW path.
//! A data-dependent hint selects eligible buffers, never the identity of
//! an application or file. Cached sums are valid only for the pinned frames.
use alloc::{vec::Vec, sync::Arc};
use super::{
    AddrSpace, Backend, Memory, NoPreemptIrqSave, PAGE, Perm, Thread, VirtAddr, phys_to_virt,
    prefix::Prefix,
};

const SLOTS: usize = 128;
const MAX: usize = 16;

struct Snapshot {
    id: u64,
    frame: usize,
    sums: Prefix,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        AddrSpace::release_tx_frame(self.frame.into());
    }
}
// One dense translation list and one wrapping sum per full read window.
// A slot and its pin are updated together under the address-space lock.
// An incomplete group is never used without traversing its live slots.
#[derive(Default)]
struct Batch {
    slots: [Option<Snapshot>; MAX],
    frames: [usize; MAX],
    full: u16,
    total: usize,
}
#[derive(Default)]
pub(crate) struct Reads {
    pub(super) hint: usize,
    batches: Vec<Batch>,
    // Virtual address, source index, whole pages delivered by the last read.
    pub(super) active: Option<(usize, usize, usize)>,
}

impl Reads {
    #[inline(always)]
    fn snapshot(&self, idx: usize) -> Option<&Snapshot> {
        self.batches[idx % SLOTS / MAX].slots[idx % MAX].as_ref()
    }
    fn replace(&mut self, idx: usize, s: Snapshot) {
        let b = &mut self.batches[idx % SLOTS / MAX];
        let i = idx % MAX;
        if let Some(old) = &b.slots[i] {
            b.total = b.total.wrapping_sub(old.sums.total());
        }
        b.frames[i] = s.frame;
        b.total = b.total.wrapping_add(s.sums.total());
        b.slots[i] = Some(s);
        b.full |= 1u16 << i;
    }
    #[inline(always)]
    fn batch(&self, first: usize, count: usize) -> Option<&Batch> {
        if first % MAX != 0 || count != MAX {
            return None;
        }
        let b = &self.batches[first % SLOTS / MAX];
        (b.full == u16::MAX).then_some(b)
    }
    fn addresses(&self, first: usize, buf: &mut [usize]) -> Option<usize> {
        let mut total = 0usize;
        for (i, f) in buf.iter_mut().enumerate() {
            let s = self.snapshot(first + i)?;
            *f = s.frame;
            total = total.wrapping_add(s.sums.total());
        }
        Some(total)
    }
    #[inline(always)]
    fn current(&self, idx: usize, id: u64) -> bool {
        self.snapshot(idx).is_some_and(|s| s.id == id)
    }

    fn prepare(&mut self, idx: usize, id: u64, data: &[u8]) -> bool {
        let i = idx % SLOTS;
        if self.current(idx, id) {
            return true;
        }
        // Consecutive identical pages can share the same immutable copy.
        // Compare all bytes, never a hash or checksum.
        if let Some(prev)=self.snapshot(i+SLOTS-1)
            // SAFETY: the preceding slot owns its immutable pin.
            && let Some(frame)=(unsafe { AddrSpace::reuse_snapshot(prev.frame,data) })
        {
            self.replace(
                i,
                Snapshot {
                    id,
                    frame,
                    sums: prev.sums,
                },
            );
            return true;
        }
        let Some(frame) = AddrSpace::snapshot_page(data) else {
            return false;
        };
        // SAFETY: this freshly allocated frame is aligned, initialized and pinned.
        let words = unsafe { &*phys_to_virt(frame).as_ptr().cast::<[usize; PAGE / 8]>() };
        self.replace(
            i,
            Snapshot {
                id,
                frame: frame.as_usize(),
                sums: Prefix::new(words),
            },
        );
        true
    }
    fn commit(&mut self, space: &mut AddrSpace, va: VirtAddr, first: usize, count: usize) -> usize {
        let mut slow;
        let frames = if let Some(b) = self.batch(first, count) {
            &b.frames[..]
        } else {
            slow = [0usize; MAX];
            if self.addresses(first, &mut slow[..count]).is_none() {
                return 0;
            }
            &slow[..count]
        };
        if space.matches_staged(va, frames, true) {
            self.active = Some((va.as_usize(), first, count));
            return count;
        }
        let mut pages: [&[u8]; MAX] = [&[]; MAX];
        for (i, page) in pages[..count].iter_mut().enumerate() {
            let Some(s) = self.snapshot(first + i) else {
                return 0;
            };
            // SAFETY: every slot owns a COW reference until after remapping.
            *page =
                unsafe { core::slice::from_raw_parts(phys_to_virt(s.frame.into()).as_ptr(), PAGE) };
        }
        // SAFETY: separate, fully initialized 4K frames are held immutable
        // by this cache. The remapper takes its own reference for each PTE.
        let n = unsafe { space.map_staged_rx(va, &pages[..count]) };
        if n != 0 {
            self.active = Some((va.as_usize(), first, n));
        }
        n
    }
}

#[inline(never)]
pub(crate) fn try_read(
    thr: &Thread,
    burst: &mut axfs::ResidentFileBurst<'_>,
    addr: usize,
    len: usize,
    _guard: &NoPreemptIrqSave,
) -> Option<usize> {
    if !axtask::SINGLE_CPU
        || (addr | len) & (PAGE - 1) != 0
        || !(4 * PAGE..=MAX * PAGE).contains(&len)
        || axtask::future::has_realtime_timer()
        || axtask::current().is_realtime()
        || Arc::strong_count(&thr.proc_data) != 1
    {
        return None;
    }
    #[cfg(target_arch = "loongarch64")]
    if !super::la::available() {
        return None;
    }
    let memory = thr.proc_data.memory.read();
    if Arc::strong_count(&*memory) != 1 {
        return None;
    }
    let mut space = memory.aspace.try_lock()?;
    if space.reads.hint.wrapping_sub(addr) >= len {
        return None;
    }
    let va = VirtAddr::from(addr);
    let area = space.find_area(va)?;
    if !matches!(area.backend(),Backend::Cow(c) if c.is_anonymous())
        || area.end() - va < len
        || !area.flags().contains(Perm::USER | Perm::READ | Perm::WRITE)
        || area
            .flags()
            .intersects(Perm::EXECUTE | Perm::UNCACHED | Perm::DEVICE)
    {
        return None;
    }
    let reads = &mut space.reads;
    if reads.batches.is_empty() {
        reads.batches.try_reserve_exact(SLOTS / MAX).ok()?;
        reads.batches.resize_with(SLOTS / MAX, Batch::default);
    }
    reads.active = None;
    let mut cache = core::mem::take(reads);
    let done = burst.try_read_snapshots(
        len,
        &mut cache,
        Reads::current,
        Reads::prepare,
        |cache, first| cache.commit(&mut space, va, first, len / PAGE),
    );
    space.reads = cache;
    if done.is_some() {
        axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 1_400);
    }
    done
}

impl Snapshot {
    #[inline]
    fn through(&self, bytes: usize) -> usize {
        if bytes == 0 {
            return 0;
        }
        if bytes == PAGE {
            return self.sums.total();
        }
        // SAFETY: the snapshot owns a pin on this initialized, aligned
        // frame. read.rs never exposes a writable alias to the snapshot.
        let data = unsafe {
            &*phys_to_virt(self.frame.into())
                .as_ptr()
                .cast::<[usize; PAGE / 8]>()
        };
        self.sums.through(data, bytes / 8)
    }
}

impl Reads {
    // Only for a word covered by the reduction's same-interrupt PTE proof.
    pub(super) fn word(&self, addr: usize) -> Option<usize> {
        let (base, idx, count) = self.active?;
        let off = addr.checked_sub(base)?;
        if off & 7 != 0 || off >= count * PAGE {
            return None;
        }
        let s = self.snapshot(idx + off / PAGE)?;
        // SAFETY: an initialized, pinned 4K snapshot. The 8-byte-aligned
        // word cannot cross the end of the frame.
        let ptr = phys_to_virt(s.frame.into()).as_ptr();
        Some(unsafe { ptr.add(off % PAGE).cast::<usize>().read() })
    }

    // Caller has verified the whole span this interrupt. Reconstruct
    // the last scratch register without walking the same PTE a second time.
    pub(super) fn page_sum(&self, addr: usize, len: usize) -> Option<usize> {
        let (base, idx, count) = self.active?;
        let off = addr.checked_sub(base)?;
        let first = off / PAGE;
        let at = off % PAGE;
        if first >= count || len > PAGE - at || (at | len) & 7 != 0 {
            return None;
        }
        let s = self.snapshot(idx + first)?;
        Some(s.through(at + len).wrapping_sub(s.through(at)))
    }
}

impl Memory<'_> {
    pub(super) fn sum_snapshot(&mut self, addr: usize, len: usize) -> Option<(usize, usize)> {
        let (reads, pt) = self.space.snapshot_parts();
        let (base, idx, count) = reads.active?;
        let off = addr.checked_sub(base)?;
        if off >= count * PAGE || len > count * PAGE - off || len < 2 * PAGE || (len | off) & 7 != 0
        {
            return None;
        }
        let lo = off / PAGE;
        let hi = (off + len).div_ceil(PAGE);
        // Keep the complete PTE proof, including partial edge pages.
        // The cached total alone is never evidence that a mapping is live.
        let mut slow;
        let (frames, mut sum) = if let Some(b) = reads.batch(idx + lo, hi - lo) {
            (&b.frames[..], b.total)
        } else {
            slow = [0usize; MAX];
            let total = reads.addresses(idx + lo, &mut slow[..hi - lo])?;
            (&slow[..hi - lo], total)
        };
        if off % PAGE != 0 {
            let s = reads.snapshot(idx + lo)?;
            sum = sum.wrapping_sub(s.through(off % PAGE));
        }
        if (off + len) % PAGE != 0 {
            let s = reads.snapshot(idx + hi - 1)?;
            sum = sum
                .wrapping_sub(s.sums.total())
                .wrapping_add(s.through((off + len) % PAGE));
        }
        let va = VirtAddr::from(base + lo * PAGE);
        if !pt.matches_readonly_4k(va, frames) {
            return None;
        }
        self.snapshot_span = Some((addr, addr + len));
        Some((len, sum))
    }
}
