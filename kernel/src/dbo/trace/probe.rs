//! Prove a bounded, read-only leaf on a non-zero byte interval. Interpret
//! instructions using tagged values, not sample bytes. Reject unknown reads,
//! wraparound, unsupported control flow and any unproved memory access.
//! The eight entries model every possible initial alignment of the stream.
use super::super::ir::Cond;
use super::decode::{Kind::*, alu, compare, decode};
use super::{Env, Pages, Regs, base, bit};
use alloc::vec::Vec;

const NEG: usize = 0usize.wrapping_sub(0x0101_0101_0101_0101);
const HI: usize = 0x8080_8080_8080_8080;
#[derive(Copy, Clone, PartialEq, Debug)]
enum Value {
    Unknown,
    Num(usize),
    Ptr(usize),
    Byte(usize),
    Word(usize),
    Minus(usize),
    Inverted(usize),
    Flags(usize),
}
use Value::*;

impl Value {
    fn plus(self, n: usize) -> Option<Value> {
        match self {
            Num(x) => Some(Num(x.wrapping_add(n))),
            Ptr(off) => Some(Ptr(off.checked_add_signed(n as isize)?)),
            Word(x) if n == NEG => Some(Minus(x)),
            _ if n == 0 && self != Unknown => Some(self),
            _ => None,
        }
    }
    fn materialize(
        self,
        p: usize,
        get: &mut impl FnMut(usize, usize) -> Option<usize>,
    ) -> Option<usize> {
        let load =
            |get: &mut dyn FnMut(usize, usize) -> Option<usize>, off| get(p.checked_add(off)?, 8);
        Some(match self {
            Unknown => return None,
            Num(x) => x,
            Ptr(o) => p.checked_add(o)?,
            Byte(o) => get(p.checked_add(o)?, 1)?,
            Word(o) => load(get, o)?,
            Minus(o) => load(get, o)?.wrapping_add(NEG),
            Inverted(o) => !load(get, o)?,
            Flags(o) => {
                let x = load(get, o)?;
                x.wrapping_add(NEG) & !x
            }
        })
    }
}

#[derive(Default)]
pub(crate) struct Probe {
    pub(super) cache: super::decode::Cache,
    pub(super) hint: (usize, usize),
    entry: usize,
    len: usize,
    loong: bool,
    gp: usize,
    image: Vec<u8>,
    loads: Vec<(usize, usize, usize)>,
    outputs: Vec<[Value; 32]>,
    pub(super) writes: u32,
}

