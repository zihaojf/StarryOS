//! Bounded RV64I/C loop recognition. No symbol names or cross-page decoding.
//! Accept linear SD/C.SD runs with an in-place increment followed by either a
//! BNE latch or a J returning to a SUB/BLTU remaining-byte guard. Resume at
//! the exact first unexecuted instruction, including the final ADDI.
use super::Memory;

type Page = [u8; 4096];

#[inline]
fn half(page: &Page, pc: usize) -> Option<u16> {
    Some(u16::from_le_bytes(page.get(pc..pc + 2)?.try_into().ok()?))
}

#[inline]
fn word(page: &Page, pc: usize) -> Option<u32> {
    Some(u32::from_le_bytes(page.get(pc..pc + 4)?.try_into().ok()?))
}

fn branch_target(pc: usize, i: u32) -> Option<usize> {
    let bits =
        (i >> 31) << 12 | ((i >> 7) & 1) << 11 | ((i >> 25) & 63) << 5 | ((i >> 8) & 15) << 1;
    pc.checked_add_signed(((bits << 19) as i32 >> 19) as isize)
}

fn jump_target(pc: usize, i: u32) -> Option<usize> {
    let bits = (i >> 31) << 20 | (i & 0xff000) | ((i >> 20) & 1) << 11 | ((i >> 21) & 1023) << 1;
    pc.checked_add_signed(((bits << 11) as i32 >> 11) as isize)
}

fn rs1(i: u32) -> usize {
    (i >> 15 & 31) as usize
}
fn rs2(i: u32) -> usize {
    (i >> 20 & 31) as usize
}
fn rd(i: u32) -> usize {
    (i >> 7 & 31) as usize
}

// (pointer, source, non-negative displacement, encoded instruction length)
fn store(page: &Page, pc: usize) -> Option<(usize, usize, usize, usize)> {
    let h = half(page, pc)? as usize;
    if h & 0xe003 == 0xe000 {
        let off = (h >> 7 & 0x38) | (h << 1 & 0xc0);
        Some((8 + (h >> 7 & 7), 8 + (h >> 2 & 7), off, 2))
    } else if h & 0x707f == 0x3023 {
        let i = word(page, pc)?;
        Some((rs1(i), rs2(i), ((i >> 25) as usize) << 5 | rd(i), 4))
    } else {
        None
    }
}

// (pointer, positive increment, encoded instruction length)
fn increment(page: &Page, pc: usize) -> Option<(usize, usize, usize)> {
    let h = half(page, pc)? as usize;
    if h & 0xf003 == 1 {
        return Some((h >> 7 & 31, h >> 2 & 31, 2));
    }
    let i = word(page, pc)?;
    (i & 0x707f == 0x13 && rd(i) == rs1(i)).then_some((rd(i), (i >> 20) as usize, 4))
}

const MAX_STORES: usize = 32;

fn find_latch(page: &Page, pc: usize) -> Option<usize> {
    let i = word(page, pc)?;
    let mut at = match i & 0x707f {
        0x1063 => return Some(pc),
        0x6063 => branch_target(pc, i)?,
        _ if i & 0xfff == 0x6f => return Some(pc),
        _ if i & 0xfe00707f == 0x40000033 => branch_target(pc + 4, word(page, pc + 4)?)?,
        _ => pc,
    };
    for _ in 0..MAX_STORES {
        if let Some((_, _, _, width)) = store(page, at) {
            at += width;
        } else {
            break;
        }
    }
    Some(at + increment(page, at)?.2)
}

pub(super) fn run(
    code: &Page,
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut Memory<'_>,
) -> Option<usize> {
    execute(code, pc, regs, |addr, len, value, step| {
        mem.fill(addr, len, value, step)
    })
}

