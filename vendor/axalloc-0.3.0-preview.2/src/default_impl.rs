//! Default memory allocator implementation using axallocator crate.
//!
//! This is the standard ArceOS memory allocator implementation that uses
//! the axallocator crate with support for different byte allocator algorithms
//! (TLSF, slab, buddy) and page allocation.

#![allow(dead_code)]

use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use axallocator::{AllocResult, BaseAllocator, BitmapPageAllocator, ByteAllocator, PageAllocator};
use kspin::SpinNoIrq;
use strum::VariantArray;

use super::{UsageKind, Usages};

/// The global allocator instance for standard mode.
#[cfg_attr(all(target_os = "none", not(test)), global_allocator)]
static GLOBAL_ALLOCATOR: GlobalAllocator = GlobalAllocator::new();

const PAGE_SIZE: usize = 0x1000;
const MIN_HEAP_SIZE: usize = 0x8000; // 32 K
#[cfg(not(feature = "level-1"))]
// Hold up to 128 MiB of immediately reusable frames before spilling to
// the bitmap. Allocation pressure drains this stack before retrying.
const PAGE_CACHE_CAP: usize = 32768;
// Absorb bursts of detached file pages before spilling into the general
// stack. These frames remain available to other users and allocation retries.
#[cfg(not(feature = "level-1"))]
const FILE_PAGE_CACHE_CAP: usize = 4096;
#[cfg(not(feature = "level-1"))]
const ZERO_CACHE_CAP: usize = 65536;
#[cfg(not(feature = "level-1"))]
const PAGE_CACHE_REFILL: usize = 16;

#[cfg(not(feature = "level-1"))]
struct PageStack<const N: usize> {
    pages: [usize; N],
    len: usize,
}

#[cfg(not(feature = "level-1"))]
struct PageCache4K {
    general: PageStack<PAGE_CACHE_CAP>,
    file: PageStack<FILE_PAGE_CACHE_CAP>,
    // Only the scrubber publishes here, after clearing the whole page.
    zero: PageStack<ZERO_CACHE_CAP>,
}

#[cfg(not(feature = "level-1"))]
impl PageCache4K {
    const fn new() -> Self {
        Self { general: PageStack::new(), file: PageStack::new(), zero: PageStack::new() }
    }

    fn len(&self) -> usize { self.general.len + self.file.len + self.zero.len }

    // SpinNoIrq compiles to a local IRQ/preemption guard on UP. File-page
    // churn reuses its own LIFO; other users can borrow every free frame.
    #[inline]
    fn pop(&mut self, kind: UsageKind) -> Option<usize> {
        if matches!(kind, UsageKind::PageCache) {
            self.file.pop().or_else(|| self.general.pop())
        } else {
            self.general.pop().or_else(|| self.file.pop())
        }.or_else(|| self.zero.pop())
    }

    #[inline]
    fn pop_dirty_into(&mut self, out: &mut [usize]) -> usize {
        let n = self.general.pop_into(out);
        if n == out.len() {
            n
        } else {
            n + self.file.pop_into(&mut out[n..])
        }
    }

    #[inline]
    fn try_push(&mut self, addr: usize, kind: UsageKind) -> bool {
        (matches!(kind, UsageKind::PageCache) && self.file.try_push(addr))
            || self.general.try_push(addr)
    }

    fn drain_overflow(&mut self, palloc: &mut BitmapPageAllocator<PAGE_SIZE>) {
        #[cfg(feature = "profile")]
        crate::profile::POOL_OVERFLOW_DRAINS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // A failed push always implies a full general stack. Keep the
        // file reserve hot. Bound bitmap operations on fragmented returns,
        // but still release a long contiguous run in a single operation.
        const MAX_RUNS: usize = 32;
        self.general.drain_runs(palloc, 8192, MAX_RUNS);
    }

    fn drain_to(&mut self, palloc: &mut BitmapPageAllocator<PAGE_SIZE>, count: usize) {
        let general = count.min(self.general.len);
        // Allocation retries must see every frame, even if fragmented.
        self.general.drain_runs(palloc, general, usize::MAX);
        let file = (count - general).min(self.file.len);
        self.file.drain_runs(palloc, file, usize::MAX);
        self.zero.drain_runs(palloc, count - general - file, usize::MAX);
    }
}

