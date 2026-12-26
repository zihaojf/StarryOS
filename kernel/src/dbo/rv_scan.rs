//! Bounded recognition of RV64I/C loops that search for zero or a second
//! byte. Prove the predicate from data flow, then replay the interrupted
//! suffix and the last completed iteration to recover the full integer state.
use super::{Memory, SCAN_LIMIT as LIMIT};

type Page = [u8; 4096];
const ONES: usize = 0x0101_0101_0101_0101;
const HIGH: usize = ONES * 128;
const MAGIC: usize = 0x7efe_fefe_fefe_feff;
const MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Load,
    Add,
    Xor,
    Not,
    And,
    Or,
    Move,
    Inc,
    Eq,
    Jump,
}

#[derive(Clone, Copy)]
struct Insn {
    op: Op,
    dst: u8,
    a: u8,
    b: u8,
    // Next PC on the taken path, relative to the RX page.
    next: u16,
}

#[inline]
fn decode(code: &Page, at: usize) -> Option<Insn> {
    use Op::*;
    let h = u16::from_le_bytes(code.get(at..at + 2)?.try_into().ok()?) as u32;
    let (mut d, mut a, mut b) = ((h >> 7) & 31, 8 + ((h >> 7) & 7), 8 + ((h >> 2) & 7));
    let mut next = at + 2;
    let op = if h & 3 == 3 {
        let w = u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?);
        next = at + 4;
        a = (w >> 15) & 31;
        b = (w >> 20) & 31;
        match w & 0xfe00_707f {
            0x3003 if w >> 20 == 0 => Load,
            0x0033 => Add,
            0x4033 => Xor,
            0x7033 => And,
            0x6033 => Or,
            0xfe00_4013 if w >> 20 == 4095 => Not,
            0x0013 if w >> 20 == 8 && d == a => Inc,
            0x0013 if w >> 20 == 0 => Move,
            _ if w & 0x707f == 0x63 => {
                let imm = (w >> 31) << 12
                    | ((w >> 7) & 1) << 11
                    | ((w >> 25) & 63) << 5
                    | ((w >> 8) & 15) << 1;
                next = at.checked_add_signed(((imm << 19) as i32 >> 19) as isize)?;
                Eq
            }
            _ if w & 0xfff == 0x6f => {
                let imm = (w >> 31) << 20
                    | (w & 0xff000)
                    | ((w >> 20) & 1) << 11
                    | ((w >> 21) & 1023) << 1;
                next = at.checked_add_signed(((imm << 11) as i32 >> 11) as isize)?;
                Jump
            }
            _ => return None,
        }
    } else if h & 0xfc63 == 0x6000 {
        d = b;
        Load
    } else if h & 0xf003 == 0x8002 && (h >> 2) & 31 != 0 {
        a = (h >> 2) & 31;
        Move
    } else if h & 0xf07f == 0x21 {
        a = d;
        Inc
    } else if h & 0xfc03 == 0x8c01 {
        d = a;
        match (h >> 5) & 3 {
            1 => Xor,
            2 => Or,
            3 => And,
            _ => return None,
        }
    } else if h & 0xe003 == 0xc001 {
        let imm = ((h >> 12) & 1) << 8
            | ((h >> 10) & 3) << 3
            | ((h >> 5) & 3) << 6
            | ((h >> 3) & 3) << 1
            | ((h >> 2) & 1) << 5;
        next = at.checked_add_signed(((imm << 23) as i32 >> 23) as isize)?;
        b = 0;
        Eq
    } else {
        return None;
    };
    if next >= code.len() || (d == 0 && !matches!(op, Eq | Jump)) {
        return None;
    }
    Some(Insn {
        op,
        dst: d as u8,
        a: a as u8,
        b: b as u8,
        next: next as u16,
    })
}

