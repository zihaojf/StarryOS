//! Pure integer subset for read-only traces. Normalize immediate operands
//! as (zero + immediate), jumps as always-taken branches. Unsupported and
//! privileged operations, stores and unaligned instruction fetches end a trace.
use super::super::ir::{Cond, Op};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Add,
    Sub,
    Xor,
    Mul,
    And,
    NotAnd,
    Or,
    Sll,
    Srl,
    Less,
    MaskNz,
    MaskZ,
    Scaled(u8),
    High32,
    High52,
    Load(u8),
    If(Cond),
    Call,
    Ret,
}

#[derive(Copy, Clone, Debug)]
pub(super) struct Ins {
    pub kind: Kind,
    pub dst: usize,
    pub a: usize,
    pub b: usize,
    pub imm: usize,
    pub next: usize,
}
use Kind::*;
pub(super) fn compare(c: Cond, a: usize, b: usize) -> bool {
    match c {
        Cond::Eq => a == b,
        Cond::Ne => a != b,
        Cond::Lt => (a as isize) < (b as isize),
        Cond::Ge => (a as isize) >= (b as isize),
        Cond::Ltu => a < b,
        Cond::Geu => a >= b,
    }
}
pub(super) fn alu(k: Kind, a: usize, b: usize) -> Option<usize> {
    Some(match k {
        Add => a.wrapping_add(b),
        Sub => a.wrapping_sub(b),
        Xor => a ^ b,
        Mul => a.wrapping_mul(b),
        And => a & b,
        NotAnd => a & !b,
        Or => a | b,
        Sll => a.wrapping_shl(b as u32),
        Srl => a.wrapping_shr(b as u32),
        Less => usize::from(a < b),
        MaskNz => {
            if b != 0 {
                0
            } else {
                a
            }
        }
        MaskZ => {
            if b == 0 {
                0
            } else {
                a
            }
        }
        Scaled(n) => (a << n).wrapping_add(b),
        High32 => (a & 0xffff_ffff) | b,
        High52 => (a & ((1usize << 52) - 1)) | b,
        _ => return None,
    })
}
fn expand(op: Op, next: usize) -> Option<Ins> {
    let (kind, d, a, b, imm) = match op {
        Op::Li(d, v) => (Add, d, 0, 0, v),
        Op::Mov(d, a) => (Add, d, a, 0, 0),
        Op::AddI(d, a, v) => (Add, d, a, 0, v as usize),
        Op::Add(d, a, b) => (Add, d, a, b, 0),
        Op::AndI(d, a, v) => (And, d, a, 0, v),
        Op::Ld(d, a, v) => (Load(8), d, a, 0, v as usize),
        Op::Lbu(d, a, v) => (Load(1), d, a, 0, v as usize),
        Op::Branch(c, a, b, t) => (If(c), 0, a, b, t),
        Op::Call(t) => (Call, 1, 0, 0, t),
        Op::Ret => (Ret, 0, 1, 0, 0),
        _ => return None,
    };
    Some(Ins {
        kind,
        dst: d.into(),
        a: a.into(),
        b: b.into(),
        imm,
        next,
    })
}

#[cfg(any(target_arch = "riscv64", test))]
fn rv(x: u32, pc: usize) -> Option<Ins> {
    let d = (x >> 7 & 31) as usize;
    let a = (x >> 15 & 31) as usize;
    let b = (x >> 20 & 31) as usize;
    let next = pc.checked_add(4)?;
    if x & 0xfff == 0x6f {
        let raw = (x >> 31) << 20 | (x & 0xff000) | (x >> 9 & 0x800) | (x >> 20 & 0x7fe);
        let disp = ((raw << 11) as i32 >> 11) as isize;
        return expand(
            Op::Branch(Cond::Eq, 0, 0, pc.checked_add_signed(disp)?),
            next,
        );
    }
    if d == 0 {
        return None;
    }
    let reg = |kind| Ins {
        kind,
        dst: d,
        a,
        b,
        imm: 0,
        next,
    };
    let im = |kind, imm| Ins {
        kind,
        dst: d,
        a,
        b: 0,
        imm,
        next,
    };
    match x & 0xfe00_707f {
        0x4000_0033 => return Some(reg(Sub)),
        0x0200_0033 => return Some(reg(Mul)),
        0x4033 => return Some(reg(Xor)),
        0x7033 => return Some(reg(And)),
        0x5033 => return Some(reg(Srl)),
        0x6033 => return Some(reg(Or)),
        0x3033 => return Some(reg(Less)),
        _ => {}
    }
    match x & 0xfc00_707f {
        0x1013 => Some(im(Sll, (x >> 20 & 63) as usize)),
        0x5013 => Some(im(Srl, (x >> 20 & 63) as usize)),
        _ if x & 0x707f == 0x4013 => Some(im(Xor, (x as i32 >> 20) as usize)),
        _ => None,
    }
}