#[cfg(not(feature = "level-1"))]
impl<const N: usize> PageStack<N> {
    const fn new() -> Self {
        Self {
            pages: [0; N],
            len: 0,
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<usize> {
        if self.len > 0 {
            self.len -= 1;
            Some(self.pages[self.len])
        } else {
            None
        }
    }

    // Transfer the same LIFO prefix as individual pops under the cache lock.
    #[inline]
    fn pop_into(&mut self, out: &mut [usize]) -> usize {
        let n = self.len.min(out.len());
        let start = self.len - n;
        for (slot, &addr) in out[..n].iter_mut().zip(self.pages[start..self.len].iter().rev()) {
            *slot = addr;
        }
        self.len = start;
        n
    }

    // Batched unmap returns frames in virtual address order. An intact
    // aligned tail can satisfy another block fault without touching the
    // bitmap. A partially recycled block stays available for single pages.
    fn pop_aligned_run(&mut self, pages: usize, align: usize) -> Option<usize> {
        let start = self.len.checked_sub(pages)?;
        let base = self.pages[start];
        if base & (align - 1) != 0 {
            return None;
        }
        for i in 1..pages {
            if self.pages[start + i] != base + i * PAGE_SIZE {
                return None;
            }
        }
        self.len = start;
        Some(base)
    }

    #[inline]
    fn try_push(&mut self, addr: usize) -> bool {
        if self.len < N {
            self.pages[self.len] = addr;
            self.len += 1;
            true
        } else {
            false
        }
    }

    fn drain_runs(
        &mut self, palloc: &mut BitmapPageAllocator<PAGE_SIZE>, count: usize, mut runs: usize,
    ) {
        // Coalesce runs in either stack order. A sequential unmap often
        // returns an entire group to the cache, and refills reverse it.
        let stop = self.len.saturating_sub(count);
        while self.len > stop && runs != 0 {
            runs -= 1;
            self.len -= 1;
            let mut first = self.pages[self.len];
            let mut last = first;
            while self.len > stop {
                let next = self.pages[self.len - 1];
                if next.checked_add(PAGE_SIZE) == Some(first) {
                    first = next;
                } else if last.checked_add(PAGE_SIZE) == Some(next) {
                    last = next;
                } else {
                    break;
                }
                self.len -= 1;
            }
            palloc.dealloc_pages(first, (last - first) / PAGE_SIZE + 1);
        }
    }
}

cfg_if::cfg_if! {
    if #[cfg(feature = "slab")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::SlabByteAllocator;
    } else if #[cfg(feature = "buddy")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::BuddyByteAllocator;
    } else if #[cfg(feature = "tlsf")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::TlsfByteAllocator;
    }
}

/// The global allocator used by ArceOS.
///
/// It combines a [`ByteAllocator`] and a [`PageAllocator`] into a simple
/// two-level allocator: firstly tries allocate from the byte allocator, if
/// there is no memory, asks the page allocator for more memory and adds it to
/// the byte allocator.
pub struct GlobalAllocator {
    balloc: SpinNoIrq<DefaultByteAllocator>,
    #[cfg(not(feature = "level-1"))]
    palloc: SpinNoIrq<BitmapPageAllocator<PAGE_SIZE>>,
    #[cfg(not(feature = "level-1"))]
    page_cache_4k: SpinNoIrq<PageCache4K>,
    usages: [AtomicUsize; UsageKind::VARIANTS.len()],
}

impl Default for GlobalAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalAllocator {
    /// Creates an empty [`GlobalAllocator`].
    pub const fn new() -> Self {
        Self {
            balloc: SpinNoIrq::new(DefaultByteAllocator::new()),
            #[cfg(not(feature = "level-1"))]
            palloc: SpinNoIrq::new(BitmapPageAllocator::new()),
            #[cfg(not(feature = "level-1"))]
            page_cache_4k: SpinNoIrq::new(PageCache4K::new()),
            usages: [const { AtomicUsize::new(0) }; UsageKind::VARIANTS.len()],
        }
    }

    #[inline(always)]
    fn record_usage_alloc(&self, kind: UsageKind, size: usize) {
        self.usages[kind as usize].fetch_add(size, Ordering::Relaxed);
    }

    #[inline(always)]
    fn record_usage_dealloc(&self, kind: UsageKind, size: usize) {
        self.usages[kind as usize].fetch_sub(size, Ordering::Relaxed);
    }

