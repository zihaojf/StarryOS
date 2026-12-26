//! RV64 unsigned reduction with LD, ADD (or C.ADD), ADDI and BGEU.
//! Reject mixed widths, register aliases and interrupted half-instructions.
//! A valid block fits in 2048 bytes but can straddle two unrelated RX frames.
use super::reduce::Block;

struct Text<'a>([Option<&'a [u8; 4096]>; 2]);

impl Text<'_> {
    #[inline(always)]
    fn half(&self, at: usize) -> Option<u32> {
        let b = self.0.get(at >> 12)?.as_ref()?;
        let i = at & 4095;
        Some(u16::from_le_bytes([b[i], b[i + 1]]) as u32)
    }
    #[inline(always)]
    fn word(&self, at: usize) -> Option<u32> {
        Some(self.half(at)? | self.half(at + 2)? << 16)
    }
}

#[inline]
fn candidate(lo: u32) -> bool {
    matches!(lo & 0x707f, 0x3003 | 0x33 | 0x13 | 0x7063) || lo & 0xf003 == 0x9002
}

pub(super) fn run(
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut super::Memory<'_>,
) -> Option<usize> {
    let off = pc & 4095;
    if off & 1 != 0 || !candidate(u16::from_le_bytes([code[off], code[off + 1]]) as u32) {
        return None;
    }
    let start = pc - off;
    let (text, base) = if off < 2048 {
        let prev = start.checked_sub(4096)?;
        (Text([mem.rx_page(prev), Some(code)]), prev)
    } else {
        (
            Text([Some(code), mem.rx_page(start.checked_add(4096)?)]),
            start,
        )
    };
    let (block, index) = decode(&text, pc - base, base, regs)?;
    mem.apply_reduction(block, index, regs)
}