// Only follow equality edges, including a split increment-and-jump block.
// The second pass must also see the exact interrupted instruction boundary.
fn head(code: &Page, mut pos: usize) -> Option<usize> {
    for _ in 0..MAX {
        let next = decode(code, pos)?.next as usize;
        if next < pos {
            return Some(next);
        }
        if next == pos {
            return None;
        }
        pos = next;
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    Fixed,
    Pointer,
    Copy,
    Word,
    Alt,
    Minus,
    AltMinus,
    Inv,
    AltInv,
    Hit,
    AltHit,
    Either,
    Masked,
    Plus,
    AltPlus,
    Carry,
    AltCarry,
    Both,
    Merged,
}

struct Search {
    other: Option<u8>,
    carry: bool,
}

fn prove(ops: &[Insn], r: &[usize; 32]) -> Option<Search> {
    use Value::*;
    let ld = ops[0];
    let ptr = ld.a as usize;
    if ld.op != Op::Load || ptr == 0 || ld.dst == ld.a {
        return None;
    }
    let mut state = [Fixed; 32];
    state[ptr] = Pointer;
    state[ld.dst as usize] = Word;
    let mut fixed = 0u32;
    let mut inc = false;
    let mut other = None;
    let mut carry = None;
    for i in &ops[1..] {
        let (d, a, b) = (i.dst as usize, i.a as usize, i.b as usize);
        if i.op == Op::Jump {
            if carry.is_none() || !inc {
                return None;
            }
            continue;
        }
        if i.op == Op::Inc {
            if d != ptr || inc {
                return None;
            }
            inc = true;
            continue;
        }
        if carry.is_some() {
            return None;
        }
        let (mut x, mut y) = (state[a], state[b]);
        let mut c = r[b];
        if !matches!(i.op, Op::Move | Op::Not) {
            if x == Fixed {
                fixed |= 1 << a;
                c = r[a];
                core::mem::swap(&mut x, &mut y);
            } else if y == Fixed {
                fixed |= 1 << b;
            }
        }
        if i.op == Op::Eq {
            carry = Some(match (x, y, c) {
                (Masked, Fixed, 0) => false,
                (Merged, Fixed, usize::MAX) => true,
                _ => return None,
            });
            continue;
        }
        // A live-in mask or comparison operand must never be clobbered,
        // even *after* its last use in this iteration.
        if d == ptr || fixed & (1 << d) != 0 {
            return None;
        }
        state[d] = match (i.op, x, y) {
            (Op::Move, Pointer, _) => Copy,
            (Op::Xor, Word, Fixed) if other.is_none() && c == ONES * (c as u8 as usize) => {
                other = Some(c as u8);
                Alt
            }
            (Op::Add, Word, Fixed) if c == ONES.wrapping_neg() => Minus,
            (Op::Add, Alt, Fixed) if c == ONES.wrapping_neg() => AltMinus,
            (Op::Not, Word, _) => Inv,
            (Op::Not, Alt, _) => AltInv,
            (Op::And, Minus, Inv) | (Op::And, Inv, Minus) => Hit,
            (Op::And, AltMinus, AltInv) | (Op::And, AltInv, AltMinus) => AltHit,
            (Op::Or, Hit, AltHit) | (Op::Or, AltHit, Hit) => Either,
            (Op::And, Either | Hit, Fixed) if c == HIGH => Masked,
            (Op::Add, Word, Fixed) if c == MAGIC => Plus,
            (Op::Add, Alt, Fixed) if c == MAGIC => AltPlus,
            (Op::Xor, Plus, Word) | (Op::Xor, Word, Plus) => Carry,
            (Op::Xor, AltPlus, Alt) | (Op::Xor, Alt, AltPlus) => AltCarry,
            (Op::And, Carry, AltCarry) | (Op::And, AltCarry, Carry) => Both,
            (Op::Or, Both | Carry, Fixed) if c == MAGIC => Merged,
            _ => return None,
        };
    }
    inc.then_some(Search {
        other,
        carry: carry?,
    })
}

// Do not reload a word whose LD already executed. On a non-taken branch
// bail out without committing any changes to the saved user registers.
fn finish(ops: &[Insn], r: &mut [usize; 32]) -> Option<()> {
    for i in ops {
        let x = r[i.a as usize];
        let y = r[i.b as usize];
        r[i.dst as usize] = match i.op {
            Op::Add => x.wrapping_add(y),
            Op::Xor => x ^ y,
            Op::And => x & y,
            Op::Or => x | y,
            Op::Not => !x,
            Op::Move => x,
            Op::Inc => x.checked_add(8)?,
            Op::Eq if x == y => continue,
            Op::Jump => continue,
            _ => return None,
        };
    }
    Some(())
}

pub(super) fn run(
    code: &Page,
    pc: usize,
    regs: &mut [usize; 32],
    mem: &mut Memory<'_>,
) -> Option<usize> {
    let pos = pc & 4095;
    if pos & 1 != 0 || regs[0] != 0 {
        return None;
    }
    let begin = head(code, pos)?;
    let mut ops = [decode(code, begin)?; MAX];
    let mut at = begin;
    let mut resume = None;
    let mut n = 0;
    loop {
        if at == pos {
            resume = Some(n);
        }
        let i = decode(code, at)?;
        *ops.get_mut(n)? = i;
        n += 1;
        if i.next as usize == begin {
            break;
        }
        if i.next as usize <= at || i.op == Op::Jump {
            return None;
        }
        at = i.next as usize;
    }
    let resume = resume?;
    let ops = &ops[..n];
    let s = prove(ops, regs)?;
    let mut r = *regs;
    if resume != 0 {
        finish(&ops[resume..], &mut r)?;
    }
    let ptr = ops[0].a as usize;
    let addr = r[ptr];
    addr.checked_add(LIMIT)?;
    if addr & 7 != 0 {
        return None;
    }
    // The carry test may also stop at a nonzero high byte (0x80).
    // Never treat it as a plain zero-byte predicate.
    let len = if s.carry {
        mem.scan_carry(addr, LIMIT, s.other.unwrap_or(0))
    } else {
        mem.scan(addr, LIMIT, s.other)
    } & !7;
    if !(64..=LIMIT).contains(&len) {
        return None;
    }
    r[ptr] = addr + len - 8;
    r[ops[0].dst as usize] = mem.read_word(r[ptr])?;
    finish(&ops[1..], &mut r)?;
    *regs = r;
    Some((pc & !4095) + begin)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x1000;
    const CODE: usize = 0x8234;
    fn assemble(ins: &[u32]) -> Page {
        let mut page = [0; 4096];
        let mut pos = CODE & 4095;
        for &i in ins {
            let n = if i & 3 == 3 { 4 } else { 2 };
            page[pos..pos + n].copy_from_slice(&i.to_le_bytes()[..n]);
            pos += n;
        }
        page
    }
    const SHORT: &[u32] = &[
        0x6394, 0x863e, 0x07a1, 0x01068733, 0xfff6c693, 0x8f75, 0x8f6d, 0xd77d,
    ];
    const SPLIT: &[u32] = &[
        0x00043703, 0x00c746b3, 0x00a707b3, 0xfff74713, 0x00e7f7b3, 0x00a68733, 0xfff6c693,
        0x00d776b3, 0x00d7e7b3, 0x0107f7b3, 0x00078c63, 0x13, 0x13, 0x13, 0x13, 0x13, 0x00840413,
        0xfbdff06f,
    ];
    const CARRY: &[u32] = &[
        0x638c, 0x853e, 0x07a1, 0x00b348b3, 0x01058733, 0x01088633, 0x8f2d, 0x01164633, 0x8f71,
        0x01076733, 0xffc701e3,
    ];

    fn initial() -> [usize; 32] {
        let mut r = [0; 32];
        r[15] = BASE;
        r[16] = ONES.wrapping_neg();
        r[11] = HIGH;
        r
    }

    #[test]
    fn compressed_at_every_interruption() {
        let mut bytes = [66; 288];
        bytes[275] = 0;
        let mut mem = Memory::new(BASE, &mut bytes);
        let code = assemble(SHORT);
        let mut saved = initial();
        let mut expect = saved;
        expect[15] += 272;
        expect[12] = expect[15] - 8;
        expect[13] = !(66 * ONES);
        for i in 0..8 {
            let mut r = saved;
            let offset = [0, 2, 4, 6, 10, 14, 16, 18][i];
            assert_eq!(run(&code, CODE + offset, &mut r, &mut mem), Some(CODE));
            assert_eq!(r, expect);
            match i {
                0 => saved[13] = 66 * ONES,
                1 => saved[12] = BASE,
                2 => saved[15] += 8,
                3 => saved[14] = 65 * ONES,
                4 => saved[13] = !saved[13],
                5 => saved[14] &= saved[13],
                6 => saved[14] &= HIGH,
                _ => (),
            }
        }
    }

    #[test]
    fn split_path_preserves_all_scratch_and_terminating_word() {
        let mut bytes = [66; 288];
        bytes[173] = 77;
        bytes[187] = 0;
        let mut mem = Memory::new(BASE, &mut bytes);
        let code = assemble(SPLIT);
        let mut r = [0; 32];
        r[8] = BASE;
        r[10] = ONES.wrapping_neg();
        r[12] = 77 * ONES;
        r[16] = HIGH;
        let mut expect = r;
        let y = (66 ^ 77) * ONES;
        expect[14] = y - ONES;
        expect[13] = expect[14] & !y;
        expect[8] += 168;
        for off in [0, 64, 68] {
            let mut saved = r;
            if off == 68 {
                saved[8] += 8;
            }
            assert_eq!(run(&code, CODE + off, &mut saved, &mut mem), Some(CODE));
            assert_eq!(saved, expect);
        }
    }

    #[test]
    fn carry_obeys_high_byte_early_exit() {
        let code = assemble(CARRY);
        for stop in [0, 77, 128, 128 ^ 77] {
            let mut bytes = [66; 288];
            bytes[143] = stop;
            let mut mem = Memory::new(BASE, &mut bytes);
            let mut r = [0; 32];
            r[15] = BASE;
            r[16] = MAGIC;
            r[6] = 77 * ONES;
            r[28] = usize::MAX;
            let mut expect = r;
            expect[15] += 136;
            expect[10] = BASE + 128;
            expect[11] = 66 * ONES;
            expect[17] = (66 ^ 77) * ONES;
            expect[12] = expect[17].wrapping_add(MAGIC) ^ expect[17];
            expect[14] = usize::MAX;
            assert_eq!(run(&code, CODE, &mut r, &mut mem), Some(CODE));
            assert_eq!(r, expect);
        }
    }

    #[test]
    fn invalid_or_terminal_never_commits() {
        let mut bytes = [11; 288];
        let mut mem = Memory::new(BASE, &mut bytes);
        let code = assemble(SHORT);
        {
            let mut r = initial();
            r[14] = HIGH;
            let before = r;
            assert_eq!(run(&code, CODE + 18, &mut r, &mut mem), None);
            assert_eq!(r, before);
        }
        for pc in [CODE + 1, CODE + 8, CODE + 20, 4094, 4095] {
            let mut r = initial();
            assert_eq!(run(&code, pc, &mut r, &mut mem), None);
            assert_eq!(r, initial());
        }
        let mut r = initial();
        r[16] += 1;
        let before = r;
        assert_eq!(run(&code, CODE, &mut r, &mut mem), None);
        assert_eq!(r, before);
        let mut bad = SHORT.to_vec();
        bad[1] = 0x883e; // move to the register containing -ONES
        let mut r = initial();
        assert_eq!(run(&assemble(&bad), CODE, &mut r, &mut mem), None);
        assert_eq!(r, initial());
    }

    #[test]
    fn forward_latch_resumes_without_reloading() {
        // split control flow, LD followed by the plain zero-byte predicate
        let code = assemble(&[
            0x0007b683, 0x00b68733, 0xfff6c693, 0x00d77733, 0x00c77733, 0x02070663, 0x13, 0x13,
            0x13, 0x13, 0x13, 0x13, 0x13, 0x13, 0x13, 0x13, 0x00878793, 0xfbdff06f,
        ]);
        let mut bytes = [66; 300];
        bytes[0] = 0;
        let mut mem = Memory::new(BASE, &mut bytes);
        let mut r = [0; 32];
        r[15] = BASE;
        r[11] = ONES.wrapping_neg();
        r[12] = HIGH;
        // An earlier LD produced a nonzero word. The memory has since changed.
        r[13] = 0x3131_3131_3131_3131;
        let mut expected = r;
        expected[15] += 296;
        expected[13] = !(66 * ONES);
        assert_eq!(run(&code, CODE + 4, &mut r, &mut mem), Some(CODE));
        assert_eq!(r, expected);
    }
    #[test]
    fn invariant_operand_on_left_and_unaligned_rejection() {
        let mut bytes = [22; 260];
        let mut mem = Memory::new(BASE, &mut bytes);
        let mut ops = SHORT.to_vec();
        ops[3] = 0x00d80733; // ADD t, -ONES, x
        let code = assemble(&ops);
        let mut r = initial();
        assert_eq!(run(&code, CODE, &mut r, &mut mem), Some(CODE));
        assert_eq!(r[15], BASE + 256);
        for addr in [BASE + 1, BASE + 200, usize::MAX - 7] {
            let mut r = initial();
            r[15] = addr;
            let before = r;
            assert_eq!(run(&code, CODE, &mut r, &mut mem), None);
            assert_eq!(r, before);
        }
    }
}
