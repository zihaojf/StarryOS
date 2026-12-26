//! Shared, single-call trace IR. Values are iteration-relative. The verified
//! fast edge lowers to one bounded byte operation and an exit register map.
//! One revalidated decode plan per address space. No guest code changes,
//! retained mappings, guest output cache or symbol-based dispatch.
use alloc::vec::Vec;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Cond {
    Eq,
    Ne,
    Lt,
    Ge,
    Ltu,
    Geu,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Op {
    Mov(u8, u8),
    Li(u8, usize),
    AddI(u8, u8, i16),
    Add(u8, u8, u8),
    AndI(u8, u8, usize),
    SextW(u8, u8),
    Ld(u8, u8, i16),
    Lw(u8, u8, i16),
    Lbu(u8, u8, i16),
    Sd(u8, u8, i16),
    Sb(u8, u8, i16),
    Branch(Cond, u8, u8, usize),
    Call(usize),
    Ret,
}
pub(super) type Decode = fn(&[u8; 4096], usize) -> Option<(Op, usize)>;
const MASK: usize = 4095;
fn page(p: usize) -> usize {
    p & !MASK
}
/// # Safety
/// Both functions return stable mappings of entire pages until run returns.
/// Text is immutable. Data must be aligned, ordinary RAM, readable, also
/// private and writable on a write request. No concurrent guest access.
pub(super) unsafe trait Pages {
    fn text(&self, base: usize) -> Option<&[u8; 4096]>;
    fn data(&self, base: usize, write: bool) -> Option<usize>;
}

struct Block<'a> {
    code: &'a [u8; 4096],
    base: usize,
    decode: Decode,
}
impl Block<'_> {
    fn at(&self, pc: usize) -> Option<(Op, usize)> {
        if page(pc) != self.base {
            return None;
        }
        (self.decode)(self.code, pc)
    }
    fn latch(&self, mut pc: usize) -> Option<usize> {
        for _ in 0..7 {
            let (op, next) = self.at(pc)?;
            match op {
                Op::Branch(Cond::Ne, _, 0, dst) if dst < pc && pc - dst <= 24 => return Some(dst),
                Op::Call(_) | Op::Mov(..) | Op::Li(..) | Op::Add(..) | Op::AddI(_, _, -1) => {
                    pc = next
                }
                _ => return None,
            }
        }
        None
    }
}
#[derive(Clone, Copy)]
struct Caller {
    head: usize,
    call: usize,
    entry: usize,
    link: usize,
    latch: usize,
    exit: usize,
    base: u8,
    arg: u8,
    literal: Option<(u8, usize, usize)>,
    counter: u8,
    dec: usize,
    reduce: Option<(u8, u8, usize)>,
}
impl Caller {
    fn lift(block: &Block, head: usize, sp: u8) -> Option<Self> {
        let (Op::Mov(arg, base), mut pc) = block.at(head)? else {
            return None;
        };
        let (mut literal, mut reduce, mut dec, mut call) = (None, None, None, None);
        for _ in 0..6 {
            let (op, next) = block.at(pc)?;
            match op {
                Op::Li(d, k) if literal.is_none() && call.is_none() => literal = Some((d, k, pc)),
                Op::AddI(d, a, -1) if d == a && dec.is_none() => dec = Some((d, pc)),
                Op::Call(dst) if call.is_none() => call = Some((pc, dst, next)),
                Op::Add(d, a, b) if d == a && call.is_some() && reduce.is_none() => {
                    reduce = Some((d, b, pc))
                }
                Op::Branch(Cond::Ne, counter, 0, dst) if dst == head => {
                    let (call, entry, link) = call?;
                    let (d, dec) = dec?;
                    if counter != d {
                        return None;
                    }
                    let mut mask = 3u32 | (1 << sp);
                    for reg in [
                        Some(base),
                        Some(arg),
                        Some(counter),
                        literal.map(|t| t.0),
                        reduce.map(|t| t.0),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        if mask & (1 << reg) != 0 {
                            return None;
                        }
                        mask |= 1 << reg;
                    }
                    return Some(Self {
                        head,
                        call,
                        entry,
                        link,
                        latch: pc,
                        exit: next,
                        base,
                        arg,
                        literal,
                        counter,
                        dec,
                        reduce,
                    });
                }
                _ => return None,
            }
            pc = next;
        }
        None
    }
    // Finish only the arithmetic suffix of an already returned call. For a
    // partial prefix, reconstruct the live loop header and validate it below.
    fn normalize(&self, pc: usize, in_body: bool, r: &mut [usize; 32]) -> Option<bool> {
        let c = self.counter as usize;
        if !in_body && pc >= self.link {
            if pc != self.latch && pc != self.dec && self.reduce.is_none_or(|t| t.2 != pc) {
                return None;
            }
            if self.dec >= pc {
                r[c] = r[c].wrapping_sub(1);
            }
            if let Some((a, b, at)) = self.reduce
                && at >= pc
            {
                // Addition can precede the decrement. A legal reduction
                // operand will be a byte, never the induction register.
                if b == self.counter {
                    return None;
                }
                r[a as usize] = r[a as usize].wrapping_add(r[b as usize]);
            }
            return Some(true);
        }
        if !in_body
            && pc != self.head
            && pc != self.call
            && pc != self.dec
            && self.literal.is_none_or(|t| t.2 != pc)
        {
            return None;
        }
        if self.dec < if in_body { self.call } else { pc } {
            r[c] = r[c].wrapping_add(1);
        }
        Some(pc == self.head && !in_body)
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum V {
    Live(u8),
    K(usize),
    Object,
    Ptr,
    Limit,
    Next,
    Byte,
    Frame,
}
impl V {
    fn imm(self) -> Option<usize> {
        if let Self::K(x) = self { Some(x) } else { None }
    }
}
// The only mutable locations permitted in an inlined body are a cursor,
// the selected byte, and up to four exact callee-save slots.
#[derive(Clone, Copy)]
struct Spill {
    offset: usize,
    value: V,
}
#[derive(Clone, Copy)]
struct Trace {
    // Only immediate loads may influence branches other than start < end.
    // Remember the first two, and decline to cache longer dependency lists.
    guards: [Option<(usize, i32)>; 2],
    reusable: bool,
    limit_offset: usize,
    after_ret: usize,
    regs: [V; 32],
    meta: usize,
    object: usize,
    lo: usize,
    hi: usize,
    cursor: Option<usize>,
    start: usize,
    end: Option<usize>,
    guarded: bool,
    stored: bool,
    transfer: Option<Option<u8>>,
    frame: Option<(usize, usize)>,
    slots: [Option<Spill>; 4],
}
impl Trace {
    fn field(&mut self, off: i16, n: usize) -> Option<usize> {
        let addr = self.object.checked_add_signed(off as isize)?;
        let pos = addr & MASK;
        if page(addr) != page(self.object) || pos & (n - 1) != 0 {
            return None;
        }
        self.lo = self.lo.min(pos);
        self.hi = self.hi.max(pos + n);
        Some(pos)
    }
    fn slot(&self, off: i16) -> Option<usize> {
        let (base, n) = self.frame?;
        let k = usize::try_from(off).ok()?;
        (k & 7 == 0 && k + 8 <= n).then_some((base & MASK) + k)
    }
    fn value(&self, v: V, r: &[usize; 32], i: usize, byte: usize) -> Option<usize> {
        Some(match v {
            V::Live(a) => r[a as usize],
            V::K(n) => n,
            V::Ptr => self.start + i,
            V::Next => self.start + i + 1,
            V::Limit => self.end?,
            V::Byte => byte,
            V::Object => self.object,
            V::Frame => self.frame?.0,
        })
    }
    fn branch(&mut self, cond: Cond, a: V, b: V) -> Option<bool> {
        if a == V::Ptr && b == V::Limit && self.start < self.end? {
            let take = match cond {
                Cond::Ne | Cond::Ltu => true,
                Cond::Eq | Cond::Geu => false,
                _ => return None,
            };
            self.guarded = true;
            return Some(take);
        }
        let (x, y) = (a.imm()?, b.imm()?);
        Some(match cond {
            Cond::Eq => x == y,
            Cond::Ne => x != y,
            Cond::Lt => (x as isize) < (y as isize),
            Cond::Ge => (x as isize) >= (y as isize),
            Cond::Ltu => x < y,
            Cond::Geu => x >= y,
        })
    }
    fn inline(
        &mut self,
        block: &Block,
        caller: &Caller,
        sp: u8,
        r: &[usize; 32],
        resume: Option<usize>,
    ) -> Option<()> {
        let mut pc = caller.entry;
        let mut checked = resume.is_none();
        for _ in 0..28 {
            if resume == Some(pc) {
                // Replay only side-effect-free prefixes. Once a store has
                // executed we cannot infer the pre-store state from RAM.
                if self.stored || self.frame.is_some() {
                    return None;
                }
                for (d, &v) in self.regs.iter().enumerate() {
                    if self.value(v, r, 0, 0)? != r[d] {
                        return None;
                    }
                }
                checked = true;
            }
            let (op, next) = block.at(pc)?;
            let v = &mut self.regs;
            match op {
                Op::Mov(d, a) => v[d as usize] = v[a as usize],
                Op::Li(d, k) => v[d as usize] = V::K(k),
                Op::AndI(d, a, k) => v[d as usize] = V::K(v[a as usize].imm()? & k),
                Op::SextW(d, a) => v[d as usize] = V::K(v[a as usize].imm()? as i32 as usize),
                Op::AddI(d, a, k)
                    if d == sp
                        && a == sp
                        && k < 0
                        && v[d as usize] == V::Live(sp)
                        && self.frame.is_none() =>
                {
                    let n = -(k as isize) as usize;
                    let start = r[d as usize].checked_sub(n)?;
                    if start & 7 != 0 || (start & MASK) + n > 4096 {
                        return None;
                    }
                    self.frame = Some((start, n));
                    v[d as usize] = V::Frame;
                }
                Op::AddI(d, a, k)
                    if d == sp
                        && a == sp
                        && v[d as usize] == V::Frame
                        && k as usize == self.frame?.1 =>
                {
                    v[d as usize] = V::Live(sp)
                }
                Op::Sd(s, a, k) if v[a as usize] == V::Frame => {
                    let val = v[s as usize];
                    if val != V::Live(s) && !(s == 1 && val == V::K(caller.link)) {
                        return None;
                    }
                    let offset = self.slot(k)?;
                    if self.slots.iter().flatten().any(|s| s.offset == offset) {
                        return None;
                    }
                    *self.slots.iter_mut().find(|s| s.is_none())? =
                        Some(Spill { offset, value: val });
                }
                Op::Ld(d, a, k) if v[a as usize] == V::Frame => {
                    let offset = self.slot(k)?;
                    let saved = self
                        .slots
                        .iter()
                        .flatten()
                        .find(|s| s.offset == offset)?
                        .value;
                    self.regs[d as usize] = saved;
                }
                Op::Lw(d, a, k) if v[a as usize] == V::Object && self.cursor.is_none() => {
                    let offset = self.field(k, 4)?;
                    // SAFETY: field checks alignment and page membership.
                    let word = unsafe { ((self.meta + offset) as *const i32).read() };
                    if let Some(slot) = self.guards.iter_mut().find(|g| g.is_none()) {
                        *slot = Some((offset, word));
                    } else {
                        self.reusable = false;
                    }
                    self.regs[d as usize] = V::K(word as usize);
                }
                Op::Ld(d, a, k) if v[a as usize] == V::Object && self.end.is_none() => {
                    let (lo, hi) = (self.lo, self.hi);
                    let offset = self.field(k, 8)?;
                    // SAFETY: an aligned field on the validated metadata page.
                    let word = unsafe { ((self.meta + offset) as *const usize).read() };
                    self.regs[d as usize] = if let Some(cursor) = self.cursor {
                        if cursor == offset {
                            return None;
                        }
                        self.limit_offset = offset;
                        self.end = Some(word);
                        V::Limit
                    } else {
                        if offset < hi && lo < offset + 8 {
                            return None;
                        }
                        self.cursor = Some(offset);
                        self.start = word;
                        V::Ptr
                    };
                }
                Op::Branch(c, a, b, dst) => {
                    let (x, y) = (v[a as usize], v[b as usize]);
                    if self.branch(c, x, y)? {
                        if dst <= pc {
                            return None;
                        }
                        pc = dst;
                        continue;
                    }
                }
                Op::AddI(d, a, 1) if v[a as usize] == V::Ptr && self.guarded => {
                    v[d as usize] = V::Next
                }
                Op::Sd(s, a, k)
                    if v[a as usize] == V::Object && v[s as usize] == V::Next && !self.stored =>
                {
                    if self.field(k, 8)? != self.cursor? {
                        return None;
                    }
                    self.stored = true;
                }
                Op::Sb(s, a, 0)
                    if v[a as usize] == V::Ptr && self.stored && self.transfer.is_none() =>
                {
                    self.transfer = Some(Some(v[s as usize].imm()? as u8));
                }
                Op::Lbu(d, a, 0)
                    if v[a as usize] == V::Ptr && self.stored && self.transfer.is_none() =>
                {
                    self.transfer = Some(None);
                    v[d as usize] = V::Byte;
                }
                Op::Ret
                    if checked && v[1] == V::K(caller.link) && v[sp as usize] == V::Live(sp) =>
                {
                    for (i, &x) in v.iter().enumerate() {
                        if matches!(x,V::Live(s) if s as usize!=i) || x == V::Frame {
                            return None;
                        }
                    }
                    if v[caller.base as usize] != V::Live(caller.base)
                        || v[caller.counter as usize] != V::Live(caller.counter)
                    {
                        return None;
                    }
                    // An input spilled by the final call must not have
                    // changed in earlier calls (except count and reduction,
                    // whose final entry values are computed separately).
                    for saved in self.slots.iter().flatten() {
                        if let V::Live(s) = saved.value {
                            if v[s as usize] != saved.value {
                                return None;
                            }
                        }
                    }
                    match (self.transfer?, caller.reduce) {
                        (Some(_), None) => (),
                        (None, Some((a, b, _)))
                            if v[a as usize] == V::Live(a) && v[b as usize] == V::Byte =>
                        {
                            ()
                        }
                        _ => return None,
                    }
                    self.after_ret = next;
                    return Some(());
                }
                _ => return None,
            }
            pc = next;
        }
        None
    }
}

// Sum disjoint 16-bit lanes. At most 256 bytes in total, so no
// carry can escape. The short leading and trailing fragments stay scalar.
fn sum(bytes: &[u8]) -> usize {
    // SAFETY: plain u64 values, no padding, no uninitialized data.
    let (pre, words, post) = unsafe { bytes.align_to::<u64>() };
    let mut total = pre.iter().chain(post).map(|b| *b as usize).sum::<usize>();
    // Fold full groups of equal words by multiplicity. An exact
    // comparison of every lane is cheaper than eight separate byte sums.
    // Continue with the regular reduction at the first differing group.
    let mut words = words;
    if words.len() >= 8 && words[0] == words[1] {
        let v = words[0];
        let n = words.len();
        while words.len() >= 8
            && words[0] == v
            && words[1] == v
            && words[2] == v
            && words[3] == v
            && words[4] == v
            && words[5] == v
            && words[6] == v
            && words[7] == v
        {
            words = &words[8..];
        }
        let mask = 0x00ff00ff00ff00ff;
        let lanes = (v & mask) + ((v >> 8) & mask);
        total += (n - words.len()) * (lanes.wrapping_mul(0x0001000100010001) >> 48) as usize;
    }
    for chunk in words.chunks(32) {
        let mut lanes = 0u64;
        let mask = 0x00ff00ff00ff00ff;
        for &v in chunk {
            lanes += (v & mask) + ((v >> 8) & mask)
        }
        total += (lanes.wrapping_mul(0x0001000100010001) >> 48) as usize;
    }
    total
}
// A sample may be after the last observable store, with the callee's
// stack still active. Interpret just its straight-line, read-only suffix in
// a private register copy. A failed check never changes the guest state.
fn finish_return<M: Pages>(
    mem: &M,
    code: &Block<'_>,
    mut pc: usize,
    link: usize,
    mut r: [usize; 32],
) -> Option<[usize; 32]> {
    let mut cache = None;
    for _ in 0..10 {
        let (op, next) = code.at(pc)?;
        let (dst, value) = match op {
            Op::Ret if r[1] == link => return Some(r),
            Op::Mov(d, a) => (d, r[a as usize]),
            Op::AddI(d, a, k) => (d, r[a as usize].wrapping_add_signed(k as isize)),
            Op::Ld(d, a, k) | Op::Lbu(d, a, k) => {
                let addr = r[a as usize].checked_add_signed(k as isize)?;
                let base = page(addr);
                let p = match cache {
                    Some((b, p)) if base == b => p,
                    _ => {
                        let p = mem.data(base, false)?;
                        cache = Some((base, p));
                        p
                    }
                };
                let pa = p + (addr & MASK);
                // SAFETY: a stable normal read mapping until this call ends,
                // and the alignment check keeps a word within its page.
                let value = match op {
                    Op::Ld(..) if addr & 7 == 0 => unsafe { (pa as *const usize).read() },
                    Op::Lbu(..) => unsafe { (pa as *const u8).read() as usize },
                    _ => return None,
                };
                (d, value)
            }
            _ => return None,
        };
        if dst == 0 {
            return None;
        }
        r[dst as usize] = value;
        pc = next;
    }
    None
}

// Code is compared by value on every reuse, including both ends of
// taken branches. A single immutable RX page must contain each region.
fn image<'p>(code: &Block<'p>, start: usize, end: usize) -> Option<&'p [u8]> {
    let lo = start.checked_sub(code.base)? & !7;
    let hi = end.checked_sub(code.base)?.checked_add(7)? & !7;
    code.code.get(lo..hi)
}