fn execute(
    code: &Page,
    pc: usize,
    regs: &mut [usize; 32],
    fill: impl FnOnce(usize, usize, u8, usize) -> usize,
) -> Option<usize> {
    let at = pc & 4095;
    if at & 1 != 0 {
        return None;
    }
    let latch = find_latch(code, at)?;
    let back = word(code, latch)?;
    let guard = back & 0xfff == 0x6f; // JAL x0
    let (head, check) = if guard {
        let check = jump_target(latch, back)?;
        let head = branch_target(check + 4, word(code, check + 4)?)?;
        if check + 8 > head {
            return None;
        }
        (head, check)
    } else if back & 0x707f == 0x1063 {
        (branch_target(latch, back)?, latch)
    } else {
        return None;
    };
    if head >= latch {
        return None;
    }

    let (ptr, src, ..) = store(code, head)?;
    if ptr == 0 || ptr == src {
        return None;
    }
    let mut positions = [0u16; MAX_STORES + 1];
    let mut cursor = head;
    let mut slots = 0;
    let mut offset = None;
    while let Some((base, value, disp, width)) = store(code, cursor) {
        if slots >= MAX_STORES || base != ptr || value != src || disp != slots * 8 {
            return None;
        }
        if at == cursor {
            offset = Some(disp);
        }
        positions[slots] = cursor as u16;
        cursor += width;
        slots += 1;
    }
    positions[slots] = cursor as u16;
    let (index, step, width) = increment(code, cursor)?;
    if cursor + width != latch || index != ptr || step != slots * 8 || step == 0 {
        return None;
    }

    let mut remaining = None;
    let limit = if guard {
        let sub = word(code, check)?;
        let branch = word(code, check + 4)?;
        let left = rd(sub);
        let bound = rs1(sub);
        let threshold = rs1(branch);
        if sub & 0xfe00707f != 0x40000033
            || rs2(sub) != ptr
            || branch & 0x707f != 0x6063
            || rs2(branch) != left
            || [0, ptr, src, bound, threshold].contains(&left)
            || threshold == ptr
            || regs[threshold] != step - 1
        {
            return None;
        }
        remaining = Some(left);
        bound
    } else if rs1(back) == ptr {
        rs2(back)
    } else if rs2(back) == ptr {
        rs1(back)
    } else {
        return None;
    };
    if limit == 0 || ptr == limit {
        return None;
    }

    let end = regs[limit];
    let mut base = regs[ptr];
    if at == cursor {
        // Stores in the current iteration have already executed.
        base = base.checked_add(step)?;
    } else if at != latch && offset.is_none() && !(guard && (at == check || at == check + 4)) {
        return None;
    }
    let available = end.checked_sub(base)?;
    if available < step || (!guard && available % step != 0) || base & 7 != 0 {
        return None;
    }
    if guard && at == check + 4 && regs[remaining?] != available {
        return None;
    }

    let value = if src == 0 { 0 } else { regs[src] };
    let byte = value as u8;
    if value != usize::from_ne_bytes([byte; 8]) {
        return None;
    }
    let skip = offset.unwrap_or(0);
    let bytes = available / step * step - skip;
    let done = fill(base + skip, bytes, byte, 8);
    if done == 0 {
        return None;
    }
    // The memory helper only commits whole stores, stopping at its budget or
    // a page boundary. The ADDI after the last store is still outstanding.
    let advanced = (skip + done - 1) / step * step;
    let next = (skip + done - advanced) / 8;
    regs[ptr] = base + advanced;
    if let Some(left) = remaining {
        if advanced != 0 || offset.is_none() {
            regs[left] = end - regs[ptr];
        }
    }
    Some((pc & !4095) | positions[next] as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x14000;
    const TEXT: usize = 0x27000;

    // Compare a single fused run against its scalar next-store position for
    // each instruction boundary and each possible 8-byte stop in a block.
    #[test]
    fn compressed_bne() {
        let mut code = [0; 4096];
        for i in 0..8usize {
            let sd = 0xe398u16 + (i as u16) * 1024;
            code[i * 2..i * 2 + 2].copy_from_slice(&sd.to_le_bytes());
        }
        code[16..20].copy_from_slice(&0x04078793u32.to_le_bytes());
        code[20..24].copy_from_slice(&0xfef616e3u32.to_le_bytes());
        for pos in [0usize, 2, 4, 6, 8, 10, 12, 14, 16, 20] {
            let skip = if pos == 20 { 0 } else { pos * 4 };
            for stop in (136usize..=256).step_by(8) {
                let mut regs = [0; 32];
                regs[14] = usize::from_ne_bytes([0x66; 8]);
                regs[15] = BASE;
                regs[12] = BASE + 256;
                let mut bytes = [1u8; 256];
                let got = execute(&code, TEXT + pos, &mut regs, |addr, len, value, step| {
                    assert_eq!((addr, len, step), (BASE + skip, 256 - skip, 8));
                    bytes[addr - BASE..stop].fill(value);
                    stop - skip
                });
                let mut expected = [1u8; 256];
                for i in (skip..stop).step_by(8) {
                    expected[i..i + 8].copy_from_slice(&[0x66; 8]);
                }
                assert_eq!(bytes, expected);
                let iter = (stop - 1) / 64;
                assert_eq!(regs[15], BASE + iter * 64);
                assert_eq!(got, Some(TEXT + (stop - iter * 64) / 4));
            }
        }
    }

    #[test]
    fn guarded_full_width_loop() {
        // sub, bltu, ret, four sd, addi, j
        let mut code = [0; 4096];
        let program = [
            0x40e606b3u32,
            0x00d7e463,
            0x00008067,
            0x00b73023,
            0x00b73423,
            0x00b73823,
            0x00b73c23,
            0x02070713,
            0xfe1ff06f,
        ];
        for (i, instruction) in program.iter().enumerate() {
            code[i * 4..i * 4 + 4].copy_from_slice(&instruction.to_le_bytes());
        }
        for (pos, skip) in [
            (0, 0),
            (4, 0),
            (12, 0),
            (16, 8),
            (20, 16),
            (24, 24),
            (28, 32),
            (32, 0),
        ] {
            let mut regs = [0; 32];
            regs[11] = usize::from_ne_bytes([0xbd; 8]);
            regs[12] = BASE + 269;
            regs[13] = 269;
            regs[14] = BASE;
            regs[15] = 31;
            let got = execute(&code, TEXT + pos, &mut regs, |addr, len, value, step| {
                assert_eq!((addr, len, value, step), (BASE + skip, 256 - skip, 0xbd, 8));
                len
            });
            assert_eq!(got, Some(TEXT + 28));
            assert_eq!(regs[14], BASE + 224);
            assert_eq!(regs[13], 269 - 224);
        }

        let mut regs = [0; 32];
        regs[14] = BASE;
        regs[12] = BASE + 8192;
        regs[15] = 31;
        for pos in [8, 15, 4094] {
            assert_eq!(
                execute(&code, TEXT + pos, &mut regs, |_, _, _, _| unreachable!()),
                None
            );
        }
        code[12] ^= 0x80; // corrupt the first offset before the sampled PC
        assert_eq!(
            execute(&code, TEXT + 20, &mut regs, |_, _, _, _| unreachable!()),
            None
        );
    }
}