#[cfg(any(target_arch = "loongarch64", test))]
fn la(x: u32, pc: usize) -> Option<Ins> {
    let d = (x & 31) as usize;
    let a = (x >> 5 & 31) as usize;
    let b = (x >> 10 & 31) as usize;
    let next = pc.checked_add(4)?;
    if x >> 26 == 0x14 {
        let raw = ((x & 1023) << 16) | (x >> 10 & 0xffff);
        let disp = ((raw << 6) as i32 >> 4) as isize;
        return expand(
            Op::Branch(Cond::Eq, 0, 0, pc.checked_add_signed(disp)?),
            next,
        );
    }
    if d == 0 {
        return None;
    }
    let reg = |kind| Ins {
        kind,
        dst: d,
        a,
        b,
        imm: 0,
        next,
    };
    let im = |kind, a, imm| Ins {
        kind,
        dst: d,
        a,
        b: 0,
        imm,
        next,
    };
    match x & 0xffff_8000 {
        0x0011_8000 => return Some(reg(Sub)),
        0x0012_8000 => return Some(reg(Less)),
        0x0013_0000 => return Some(reg(MaskZ)),
        0x0013_8000 => return Some(reg(MaskNz)),
        0x0014_8000 => return Some(reg(And)),
        0x0015_0000 => return Some(reg(Or)),
        0x0015_8000 => return Some(reg(Xor)),
        0x0016_8000 => return Some(reg(NotAnd)),
        0x0019_0000 => return Some(reg(Srl)),
        0x001d_8000 => return Some(reg(Mul)),
        _ => {}
    }
    match x & 0xffff_0000 {
        0x0041_0000 => return Some(im(Sll, a, (x >> 10 & 63) as usize)),
        0x0045_0000 => return Some(im(Srl, a, (x >> 10 & 63) as usize)),
        _ => {}
    }
    if x & 0xfffe_0000 == 0x002c_0000 {
        return Some(reg(Scaled(((x >> 15 & 3) + 1) as u8)));
    }
    match x & 0xffc0_0000 {
        0x0380_0000 => return Some(im(Or, a, (x >> 10 & 0xfff) as usize)),
        0x0300_0000 => return Some(im(High52, a, ((x >> 10) as usize) << 52)),
        _ => {}
    }
    let signed = ((x << 7) as i32 >> 12) as usize;
    match x >> 25 {
        0xa => Some(im(Add, 0, signed << 12)),
        0xb => Some(im(High32, d, signed << 32)),
        _ => None,
    }
}
pub(super) fn decode(code: &[u8; 4096], pc: usize, loong: bool) -> Option<Ins> {
    let at = pc & 4095;
    let raw = || Some(u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?));
    if loong {
        #[cfg(any(target_arch = "loongarch64", test))]
        {
            if pc & 3 != 0 {
                return None;
            }
            if let Some((op, next)) = super::super::ir_la::decode(code, pc) {
                return expand(op, next);
            }
            return la(raw()?, pc);
        }
    } else {
        #[cfg(any(target_arch = "riscv64", test))]
        {
            if pc & 1 != 0 {
                return None;
            }
            if let Some((op, next)) = super::super::ir_rv::decode(code, pc) {
                return expand(op, next);
            }
            return rv(raw()?, pc);
        }
    }
    #[allow(unreachable_code)]
    None
}
// A direct-mapped decode cache. The full address and current instruction
// bytes are checked on every hit; remaps and edits cannot reuse stale ops.
#[derive(Clone, Copy)]
pub(super) struct Slot {
    pc: usize,
    raw: u32,
    i: Ins,
}
#[derive(Default)]
pub(super) struct Cache {
    entries: alloc::vec::Vec<Option<Slot>>,
    arch: bool,
}
impl Cache {
    pub(super) fn begin(&mut self, la: bool) -> Option<()> {
        if self.arch != la {
            self.entries.clear();
            self.arch = la
        }
        if self.entries.is_empty() {
            self.entries.try_reserve_exact(128).ok()?;
            self.entries.resize(128, None)
        }
        Some(())
    }
    #[inline(always)]
    pub(super) fn at(&self, code: &[u8; 4096], pc: usize) -> Option<Ins> {
        let p = pc & 4095;
        let slot = &self.entries[(pc >> 2) & 127];
        let raw = u32::from_le_bytes(code.get(p..p + 4)?.try_into().ok()?);
        if let Some(s) = slot
            && s.pc == pc
            && s.raw == raw
        {
            return Some(s.i);
        }
        None
    }
    #[inline(never)]
    pub(super) fn put(&mut self, code: &[u8; 4096], pc: usize, i: Ins) {
        let p = pc & 4095;
        if let Some(bytes) = code.get(p..p + 4) {
            self.entries[(pc >> 2) & 127] = Some(Slot {
                pc,
                raw: u32::from_le_bytes(bytes.try_into().unwrap()),
                i,
            });
        }
    }
}