struct Template {
    caller: Caller,
    trace: Trace,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Plans(Vec<Template>,pub(super) super::trace::Probe);
impl Plans {
    fn put(&mut self, c: Caller, t: &Trace, outer: &Block<'_>, inner: &Block<'_>) -> Option<()> {
        if !t.reusable || t.after_ret.checked_sub(c.entry)? > 768 {
            return None;
        }
        let a = image(outer, c.head, c.exit)?;
        let b = image(inner, c.entry, t.after_ret)?;
        // Keep allocation fallible and bounded. Store no host/physical
        // address and never refer to the guest's old buffer on a hit.
        let mut trace = *t;
        trace.meta = 0;
        trace.start = 0;
        trace.end = None;
        if self.0.is_empty() {
            self.0.try_reserve_exact(1).ok()?;
            self.0.push(Template {
                caller: c,
                trace,
                bytes: Vec::new(),
            });
        }
        let slot = &mut self.0[0];
        slot.bytes.clear();
        slot.bytes.try_reserve_exact(a.len() + b.len()).ok()?;
        slot.bytes.extend_from_slice(a);
        slot.bytes.extend_from_slice(b);
        slot.caller = c;
        slot.trace = trace;
        Some(())
    }
}
impl Template {
    fn blocks<'a, M: Pages>(
        &self,
        mem: &'a M,
        here: &Block<'a>,
        pc: usize,
        ra: usize,
    ) -> Option<(Caller, Block<'a>, Block<'a>, bool)> {
        let c = self.caller;
        let inside = if (c.head..c.exit).contains(&pc) {
            false
        } else if (c.entry..self.trace.after_ret).contains(&pc)
            && ra == c.link
            && pc - c.entry <= 512
        {
            true
        } else {
            return None;
        };
        let resolve = |base| -> Option<Block<'a>> {
            Some(Block {
                base,
                decode: here.decode,
                code: if base == here.base {
                    here.code
                } else {
                    mem.text(base)?
                },
            })
        };
        let outer = resolve(page(c.head))?;
        let inner = resolve(page(c.entry))?;
        let a = image(&outer, c.head, c.exit)?;
        let b = image(&inner, c.entry, self.trace.after_ret)?;
        if self.bytes.get(..a.len()) != Some(a) || self.bytes.get(a.len()..) != Some(b) {
            return None;
        }
        Some((c, outer, inner, inside))
    }

    fn bind(&self, meta: usize, object: usize, sp: usize) -> Option<Trace> {
        let t = &self.trace;
        if object != t.object
            || t.frame
                .is_some_and(|(base, n)| base.checked_add(n) != Some(sp))
        {
            return None;
        }
        // SAFETY: aligned offsets were established by Trace::field for
        // this same object. The live metadata page was freshly checked.
        unsafe {
            for &(off, value) in t.guards.iter().flatten() {
                if ((meta + off) as *const i32).read() != value {
                    return None;
                }
            }
            let start = ((meta + t.cursor?) as *const usize).read();
            let end = ((meta + t.limit_offset) as *const usize).read();
            if start >= end {
                return None;
            }
            Some(Trace {
                meta,
                start,
                end: Some(end),
                ..*t
            })
        }
    }
}

