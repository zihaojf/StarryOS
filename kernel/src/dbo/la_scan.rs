//! LA64 word-at-a-time searches. Recognise the zero-byte predicate
//! ((x - 0x0101...) & !x & 0x8080...) != 0, optionally ORed with the
//! same predicate on x XOR a broadcast byte. Keep the terminating word
//! for scalar execution. No memory mutation or translation cache here.
use super::Memory;

const ADD: u32 = 0x0010_8000;
const AND: u32 = 0x0014_8000;
const OR: u32 = 0x0015_0000;
const XOR: u32 = 0x0015_8000;
const ANDN: u32 = 0x0016_8000;
const INC: u32 = 0x02c0_2000;
const BEQZ: u32 = 0x4000_0000;
const BNEZ: u32 = 0x4400_0000;
const B: u32 = 0x5000_0000;
const ONES: usize = 0x0101_0101_0101_0101;
const HIGH: usize = 0x8080_8080_8080_8080;

fn d(i: u32) -> usize {
    (i & 31) as usize
}
fn j(i: u32) -> usize {
    d(i >> 5)
}
fn k(i: u32) -> usize {
    d(i >> 10)
}

fn word(page: &[u8; 4096], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        page.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

// Only a backwards conditional zero test or an unconditional latch can
// end an accepted loop. Do not fetch an instruction across a page boundary.
fn bounds(page: &[u8; 4096], pos: usize) -> Option<(usize, usize)> {
    for end in (pos..=pos + 40).step_by(4) {
        let i = word(page, end)?;
        let (imm, shift) = match i & 0xfc00_0000 {
            BEQZ => (i & 31, 11),
            B => (i & 1023, 6),
            _ => continue,
        };
        let bits = (imm << 16) | ((i >> 10) & 65535);
        let delta = ((bits << shift) as i32) >> shift;
        if !matches!(delta, -5 | -6 | -9 | -10) {
            return None;
        }
        let begin = end.checked_sub((-delta * 4) as usize)?;
        return (begin <= pos).then_some((begin, end + 4));
    }
    None
}

struct Search {
    ptr: usize,
    displacement: usize,
    other: Option<u8>,
}

fn decode(ins: &[u32], r: &[usize; 32]) -> Option<Search> {
    let load = ins[0];
    let ptr = j(load);
    let data = d(load);
    let displacement = match load & !1023 {
        0x28c0_2000 => 8,               // ld.d +8, pre-increment
        0x28c0_0000 | 0x2600_0000 => 0, // ld.d / ldptr.d +0
        _ => return None,
    };
    let last = *ins.last()?;
    let inc = INC | (ptr as u32 * 33);
    let (body, branch) = match (last & 0xfc00_0000, displacement) {
        (BEQZ, 8) if ins[1] == inc => (&ins[2..ins.len() - 1], last),
        (B, 0) if ins[ins.len() - 2] == inc => {
            let exit = ins[ins.len() - 3];
            if exit & 0xfc00_0000 != BNEZ {
                return None;
            }
            (&ins[1..ins.len() - 3], exit)
        }
        _ => return None,
    };
    if j(branch) != data {
        return None;
    }
    let tri = |op: u32, dst: usize, a: usize, b: usize| {
        op | (b as u32) << 10 | (a as u32) << 5 | dst as u32
    };
    let mask = *body.last()?;
    let high = k(mask);
    if mask != tri(AND, data, data, high) || r[high] != HIGH {
        return None;
    }
    let (tmp, neg, extra, other) = match *body {
        [sum, invert, _] => {
            let tmp = d(sum);
            let neg = k(sum);
            if sum != tri(ADD, tmp, data, neg) || invert != tri(ANDN, data, tmp, data) {
                return None;
            }
            (tmp, neg, 0, None)
        }
        [cmp, sum, sum2, inv, inv2, either, _] => {
            let alt = d(cmp);
            let pattern = k(cmp);
            let tmp = d(sum);
            let tmp2 = d(sum2);
            let neg = k(sum);
            let c = r[pattern] as u8;
            if r[pattern] != c as usize * ONES
                || cmp != tri(XOR, alt, data, pattern)
                || sum != tri(ADD, tmp, data, neg)
                || sum2 != tri(ADD, tmp2, alt, neg)
                || inv != tri(ANDN, data, tmp, data)
                || inv2 != tri(ANDN, alt, tmp2, alt)
                || either != tri(OR, data, data, alt)
            {
                return None;
            }
            let bits = (1u32 << alt) | (1 << pattern) | (1 << tmp2);
            if bits.count_ones() != 3 {
                return None;
            }
            (tmp, neg, bits, Some(c))
        }
        _ => return None,
    };
    // No role may alias r0 or any other role. In particular the two masks
    // and candidate byte must be invariant for the entire scan.
    let fixed = 1u32 | (1 << ptr) | (1 << data) | (1 << high) | (1 << tmp) | (1 << neg);
    if r[neg] != ONES.wrapping_neg() || fixed.count_ones() != 6 || fixed & extra != 0 {
        return None;
    }
    Some(Search {
        ptr,
        displacement,
        other,
    })
}

// Only called after full decoding. Simulate the suffix of an interrupted
// iteration or the last completed iteration, including all scratch registers.
// If control would exit the loop, return to the original PC without changes.
fn finish(ins: &[u32], r: &mut [usize; 32]) -> Option<()> {
    for &i in ins {
        let op = i & 0xfc00_0000;
        if op == B {
            continue;
        }
        let x = r[j(i)];
        if op == BEQZ || op == BNEZ {
            if x != 0 {
                return None;
            }
            continue;
        }
        let y = r[k(i)];
        r[d(i)] = match i & 0xffff_8000 {
            ADD => x.wrapping_add(y),
            ANDN => x & !y,
            XOR => x ^ y,
            OR => x | y,
            AND => x & y,
            _ if i & !1023 == INC => x.checked_add(8)?,
            _ => return None,
        };
    }
    Some(())
}

pub(super) fn run(
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut Memory<'_>,
) -> Option<usize> {
    let pos = pc & 4095;
    if pos & 3 != 0 {
        return None;
    }
    let (begin, end) = bounds(code, pos)?;
    let mut words = [0u32; 11];
    let ins = &mut words[..(end - begin) / 4];
    for (i, dst) in ins.iter_mut().enumerate() {
        *dst = word(code, begin + i * 4)?;
    }
    let s = decode(ins, regs)?;
    let mut r = *regs;
    if pos != begin {
        finish(&ins[(pos - begin) / 4..], &mut r)?;
    }
    let addr = r[s.ptr].checked_add(s.displacement)?;
    if addr & 7 != 0 {
        return None;
    }
    let limit = super::SCAN_LIMIT;
    addr.checked_add(limit)?;
    let n = mem.scan(addr, limit, s.other) & !7;
    if n < 64 || n > limit {
        return None;
    }
    r[s.ptr] += n - 8;
    r[d(ins[0])] = mem.read_word(addr + n - 8)?;
    finish(&ins[1..], &mut r)?;
    *regs = r;
    Some(pc - pos + begin)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: usize = 0x3000;
    const BASE: usize = 0x6000;
    const PREFIX: usize = 120;
    const TARGET: u8 = b'k';

    // Build the two induction forms with independently selected registers.
    // Base = r5, loaded word = r6, optional XOR lane = r7, temps = r8/r9.
    fn fixture(pre: bool, pair: bool) -> ([u8; 4096], usize) {
        let mut page = [0; 4096];
        let mut n = 0;
        let put = |page: &mut [u8; 4096], i: &mut usize, word: u32| {
            page[4 * *i..4 * *i + 4].copy_from_slice(&word.to_le_bytes());
            *i += 1;
        };
        let tri = |op: u32, dst: u32, a: u32, b: u32| op | dst | (a << 5) | (b << 10);
        let load = if pre { 0x28c0_2000 } else { 0x2600_0000 };
        put(&mut page, &mut n, tri(load, 6, 5, 0));
        if pre {
            put(&mut page, &mut n, tri(INC, 5, 5, 0));
        }
        if pair {
            put(&mut page, &mut n, tri(XOR, 7, 6, 12));
        }
        put(&mut page, &mut n, tri(ADD, 8, 6, 10));
        if pair {
            put(&mut page, &mut n, tri(ADD, 9, 7, 10));
        }
        put(&mut page, &mut n, tri(ANDN, 6, 8, 6));
        if pair {
            put(&mut page, &mut n, tri(ANDN, 7, 9, 7));
            put(&mut page, &mut n, tri(OR, 6, 6, 7));
        }
        put(&mut page, &mut n, tri(AND, 6, 6, 11));
        if !pre {
            put(&mut page, &mut n, BNEZ | (6 << 5) | (3 << 10));
            put(&mut page, &mut n, tri(INC, 5, 5, 0));
        }
        let low = (0u32.wrapping_sub(n as u32) & 65535) << 10;
        let jump = if pre { BEQZ | (6 << 5) | 31 } else { B | 1023 };
        put(&mut page, &mut n, jump | low);
        (page, n)
    }

    fn init(pre: bool) -> [usize; 32] {
        let mut r = [0; 32];
        r[5] = BASE - (pre as usize) * 8;
        r[10] = ONES.wrapping_neg();
        r[11] = HIGH;
        r[12] = ONES * TARGET as usize;
        r
    }

    #[test]
    fn scan_all_timer_positions_preserves_complete_register_file() {
        for pre in [true, false] {
            for pair in [true, false] {
                let (page, n) = fixture(pre, pair);
                for stop in 0..8 {
                    let mut data = [b'x'; 192];
                    data[..8].fill(b'a');
                    data[PREFIX - 8..PREFIX].fill(b'b');
                    data[PREFIX + stop] = if pair { TARGET } else { 0 };
                    let mut mem = Memory::new(BASE, &mut data);
                    let mut expected = init(pre);
                    expected[5] += PREFIX;
                    expected[8] = ONES * (b'b' - 1) as usize;
                    if pair {
                        expected[9] = ONES * ((b'b' ^ TARGET) - 1) as usize;
                    }
                    for pos in 0..n {
                        let mut r = init(pre);
                        // Partially execute the first non-terminating word.
                        for idx in 0..pos {
                            let w = word(&page, 4 * idx).unwrap();
                            let x = r[j(w)];
                            let y = r[k(w)];
                            r[d(w)] = match w & 0xffff_8000 {
                                AND => x & y,
                                OR => x | y,
                                XOR => x ^ y,
                                ADD => x.wrapping_add(y),
                                ANDN => x & !y,
                                _ if idx == 0 => ONES * b'a' as usize,
                                _ if w & !1023 == INC => x + 8,
                                _ => {
                                    assert_eq!(w & 0xfc00_0000, BNEZ);
                                    continue;
                                }
                            };
                        }
                        assert_eq!(run(&page, PC + 4 * pos, &mut r, &mut mem), Some(PC));
                        assert_eq!(r, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_or_exiting_scan_does_not_modify_registers() {
        let mut data = [b'x'; 192];
        let mut mem = Memory::new(BASE, &mut data);
        let (page, n) = fixture(true, true);
        let mut r = init(true);
        r[6] = 128;
        let before = r;
        assert_eq!(run(&page, PC + 4 * (n - 1), &mut r, &mut mem), None);
        assert_eq!(r, before);
        for index in [10, 11, 12] {
            let mut r = init(true);
            r[index] ^= 1;
            let before = r;
            assert_eq!(run(&page, PC, &mut r, &mut mem), None);
            assert_eq!(r, before);
        }
    }
}
