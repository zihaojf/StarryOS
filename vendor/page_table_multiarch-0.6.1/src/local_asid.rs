//! Hardware-sized tag pool for a single CPU. Zero is reserved for untagged roots.
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kspin::SpinNoIrq;
use memory_addr::PhysAddr;

const BITS: usize = if cfg!(target_arch = "loongarch64") { 10 } else { 16 };
const TAGS: usize = 1 << BITS;
const BUCKETS: usize = TAGS / 4;

// UP only. The direct-mode refill handler reserves a replacement slot
// on repeated collisions. It always fetches fresh PTEs. These bytes name
// victims only. IDs 1..7 protect STLB ways 0..6, 8..55 select a group of
// eight MTLB entries and a three-bit cursor. Zero means no reservation.
#[cfg(target_arch = "loongarch64")]
#[used]
#[unsafe(no_mangle)]
static LA_BASE_SLOTS: [core::sync::atomic::AtomicU8; TAGS] =
    [const { core::sync::atomic::AtomicU8::new(0) }; TAGS];

#[cfg(target_arch = "loongarch64")]
#[used]
#[unsafe(no_mangle)]
static LA_BASE_FREE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Activate indexed placement after the CPU has verified the TLB layout.
///
/// # Safety
/// Called once at boot on a single CPU before installing the refill vector.
#[cfg(target_arch = "loongarch64")]
pub unsafe fn enable_base_slots() {
    // Bit 31 distinguishes a full set of reservations from an unsupported TLB.
    // Bits 0..6: STLB ways 0..6; bits 7..13: 7 eight-entry MTLB groups (2048..2103).
    LA_BASE_FREE.store((1 << 31) | 0x3fff, Ordering::Release);
}

#[cfg(target_arch = "loongarch64")]
fn release_base_slot(id: usize) {
    let value = LA_BASE_SLOTS[id].load(Ordering::Relaxed);
    if value != 0 {
        let slot = if value < 8 { value - 1 } else { (value >> 3) + 6 };
        LA_BASE_SLOTS[id].store(0, Ordering::Relaxed);
        LA_BASE_FREE.fetch_or(1 << slot, Ordering::Relaxed);
    }
}

// The UP LoongArch refill handler accesses this array in direct mode with
// PC-relative addressing. Each 64-byte bank contains eight packed entries.
// Hash collisions may evict entries, but a lookup checks the entire tag.
// Only the non-interruptible refill handler publishes a nonzero entry.
#[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
#[repr(C, align(64))]
struct WalkCache([[AtomicUsize; 8]; 64]);

#[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
#[used]
#[unsafe(no_mangle)]
static LA_WALK_CACHE: WalkCache =
    WalkCache([const { [const { AtomicUsize::new(0) }; 8] }; 64]);

// All callers hold POOL (IRQ and preemption exclusion). Never take POOL
// from the refill handler. Use the same ASID bits as the assembly index.
#[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
#[inline]
fn clear_walk_bank(id: usize) {
    for slot in &LA_WALK_CACHE.0[id & 63] {
        slot.store(0, Ordering::Relaxed);
    }
    // Publish the revocation before handing out the ASID or freeing tables.
    unsafe { core::arch::asm!("dbar 0", options(nostack)) };
}

// Replace a root descriptor before reclaiming its former subtree. This
// also covers a borrowed descriptor changing owners without a deallocation.
#[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache", feature = "copy-from"))]
pub(crate) fn replace_root_entry<T: Copy>(root: PhysAddr, dst: &mut T, new: T) -> T {
    if !enabled() {
        return core::mem::replace(dst, new);
    }
    let pool = POOL.lock();
    let id = pool.find(root.as_usize());
    let old = core::mem::replace(dst, new);
    if id != 0 {
        clear_walk_bank(id);
    }
    old
}

// A hint contains the complete physical page number and the tag as one
// atomic word. Only used by the serialized single-CPU root installer.
// Collisions cost a pool lookup. Every ownership change goes through unlink,
// which revokes the hint before a tag or a root frame can be reused.
const HINT_COUNT: usize = 512;
static HINTS: [AtomicUsize; HINT_COUNT] = [const { AtomicUsize::new(0) }; HINT_COUNT];

#[inline]
fn hint(root: usize) -> &'static AtomicUsize {
    let page = root >> 12;
    &HINTS[(page ^ (page >> 9)) & (HINT_COUNT - 1)]
}

// Buckets index owners, not available ASIDs. Colliding roots coexist in a
// chain. A free slot reuses its chain link for the free stack.
struct Pool {
    roots: [usize; TAGS],
    links: [u16; TAGS],
    heads: [u16; BUCKETS],
    free: u16,
    fresh: usize,
    limit: usize,
    victim: usize,
}