impl Probe {
    // An unrecognized instruction or memory read cancels the proof. Keep a
    // strict limit even if the candidate is a branch to itself.
    fn alignment<M: Pages>(
        &mut self,
        env: &mut Env<M>,
        code: &[u8; 4096],
        align: usize,
        hi: &mut usize,
    ) -> Option<()> {
        let mut vars = [Unknown; 32];
        let arg = if self.loong { 4 } else { 10 };
        vars[0] = Num(0);
        vars[arg] = Ptr(0);
        vars[arg + 1] = Num(0);
        vars[arg + 2] = Num(self.len);
        if !self.loong {
            vars[3] = Num(self.gp)
        }
        let mut writes = bit(arg) | bit(arg + 1) | bit(arg + 2);
        let mut pc = self.entry;
        for _ in 0..256 {
            if pc < self.entry || pc - self.entry >= 512 || base(pc) != base(self.entry) {
                return None;
            }
            let i = decode(code, pc, self.loong)?;
            *hi = (*hi).max(i.next);
            let a = vars[i.a];
            let b = vars[i.b];
            pc = i.next;
            match i.kind {
                Ret => {
                    if vars[arg] != Num(0) || (self.loong == false && writes & bit(3) != 0) {
                        return None;
                    }
                    if self.outputs.is_empty() {
                        self.writes = writes
                    }
                    if self.writes != writes {
                        return None;
                    }
                    self.outputs.push(vars);
                    return Some(());
                }
                If(c) => {
                    let taken = match (a, b) {
                        (Num(x), Num(y)) => compare(c, x, y),
                        (Ptr(x), Ptr(y))
                            if matches!(c, Cond::Eq | Cond::Ne | Cond::Ltu | Cond::Geu) =>
                        {
                            compare(c, x, y)
                        }
                        (Byte(_), Num(0)) | (Num(0), Byte(_))
                            if matches!(c, Cond::Eq | Cond::Ne) =>
                        {
                            c == Cond::Ne
                        }
                        _ => return None,
                    };
                    if taken {
                        pc = i.imm
                    }
                    continue;
                }
                Call => return None,
                _ => {}
            }
            if i.dst == 0 || i.dst == 1 {
                return None;
            }
            writes |= bit(i.dst);
            let b = b.plus(i.imm)?;
            vars[i.dst] = match (i.kind, a, b) {
                (Load(n), Ptr(o), Num(off)) => {
                    let o = o.checked_add_signed(off as isize)?;
                    if o.checked_add(n as usize)? > self.len {
                        return None;
                    }
                    match n {
                        1 => Byte(o),
                        8 if (o + align) % 8 == 0 => Word(o),
                        _ => return None,
                    }
                }
                (Load(n), Num(x), Num(off)) => {
                    let addr = x.wrapping_add(off);
                    let value = env.read(addr, n as usize)?;
                    let item = (addr, n as usize, value);
                    if !self.loads.contains(&item) {
                        if self.loads.len() >= 6 {
                            return None;
                        }
                        self.loads.push(item);
                    }
                    Num(value)
                }
                (_, Num(x), Num(y)) => Num(alu(i.kind, x, y)?),
                (Add, v, Num(n)) | (Add, Num(n), v) => v.plus(n)?,
                (Sub, Ptr(x), Ptr(y)) => Num(x.wrapping_sub(y)),
                (Scaled(n), Num(x), v) => v.plus(x << n)?,
                (And, Ptr(x), Num(mask)) if mask <= 7 => Num((x + align) & mask),
                (Xor, Word(o), Num(usize::MAX)) => Inverted(o),
                (Xor, Num(0), v) | (Xor, v, Num(0)) if v != Unknown => v,
                (And, Minus(x), Inverted(y))
                | (And, Inverted(y), Minus(x))
                | (NotAnd, Minus(x), Word(y))
                    if x == y =>
                {
                    Flags(x)
                }
                // No byte can borrow from the next byte, because every
                // byte is >= 1. The high-bit zero detector is therefore clear.
                (And, Flags(_), Num(HI)) | (And, Num(HI), Flags(_)) => Num(0),
                _ => return None,
            };
            if let Ptr(off) = vars[i.dst]
                && off > self.len
            {
                return None;
            }
        }
        None
    }
    pub(super) fn prepare<M: Pages>(
        &mut self,
        env: &mut Env<M>,
        entry: usize,
        len: usize,
        gp: usize,
    ) -> Option<()> {
        let loong = env.loong;
        let gp = if loong { 0 } else { gp };
        let code = env.mem.text(base(entry))?;
        let start = entry & 4095;
        if self.outputs.len() == 8
            && self.entry == entry
            && self.len == len
            && self.loong == loong
            && self.gp == gp
            && code.get(start..start + self.image.len()) == Some(self.image.as_slice())
            && self
                .loads
                .iter()
                .all(|&(p, n, v)| env.read(p, n) == Some(v))
        {
            return Some(());
        }
        if !(16..=112).contains(&len) {
            return None;
        }
        self.outputs.clear();
        self.loads.clear();
        self.image.clear();
        self.loong = loong;
        self.gp = gp;
        self.entry = entry;
        self.len = len;
        self.outputs.try_reserve_exact(8).ok()?;
        self.loads.try_reserve_exact(6).ok()?;
        self.image.try_reserve_exact(516).ok()?;
        let mut hi = entry;
        for align in 0..8 {
            self.alignment(env, code, align, &mut hi)?
        }
        self.image
            .extend_from_slice(&code[start..(hi - base(entry))]);
        Some(())
    }
    pub(super) fn emit<M: Pages>(
        &self,
        r: &mut Regs,
        env: &mut Env<M>,
        p: usize,
        mut mask: u32,
    ) -> Option<()> {
        let outputs = self.outputs.get(p & 7)?;
        while mask != 0 {
            let d = mask.trailing_zeros() as usize;
            r[d] = outputs[d].materialize(p, &mut |addr, n| env.read(addr, n))?;
            mask &= mask - 1;
        }
        Some(())
    }
}
