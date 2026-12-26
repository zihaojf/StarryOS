//! One exact decoded block per address space. The original RX pages may
//! disappear, be remapped or change between interrupts. Never store their
//! pointers. Check the current permissions and bytes on every reuse.
use alloc::vec::Vec;

use super::{Memory, PAGE, reduce::Block};

pub(crate) struct Cache {
    block: Block,
    image: Vec<usize>,
}

impl Block {
    #[inline]
    fn bytes(self) -> usize {
        self.words * self.pair + 8
    }

    // Every load has four bytes and every addition has the same width.
    // Reject the middle of a noncompressed instruction, even on RV64C.
    fn position(self, pc: usize) -> Option<usize> {
        let pos = pc.checked_sub(self.head)?;
        if pos >= self.bytes() {
            return None;
        }
        if pos == 0 {
            return Some(0);
        }
        if pos == self.bytes() - 4 {
            return Some(self.words * 2 + 1);
        }
        if pos == self.bytes() - 8 {
            return Some(self.words * 2);
        }
        let offset = pos.checked_sub(4)?;
        let extra = match offset % self.pair {
            0 => 1,
            4 => 2,
            _ => return None,
        };
        let i = offset / self.pair * 2 + extra;
        (i < self.words * 2).then_some(i)
    }

    fn visit(
        self,
        mem: &Memory<'_>,
        current: Option<(usize, &[u8; PAGE])>,
        mut visit: impl FnMut(&[usize]) -> Option<()>,
    ) -> Option<()> {
        let mut addr = self.head & !7;
        let last = self.head.checked_add(self.bytes())?.checked_add(7)? & !7;
        while addr < last {
            let offset = addr & (PAGE - 1);
            // The interrupt handler has already verified the current RX
            // page under the same address-space lock. Never reuse it for
            // an adjacent virtual page, even if both frames alias.
            let code = match current {
                Some((base, bytes)) if base == addr - offset => bytes,
                _ => mem.rx_page(addr - offset)?,
            };
            let n = (last - addr).min(PAGE - offset);
            // SAFETY: RX pages are 4 KiB aligned and both ends were
            // rounded outwards to word boundaries inside the same pages.
            // The extra bytes can only cause conservative cache misses.
            let src = unsafe {
                core::slice::from_raw_parts(code.as_ptr().add(offset).cast::<usize>(), n / 8)
            };
            visit(src)?;
            addr += n;
        }
        Some(())
    }
}

impl Cache {
    pub(super) fn capture(block: Block, mem: &Memory<'_>) -> Option<Self> {
        let mut image = Vec::new();
        image.try_reserve_exact(block.bytes() / 8 + 2).ok()?;
        block.visit(mem, None, |src| {
            image.extend_from_slice(src);
            Some(())
        })?;
        Some(Self { block, image })
    }

    pub(super) fn lookup(
        &self,
        pc: usize,
        mem: &Memory<'_>,
        code: &[u8; PAGE],
    ) -> Option<(Block, usize)> {
        let pos = self.block.position(pc)?;
        let mut at = 0;
        self.block
            .visit(mem, Some((pc & !(PAGE - 1), code)), |src| {
                let end = at + src.len();
                let expected = self.image.get(at..end)?;
                // Compare every byte including the rounded tail. Check eight
                // native words per iteration on immutable, aligned slices.
                let mut a = expected.chunks_exact(8);
                let mut b = src.chunks_exact(8);
                for (x, y) in a.by_ref().zip(b.by_ref()) {
                    if x[0] != y[0]
                        || x[1] != y[1]
                        || x[2] != y[2]
                        || x[3] != y[3]
                        || x[4] != y[4]
                        || x[5] != y[5]
                        || x[6] != y[6]
                        || x[7] != y[7]
                    {
                        return None;
                    }
                }
                at = end;
                (a.remainder() == b.remainder()).then_some(())
            })?;
        (at == self.image.len()).then_some((self.block, pos))
    }
}
