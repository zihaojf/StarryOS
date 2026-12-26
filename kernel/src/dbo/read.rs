//! Retain a bounded set of immutable read snapshots for reductions.
//! The next write by an application always takes the normal COW path.
//! A data-dependent hint selects eligible buffers, never the identity of
//! an application or file. Cached sums are valid only for the pinned frames.
use alloc::{vec::Vec, sync::Arc};
use super::{
    AddrSpace, Backend, Memory, NoPreemptIrqSave, PAGE, Perm, Thread, VirtAddr, phys_to_virt,
    sum_words,
};

const SLOTS: usize = 128;
const MAX: usize = 16;

struct Snapshot {
    id: u64,
    frame: usize,
    sum: usize,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        AddrSpace::release_tx_frame(self.frame.into());
    }
}
#[derive(Default)]
pub(crate) struct Reads {
    pub(super) hint: usize,
    frames: Vec<Option<Snapshot>>,
    // Virtual address, source index, whole pages delivered by the last read.
    pub(super) active: Option<(usize, usize, usize)>,
}

impl Reads {
    fn prepare(&mut self, idx: usize, id: u64, data: &[u8]) -> bool {
        let i = idx % SLOTS;
        if self.frames[i].as_ref().is_some_and(|s| s.id == id) {
            return true;
        }
        // Consecutive identical pages can share the same immutable copy.
        // Compare all bytes, never a hash or checksum.
        if let Some(prev)=self.frames[(i+SLOTS-1)%SLOTS].as_ref()
            // SAFETY: the preceding slot owns its immutable pin.
            && let Some(frame)=(unsafe { AddrSpace::reuse_snapshot(prev.frame,data) })
        {
            self.frames[i] = Some(Snapshot {
                id,
                frame,
                sum: prev.sum,
            });
            return true;
        }
        let slot = &mut self.frames[i];
        let Some(frame) = AddrSpace::snapshot_page(data) else {
            return false;
        };
        // SAFETY: this freshly allocated frame is aligned, initialized and pinned.
        let words = unsafe {
            core::slice::from_raw_parts(phys_to_virt(frame).as_ptr().cast::<usize>(), PAGE / 8)
        };
        *slot = Some(Snapshot {
            id,
            frame: frame.as_usize(),
            sum: sum_words(words),
        });
        true
    }
    fn commit(&mut self, space: &mut AddrSpace, va: VirtAddr, first: usize, count: usize) -> usize {
        let mut frames = [0usize; MAX];
        for (i, f) in frames[..count].iter_mut().enumerate() {
            let Some(s) = self.frames[(first + i) % SLOTS].as_ref() else {
                return 0;
            };
            *f = s.frame;
        }
        if space.matches_staged(va, &frames[..count], true) {
            self.active = Some((va.as_usize(), first, count));
            return count;
        }
        let mut pages: [&[u8]; MAX] = [&[]; MAX];
        for (i, page) in pages[..count].iter_mut().enumerate() {
            let Some(s) = self.frames[(first + i) % SLOTS].as_ref() else {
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
    if reads.frames.is_empty() {
        reads.frames.try_reserve_exact(SLOTS).ok()?;
        reads.frames.resize_with(SLOTS, || None);
    }
    reads.active = None;
    let mut cache = core::mem::take(reads);
    let done = burst.try_read_snapshots(len, &mut cache, Reads::prepare, |cache, first| {
        cache.commit(&mut space, va, first, len / PAGE)
    });
    space.reads = cache;
    if done.is_some() {
        axtask::future::request_early_interrupt(axhal::time::monotonic_time_nanos() + 1_400);
    }
    done
}

impl Memory<'_> {
    pub(super) fn sum_snapshot(&self, addr: usize, len: usize) -> Option<(usize, usize)> {
        let reads = &self.space.reads;
        let (base, idx, count) = reads.active?;
        let off = addr.checked_sub(base)?;
        if off >= count * PAGE || len > count * PAGE - off || len < 2 * PAGE {
            return None;
        }
        let lead = addr.wrapping_neg() & (PAGE - 1);
        let first = addr + lead;
        let pages = (len - lead) / PAGE;
        let mut frames = [0usize; MAX];
        let ready = self.space.page_table().user_data_frames(
            VirtAddr::from(first),
            Perm::READ,
            &mut frames[..pages],
        );
        if ready != pages {
            return None;
        }
        let mut sum = 0usize;
        let j = idx + (first - base) / PAGE;
        for (i, &frame) in frames[..pages].iter().enumerate() {
            let s = reads.frames[(j + i) % SLOTS].as_ref()?;
            if s.frame != frame {
                return None;
            }
            sum = sum.wrapping_add(s.sum);
        }
        let (n, front) = if lead == 0 {
            (0, 0)
        } else {
            self.sum_prefix(addr, lead)
        };
        if n != lead {
            return None;
        }
        let used = n + pages * PAGE;
        let (tail, back) = if used == len {
            (0, 0)
        } else {
            self.sum_prefix(addr + used, len - used)
        };
        Some((used + tail, front.wrapping_add(sum).wrapping_add(back)))
    }
}