#[cfg(test)]
pub(super) fn run<M: Pages>(
    mem: &M,
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    decode: Decode,
    sp: u8,
) -> Option<usize> {
    run_cached(mem, code, pc, regs, decode, sp, &mut Plans::default())
}

#[cfg(test)]
pub(super) fn run_cached<M: Pages>(
    mem: &M,
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    decode: Decode,
    sp: u8,
    plans: &mut Plans,
) -> Option<usize> {
    run_sample(mem, code, pc, regs, decode, sp, plans).map(|(pc, _)| pc)
}

/// The second result requests discovery after a possible buffer flush.
/// It never authorizes reusing a mapping or skipping a syscall.
pub(super) fn run_sample<M: Pages>(
    mem: &M,
    code: &[u8; 4096],
    pc: usize,
    regs: &mut [usize; 32],
    decode: Decode,
    sp: u8,
    plans: &mut Plans,
) -> Option<(usize, bool)> {
    let here = Block {
        base: page(pc),
        code,
        decode,
    };
    let cached = plans
        .0
        .first()
        .and_then(|t| t.blocks(mem, &here, pc, regs[1]));
    let reuse = cached.is_some();
    let (caller, outer, inner, inside) = if let Some(saved) = cached {
        saved
    } else if let Some(head) = here.latch(pc) {
        let c = Caller::lift(&here, head, sp)?;
        let base = page(c.entry);
        let body = Block {
            code: if base == here.base {
                code
            } else {
                mem.text(base)?
            },
            base,
            decode,
        };
        (c, here, body, false)
    } else {
        let ra = regs[1];
        let base = page(ra);
        let prior = ra.checked_sub(4)?;
        let outer = Block {
            code: if base == here.base {
                code
            } else {
                mem.text(base)?
            },
            base,
            decode,
        };
        let (Op::Call(entry), link) = outer.at(prior)? else {
            return None;
        };
        if link != ra || page(entry) != here.base || pc < entry || pc - entry > 512 {
            return None;
        }
        let c = Caller::lift(&outer, outer.latch(ra)?, sp)?;
        if c.call != prior || c.entry != entry {
            return None;
        }
        (c, outer, here, true)
    };
    let returned = inside
        .then(|| finish_return(mem, &inner, pc, caller.link, *regs))
        .flatten();
    let resume = if returned.is_some() { caller.link } else { pc };
    let body = inside && returned.is_none();
    let mut r = returned.unwrap_or(*regs);
    let from_head = caller.normalize(resume, body, &mut r)?;
    let count = r[caller.counter as usize];
    if count < 256 {
        return None;
    }
    let object = r[caller.base as usize];
    let meta = mem.data(page(object), true)?;
    let valid = |p: usize| p != outer.code.as_ptr() as usize && p != inner.code.as_ptr() as usize;
    if !valid(meta) {
        return None;
    }

    if !from_head && !body && r[caller.arg as usize] != object {
        return None;
    }
    if let Some((d, k, at)) = caller.literal {
        if !from_head && !body && at < pc && r[d as usize] != k {
            return None;
        }
    }
    let bound = if reuse && !body {
        plans.0[0].bind(meta, object, r[sp as usize])
    } else {
        None
    };
    let t = if let Some(t) = bound {
        t
    } else {
        let mut v = core::array::from_fn(|d| V::Live(d as u8));
        v[0] = V::K(0);
        v[1] = V::K(caller.link);
        v[caller.arg as usize] = V::Object;
        if let Some((d, k, _)) = caller.literal {
            v[d as usize] = V::K(k);
        }
        let mut t = Trace {
            guards: [None; 2],
            reusable: true,
            limit_offset: 0,
            after_ret: 0,
            regs: v,
            meta,
            object,
            lo: 4096,
            hi: 0,
            cursor: None,
            start: 0,
            end: None,
            guarded: false,
            stored: false,
            transfer: None,
            frame: None,
            slots: [None; 4],
        };
        // A partially executed body observes the post-decrement value at
        // call entry. Do not validate its live registers against a reconstructed
        // header in which the induction register has already been rewound.
        let snapshot = if body { &*regs } else { &r };
        t.inline(&inner, &caller, sp, snapshot, body.then_some(pc))?;
        if !reuse || !body {
            let _ = plans.put(caller, &t, &outer, &inner);
        }
        t
    };
    let byte = t.transfer?;
    let pos = t.start & MASK;
    let available = count.min(t.end?.checked_sub(t.start)?);
    let mut n = available.min(4096 - pos);
    if available < 256 {
        return None;
    }
    let frame = mem.data(page(t.start), byte.is_some())?;
    if !valid(frame) || (frame == meta && pos < t.hi && t.lo < pos + n) {
        return None;
    }
    let stack = if let Some((addr, _)) = t.frame {
        let s = mem.data(page(addr), true)?;
        if !valid(s) || s == frame || s == meta {
            return None;
        }
        s
    } else {
        0
    };
    // A user buffer can cross multiple physical frames. Only extend
    // across distinct resident pages with identical permissions. Stay
    // within three physical pages per visit, and never speculate stores.
    let mut segments = [(0usize, 0usize); 3];
    segments[0] = (frame + pos, n);
    for index in 1..segments.len() {
        if n == available {
            break;
        }
        let addr = t.start.checked_add(n)?;
        let Some(next) = mem.data(addr, byte.is_some()) else {
            break;
        };
        if !valid(next) || next == meta || next == stack
            || segments[..index].iter().any(|&(a, _)| page(a) == next)
        {
            break;
        }
        let len = (available - n).min(4096);
        segments[index] = (next, len);
        n += len;
    }
    if n < 256 {
        return None;
    }
    let cursor = meta + t.cursor?;
    let (last, delta) = if let Some(b) = byte {
        (b as usize, 0)
    } else {
        // SAFETY: bounds and permissions were checked above. This immutable
        // borrow ends before committing any writes, including same-page ones.
        let mut last = 0;
        let mut delta = 0;
        for &(src, len) in &segments {
            if len == 0 {
                break;
            }
            // SAFETY: each read stays inside one verified page.
            let bytes = unsafe { core::slice::from_raw_parts(src as *const u8, len) };
            last = bytes[len - 1] as usize;
            delta += sum(bytes);
        }
        (last, delta)
    };
    // Snapshot the *last* call entry, including the pre/post decrement
    // distinction. Spills remain observable after the function returns.
    let c = caller.counter as usize;
    r[c] = count - n + usize::from(caller.dec > caller.call);
    if let Some((a, ..)) = caller.reduce {
        r[a as usize] = r[a as usize].wrapping_add(delta - last)
    }
    let mut spills = [(0, 0); 4];
    for (slot, s) in spills.iter_mut().zip(t.slots.iter().flatten()) {
        *slot = (stack + s.offset, t.value(s.value, &r, n - 1, last)?);
    }
    for (d, &x) in t.regs.iter().enumerate() {
        if !matches!(x, V::Live(_)) {
            r[d] = t.value(x, &r, n - 1, last)?
        }
    }
    r[c] = count - n;
    if let Some((a, ..)) = caller.reduce {
        r[a as usize] = r[a as usize].wrapping_add(last)
    }
    let filled_output = byte.is_some() && t.start + n == t.end?;
    // Commit point. No fallible operations from here to publishing the PC.
    // SAFETY: private resident pages, no alias between effects or with text.
    unsafe {
        if let Some(b) = byte {
            for &(dst, len) in &segments {
                if len == 0 {
                    break;
                }
                core::ptr::write_bytes(dst as *mut u8, b, len);
            }
        }
        (cursor as *mut usize).write(t.start + n);
        for (dst, value) in spills {
            if dst != 0 {
                (dst as *mut usize).write(value)
            }
        }
    }
    *regs = r;
    Some((if count == n { caller.exit } else { caller.head }, filled_output))
}

#[cfg(test)]
mod byte_sum_tests {
    #[test]
    fn repeated_words_keep_edges_and_first_mismatch() {
        #[repr(align(8))]
        struct Aligned([u8; 4096]);
        for value in [0, 1, 127, 254, 255] {
            let mut b = Aligned([value; 4096]);
            for off in 0..8 {
                for len in [0, 1, 7, 8, 48, 63, 64, 65, 127, 128, 256, 257, 4096 - off] {
                    for j in [0, 8, 15, 16, 31, 47, 63, 64, 127, 188, 4095] {
                        b.0[j] ^= 0xff;
                        let data = &b.0[off..off + len];
                        assert_eq!(
                            super::sum(data),
                            data.iter().map(|&v| v as usize).sum::<usize>()
                        );
                        b.0[j] ^= 0xff;
                    }
                }
            }
        }
    }
}
