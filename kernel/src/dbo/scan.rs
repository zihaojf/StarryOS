//! One bounded, negative scan result per address space. The result is not
//! transferable to a different search or to a different mapping. Never
//! cache a pointer to a user page or the position of a matching byte.
use alloc::vec::Vec;
use axhal::paging::MappingFlags as Perm;
use memory_addr::VirtAddr;

use super::{AddrSpace, Backend, LIMIT, Memory, PAGE, SCAN_LIMIT};

#[derive(Copy, Clone, PartialEq, Eq)]
enum Test {
    ZeroOr(u8),
    #[cfg(target_arch = "riscv64")]
    Carry(u8),
}

pub(crate) struct Proof {
    pub(crate) start: usize,
    // Pin complete pages but never extend the verified negative interval
    // past the last actually checked word in its final page.
    checked_end: usize,
    test: Test,
    tile: Option<super::trace::Tile>,
    pub(crate) frames: Vec<usize>,
    pub(super) retries: u8,
}

impl Proof {
    fn end(&self) -> usize {
        self.checked_end
    }

    pub(crate) fn intersects(&self, start: usize, end: usize) -> bool {
        start < self.start + self.frames.len() * PAGE && self.start < end
    }
}

impl Drop for Proof {
    fn drop(&mut self) {
        for &frame in &self.frames {
            AddrSpace::release_tx_frame(frame.into());
        }
    }
}