    /// Returns the name of the allocator.
    pub const fn name(&self) -> &'static str {
        cfg_if::cfg_if! {
            if #[cfg(feature = "slab")] {
                "slab"
            } else if #[cfg(feature = "buddy")] {
                "buddy"
            } else if #[cfg(feature = "tlsf")] {
                "TLSF"
            } else {
                "unknown"
            }
        }
    }

    /// Initializes the allocator with the given region.
    ///
    /// It firstly adds the whole region to the page allocator, then allocates
    /// a small region (32 KB) to initialize the byte allocator. Therefore,
    /// the given region must be larger than 32 KB.
    pub fn init(&self, start_vaddr: usize, size: usize) {
        assert!(size > MIN_HEAP_SIZE);
        #[cfg(not(feature = "level-1"))]
        {
            let init_heap_size = MIN_HEAP_SIZE;
            self.palloc.lock().init(start_vaddr, size);
            let heap_ptr = self
                .alloc_pages(init_heap_size / PAGE_SIZE, PAGE_SIZE, UsageKind::RustHeap)
                .unwrap();

            self.balloc.lock().init(heap_ptr, init_heap_size);
            self.seed_zero_pages();
        }
        #[cfg(feature = "level-1")]
        {
            self.balloc.lock().init(start_vaddr, size);
        }
    }

    /// Add the given region to the allocator.
    ///
    /// It will add the whole region to the byte allocator.
    pub fn add_memory(&self, start_vaddr: usize, size: usize) -> AllocResult {
        self.balloc.lock().add_memory(start_vaddr, size)
    }

    /// Allocate arbitrary number of bytes. Returns the left bound of the
    /// allocated region.
    ///
    /// It firstly tries to allocate from the byte allocator. If there is no
    /// memory, it asks the page allocator for more memory and adds it to the
    /// byte allocator.
    pub fn alloc(&self, layout: Layout) -> AllocResult<NonNull<u8>> {
        #[cfg(feature = "level-1")]
        {
            self.alloc_level1(layout)
        }
        #[cfg(not(feature = "level-1"))]
        {
            self.alloc_level2(layout)
        }
    }

    #[cfg(feature = "level-1")]
    fn alloc_level1(&self, layout: Layout) -> AllocResult<NonNull<u8>> {
        // single-level allocator: only use the byte allocator.
        let mut balloc = self.balloc.lock();
        let ptr = balloc.alloc(layout)?;
        self.record_usage_alloc(UsageKind::RustHeap, layout.size());
        Ok(ptr)
    }

    #[cfg(not(feature = "level-1"))]
    fn alloc_level2(&self, layout: Layout) -> AllocResult<NonNull<u8>> {
        // simple two-level allocator: if no heap memory, allocate from the page allocator.
        let mut balloc = self.balloc.lock();
        loop {
            if let Ok(ptr) = balloc.alloc(layout) {
                self.record_usage_alloc(UsageKind::RustHeap, layout.size());
                return Ok(ptr);
            } else {
                let old_size = balloc.total_bytes();
                let expand_size = old_size
                    .max(layout.size())
                    .next_power_of_two()
                    .max(PAGE_SIZE);

                let mut try_size = expand_size;
                let min_size = PAGE_SIZE.max(layout.size());
                loop {
                    let heap_ptr = match self.alloc_pages(
                        try_size / PAGE_SIZE,
                        PAGE_SIZE,
                        UsageKind::RustHeap,
                    ) {
                        Ok(ptr) => ptr,
                        Err(err) => {
                            try_size /= 2;
                            if try_size < min_size {
                                return Err(err);
                            }
                            continue;
                        }
                    };
                    debug!(
                        "expand heap memory: [{:#x}, {:#x})",
                        heap_ptr,
                        heap_ptr + try_size
                    );
                    balloc.add_memory(heap_ptr, try_size)?;
                    break;
                }
            }
        }
    }

    /// Gives back the allocated region to the byte allocator.
    ///
    /// The region should be allocated by [`alloc`], and `align_pow2` should be
    /// the same as the one used in [`alloc`]. Otherwise, the behavior is
    /// undefined.
    pub fn dealloc(&self, pos: NonNull<u8>, layout: Layout) {
        self.record_usage_dealloc(UsageKind::RustHeap, layout.size());
        self.balloc.lock().dealloc(pos, layout)
    }

    /// Allocate an aligned run whose pages may subsequently be freed individually.
    pub fn alloc_splittable_pages(&self, pages: usize, kind: UsageKind) -> Option<usize> {
        if cfg!(feature = "level-1") || !pages.is_power_of_two() { return None; }
        let align = pages.checked_mul(PAGE_SIZE)?;
        #[cfg(not(feature = "level-1"))]
        if kind == UsageKind::VirtMem && (2..=PAGE_CACHE_REFILL).contains(&pages) {
            let run = self.page_cache_4k.lock().general.pop_aligned_run(pages, align);
            if let Some(addr) = run {
                self.record_usage_alloc(kind, align);
                #[cfg(feature = "profile")]
                crate::profile::record_alloc(kind, pages);
                return Some(addr);
            }
        }
        self.alloc_pages(pages, align, kind).ok()
    }

    /// Allocates contiguous pages.
    ///
    /// It allocates `num_pages` pages from the page allocator.
    ///
    /// `align_pow2` must be a power of 2, and the returned region bound will be
    /// aligned to it.
    pub fn alloc_pages(
        &self,
        num_pages: usize,
        align_pow2: usize,
        kind: UsageKind,
    ) -> AllocResult<usize> {
        #[cfg(feature = "level-1")]
        {
            // single-level allocator: allocate from the byte allocator.
            let mut balloc = self.balloc.lock();
            let layout = Layout::from_size_align(num_pages * PAGE_SIZE, align_pow2).unwrap();
            let ptr = balloc.alloc(layout)?;
            self.record_usage_alloc(kind, num_pages * PAGE_SIZE);
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(kind, num_pages);
            Ok(ptr.as_ptr() as usize)
        }
        #[cfg(not(feature = "level-1"))]
        {
            let addr = if num_pages == 1 && align_pow2 <= PAGE_SIZE {
                let mut cache = self.page_cache_4k.lock();
                if let Some(cached) = cache.pop(kind) {
                    cached
                } else {
                    drop(cache);
                    let mut palloc = self.palloc.lock();
                    // The bitmap supports splitting a contiguous allocation.
                    // Under fragmentation a single frame still suffices.
                    // Matching the alignment to the run lets the bitmap
                    // descend by subtree instead of probing individual bits.
                    let batch_align = PAGE_CACHE_REFILL * PAGE_SIZE;
                    let (first, count) = match palloc.alloc_pages(PAGE_CACHE_REFILL, batch_align) {
                        Ok(base) => (base, PAGE_CACHE_REFILL),
                        Err(_) => (palloc.alloc_pages(1, align_pow2)?, 1),
                    };
                    drop(palloc);
                    if count > 1 {
                        let mut cache = self.page_cache_4k.lock();
                        for i in 1..count {
                            let frame = first + i * PAGE_SIZE;
                            if !cache.try_push(frame, kind) {
                                drop(cache);
                                self.palloc.lock().dealloc_pages(frame, count - i);
                                break;
                            }
                        }
                    }
                    first
                }
            } else {
                let res = self.palloc.lock().alloc_pages(num_pages, align_pow2);
                match res {
                    Ok(addr) => addr,
                    Err(_) => {
                        let mut cache = self.page_cache_4k.lock();
                        let mut palloc = self.palloc.lock();
                        let len = cache.len();
                        cache.drain_to(&mut palloc, len);
                        palloc.alloc_pages(num_pages, align_pow2)?
                    }
                }
            };
            if !matches!(kind, UsageKind::RustHeap) {
                self.record_usage_alloc(kind, num_pages * PAGE_SIZE);
            }
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(kind, num_pages);
            Ok(addr)
        }
    }

    /// Take a zeroed file frame without a bitmap allocation. The caller
    /// owns it and must return it as one PageCache page, even on failure.
    #[inline]
    pub fn try_take_file_page(&self) -> Option<usize> {
        #[cfg(feature = "level-1")]
        { None }
        #[cfg(not(feature = "level-1"))]
        {
            // Consume surplus clean frames first. An idle-
            // scrubbed frame has already been cleared; consuming it through
            // the ordinary slow allocator would clear it a second time.
            // Preserve several batches for latency-sensitive anon faults.
            let (addr, clean) = {
                let mut cache = self.page_cache_4k.try_lock()?;
                if cache.zero.len > FILE_PAGE_CACHE_CAP {
                    (cache.zero.pop()?, true)
                } else if let Some(addr) = cache.file.pop() {
                    (addr, false)
                } else if cache.zero.len > 4 * PAGE_CACHE_REFILL {
                    (cache.zero.pop()?, true)
                } else {
                    (cache.general.pop()?, false)
                }
            };
            if !clean {
                // SAFETY: the frame was removed from the free stack. Its
                // whole tail must be initialized before any file mapping.
                #[cfg(target_pointer_width = "64")]
                unsafe { page_table_multiarch::zero_page_4k(addr as *mut u8) };
                #[cfg(not(target_pointer_width = "64"))]
                unsafe { core::ptr::write_bytes(addr as *mut u8, 0, PAGE_SIZE) };
            }
            self.record_usage_alloc(UsageKind::PageCache, PAGE_SIZE);
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(UsageKind::PageCache, 1);
            Some(addr)
        }
    }

    /// Take one anonymous frame without allocating a batch or touching the
    /// bitmap. Return the direct-map address and whether it is already clean.
    /// A dirty frame is privately owned and must be cleared before publication.
    #[inline]
    pub fn try_take_anon_page(&self, allow_dirty: bool) -> Option<(usize, bool)> {
        #[cfg(feature = "level-1")]
        {
            let _ = allow_dirty;
            None
        }
        #[cfg(not(feature = "level-1"))]
        {
            let mut cache = self.page_cache_4k.try_lock()?;
            let page = if let Some(addr) = cache.zero.pop() {
                (addr, true)
            } else if allow_dirty {
                (cache.general.pop().or_else(|| cache.file.pop())?, false)
            } else {
                return None;
            };
            drop(cache);
            self.record_usage_alloc(UsageKind::VirtMem, PAGE_SIZE);
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(UsageKind::VirtMem, 1);
            Some(page)
        }
    }

    /// Pull anonymous frames from the free stacks with a single nonblocking
    /// guard. Return (count, clean prefix). Do not mix dirty frames into a
    /// partial clean batch: bounded clearing is only needed on a clean miss.
    pub fn try_take_cached_anon(&self, out: &mut [usize], dirty_limit: usize) -> (usize, usize) {
        #[cfg(feature = "level-1")]
        {
            let _ = (out, dirty_limit);
            (0, 0)
        }
        #[cfg(not(feature = "level-1"))]
        {
            let Some(mut cache) = self.page_cache_4k.try_lock() else { return (0, 0) };
            let clean = cache.zero.pop_into(out);
            let count = if clean != 0 {
                clean
            } else {
                let limit = out.len().min(dirty_limit);
                cache.pop_dirty_into(&mut out[..limit])
            };
            drop(cache);
            if count != 0 {
                self.record_usage_alloc(UsageKind::VirtMem, count * PAGE_SIZE);
                #[cfg(feature = "profile")]
                crate::profile::record_alloc(UsageKind::VirtMem, count);
            }
            (count, clean)
        }
    }

    /// Consume only previously scrubbed pages. No allocator refill, clearing
    /// or bitmap walk while the caller is servicing an IRQ-off fault.
    pub fn take_clean_anon(&self, out: &mut [usize], block: bool) -> usize {
        #[cfg(feature = "level-1")]
        { let _ = (out, block); 0 }
        #[cfg(not(feature = "level-1"))]
        {
            let Some(mut cache) = self.page_cache_4k.try_lock() else { return 0 };
            let zero = &mut cache.zero;
            let mut n = out.len().min(zero.len);
            if block {
                // Keep aligned 16 KiB LoongArch groups contiguous, even
                // when the idle scrubber reversed the free-stack order.
                if n < 4 { return 0; }
                let start = zero.len - 4;
                let tail = &zero.pages[start..zero.len];
                let base = tail[0].min(tail[3]);
                if base & (4 * PAGE_SIZE - 1) != 0 { return 0; }
                let reverse = tail[0] > tail[3];
                for (i, slot) in out[..4].iter_mut().enumerate() {
                    let addr = base + i * PAGE_SIZE;
                    if tail[if reverse { 3 - i } else { i }] != addr { return 0; }
                    *slot = addr;
                }
                n = 4;
                zero.len = start;
            } else {
                n = zero.pop_into(out);
            }
            drop(cache);
            if n > 0 {
                self.record_usage_alloc(UsageKind::VirtMem, n * PAGE_SIZE);
                #[cfg(feature = "profile")]
                crate::profile::record_alloc(UsageKind::VirtMem, n);
            }
            n
        }
    }

    /// Pull a batch for anonymous faults under one local guard. The first
    /// returned count is the number of frames, the second the zeroed prefix.
    /// On a cold miss return the demand prefix directly. The surplus stays
    /// on the ordinary reclaimable stack, uncharged and still dirty.
    pub fn take_anon_pages(&self, out: &mut [usize]) -> (usize, usize) {
        if out.is_empty() { return (0, 0); }
        #[cfg(not(feature = "level-1"))]
        {
            let mut cache = self.page_cache_4k.lock();
            let clean = cache.zero.pop_into(out);
            let mut count = clean;
            if count == 0 && cache.general.len == 0 && cache.file.len == 0 {
                // Match the bitmap's cached subtree searches. Segments need
                // not be adjacent. Keep the cache -> bitmap lock order and
                // bound the work under both locks. Never drain on a miss.
                const RESERVE: usize = 16 * 1024 * 1024 / PAGE_SIZE;
                const SEGMENT: usize = PAGE_CACHE_REFILL;
                if let Some(mut alloc) = self.palloc.try_lock() {
                    let stack = &mut cache.general;
                    let segments = (alloc.available_pages().saturating_sub(RESERVE) / SEGMENT).min(4);
                    for _ in 0..segments {
                        let Ok(base) = alloc.alloc_pages(SEGMENT, SEGMENT * PAGE_SIZE) else { break };
                        let n = (out.len() - count).min(SEGMENT);
                        for (i, slot) in out[count..count + n].iter_mut().enumerate() {
                            *slot = base + i * PAGE_SIZE;
                        }
                        count += n;
                        // The stack started empty and holds at most four segments.
                        let end = stack.len + SEGMENT - n;
                        for (i, slot) in stack.pages[stack.len..end].iter_mut().enumerate() {
                            *slot = base + (n + i) * PAGE_SIZE;
                        }
                        stack.len = end;
                    }
                }
            }
            if count < out.len() {
                count += cache.pop_dirty_into(&mut out[count..]);
            }
            drop(cache);
            if count != 0 {
                self.record_usage_alloc(UsageKind::VirtMem, count * PAGE_SIZE);
                #[cfg(feature = "profile")]
                crate::profile::record_alloc(UsageKind::VirtMem, count);
                return (count, clean);
            }
        }
        if let Ok(addr) = self.alloc_pages(1, PAGE_SIZE, UsageKind::VirtMem) {
            out[0] = addr;
            (1, 0)
        } else {
            (0, 0)
        }
    }

    /// Pre-clear a bounded share of free physical memory at boot so early
    /// anonymous bursts and aligned 16 KiB groups avoid zeroing on demand.
    #[cfg(not(feature = "level-1"))]
    fn seed_zero_pages(&self) {
        let mut palloc = self.palloc.lock();
        let avail = palloc.available_pages();
        let count = (avail / 4).min(ZERO_CACHE_CAP) & !3;
        if count == 0 {
            return;
        }
        let Ok(base) = palloc.alloc_pages(count, 4 * PAGE_SIZE) else {
            return;
        };
        drop(palloc);
        // SAFETY: freshly allocated, exclusively owned contiguous pages.
        unsafe { core::ptr::write_bytes(base as *mut u8, 0, count * PAGE_SIZE) };
        let mut cache = self.page_cache_4k.lock();
        for i in 0..count {
            let addr = base + i * PAGE_SIZE;
            if !cache.zero.try_push(addr) {
                self.palloc.lock().dealloc_pages(addr, 1);
            }
        }
    }

    /// Convert up to eight cached frames per idle pass. Never scrub with
    /// interrupts disabled or publish a partially initialized user page.
    pub fn prezero_idle(&self) {
        self.prezero(false);
    }

    /// A busy task may have no idle passes between two allocation bursts.
    /// Only replenish a nearly empty cache from detached general frames.
    pub fn prezero_after_fault(&self) {
        self.prezero(true);
    }

    fn prezero(&self, low_only: bool) {
        #[cfg(feature = "level-1")]
        let _ = low_only;
        #[cfg(not(feature = "level-1"))]
        {
            let mut batch = [0usize; 8];
            let n = {
                let mut cache = self.page_cache_4k.lock();
                if low_only && cache.zero.len >= 4 { return; }
                let n = batch.len().min(ZERO_CACHE_CAP - cache.zero.len).min(cache.general.len);
                for slot in &mut batch[..n] {
                    *slot = cache.general.pop().unwrap();
                }
                n
            };
            if n == 0 { return; }
            for &addr in &batch[..n] {
                // SAFETY: the frames are detached from all allocation lists.
                #[cfg(target_pointer_width = "64")]
                unsafe { page_table_multiarch::zero_page_4k(addr as *mut u8) };
                #[cfg(not(target_pointer_width = "64"))]
                unsafe { core::ptr::write_bytes(addr as *mut u8, 0, PAGE_SIZE) };
            }
            let mut cache = self.page_cache_4k.lock();
            for &addr in &batch[..n] {
                if !cache.zero.try_push(addr) && !cache.general.try_push(addr) {
                    self.palloc.lock().dealloc_pages(addr, 1);
                }
            }
        }
    }

    /// Reserve a physically splittable aligned run without dipping into
    /// the free-page watermark. Speculation must never trigger a cache drain.
    pub fn try_anon_run(&self, pages: usize, reserve: usize) -> Option<usize> {
        #[cfg(feature = "level-1")]
        { let _ = (pages, reserve); None }
        #[cfg(not(feature = "level-1"))]
        {
            if !pages.is_power_of_two() { return None; }
            let bytes = pages.checked_mul(PAGE_SIZE)?;
            let mut alloc = self.palloc.lock();
            if alloc.available_pages() < pages.checked_add(reserve)? { return None; }
            let addr = alloc.alloc_pages(pages, bytes).ok()?;
            drop(alloc);
            self.record_usage_alloc(UsageKind::VirtMem, bytes);
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(UsageKind::VirtMem, pages);
            Some(addr)
        }
    }

    /// Allocates contiguous pages starting from the given address.
    ///
    /// It allocates `num_pages` pages from the page allocator starting from the
    /// given address.
    ///
    /// `align_pow2` must be a power of 2, and the returned region bound will be
    /// aligned to it.
    pub fn alloc_pages_at(
        &self,
        start: usize,
        num_pages: usize,
        align_pow2: usize,
        kind: UsageKind,
    ) -> AllocResult<usize> {
        #[cfg(feature = "level-1")]
        {
            let _ = (start, num_pages, align_pow2, kind);
            unimplemented!("level-1 allocator does not support alloc_pages_at")
        }
        #[cfg(not(feature = "level-1"))]
        {
            let attempt = self.palloc.lock().alloc_pages_at(start, num_pages, align_pow2);
            let addr = match attempt {
                Ok(addr) => addr,
                Err(_) => {
                    let mut cache = self.page_cache_4k.lock();
                    let mut palloc = self.palloc.lock();
                    let len = cache.len();
                    cache.drain_to(&mut palloc, len);
                    palloc.alloc_pages_at(start, num_pages, align_pow2)?
                }
            };
            if !matches!(kind, UsageKind::RustHeap) {
                self.record_usage_alloc(kind, num_pages * PAGE_SIZE);
            }
            #[cfg(feature = "profile")]
            crate::profile::record_alloc(kind, num_pages);
            Ok(addr)
        }
    }

    /// Gives back the allocated pages starts from `pos` to the page allocator.
    ///
    /// The pages should be allocated by [`alloc_pages`], and `align_pow2`
    /// should be the same as the one used in [`alloc_pages`]. Otherwise, the
    /// behavior is undefined.
    pub fn dealloc_pages(&self, pos: usize, num_pages: usize, kind: UsageKind) {
        self.record_usage_dealloc(kind, num_pages * PAGE_SIZE);
        #[cfg(feature = "profile")]
        crate::profile::record_dealloc(kind, num_pages);
        #[cfg(feature = "level-1")]
        {
            // single-level allocator: deallocate to the byte allocator.
            let mut balloc = self.balloc.lock();
            let layout = Layout::from_size_align(num_pages * PAGE_SIZE, PAGE_SIZE).unwrap();
            let ptr = NonNull::new(pos as *mut u8).unwrap();
            balloc.dealloc(ptr, layout);
        }
        #[cfg(not(feature = "level-1"))]
        {
            if num_pages == 1 {
                let mut cache = self.page_cache_4k.lock();
                if cache.try_push(pos, kind) {
                    return;
                }
                let mut palloc = self.palloc.lock();
                cache.drain_overflow(&mut palloc);
                let pushed = cache.try_push(pos, kind);
                debug_assert!(pushed);
            } else {
                self.palloc.lock().dealloc_pages(pos, num_pages);
            }
        }
    }

    /// Returns a batch of single 4K pages back to the allocator under one cache lock.
    pub fn dealloc_pages_4k_batch(&self, addrs: &[usize], kind: UsageKind) {
        let num_pages = addrs.len();
        if num_pages == 0 {
            return;
        }
        self.record_usage_dealloc(kind, num_pages * PAGE_SIZE);
        #[cfg(feature = "profile")]
        crate::profile::record_dealloc(kind, num_pages);
        #[cfg(feature = "level-1")]
        {
            let mut balloc = self.balloc.lock();
            let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
            for &pos in addrs {
                let ptr = NonNull::new(pos as *mut u8).unwrap();
                balloc.dealloc(ptr, layout);
            }
        }
        #[cfg(not(feature = "level-1"))]
        {
            let mut cache = self.page_cache_4k.lock();
            // Preserve the same LIFO order and reserve policy. Fall back
            // to the per-frame drain path if the entire batch cannot fit.
            if !matches!(kind, UsageKind::PageCache) {
                // Preserve push order and the exact overflow boundary. A
                // fragmented stack can drain fewer than the requested pages.
                let mut pending = addrs;
                loop {
                    let stack = &mut cache.general;
                    let count = pending.len().min(PAGE_CACHE_CAP - stack.len);
                    let end = stack.len + count;
                    stack.pages[stack.len..end].copy_from_slice(&pending[..count]);
                    stack.len = end;
                    if count == pending.len() {
                        return;
                    }
                    pending = &pending[count..];
                    cache.drain_overflow(&mut self.palloc.lock());
                }
            }
            for &pos in addrs {
                if !cache.try_push(pos, kind) {
                    let mut palloc = self.palloc.lock();
                    cache.drain_overflow(&mut palloc);
                    let pushed = cache.try_push(pos, kind);
                    debug_assert!(pushed);
                }
            }
        }
    }

    /// Returns the number of allocated bytes in the byte allocator.
    pub fn used_bytes(&self) -> usize {
        self.balloc.lock().used_bytes()
    }

    /// Returns the number of available bytes in the byte allocator.
    pub fn available_bytes(&self) -> usize {
        self.balloc.lock().available_bytes()
    }

    /// Returns the number of allocated pages in the page allocator.
    pub fn used_pages(&self) -> usize {
        #[cfg(feature = "level-1")]
        {
            self.used_bytes().div_ceil(PAGE_SIZE)
        }
        #[cfg(not(feature = "level-1"))]
        {
            self.palloc.lock().used_pages()
        }
    }

    /// Returns the number of available pages in the page allocator.
    pub fn available_pages(&self) -> usize {
        #[cfg(feature = "level-1")]
        {
            self.available_bytes().div_ceil(PAGE_SIZE)
        }
        #[cfg(not(feature = "level-1"))]
        {
            let cached = self.page_cache_4k.lock().len();
            self.palloc.lock().available_pages() + cached
        }
    }

    /// Returns the usage statistics of the allocator.
    pub fn usages(&self) -> Usages {
        let mut counts = [0; UsageKind::VARIANTS.len()];
        for (dst, src) in counts.iter_mut().zip(self.usages.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        Usages(counts)
    }
}

