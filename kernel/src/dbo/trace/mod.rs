//! Guarded trace batching for read-only, sliding-window loops. Decode a
//! remaining-length test, a pure window-extension subroutine and the common
//! continuation. Trace one path on real input and require an inductive
//! register relation AND a verified periodic prefix before committing.
use super::ir::{Cond, Pages};
mod decode;
mod probe;
mod tile;
use decode::{Ins, Kind::*, alu, compare};
pub(super) use tile::WordPattern;

type Regs = [usize; 32];
pub(super) use probe::Probe;
fn bit(i: usize) -> u32 {
    1u32 << i
}
fn base(p: usize) -> usize {
    p & !4095
}

struct Env<'a, M> {
    mem: &'a M,
    loong: bool,
    pages: [(usize, usize); 4],
    replace: usize,
}
impl<'a, M: Pages> Env<'a, M> {
    fn new(mem: &'a M, loong: bool) -> Self {
        Self {
            mem,
            loong,
            pages: [(0, 0); 4],
            replace: 0,
        }
    }
    fn resolve(&mut self, addr: usize) -> Option<usize> {
        let page = base(addr);
        let pa = if let Some((_, pa)) = self.pages.iter().find(|&&(p, q)| p == page && q != 0) {
            *pa
        } else {
            // Read-only ELF literal pools may share an RX mapping.
            let pa = self
                .mem
                .data(page, false)
                .or_else(|| self.mem.text(page).map(|code| code.as_ptr() as usize))?;
            self.pages[self.replace] = (page, pa);
            self.replace = (self.replace + 1) & 3;
            pa
        };
        Some(pa + (addr & 4095))
    }
    #[inline]
    fn read(&mut self, addr: usize, n: usize) -> Option<usize> {
        if !matches!(n, 1 | 8) || addr & (n - 1) != 0 {
            return None;
        }
        let at = self.resolve(addr)?;
        // SAFETY: Pages guarantees ordinary, resident RAM for this visit.
        // Both widths are naturally aligned inside the checked page.
        Some(unsafe {
            if n == 8 {
                (at as *const usize).read()
            } else {
                (at as *const u8).read() as usize
            }
        })
    }
}
struct Text<'a> {
    loong: bool,
    start: usize,
    code: &'a [u8; 4096],
}
impl Text<'_> {
    fn at(&self, pc: usize) -> Option<Ins> {
        if base(pc) != self.start {
            return None;
        }
        decode::decode(self.code, pc, self.loong)
    }
    #[inline(always)]
    fn cached(&self, pc: usize, cache: &mut decode::Cache) -> Option<Ins> {
        if base(pc) != self.start {
            return None;
        }
        if let Some(i) = cache.at(self.code, pc) {
            return Some(i);
        }
        let i = self.at(pc)?;
        cache.put(self.code, pc, i);
        Some(i)
    }
    fn next(&self, pc: &mut usize) -> Option<Ins> {
        let op = self.at(*pc)?;
        *pc = op.next;
        Some(op)
    }
    fn follow(&self, pc: usize) -> Option<usize> {
        let j = self.at(pc)?;
        if j.kind == If(Cond::Eq) && j.a == j.b {
            Some(j.imm)
        } else {
            Some(pc)
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct Guard {
    head: usize,
    body: usize,
    link: usize,
    target: usize,
    scratch: usize,
    limit: usize,
    cursor: usize,
    width: usize,
    chunk: usize,
}

impl Guard {
    // The edge taken on an insufficient window must set up exactly the
    // inputs of the probed function. Follow targets, not layout offsets.
    fn parse(t: &Text, head: usize, link: usize) -> Option<Self> {
        let sub = t.at(head)?;
        if sub.kind != Sub {
            return None;
        }
        let test = t.at(sub.next)?;
        if test.a != sub.dst {
            return None;
        }
        let (mut p, body) = match test.kind {
            If(Cond::Geu) => (test.next, test.imm),
            If(Cond::Ltu) => (test.imm, test.next),
            _ => return None,
        };
        // The probe may depend on an invariant gp. The bound, cursor and
        // temporary are all changed by the loop or its extension edge.
        if !t.loong && [sub.dst, sub.a, sub.b].contains(&3) {
            return None;
        }
        let mut mask = bit(0) | bit(1);
        for d in [sub.dst, sub.a, sub.b, test.b] {
            if mask & bit(d) != 0 {
                return None;
            }
            mask |= bit(d);
        }
        let arg = if t.loong { 4 } else { 10 };
        if mask & (7 << arg) != 0 {
            return None;
        }
        let mut setup = 0;
        let mut chunk = 0;
        for _ in 0..3 {
            let i = t.next(&mut p)?;
            if !matches!(i.kind, Add | Or) || i.imm != 0 || i.b != 0 {
                return None;
            }
            match i.dst {
                d if d == arg && i.a == sub.a => setup |= 1,
                d if d == arg + 1 && i.a == 0 => setup |= 2,
                d if d == arg + 2 => {
                    chunk = i.a;
                    setup |= 4;
                }
                _ => return None,
            }
        }
        if setup != 7 || mask & bit(chunk) != 0 || (7 << arg) & bit(chunk) != 0 {
            return None;
        }
        let call = t.next(&mut p)?;
        if call.kind != Call || p != link {
            return None;
        }
        let ret = t.next(&mut p)?;
        if ret.a != arg || ret.b != 0 {
            return None;
        }
        p = match ret.kind {
            If(Cond::Eq) => ret.imm,
            If(Cond::Ne) => p,
            _ => return None,
        };
        let add = t.next(&mut p)?;
        if add.kind != Add
            || add.imm != 0
            || add.dst != sub.a
            || !((add.a == sub.a && add.b == chunk) || (add.b == sub.a && add.a == chunk))
            || (p != body && t.follow(p)? != body)
        {
            return None;
        }
        Some(Self {
            head,
            body,
            link,
            target: call.imm,
            scratch: sub.dst,
            limit: sub.a,
            cursor: sub.b,
            width: test.b,
            chunk,
        })
    }
    fn locate(t: &Text, link: usize) -> Option<Self> {
        // Bound the search around the return site. Check the shape of
        // the direct call before decoding any surrounding basic blocks.
        let call = t.at(link.checked_sub(4)?)?;
        if call.kind != Call {
            return None;
        }
        let test = t.at(link)?;
        if !matches!(test.kind, If(Cond::Eq | Cond::Ne))
            || test.a != if t.loong { 4 } else { 10 }
            || test.b != 0
        {
            return None;
        }
        let low = link.saturating_sub(64).max(t.start);
        for h in (low..link.saturating_add(96)).step_by(if t.loong { 4 } else { 2 }) {
            if let Some(g) = Self::parse(t, h, link) {
                return Some(g);
            }
        }
        None
    }
    fn fixed(&self, loong: bool) -> u32 {
        bit(self.limit) | bit(self.width) | bit(self.chunk) | if loong { 0 } else { bit(3) }
    }
}

// Execute a partial iteration exactly in a private register file. Only
// forward progress reaching the verified header can ever be committed.
fn resume<M: Pages>(
    env: &mut Env<M>,
    caller: &Text,
    sub: &Text,
    g: Guard,
    mut pc: usize,
    r: &mut Regs,
    cache: &mut decode::Cache,
) -> Option<()> {
    for _ in 0..320 {
        if pc == g.head {
            return Some(());
        }
        let t = if base(pc) == caller.start {
            caller
        } else {
            sub
        };
        let i = t.cached(pc, cache)?;
        let a = r[i.a];
        let b = r[i.b];
        pc = i.next;
        match i.kind {
            If(c) => {
                if compare(c, a, b) {
                    pc = i.imm
                }
            }
            Call if pc == g.link && i.imm == g.target => {
                r[1] = pc;
                pc = i.imm
            }
            Call => return None,
            Ret if r[1] == g.link => pc = g.link,
            Ret => return None,
            Load(n) => r[i.dst] = env.read(a.wrapping_add(i.imm), n as usize)?,
            k => r[i.dst] = alu(k, a, b.wrapping_add(i.imm))?,
        }
    }
    None
}

// A fixed period, indexed by virtual address modulo stride. Repeated bytes
// are a guard on the specialization, never a substitute for checking RAM.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Tile {
    pub(super) data: [u8; 64],
    pub(super) len: usize,
}

pub(super) trait Stream: Pages {
    // Return the length of the checked prefix, limited to the visit budget.
    fn verified(&mut self, p: usize, n: usize, t: &Tile) -> usize;
}

struct Path {
    out: Regs,
    delta: usize,
    last: usize,
    reach: usize,
    affine: u32,
    assigned: u32,
}

fn path<M: Pages>(
    env: &mut Env<M>,
    t: &Text,
    g: Guard,
    entry: &Regs,
    clobber: u32,
    count: usize,
    cache: &mut decode::Cache,
) -> Option<Path> {
    // Affine registers advance one byte for each byte of cursor progress.
    // Limit and scratch depend on the refill schedule; prohibit their use
    // until they are independently overwritten in the common path.
    let fixed = g.fixed(t.loong);
    let unknown = clobber | bit(g.scratch) | bit(1);
    if (fixed | bit(g.cursor)) & unknown != 0 {
        return None;
    }
    let mut r = *entry;
    let x = r[g.cursor];
    let mut left = 0;
    let mut prev = 0;
    let mut assigned = 0u32;
    let mut affine = bit(g.cursor);
    let mut live = 0u32;
    let mut reach = 0;
    for index in 0..count {
        left = r[g.cursor].checked_sub(x)?;
        let mut defined = 0;
        let mut pc = g.body;
        for _ in 0..56 {
            if pc == g.head {
                break;
            }
            let ins = t.cached(pc, cache)?;
            pc = ins.next;
            let inputs = bit(ins.a) | bit(ins.b);
            live |= inputs & !assigned;
            if (inputs & unknown & !defined) != 0 || inputs & bit(g.limit) != 0 {
                return None;
            }
            let a = r[ins.a];
            let b = r[ins.b];
            let moving = affine & inputs;
            if let If(c) = ins.kind {
                if moving != 0 {
                    return None;
                }
                if compare(c, a, b) {
                    pc = ins.imm
                }
                continue;
            }
            if ins.dst <= 1 || fixed & bit(ins.dst) != 0 {
                return None;
            }
            let dst = bit(ins.dst);
            assigned |= dst;
            defined |= dst;
            affine &= !dst;
            r[ins.dst] = match ins.kind {
                Load(n) => {
                    let p = a.wrapping_add(ins.imm);
                    if moving != 0 {
                        if n != 1 {
                            return None;
                        }
                        reach = reach.max(p.checked_sub(x)?.checked_add(1)?);
                    }
                    env.read(p, n as usize)?
                }
                Add if moving != 0 => {
                    if affine_input_count(moving, ins.a, ins.b) != 1 {
                        return None;
                    }
                    affine |= dst;
                    a.wrapping_add(b).wrapping_add(ins.imm)
                }
                Sub if moving == bit(ins.a) && ins.a != ins.b => {
                    affine |= dst;
                    a.wrapping_sub(b)
                }
                k if moving == 0 => alu(k, a, b.wrapping_add(ins.imm))?,
                _ => return None,
            }
        }
        if pc != g.head {
            return None;
        }
        let delta = r[g.cursor].checked_sub(x)?;
        if delta <= left || delta - left > r[g.width] || delta > 64 || affine & bit(g.cursor) == 0 {
            return None;
        }
        // Another period can take the extension edge at this boundary.
        // Any value it clobbers must be locally redefined before use.
        // A refill between two substeps must not change the output map.
        if index > 0 && (prev ^ defined) & unknown != 0 {
            return None;
        }
        prev = defined;
    }
    let delta = r[g.cursor] - x;
    for j in 0..32 {
        if live & bit(j) != 0 && j != g.cursor && (affine & bit(j) != 0 || r[j] != entry[j]) {
            return None;
        }
    }
    if reach == 0 || reach > 512 {
        return None;
    }
    Some(Path {
        out: r,
        delta,
        last: left,
        reach,
        affine,
        assigned,
    })
}
fn affine_input_count(mask: u32, a: usize, b: usize) -> usize {
    usize::from(mask & bit(a) != 0) + usize::from(mask & bit(b) != 0)
}

impl Tile {
    fn sample<M: Pages>(env: &mut Env<M>, x: usize, len: usize) -> Option<Self> {
        if !(1..=64).contains(&len) {
            return None;
        }
        let mut t = Tile { len, data: [0; 64] };
        let mut index = x % len;
        if (x & 4095) + 2 * len <= 4096 {
            let p = env.resolve(x)?;
            // SAFETY: both periods are in one readable, pinned page.
            let s = unsafe { core::slice::from_raw_parts(p as *const u8, 2 * len) };
            if s[..len] != s[len..] || s[..len].contains(&0) {
                return None;
            }
            t.data[index..len].copy_from_slice(&s[..len - index]);
            t.data[..index].copy_from_slice(&s[len - index..len]);
            return Some(t);
        }
        for j in 0..len {
            let c = env.read(x.checked_add(j)?, 1)? as u8;
            if c == 0 {
                return None;
            }
            t.data[index] = c;
            index += 1;
            if index == len {
                index = 0
            }
        }
        // Cheap rejection before asking the VM to walk a long range.
        for j in 0..len {
            if env.read(x.checked_add(j + len)?, 1)? as u8 != t.data[index] {
                return None;
            }
            index += 1;
            if index == len {
                index = 0
            }
        }
        Some(t)
    }
}

impl Probe {
    pub(super) fn run<M: Stream>(
        &mut self,
        mem: &mut M,
        loong: bool,
        pc: usize,
        r: &mut Regs,
    ) -> Option<usize> {
        if r[0] != 0 || r[1] < 4 || pc & (if loong { 3 } else { 1 }) != 0 {
            return None;
        }
        let mut trial = *r;
        let link = r[1];
        let g;
        let plan;
        let tiles;
        {
            let mut env = Env::new(&*mem, loong);
            let start = base(link - 4);
            let caller = Text {
                loong,
                start,
                code: mem.text(start)?,
            };
            g = if self.hint.0 == link {
                Guard::parse(&caller, self.hint.1, link)?
            } else {
                Guard::locate(&caller, link)?
            };
            self.hint = (link, g.head);
            self.cache.begin(loong)?;
            let sub = Text {
                loong,
                start: base(g.target),
                code: mem.text(base(g.target))?,
            };
            if base(pc) != start && base(pc) != sub.start {
                return None;
            }
            resume(&mut env, &caller, &sub, g, pc, &mut trial, &mut self.cache)?;
            let x = trial[g.cursor];
            let width = trial[g.width];
            let w = trial[g.chunk];
            if !(16..=112).contains(&w)
                || width == 0
                || width > w
                || trial[g.limit].checked_sub(x)? > w * 4
            {
                return None;
            }
            self.prepare(&mut env, g.target, w, trial[3])?;
            let mut choice = None;
            for count in 1..=4 {
                let p = path(
                    &mut env,
                    &caller,
                    g,
                    &trial,
                    self.writes,
                    count,
                    &mut self.cache,
                )?;
                if p.assigned & bit(g.scratch) == 0 {
                    return None;
                }
                if let Some(t) = Tile::sample(&mut env, x, p.delta) {
                    choice = Some((p, t));
                    break;
                }
            }
            (plan, tiles) = choice?;
        }

        let x = trial[g.cursor];
        let end = trial[g.limit];
        let chunk = trial[g.chunk];
        let width = trial[g.width];
        let verified = mem.verified(x, 512 * 1024, &tiles);
        let until = x.checked_add(verified)?;
        // Only commit whole periods. Bound both the last moving load and
        // every byte potentially touched by a refill, including overshoot.
        let far = end.checked_add(until.checked_sub(end)? / chunk * chunk)?;
        let distance = far
            .checked_sub(x)?
            .checked_sub(plan.last + width)?
            .min(verified.checked_sub(plan.reach)?);
        let skip = distance / plan.delta * plan.delta;
        if skip < 2048 {
            return None;
        }
        let need = x.checked_add(skip)?.checked_add(plan.last + width)?;
        let calls = need.checked_sub(end)?.div_ceil(chunk);
        if calls == 0 {
            return None;
        }
        let limit = end.checked_add(calls.checked_mul(chunk)?)?;
        if limit > until {
            return None;
        }
        let mut out = plan.out;
        let mut env = Env::new(&*mem, loong);
        self.emit(
            &mut out,
            &mut env,
            limit - chunk,
            self.writes & !plan.assigned,
        )?;
        let mut affine = plan.affine;
        while affine != 0 {
            let d = affine.trailing_zeros() as usize;
            out[d] = out[d].wrapping_add(skip);
            affine &= affine - 1;
        }
        out[g.limit] = limit;
        out[1] = g.link;
        *r = out;
        Some(g.head)
    }
}
#[cfg(test)]
mod tests;
