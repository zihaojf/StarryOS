//! Recognize scalar, unrolled, unsigned 64-bit reductions on LoongArch.
//! Validate every instruction, then fold a prefix using modular arithmetic.
//! The caller must keep source memory stable for the duration of this call.

const LD_D: u32 = 0x28c0_0000;
const ADD_D: u32 = 0x0010_8000;
const ADDI_D: u32 = 0x02c0_0000;
const BGEU: u32 = 0x6c00_0000;

pub(super) fn run(
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut super::Memory<'_>,
) -> Option<usize> {
    if pc & 3 != 0 {
        return None;
    }
    let page = pc & !4095;
    let pos = (pc & 4095) / 4;
    let fetch = |i: usize| {
        let j = i * 4;
        u32::from_le_bytes([code[j], code[j + 1], code[j + 2], code[j + 3]])
    };
    let mut tail = pos;
    let branch = loop {
        if tail >= 1024 || tail - pos > 511 {
            return None;
        }
        let op = fetch(tail);
        if op & 0xfc00_0000 == BGEU {
            break op;
        }
        if !matches!(op & 0xffc0_0000, LD_D | ADDI_D) && op & 0xffff_8000 != ADD_D {
            return None;
        }
        tail += 1;
    };
    // An N-word block uses (2N - 1) loads/adds, one accumulation,
    // a signed 12-bit increment of 8N, and BGEU bound, ptr, head.
    let distance = -i32::from((branch >> 10) as i16);
    if !(5..=511).contains(&distance) || distance & 1 == 0 {
        return None;
    }
    let head = tail.checked_sub(distance as usize)?;
    if pos < head {
        return None;
    }
    let words = distance as usize / 2;
    let step = words * 8;
    let rd = |op: u32| (op & 31) as usize;
    let ptr = rd(branch);
    let bound = rd(branch >> 5);
    // A long unrolled block is expensive to validate on an arbitrary IRQ.
    // Charge a conservative 40 guest instructions per input instruction
    // for decoding and restart bookkeeping. If there is too little work
    // left, let the original code finish without a follow-up interrupt.
    const DECODE_COST: usize = 40;
    if regs[bound].saturating_sub(regs[ptr]) / step < DECODE_COST {
        return None;
    }
    let sum = rd(fetch(head));
    let tmp = rd(fetch(head + 1));
    let acc = rd(fetch(tail - 2));
    let mut used = 1u32; // exclude r0
    for r in [ptr, bound, sum, tmp, acc] {
        if used & (1 << r) != 0 {
            return None;
        }
        used |= 1 << r;
    }

    let add = |dst: usize, src: usize| ADD_D | dst as u32 * 33 | (src as u32) << 10;
    let load = |dst: usize, off: usize| {
        LD_D | ((4096 - off) as u32) << 10 | (ptr as u32) << 5 | dst as u32
    };
    if fetch(tail - 1) != ADDI_D | (step as u32) << 10 | ptr as u32 * 33
        || fetch(tail - 2) != add(acc, sum)
        || fetch(head) != load(sum, step)
    {
        return None;
    }
    for i in 1..words {
        if fetch(head + 2 * i - 1) != load(tmp, step - i * 8)
            || fetch(head + 2 * i) != add(sum, tmp)
        {
            return None;
        }
    }

    // At ADDI.D or BGEU the previous block has already been accumulated.
    // Otherwise retain the interrupted block's live partial sum and, if
    // stopped between LD.D and ADD.D, its pending operand. Never reload it.
    let cur = regs[ptr].checked_add(if pos == tail - 1 { step } else { 0 })?;
    let limit = regs[bound];
    if cur & 7 != 0 || cur > limit {
        return None;
    }
    let index = if pos >= tail - 1 { 0 } else { pos - head };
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
        head + 2 * (rem / 8) - 1
    } else if next_ptr <= limit {
        head
    } else {
        tail + 1
    };
    let resume = page.checked_add(next * 4)?;
    regs[sum] = last;
    regs[tmp] = last_tmp;
    regs[ptr] = next_ptr;
    regs[acc] = total;
    Some(resume)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: usize = 0x8100;
    const BASE: usize = 0x10000;

    fn code() -> [u8; 4096] {
        // Four words per block. r5 is the end of the current block,
        // r6 bounds the loop, r7/r8 are scratch, r9 accumulates.
        let mut c = [0; 4096];
        let ops = [
            0x28ff80a7u32,
            0x28ffa0a8,
            0x0010a0e7,
            0x28ffc0a8,
            0x0010a0e7,
            0x28ffe0a8,
            0x0010a0e7,
            0x00109d29,
            0x02c080a5,
            0x6fffdcc5,
        ];
        for (op, dest) in ops.into_iter().zip(c[PC & 4095..].chunks_exact_mut(4)) {
            dest.copy_from_slice(&op.to_le_bytes());
        }
        c
    }

    #[test]
    fn reduction_registers_match_scalar_at_all_interrupts_and_stops() {
        let page = code();
        let mut bytes = [0; 1536];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i * 41 + 217) as u8;
        }
        for pos in 0..10 {
            for len in (96..=160).step_by(8).chain([1536]) {
                let mut regs = core::array::from_fn(|i| usize::MAX - 17 * i);
                regs[0] = 0;
                regs[5] = BASE + if pos == 9 { 64 } else { 32 };
                regs[6] = BASE + bytes.len() + 9;
                let mut expected = regs;
                let mut mem = super::super::Memory::new(BASE, &mut bytes[..len]);
                let next = run(&page, PC + pos * 4, &mut regs, &mut mem).unwrap();
                let mut ip = pos;
                for _ in 0..=480 {
                    let offset = expected[5] - BASE - 32;
                    match ip {
                        0 | 1 | 3 | 5 => {
                            let addr = offset + ip.div_ceil(2) * 8;
                            let v = usize::from_le_bytes(bytes[addr..addr + 8].try_into().unwrap());
                            expected[if ip == 0 { 7 } else { 8 }] = v;
                        }
                        2 | 4 | 6 => expected[7] = expected[7].wrapping_add(expected[8]),
                        7 => expected[9] = expected[9].wrapping_add(expected[7]),
                        8 => expected[5] += 32,
                        9 => {}
                        _ => panic!("ran past exit"),
                    }
                    ip = if ip == 9 && expected[6] >= expected[5] {
                        0
                    } else {
                        ip + 1
                    };
                    if next == PC + ip * 4 && regs[5] == expected[5] {
                        break;
                    }
                }
                assert_eq!(next, PC + ip * 4);
                assert_eq!(regs, expected, "pos={pos} len={len}");
            }
        }
    }

    #[test]
    fn decline_unprofitable_reduction() {
        let mut bytes = [0; 320];
        let mut mem = super::super::Memory::new(BASE, &mut bytes);
        let mut regs = [0; 32];
        regs[5] = BASE + 32;
        regs[6] = BASE + 320;
        let saved = regs;
        assert!(run(&code(), PC, &mut regs, &mut mem).is_none());
        assert_eq!(regs, saved);
    }

    #[test]
    fn malformed_reductions_leave_registers_intact() {
        let mut bytes = [0; 1536];
        let mut mem = super::super::Memory::new(BASE, &mut bytes);
        let mut regs = [0; 32];
        regs[5] = BASE + 32;
        regs[6] = BASE + 1536;
        let saved = regs;
        for i in 0..10 {
            let mut c = code();
            c[(PC & 4095) + 4 * i + 1] ^= 0x20;
            assert!(run(&c, PC, &mut regs, &mut mem).is_none());
            assert_eq!(saved, regs);
        }
    }
}