/// Returns the reference to the global allocator.
pub fn global_allocator() -> &'static GlobalAllocator {
    &GLOBAL_ALLOCATOR
}

#[cfg(all(target_os = "none", not(test), not(feature = "tracking")))]
pub(super) fn release_byte_batch(bufs: &mut [alloc::vec::Vec<u8>]) {
    use core::mem::{ManuallyDrop, take};

    // Bound the time spent with local interrupts disabled. Do not call
    // Vec's destructor or run arbitrary iterator code with balloc held.
    for batch in bufs.chunks_mut(16) {
        let mut bytes = 0;
        let mut heap = GLOBAL_ALLOCATOR.balloc.lock();
        for slot in batch {
            let mut buf = ManuallyDrop::new(take(slot));
            let cap = buf.capacity();
            if cap == 0 {
                continue;
            }
            // Vec<u8> uses Global, registered above, and has no element
            // destructors. Its allocation layout uses capacity, not length.
            let layout = Layout::array::<u8>(cap).unwrap();
            let ptr = NonNull::new(buf.as_mut_ptr()).unwrap();
            heap.dealloc(ptr, layout);
            bytes += cap;
        }
        GLOBAL_ALLOCATOR.record_usage_dealloc(UsageKind::RustHeap, bytes);
    }
}