#[inline]
fn decode(text: &Text<'_>, pos: usize, base: usize, regs: &[usize; 32]) -> Option<(Block, usize)> {
    if pos & 1 != 0 || pos >= 8192 {
        return None;
    }
    let mut tail = pos;
    let branch = loop {
        if tail - pos > 2044 {
            return None;
        }
        let half = text.half(tail)?;
        if half & 0x707f == 0x7063 {
            break text.word(tail)?;
        }
        if !candidate(half) {
            return None;
        }
        tail += if half & 3 == 3 { 4 } else { 2 };
    };
    let back = ((branch >> 31) << 12)
        | (((branch >> 7) & 1) << 11)
        | (((branch >> 25) & 63) << 5)
        | (((branch >> 8) & 15) << 1);
    let distance = 8192 - back as usize;
    if !(16..=2044).contains(&distance) {
        return None;
    }
    let head = tail.checked_sub(distance)?;
    if pos < head {
        return None;
    }
    let ptr = (branch >> 20) & 31;
    let bound = (branch >> 15) & 31;
    let inc = text.word(tail - 4)?;
    let step = inc >> 20;
    if !(16..=2040).contains(&step) || step & 7 != 0 || inc & 0xfffff != 0x13 | ptr << 7 | ptr << 15
    {
        return None;
    }
    let words = step as usize / 8;
    let pair = if distance == words * 6 + 4 {
        6
    } else if distance == words * 8 + 4 {
        8
    } else {
        return None;
    };
    if regs[bound as usize].saturating_sub(regs[ptr as usize]) < step as usize * 40 {
        return None;
    }
    let sum = (text.half(head)? >> 7) & 31;
    let tmp = (text.half(head + 4)? >> 7) & 31;
    let acc = (text.half(tail - pair)? >> 7) & 31;
    let mut used = 1u32;
    for r in [ptr, bound, sum, tmp, acc] {
        if used & (1 << r) != 0 {
            return None;
        }
        used |= 1 << r;
    }
    let load = |dst: u32| 0x3003u32 | (dst << 7) | (ptr << 15) | ((4096 - step) << 20);
    let add = |offset, dst: u32, src: u32| {
        if pair == 6 {
            text.half(offset) == Some(0x9002 | dst << 7 | src << 2)
        } else {
            text.word(offset) == Some(0x33 | dst << 7 | dst << 15 | src << 20)
        }
    };
    if text.word(head)? != load(sum) || !add(tail - pair, acc, sum) {
        return None;
    }
    let mut ld = load(tmp);
    let mut ip = head + 4;
    for _ in 1..words {
        ld = ld.wrapping_add(8 << 20);
        if text.word(ip)? != ld || !add(ip + 4, sum, tmp) {
            return None;
        }
        ip += pair;
    }
    let index = if pos == tail {
        words * 2 + 1
    } else if pos == tail - 4 {
        words * 2
    } else if pos == head {
        0
    } else {
        let n = pos.checked_sub(head + 4)?;
        let extra = match n % pair {
            0 => 1,
            4 => 2,
            _ => return None,
        };
        let i = (n / pair) * 2 + extra;
        if i >= words * 2 {
            return None;
        }
        i
    };
    let head = base.checked_add(head)?;
    head.checked_add(words * pair + 8)?;
    Some((
        Block {
            head,
            words,
            pair,
            ptr: ptr as usize,
            bound: bound as usize,
            acc: acc as usize,
            sum: sum as usize,
            tmp: tmp as usize,
        },
        index,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: usize = 0x30000;
    fn generate(words: usize, short: bool) -> (Vec<u8>, Vec<usize>) {
        let mut op = vec![];
        let mut pcs = vec![];
        let step = words as u32 * 8;
        let add = |a: u32, b: u32| {
            if short {
                (0x9002u32 | a << 7 | b << 2, 2)
            } else {
                (0x33 | a << 7 | a << 15 | b << 20, 4)
            }
        };
        for i in 0..words {
            let dst = if i == 0 { 7 } else { 11 };
            op.push((
                ((4096 - step + i as u32 * 8) << 20) | 5 << 15 | dst << 7 | 0x3003,
                4,
            ));
            if i != 0 {
                op.push(add(7, 11));
            }
        }
        op.push(add(10, 7));
        op.push((step << 20 | 5 << 15 | 5 << 7 | 0x13, 4));
        let d = 8192 - op.iter().map(|x| x.1).sum::<u32>();
        op.push((
            0x7063
                | 6 << 15
                | 5 << 20
                | (d & 4096) << 19
                | (d & 2048) >> 4
                | (d & 2016) << 20
                | (d & 30) << 7,
            4,
        ));
        let mut buf = Vec::new();
        for (bits, n) in op {
            pcs.push(buf.len());
            buf.extend_from_slice(&bits.to_le_bytes()[..n as usize]);
        }
        pcs.push(buf.len());
        (buf, pcs)
    }

    #[test]
    fn all_restarts_and_truncated_reads_match_scalar() {
        for short in [false, true] {
            for words in [2, 9, 32, 128, 255] {
                let (bytes, pcs) = generate(words, short);
                let head = 4096 - bytes.len() / 2 / 2 * 2;
                let mut image = [0u8; 8192];
                image[head..head + bytes.len()].copy_from_slice(&bytes);
                let view = Text([
                    Some(image[..4096].try_into().unwrap()),
                    Some(image[4096..].try_into().unwrap()),
                ]);
                let step = words * 8;
                let mut data: Vec<u8> = (0..step * 5)
                    .map(|i| ((i * 173 + i / 32 + 67) & 255) as u8)
                    .collect();
                for (pos, &off) in pcs[..pcs.len() - 1].iter().enumerate() {
                    for extra in [0, 8, step - 8] {
                        let mut r = core::array::from_fn(|i| usize::MAX - 571 * i);
                        r[0] = 0;
                        r[5] = BASE + if pos == 2 * words + 1 { 2 * step } else { step };
                        r[6] = BASE + step * 88 + 3;
                        let mut scalar = r;
                        let limit = 4 * step + extra;
                        let (plan, index) = decode(&view, head + off, 0, &r).unwrap();
                        assert_eq!(index, pos);
                        let mut m = super::super::Memory::new(BASE, &mut data[..limit]);
                        let next = plan.execute(index, &mut r, &mut m).unwrap();
                        let mut ip = pos;
                        for _ in 0..pcs.len() * 6 {
                            match ip {
                                j if j == 2 * words + 1 => {}
                                j if j == 2 * words => scalar[5] += step,
                                j if j == 2 * words - 1 => {
                                    scalar[10] = scalar[10].wrapping_add(scalar[7])
                                }
                                j if j == 0 || j % 2 != 0 => {
                                    let at = scalar[5] - step + j.div_ceil(2) * 8;
                                    scalar[if j == 0 { 7 } else { 11 }] = m.read_word(at).unwrap();
                                }
                                _ => scalar[7] = scalar[7].wrapping_add(scalar[11]),
                            }
                            ip = if ip == 2 * words + 1 { 0 } else { ip + 1 };
                            if next == head + pcs[ip] && scalar[5] == r[5] {
                                break;
                            }
                        }
                        assert_eq!(next, head + pcs[ip]);
                        assert_eq!(
                            r, scalar,
                            "short={short} words={words} pos={pos} tail={extra}"
                        );
                    }
                }
                let mut r = [0usize; 32];
                r[5] = BASE + step;
                r[6] = BASE + step * 70;
                let missing = Text([view.0[0], None]);
                assert!(decode(&missing, head, 0, &r).is_none());
                let missing = Text([None, view.0[1]]);
                assert!(decode(&missing, head + bytes.len() - 4, 0, &r).is_none());
                for i in (0..bytes.len()).step_by(2) {
                    if !pcs.contains(&i) {
                        assert!(decode(&view, head + i, 0, &r).is_none());
                    }
                }
            }
        }
    }
    #[test]
    fn reject_corruption_and_short_input() {
        for short in [false, true] {
            let (bytes, pcs) = generate(4, short);
            let mut r = [0usize; 32];
            r[5] = BASE + 32;
            r[6] = BASE + 4096;
            for &i in &pcs[..pcs.len() - 1] {
                let mut page = [0; 4096];
                page[..bytes.len()].copy_from_slice(&bytes);
                page[i] ^= 0x10;
                let before = r;
                let mut storage = [0u8; 4096];
                let mut m = super::super::Memory::new(BASE, &mut storage);
                assert!(run(&page, 0x4000, &mut r, &mut m).is_none());
                assert_eq!(before, r);
            }
            let mut page = [0; 4096];
            page[..bytes.len()].copy_from_slice(&bytes);
            r[6] = r[5] + 128;
            assert!(decode(&Text([Some(&page), None]), 0, 0, &r).is_none());
        }
    }
}
