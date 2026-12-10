//! Single-CPU ASID cache. The architecture code performs all hardware fences.
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use memory_addr::PhysAddr;

// Tags 1..=224 fit the eight-bit minimum on both architectures while giving
// seven ways per set to avoid conflict evictions up to 96+ active processes.
const WAYS: usize = 7;
const SETS: usize = 32;
const SLOTS: usize = SETS * WAYS;
static ENABLED: AtomicBool = AtomicBool::new(false);
static OWNERS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];

static NEXT: [AtomicUsize; SETS] = [const { AtomicUsize::new(0) }; SETS];

fn set(root: PhysAddr) -> usize {
    let page = root.as_usize() >> 12;
    (page ^ (page >> 5)) & (SETS - 1)
}

fn ways(root: PhysAddr) -> core::ops::Range<usize> {
    let first = set(root) * WAYS;
    first..first + WAYS
}

/// Whether context switches can retain tagged translations on this machine.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Enable after checking hardware and flushing old translations.
///
/// # Safety
/// The system must have one CPU and at least eight writable ASID bits.
pub unsafe fn enable() {
    ENABLED.store(true, Ordering::Release);
}

/// Find the tag for a targeted invalidation. An unclaimed root has no
/// usable translations and its next claim always issues an ASID fence.
pub fn tag(root: PhysAddr) -> usize {
    if root.as_usize() == 0 {
        return 0;
    }
    ways(root)
        .find(|&i| OWNERS[i].load(Ordering::Relaxed) == root.as_usize())
        .map_or(0, |i| i + 1)
}

/// Claim a tag for a root. Fence on every new assignment, even an empty
/// slot: a recycled physical root can leave old translations in hardware.
///
/// # Safety
/// Called on the single enabled CPU with IRQs disabled during installation.
pub unsafe fn claim(root: PhysAddr) -> (usize, bool) {
    if root.as_usize() == 0 {
        return (0, false);
    }
    let mut unused = None;
    for i in ways(root) {
        let owner = OWNERS[i].load(Ordering::Relaxed);
        if owner == root.as_usize() {
            return (i + 1, false);
        }
        if owner == 0 && unused.is_none() {
            unused = Some(i);
        }
    }
    let index = unused.unwrap_or_else(|| {
        let bucket = set(root);
        let way = NEXT[bucket].load(Ordering::Relaxed);
        NEXT[bucket].store((way + 1) % WAYS, Ordering::Relaxed);
        bucket * WAYS + way
    });
    OWNERS[index].store(root.as_usize(), Ordering::Relaxed);
    (index + 1, true)
}

/// A newly allocated root page denotes a new address space, even on frame reuse.
pub fn root_allocated(root: PhysAddr) {
    let tag = tag(root);
    if tag != 0 {
        let _ = OWNERS[tag - 1].compare_exchange(
            root.as_usize(), 0, Ordering::Relaxed, Ordering::Relaxed,
        );
    }
}