impl Memory<'_> {
    pub(super) fn scan(&mut self, addr: usize, len: usize, other: Option<u8>) -> usize {
        self.scan_checked(addr, len, Test::ZeroOr(other.unwrap_or(0)), None)
    }

    #[cfg(target_arch = "riscv64")]
    pub(super) fn scan_carry(&mut self, addr: usize, len: usize, other: u8) -> usize {
        self.scan_checked(addr, len, Test::Carry(other), None)
    }

    fn scan_raw(&self, addr: usize, len: usize, test: Test) -> usize {
        if len == 0 {
            return 0;
        }
        // The slice passed by walk is entirely inside one physical page.
        // Adjacent private pages can map the exact same immutable bytes.
        // The last visit must have consumed its full slice or walk stopped.
        // This proof is local to a single interrupt, never carried over.
        let mut prior = (0usize, 0usize);
        let mut duplicate = |words: &[usize]| {
            let p = words.as_ptr() as usize;
            let known = prior.0 == p && prior.1 >= words.len();
            prior = (p, words.len());
            known
        };
        #[cfg(target_arch = "loongarch64")]
        {
            let Test::ZeroOr(byte) = test;
            self.walk(addr, len, |words| {
                if duplicate(words) {
                    words.len() * 8
                } else {
                    super::la::scan(words, byte)
                }
            })
        }
        #[cfg(target_arch = "riscv64")]
        {
            // Do not require Zbb. Carry-based probes may stop even without
            // a matching byte. Preserve that exact predicate at word granularity.
            let byte = match test {
                Test::ZeroOr(b) | Test::Carry(b) => b,
            };
            let pattern = usize::from_ne_bytes([byte; 8]);
            let nonzero =
                |x: usize| x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 == 0;
            let carry = |x: usize| x.wrapping_add(0x7efe_fefe_fefe_feff) ^ x;
            self.walk(addr, len, |words| {
                if duplicate(words) {
                    return words.len() * 8;
                }
                let pass = |x: usize| match test {
                    Test::ZeroOr(0) => nonzero(x),
                    Test::ZeroOr(_) => nonzero(x) && nonzero(x ^ pattern),
                    Test::Carry(_) => {
                        ((carry(x) & carry(x ^ pattern)) | 0x7efe_fefe_fefe_feff) == usize::MAX
                    }
                };
                super::runs::accepted(words, pass) * 8
            })
        }
    }

    // Single private VMA. The page-table verifier also checks every
    // physical frame, the 4 KiB granularity and lack of write permission.
    fn private_range(&self, addr: usize, len: usize) -> bool {
        self.space
            .find_area(VirtAddr::from(addr))
            .is_some_and(|area| {
                area.flags().contains(Perm::USER | Perm::READ)
                    && !area
                        .flags()
                        .intersects(Perm::EXECUTE | Perm::DEVICE | Perm::UNCACHED)
                    && matches!(area.backend(), Backend::Cow(c) if c.is_anonymous())
                    && area.end().as_usize() - addr >= len
            })
    }

    fn scan_checked(
        &mut self,
        addr: usize,
        len: usize,
        test: Test,
        tile: Option<&super::trace::Tile>,
    ) -> usize {
        let scan = |mem: &Self, p, n| {
            if let Some(t) = tile {
                if n == 0 {
                    return 0;
                }
                let mut pat = super::trace::WordPattern::at(t, p);
                mem.walk(p, n, |words| pat.consume(words))
            } else {
                mem.scan_raw(p, n, test)
            }
        };
        #[cfg(target_arch = "loongarch64")]
        if !self.vector {
            return 0;
        }
        let len = len.min(SCAN_LIMIT) & !7;
        let Some(end) = addr.checked_add(len) else {
            return 0;
        };
        if addr & 7 != 0 || len < 8 {
            return 0;
        }
        self.scanned = true;
        // Scalar scans on RV64 hold IRQ exclusion longer per word.
        // Keep new work smaller than the discovery period on short loops
        // and leave enough time to establish a bounded COW proof.
        let fresh = if cfg!(target_arch = "riscv64") {
            LIMIT / 2
        } else {
            LIMIT
        };
        if !self.exclusive {
            return scan(self, addr, len.min(fresh));
        }

        // The proof can span several batches. Only the *verified* range
        // can exceed LIMIT. Bound all fresh reads per interrupt.
        let mut budget = fresh.min(len);
        let mut at = addr;
        let mut previous = None;
        if let Some(proof) = self.space.scan_proof.as_ref()
            && proof.test == test
            && proof.tile.as_ref() == tile
            && proof.start < end
            && addr <= proof.end().saturating_add(2 * PAGE)
            && proof.start.saturating_sub(addr) < budget
        {
            let start = proof.start;
            let stop = proof.end();
            if self.private_range(start, stop - start) && self.space.check_scan_frames() {
                let prefix = start.saturating_sub(addr);
                let done = scan(self, addr, prefix);
                if done != prefix {
                    return done;
                }
                budget -= prefix;
                let gap = addr.saturating_sub(stop);
                // Verify any gap before the new start. Charge it against
                // this interrupt's read budget, never against loop progress.
                if gap <= budget && scan(self, stop, gap) == gap {
                    budget -= gap;
                    at = stop.clamp(addr, end);
                    previous = Some((start, stop));
                }
            } else {
                self.space.scan_proof = None;
            }
        }
        let done = scan(self, at, budget.min(end - at));
        let new_end = at + done;
        let mut first = addr.next_multiple_of(PAGE);
        // Leave a mutable edge outside the snapshot. One change in a short
        // tail should not discard a long verified prefix.
        let last = if tile.is_some() {
            new_end & !(PAGE - 1)
        } else {
            new_end.next_multiple_of(PAGE)
        };
        if let Some((start, stop)) = previous {
            first = start.min(first);
            if new_end < stop
                || ((new_end == stop || (tile.is_some() && last == stop)) && first == start)
            {
                return new_end - addr;
            }
        }
        let bytes = last.saturating_sub(first);
        if bytes >= 4 * PAGE && bytes <= SCAN_LIMIT && self.private_range(first, bytes) {
            let mut proof = Proof {
                start: first,
                checked_end: new_end.min(last),
                test,
                tile: tile.copied(),
                frames: Vec::new(),
                retries: 0,
            };
            if proof.frames.try_reserve_exact(bytes / PAGE).is_ok() {
                let mut ok = true;
                for p in (first..last).step_by(LIMIT) {
                    let count = (last - p).min(LIMIT);
                    // stage_tx_pages takes an empty batch and transfers
                    // ownership of every pinned frame even on a short result.
                    let mut batch = Vec::new();
                    if batch.try_reserve_exact(count / PAGE).is_err() {
                        ok = false;
                        break;
                    }
                    let n = self.space.stage_tx_pages(p, count, &mut batch);
                    proof.frames.append(&mut batch);
                    if n != count {
                        ok = false;
                        break;
                    }
                }
                if ok && proof.frames.len() == bytes / PAGE {
                    self.space.scan_proof = Some(proof);
                }
            }
        }
        new_end - addr
    }
}

impl super::trace::Stream for Memory<'_> {
    fn verified(&mut self, addr: usize, len: usize, tile: &super::trace::Tile) -> usize {
        // Trace formation has already verified two whole periods. Check
        // this partial word independently to keep the trait self-contained.
        let lead = addr.wrapping_neg() & 7;
        if lead > len || addr.checked_add(len).is_none() {
            return 0;
        }
        if lead != 0 {
            let Some(w) = self.read_word(addr & !7) else {
                return 0;
            };
            let b = w.to_ne_bytes();
            for j in 0..lead {
                if b[8 - lead + j] != tile.data[(addr + j) % tile.len] {
                    return 0;
                }
            }
        }
        lead + self.scan_checked(addr + lead, len - lead, Test::ZeroOr(0), Some(tile))
    }
}