/// Initializes the global allocator with the given memory region.
///
/// Note that the memory region bounds are just numbers, and the allocator
/// does not actually access the region. Users should ensure that the region
/// is valid and not being used by others, so that the allocated memory is also
/// valid.
///
/// This function should be called only once, and before any allocation.
///
/// # Arguments
///
/// - `start_vaddr`: The starting virtual address of the memory region.
/// - `size`: The size of the memory region in bytes.
pub fn global_init(start_vaddr: usize, size: usize) {
    debug!(
        "initialize global allocator at: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.init(start_vaddr, size);
}

/// Add the given memory region to the global allocator.
///
/// Users should ensure that the region is valid and not being used by others,
/// so that the allocated memory is also valid.
///
/// It's similar to [`global_init`], but can be called multiple times.
///
/// # Arguments
///
/// - `start_vaddr`: The starting virtual address of the memory region.
/// - `size`: The size of the memory region in bytes.
pub fn global_add_memory(start_vaddr: usize, size: usize) -> AllocResult {
    debug!(
        "add a memory region to global allocator: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.add_memory(start_vaddr, size)
}

unsafe impl GlobalAlloc for GlobalAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let inner = move || {
            if let Ok(ptr) = GlobalAllocator::alloc(self, layout) {
                ptr.as_ptr()
            } else {
                alloc::alloc::handle_alloc_error(layout)
            }
        };

        #[cfg(feature = "tracking")]
        {
            crate::tracking::with_state(|state| match state {
                None => inner(),
                Some(state) => {
                    let ptr = inner();
                    let generation = state.generation;
                    state.generation += 1;
                    state.map.insert(
                        ptr as usize,
                        crate::tracking::AllocationInfo {
                            layout,
                            backtrace: axbacktrace::Backtrace::capture(),
                            generation,
                        },
                    );
                    ptr
                }
            })
        }

        #[cfg(not(feature = "tracking"))]
        inner()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let ptr = NonNull::new(ptr).expect("dealloc null ptr");
        let inner = || GlobalAllocator::dealloc(self, ptr, layout);

        #[cfg(feature = "tracking")]
        crate::tracking::with_state(|state| match state {
            None => inner(),
            Some(state) => {
                let address = ptr.as_ptr() as usize;
                state.map.remove(&address);
                inner()
            }
        });

        #[cfg(not(feature = "tracking"))]
        inner();
    }
}