impl Pool {
    fn bucket(root: usize) -> usize {
        let page = root >> 12;
        (page ^ (page >> 12)) & (BUCKETS - 1)
    }

    fn find(&self, root: usize) -> usize {
        let mut id = self.heads[Self::bucket(root)] as usize;
        while id != 0 && self.roots[id] != root {
            id = self.links[id] as usize;
        }
        id
    }

    fn unlink(&mut self, id: usize) {
        // Both eviction and release pass here, even when the next owner
        // happens to have the very same physical root and ASID.
        #[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
        clear_walk_bank(id);
        #[cfg(target_arch = "loongarch64")]
        release_base_slot(id);
        hint(self.roots[id]).store(0, Ordering::Relaxed);
        let bucket = Self::bucket(self.roots[id]);
        let next = self.links[id];
        let mut link = &mut self.heads[bucket];
        while usize::from(*link) != id {
            link = &mut self.links[usize::from(*link)];
        }
        *link = next;
    }

    fn claim(&mut self, root: usize) -> (usize, bool) {
        let found = self.find(root);
        if found != 0 { return (found, false); }
        let id = if self.free != 0 {
            let id = usize::from(self.free);
            self.free = self.links[id];
            id
        } else if self.fresh < self.limit {
            self.fresh += 1;
            self.fresh
        } else {
            self.victim = self.victim % self.limit + 1;
            let id = self.victim;
            self.unlink(id);
            id
        };
        // Fresh and recycled tags start a new lifetime. No user access is
        // permitted between this point and installing the ASID/PGDL pair.
        #[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
        clear_walk_bank(id);
        let bucket = Self::bucket(root);
        self.roots[id] = root;
        self.links[id] = self.heads[bucket];
        self.heads[bucket] = id as u16;
        (id, true)
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static POOL: SpinNoIrq<Pool> = SpinNoIrq::new(Pool {
    roots: [0; TAGS], links: [0; TAGS], heads: [0; BUCKETS],
    free: 0, fresh: 0, limit: 0, victim: 0,
});

#[inline(always)]
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) }

/// # Safety
/// Enable once, after flushing old translations on a single CPU. The mask
/// must consist of the writable low bits of the hardware ASID field.
pub unsafe fn enable(mask: usize) {
    if mask != 0 {
        POOL.lock().limit = mask.min(TAGS - 1);
        ENABLED.store(true, Ordering::Release);
    }
}

pub fn tag(root: PhysAddr) -> usize {
    if root.as_usize() == 0 || !enabled() { return 0; }
    POOL.lock().find(root.as_usize())
}

/// Resolve the owner and revoke its intermediate directory pointers in
/// one critical section. Full-root fences include in-place exec and clear.
#[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
pub(crate) fn revoke_walks(root: PhysAddr) -> usize {
    let pool = POOL.lock();
    let id = pool.find(root.as_usize());
    if id != 0 {
        clear_walk_bank(id);
    }
    id
}

/// # Safety
/// The caller serializes root installation and fences a newly assigned tag
/// before executing any user instructions under the new root.
#[inline(always)]
pub unsafe fn claim(root: PhysAddr) -> (usize, bool) {
    let root = root.as_usize();
    if root == 0 { return (0, false); }
    // Both supported platforms use 4 KiB-aligned roots with <= 56 PA bits.
    // Keep unrepresentable inputs out of the packed cache.
    if root & 0xf000_0000_0000_0fff != 0 {
        return claim_slow(root, None);
    }
    let slot = hint(root);
    let cached = slot.load(Ordering::Relaxed);
    if cached >> 16 == root >> 12 {
        #[cfg(feature = "profile")]
        crate::profile::ASID_HITS.fetch_add(1, Ordering::Relaxed);
        return (cached & 0xffff, false);
    }
    claim_slow(root, Some(slot))
}

// Keep pool locking, allocation and eviction out of the register-save path.
// A collision is only a hint miss: the pool may still own the same tag.
#[inline(never)]
fn claim_slow(root: usize, slot: Option<&AtomicUsize>) -> (usize, bool) {
    #[cfg(feature = "profile")]
    crate::profile::ASID_MISSES.fetch_add(1, Ordering::Relaxed);
    let mut pool = POOL.lock();
    let (id, replace) = pool.claim(root);
    if let Some(slot) = slot {
        slot.store((root << 4) | id, Ordering::Relaxed);
    }
    (id, replace)
}

pub fn release(root: PhysAddr) {
    if !enabled() { return; }
    let mut pool = POOL.lock();
    let id = pool.find(root.as_usize());
    if id != 0 {
        pool.unlink(id);
        pool.roots[id] = 0;
        pool.links[id] = pool.free;
        pool.free = id as u16;
    }
}
