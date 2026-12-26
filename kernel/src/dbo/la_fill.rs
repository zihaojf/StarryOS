//! Fuse an interrupted, constant-byte, ascending sequence of LoongArch stores.
//! The back edge defines the loop; no symbol, image or PC identities are used.

const BNE: u32 = 0x5c00_0000;
const ADDI_D: u32 = 0x02c0_0000;
const ST_D: u32 = 0x29c0_0000;
const STPTR_D: u32 = 0x2700_0000;
const MAX_STORES: usize = 32;

#[inline]
pub(super) fn run(
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut super::Memory<'_>,
) -> Option<usize> {
    execute(code, pc, regs, |addr, len, byte, step| {
        mem.fill(addr, len, byte, step)
    })
}

fn execute(
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    fill: impl FnOnce(usize, usize, u8, usize) -> usize,
) -> Option<usize> {
    if pc & 3 != 0 {
        return None;
    }
    let pos = (pc & 4095) / 4;
    let fetch = |i: usize| {
        let j = i * 4;
        u32::from_le_bytes([code[j], code[j + 1], code[j + 2], code[j + 3]])
    };
    // Stop at the first branch or non-store/non-increment instruction. Both
    // ends and all instructions must be on the same immutable executable page.
    let mut tail = pos;
    let branch = loop {
        if tail >= 1024 || tail - pos > MAX_STORES + 1 {
            return None;
        }
        let op = fetch(tail);
        if op & 0xfc00_0000 == BNE {
            break op;
        }
        if !matches!(op & 0xffc0_0000, ST_D | ADDI_D) && op & 0xff00_0000 != STPTR_D {
            return None;
        }
        tail += 1;
    };
    let distance = -i32::from((branch >> 10) as i16);
    if !(2..=MAX_STORES as i32 + 1).contains(&distance) {
        return None;
    }
    let head = tail.checked_sub(distance as usize)?;
    if pos < head {
        return None;
    }

    let step = (tail - head - 1) * 8;
    let inc = fetch(tail - 1);
    let ptr = (inc & 31) as usize;
    // ADDI.D ptr, ptr, step; BNE ptr, limit, head (either operand order).
    if ptr == 0 || inc != ADDI_D | (step as u32) << 10 | (ptr as u32) * 33 {
        return None;
    }
    let a = (branch & 31) as usize;
    let b = ((branch >> 5) & 31) as usize;
    if a == b || (a != ptr && b != ptr) {
        return None;
    }
    let limit = a ^ b ^ ptr;
    let src = (fetch(head) & 31) as usize;
    if limit == 0 || src == ptr || src == limit {
        return None;
    }
    let word = if src == 0 { 0 } else { regs[src] };
    let byte = word as u8;
    if word != u64::from_ne_bytes([byte; 8]) as usize {
        return None;
    }
    // Exact encodings validate width, displacement, base, source and order.
    let operands = ((ptr as u32) << 5) | src as u32;
    for i in head..tail - 1 {
        let off = ((i - head) * 8) as u32;
        let op = fetch(i);
        if op != ST_D | (off << 10) | operands && op != STPTR_D | (off << 8) | operands {
            return None;
        }
    }

    // At ADDI all stores are done. At BNE the base has already advanced.
    // For a mid-body interruption preserve the store index across the batch:
    // finish this iteration's suffix and the same prefix of the last one.
    let base = regs[ptr].checked_add(if pos == tail - 1 { step } else { 0 })?;
    let skip = if pos < tail - 1 { (pos - head) * 8 } else { 0 };
    let span = regs[limit].checked_sub(base)?;
    if base & 7 != 0 || span % step != 0 {
        return None;
    }
    let len = span.checked_sub(skip)?;
    if len < step {
        return None;
    }
    let resume = if skip == 0 {
        (pc & !4095) + head * 4
    } else {
        pc
    };
    let exit = (pc & !4095).checked_add((tail + 1) * 4)?;
    // fill only commits complete strides within len. No fallible operations
    // after a store. All computed addresses are bounded by regs[limit].
    let done = fill(base + skip, len, byte, step);
    if done == 0 {
        return None;
    }
    regs[ptr] = base + done;
    Some(if done == span { exit } else { resume })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: usize = 0x1000;
    const START: usize = 0x5000;
    const STRIDE: usize = 24;

    fn code() -> [u8; 4096] {
        // Three 64-bit stores at 0/8/16, increment r5, branch to loop if r5 != r6.
        let mut page = [0; 4096];
        let ops = [
            0x270000a7u32,
            0x29c020a7,
            0x29c040a7,
            0x02c060a5,
            0x5ffff0a6,
        ];
        for (op, dst) in ops.into_iter().zip(page.chunks_exact_mut(4)) {
            dst.copy_from_slice(&op.to_le_bytes());
        }
        page
    }

    #[test]
    fn every_restart_position_matches_scalar_execution() {
        let page = code();
        for pos in 0..5 {
            for quota in [1, 4, 256] {
                let mut regs = [0usize; 32];
                regs[5] = START + if pos == 4 { STRIDE } else { 0 };
                regs[6] = START + STRIDE * 100;
                regs[7] = usize::from_le_bytes([0xc3; 8]);
                let mut expected = regs;
                let mut counts = [0u8; STRIDE * 100];
                let mut scalar = counts;
                let mut ip = pos;
                let next = execute(&page, PC + 4 * pos, &mut regs, |addr, len, byte, step| {
                    assert_eq!((byte, step), (0xc3, STRIDE));
                    let bytes = (len / step).min(quota) * step;
                    for x in &mut counts[addr - START..addr - START + bytes] {
                        *x += 1;
                    }
                    bytes
                })
                .unwrap();

                // Independently interpret each scalar instruction up to the
                // exact branch/partial position returned by the optimization.
                for _ in 0..=500 {
                    match ip {
                        0..=2 => {
                            let offset = expected[5] - START + ip * 8;
                            for x in &mut scalar[offset..offset + 8] {
                                *x += 1;
                            }
                            ip += 1;
                        }
                        3 => {
                            expected[5] += STRIDE;
                            ip = 4;
                        }
                        4 if expected[5] != expected[6] => ip = 0,
                        4 => ip = 5,
                        _ => panic!("passed scalar exit"),
                    }
                    if PC + ip * 4 == next && expected[5] == regs[5] {
                        break;
                    }
                }
                assert_eq!(PC + ip * 4, next);
                assert_eq!(regs, expected);
                assert_eq!(counts, scalar);
            }
        }
    }

    #[test]
    fn reject_inexact_cases_without_stores() {
        let mut regs = [0usize; 32];
        regs[5] = START;
        regs[6] = START + STRIDE * 100;
        for (i, op) in [
            (1, 0x29c000a7u32),
            (2, 0x29c040a5),
            (3, 0x02c060a6),
            (4, 0x5fffeca6),
        ] {
            let mut page = code();
            page[i * 4..i * 4 + 4].copy_from_slice(&op.to_le_bytes());
            assert!(execute(&page, PC, &mut regs, |_, _, _, _| unreachable!()).is_none());
        }
        for (base, bound, word) in [
            (START, START + STRIDE * 100, 1),
            (START, START + STRIDE * 100 - 1, 0),
            (START, START - STRIDE, 0),
            (START + 1, START + STRIDE * 100 + 1, 0),
            (usize::MAX - 7, 64, 0),
        ] {
            regs[5] = base;
            regs[6] = bound;
            regs[7] = word;
            let before = regs;
            assert!(execute(&code(), PC, &mut regs, |_, _, _, _| unreachable!()).is_none());
            assert_eq!(regs, before);
        }
        assert!(execute(&code(), PC + 4092, &mut regs, |_, _, _, _| unreachable!()).is_none());
    }
}
