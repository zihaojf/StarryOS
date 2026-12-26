//! A validated block of interleaved 64-bit loads and wrapping additions.
//! Keep the restart logic identical on RV64 (including C) and LA64.

#[derive(Clone, Copy, Debug)]
pub(super) struct Block {
    pub head: usize,
    pub words: usize,
    pub pair: usize, // 4-byte load + 2/4-byte addition
    pub ptr: usize,
    pub bound: usize,
    pub acc: usize,
    pub sum: usize,
    pub tmp: usize,
}

impl Block {
    pub fn execute(
        self,
        index: usize,
        regs: &mut [usize; 32],
        mem: &mut super::Memory<'_>,
    ) -> Option<usize> {
        let Self {
            head,
            words,
            pair,
            ptr,
            bound,
            acc,
            sum,
            tmp,
        } = self;
        let step = words * 8;
        // At the pointer increment or the branch the previous block has already been accumulated.
        // Otherwise retain the interrupted block's live partial sum and, if
        // stopped between LD.D and ADD.D, its pending operand. Never reload it.
        let cur = regs[ptr].checked_add(if index == words * 2 { step } else { 0 })?;
        let limit = regs[bound];
        if cur & 7 != 0 || cur > limit {
            return None;
        }
        let index = if index >= words * 2 { 0 } else { index };
        let mut pending = if index == 0 { 0 } else { regs[sum] };
        if index != 0 && index & 1 == 0 {
            pending = pending.wrapping_add(regs[tmp]);
        }
        let start = cur.checked_sub(step)?;
        let loaded = if index == 0 { 0 } else { 1 + index / 2 };
        let from = start + loaded * 8;
        let end = limit - (limit - cur) % step;
        let (done, value) = mem.sum64(from, end - from);
        if done > end - from || done & 7 != 0 {
            return None;
        }

        // A page or work budget may truncate the batch in the middle of a
        // block. Reconstruct both scratch registers from the final block and
        // resume just before its next load (or after its closing branch).
        let stop = from + done;
        if stop - start < step * 2 {
            return None; // scratch reconstruction must only use newly read data
        }
        let rem = (stop - start) % step;
        let next_ptr = (stop - rem).checked_add(step)?;
        let size = if rem == 0 { step } else { rem };
        let (n, last) = mem.sum64(stop - size, size);
        if n != size {
            return None;
        }
        // Only the first load targets sum. At rem == 8, tmp still holds the
        // last word of the previous completed block.
        let last_tmp = mem.read_word(stop - if rem == 8 { 16 } else { 8 })?;
        let mut total = regs[acc].wrapping_add(pending).wrapping_add(value);
        let next = if rem != 0 {
            total = total.wrapping_sub(last);
            head + 4 + (rem / 8 - 1) * pair
        } else if next_ptr <= limit {
            head
        } else {
            head + words * pair + 8
        };
        regs[sum] = last;
        regs[tmp] = last_tmp;
        regs[ptr] = next_ptr;
        regs[acc] = total;
        Some(next)
    }
}
