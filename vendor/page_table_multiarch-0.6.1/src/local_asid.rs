//! Hardware-sized tag pool for a single CPU. Zero is reserved for untagged roots.
use core::sync::atomic::{AtomicBool, Ordering};
use kspin::SpinNoIrq;
use memory_addr::PhysAddr;

const BITS: usize = if cfg!(target_arch = "loongarch64") { 10 } else { 16 };
const TAGS: usize = 1 << BITS;
const BUCKETS: usize = TAGS / 4;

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

pub fn enabled() -> bool { ENABLED.load(Ordering::Acquire) }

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

/// # Safety
/// The caller serializes root installation and fences a newly assigned tag
/// before executing any user instructions under the new root.
pub unsafe fn claim(root: PhysAddr) -> (usize, bool) {
    if root.as_usize() == 0 { return (0, false); }
    POOL.lock().claim(root.as_usize())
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
