//! Standalone differential tests. Run with rustc --edition 2024 --test tests/dbo.rs.
#![allow(dead_code)]
#[path = "../kernel/src/dbo/la_fill.rs"]
mod la_fill;
#[path = "../kernel/src/dbo/la_scan.rs"]
mod la_scan;
#[path = "../kernel/src/dbo/la_sum.rs"]
mod la_sum;
#[path = "../kernel/src/dbo/rv_fill.rs"]
mod rv_fill;

/// A contiguous resident prefix. The first byte outside the slice models
/// an absent page or a permission failure.
struct Memory<'a> {
    base: usize,
    bytes: &'a mut [u8],
}
impl<'a> Memory<'a> {
    fn new(base: usize, bytes: &'a mut [u8]) -> Self {
        Self { base, bytes }
    }
    fn span(&self, addr: usize, n: usize) -> &[u8] {
        let b = self
            .bytes
            .get(addr.wrapping_sub(self.base)..)
            .unwrap_or_default();
        &b[..n.min(b.len())]
    }
    fn read_word(&self, addr: usize) -> Option<usize> {
        Some(usize::from_le_bytes(self.span(addr, 8).try_into().ok()?))
    }
    fn scan(&self, addr: usize, n: usize, other: Option<u8>) -> usize {
        self.span(addr, n)
            .iter()
            .take_while(|&&b| b != 0 && Some(b) != other)
            .count()
    }
    fn sum64(&self, addr: usize, len: usize) -> (usize, usize) {
        let chunks = self.span(addr, len).chunks_exact(8);
        (
            chunks.len() * 8,
            chunks.fold(0usize, |x, b| {
                x.wrapping_add(usize::from_le_bytes(b.try_into().unwrap()))
            }),
        )
    }
    fn fill(&mut self, addr: usize, n: usize, b: u8, step: usize) -> usize {
        let k = self.span(addr, n).len() / step * step;
        if k > 0 {
            self.bytes[addr - self.base..][..k].fill(b);
        }
        k
    }
}

const SCAN_LIMIT: usize = 128 * 1024;
#[path = "../kernel/src/dbo/rv_scan.rs"]
mod rv_scan;
impl Memory<'_> {
    fn scan_carry(&self, addr: usize, n: usize, other: u8) -> usize {
        let m: usize = 0x7efe_fefe_fefe_feff;
        self.span(addr, n)
            .chunks_exact(8)
            .take_while(|bytes| {
                let x = usize::from_le_bytes((*bytes).try_into().unwrap());
                let y = x ^ usize::from_ne_bytes([other; 8]);
                (((x.wrapping_add(m) ^ x) & (y.wrapping_add(m) ^ y)) | m) == usize::MAX
            })
            .count()
            * 8
    }
}

#[path = "../kernel/src/dbo/reduce.rs"]
mod reduce;
#[path = "../kernel/src/dbo/rv_sum.rs"]
mod rv_sum;
impl Memory<'_> {
    fn rx_page(&self, addr: usize) -> Option<&[u8; 4096]> {
        let page = self.span(addr, PAGE);
        if page.as_ptr().addr() & 7 != 0 {
            return None;
        }
        page.try_into().ok()
    }
}

extern crate alloc;
#[path = "../kernel/src/dbo/trace/mod.rs"]
mod trace;
const PAGE: usize = 4096;
#[path = "../kernel/src/dbo/cache.rs"]
mod cache;
impl Memory<'_> {
    fn apply_reduction(
        &mut self,
        block: reduce::Block,
        index: usize,
        regs: &mut [usize; 32],
    ) -> Option<usize> {
        block.execute(index, regs, self)
    }
}

#[test]
fn decoded_cache_requires_unchanged_code_and_exact_pc() {
    #[repr(align(8))]
    struct Pages([u8; PAGE * 2]);
    let mut pages = Pages([0xc3; PAGE * 2]);
    let mem = Memory::new(0x10000, &mut pages.0);
    for pair in [6, 8] {
        let head = 0x10fc2;
        let block = reduce::Block {
            head,
            words: 128,
            pair,
            ptr: 5,
            bound: 6,
            acc: 7,
            sum: 8,
            tmp: 9,
        };
        let decoded = cache::Cache::capture(block, &mem).unwrap();
        let mut pcs = vec![head];
        for i in 0..127 {
            pcs.extend([head + i * pair + 4, head + i * pair + 8]);
        }
        pcs.extend([
            head + 127 * pair + 4,
            head + 128 * pair,
            head + 128 * pair + 4,
        ]);
        for pc in (head - 2..head + 128 * pair + 10).step_by(2) {
            assert_eq!(
                decoded
                    .lookup(pc, &mem, mem.rx_page(pc & !(PAGE - 1)).unwrap())
                    .map(|(_, i)| i),
                pcs.iter().position(|&x| x == pc)
            );
        }
        for off in [0xfc2, 0xffe, 0x1000, 0x1002, 0xfc2 + 128 * pair + 7] {
            mem.bytes[off] ^= 1;
            assert!(
                decoded
                    .lookup(head, &mem, mem.rx_page(head & !(PAGE - 1)).unwrap())
                    .is_none()
            );
            mem.bytes[off] ^= 1;
        }
        assert!(
            decoded
                .lookup(head, &mem, mem.rx_page(head & !(PAGE - 1)).unwrap())
                .is_some()
        );
        let short = Memory::new(0x10000, &mut mem.bytes[..4096]);
        assert!(
            decoded
                .lookup(head, &short, short.rx_page(head & !(PAGE - 1)).unwrap())
                .is_none()
        );
    }
}

#[path = "../kernel/src/dbo/ir.rs"]
mod ir;
#[path = "../kernel/src/dbo/ir_la.rs"]
mod ir_la;
#[path = "../kernel/src/dbo/ir_rv.rs"]
mod ir_rv;
#[cfg(test)]
mod inline {
    use super::ir::{self, Cond, Op, Pages};
    use std::cell::UnsafeCell;
    const HEAD: usize = 0x1000;
    const BODY: usize = 0x2000;
    const OBJ: usize = 0x3000;
    const DATA: usize = 0x4000;
    #[repr(align(4096))]
    struct Ram(UnsafeCell<[u8; 8192]>);
    struct Map {
        code: [u8; 4096],
        body: [u8; 4096],
        ram: Box<Ram>,
        writable: bool,
    }
    // SAFETY: fixture owns both stable, exclusive data pages for each run.
    unsafe impl Pages for Map {
        fn text(&self, base: usize) -> Option<&[u8; 4096]> {
            match base {
                HEAD => Some(&self.code),
                BODY => Some(&self.body),
                _ => None,
            }
        }
        fn data(&self, base: usize, write: bool) -> Option<usize> {
            if base != OBJ && (base != DATA || write && !self.writable) {
                return None;
            }
            Some(self.ram.0.get() as usize + (base - OBJ))
        }
    }
    impl Map {
        fn new(read: bool, p: usize, n: usize) -> Self {
            let mut m = Self {
                code: [0; 4096],
                body: [0; 4096],
                ram: Box::new(Ram(UnsafeCell::new([0xff; 8192]))),
                writable: true,
            };
            m.code[0] = read as u8;
            m.body[0] = read as u8;
            m.ram.0.get_mut()[64..72].copy_from_slice(&p.to_ne_bytes());
            m.ram.0.get_mut()[96..104].copy_from_slice(&(p + n).to_ne_bytes());
            m
        }
        fn run(&self, pc: usize, r: &mut [usize; 32]) -> Option<usize> {
            ir::run(self, self.text(pc & !4095).unwrap(), pc, r, decode, 2)
        }
        fn decline(&mut self, pc: usize, r: [usize; 32]) {
            let old = *self.ram.0.get_mut();
            let mut out = r;
            assert_eq!(self.run(pc, &mut out), None);
            assert_eq!(out, r);
            assert_eq!(*self.ram.0.get_mut(), old);
        }
    }
    // Synthetic IR with a disjoint code page, different cursor layout and
    // register numbering from the guest test. One byte controls the variant.
    fn decode(code: &[u8; 4096], pc: usize) -> Option<(Op, usize)> {
        let read = code[0] != 0;
        let op = match pc {
            0x1000 => Op::Mov(6, 13),
            0x1004 => Op::Li(7, 0xab),
            0x1008 => Op::Call(BODY),
            0x100c => Op::AddI(14, 14, -1),
            0x1010 if read => Op::Add(15, 15, 7),
            0x1010 | 0x1014 => Op::Branch(Cond::Ne, 14, 0, HEAD),
            0x2000 => Op::Ld(8, 6, 64),
            0x2004 => Op::Ld(9, 6, 96),
            0x2008 => Op::Branch(Cond::Geu, 8, 9, 0x2100),
            0x200c => Op::AddI(10, 8, 1),
            0x2010 => Op::Sd(10, 6, 64),
            0x2014 if code[1] != 0 => Op::Sb(7, 8, 1),
            0x2014 if read => Op::Lbu(7, 8, 0),
            0x2014 => Op::Sb(7, 8, 0),
            0x2018 => Op::Ret,
            _ => return None,
        };
        Some((op, pc + 4))
    }
    fn inputs() -> [usize; 32] {
        let mut r = [0; 32];
        r[13] = OBJ;
        r[14] = 4096;
        r[15] = usize::MAX;
        r
    }
    #[test]
    fn only_output_limit_hints_the_following_write() {
        for (read, n, count, hint) in [
            (false, 400, 4096, true),
            (false, 4100, 5000, false),
            (true, 400, 4096, false),
            (false, 800, 400, false),
        ] {
            let m = Map::new(read, DATA, n);
            let mut r = inputs();
            r[14] = count;
            let mut plans = ir::Plans::default();
            let (_, full) = ir::run_sample(&m, &m.code, HEAD, &mut r, decode, 2, &mut plans)
                .expect("valid trace");
            assert_eq!(full, hint);
        }
    }

    #[test]
    fn multiple_segments_stop_at_inaccessible_or_repeated_frame() {
        #[repr(align(4096))]
        struct Extra(UnsafeCell<[u8; 8192]>);
        struct Cross {
            primary: Map,
            extra: Box<Extra>,
            count: usize,
            alias: bool,
        }
        // SAFETY: all simulated data pages have stable separate backing.
        // An alias maps the same frame at a second virtual address.
        unsafe impl Pages for Cross {
            fn text(&self, addr: usize) -> Option<&[u8; 4096]> {
                self.primary.text(addr)
            }
            fn data(&self, addr: usize, write: bool) -> Option<usize> {
                match addr {
                    a if a == DATA + 4096 && self.count >= 2 => Some(self.extra.0.get() as usize),
                    a if a == DATA + 8192 && self.count >= 3 => {
                        if self.alias {
                            self.primary.data(DATA, write)
                        } else {
                            Some(self.extra.0.get() as usize + 4096)
                        }
                    }
                    _ => self.primary.data(addr, write),
                }
            }
        }
        for read in [false, true] {
            for (count, alias, expected) in [(1,false,512), (2,false,4608), (3,true,4608), (3,false,6999)] {
                let mut m = Cross {
                    primary: Map::new(read, DATA + 3584, 6999),
                    extra: Box::new(Extra(UnsafeCell::new([0x42; 8192]))),
                    count,
                    alias,
                };
                let mut r = inputs();
                r[14] = 9000;
                let mut plans = ir::Plans::default();
                assert_eq!(
                    ir::run_cached(&m, &m.primary.code, HEAD, &mut r, decode, 2, &mut plans),
                    Some(HEAD)
                );
                assert_eq!(r[14], 9000 - expected);
                assert_eq!(r[8], DATA + 3584 + expected - 1);
                assert_eq!(r[10], DATA + 3584 + expected);
                let old = m.primary.ram.0.get_mut();
                assert_eq!(&old[64..72], &(DATA + 3584 + expected).to_ne_bytes());
                assert_eq!(old[4096 + 3583], 0xff);
                let extra = m.extra.0.get_mut();
                if read {
                    assert_eq!(r[15], 512 * 255 + (expected - 512) * 0x42 - 1);
                    assert!(old[4096..].iter().all(|&b| b == 0xff));
                    assert!(extra.iter().all(|&b| b == 0x42));
                } else {
                    assert!(old[4096 + 3584..].iter().all(|&b| b == 0xab));
                    assert!(extra[..expected - 512].iter().all(|&b| b == 0xab));
                    assert!(extra[expected - 512..].iter().all(|&b| b == 0x42));
                }
            }
        }
    }

    #[test]
    fn warm_plan_rechecks_code_data_access_cursor_and_limit() {
        let mut m = Map::new(false, DATA, 400);
        let mut plans = ir::Plans::default();
        let run = |m: &Map, r: &mut [usize; 32], plans: &mut ir::Plans| {
            ir::run_cached(m, &m.code, HEAD, r, decode, 2, plans)
        };
        let mut regs = inputs();
        assert_eq!(run(&m, &mut regs, &mut plans), Some(HEAD));
        assert_eq!(regs[14], 4096 - 400);
        let mut verify_no_write = |m: &mut Map| {
            let before = *m.ram.0.get_mut();
            let mut r = inputs();
            assert_eq!(run(m, &mut r, &mut plans), None);
            assert_eq!(r, inputs());
            assert_eq!(*m.ram.0.get_mut(), before);
        };
        verify_no_write(&mut m);
        m.ram.0.get_mut()[96..104].copy_from_slice(&(DATA + 1400).to_ne_bytes());
        m.writable = false;
        verify_no_write(&mut m);
        m.writable = true;
        m.body[1] = 1;
        verify_no_write(&mut m);
        m.body[1] = 0;
        m.code[0] = 1;
        verify_no_write(&mut m);
        m.code[0] = 0;
        m.ram.0.get_mut()[64..72].copy_from_slice(&(DATA + 803).to_ne_bytes());
        let mut r = inputs();
        assert_eq!(run(&m, &mut r, &mut plans), Some(HEAD));
        assert_eq!(r[14], 4096 - 597);
        let b = m.ram.0.get_mut();
        assert_eq!(b[4096 + 802], 0xff);
        assert!(b[4096 + 803..4096 + 1400].iter().all(|&v| v == 0xab));
        assert_eq!(b[4096 + 1400], 0xff);
    }

    #[test]
    fn warm_plan_rechecks_data_dependent_branch() {
        fn guarded(code: &[u8; 4096], pc: usize) -> Option<(Op, usize)> {
            match pc {
                BODY => Some((Op::Lw(11, 6, 0), pc + 4)),
                0x2004 => Some((Op::Branch(Cond::Ne, 11, 0, 0x2200), pc + 4)),
                0x2008..=0x2020 => Some((decode(code, pc - 8)?.0, pc + 4)),
                _ => decode(code, pc),
            }
        }
        let mut m = Map::new(true, DATA, 458);
        m.ram.0.get_mut()[..4].fill(0);
        let mut plans = ir::Plans::default();
        let mut r = inputs();
        assert_eq!(
            ir::run_cached(&m, &m.code, HEAD, &mut r, guarded, 2, &mut plans),
            Some(HEAD)
        );
        m.ram.0.get_mut()[96..104].copy_from_slice(&(DATA + 1600).to_ne_bytes());
        m.ram.0.get_mut()[0] = 5;
        let before = *m.ram.0.get_mut();
        let mut r = inputs();
        assert_eq!(
            ir::run_cached(&m, &m.code, HEAD, &mut r, guarded, 2, &mut plans),
            None
        );
        assert_eq!(r, inputs());
        assert_eq!(before, *m.ram.0.get_mut());
    }

    #[test]
    fn resume_after_cursor_store_without_repeating_it() {
        let mut m = Map::new(true, DATA + 1, 4095);
        m.ram.0.get_mut()[4096] = 1;
        let mut r = inputs();
        r[1] = 0x100c;
        r[8] = DATA;
        let mut invalid = r;
        invalid[8] = DATA + 4096;
        m.decline(BODY + 20, invalid);
        assert_eq!(m.run(BODY + 20, &mut r), Some(0x1018));
        assert_eq!(r[15], 4095 * 255);
        assert_eq!(r[14], 0);
        assert_eq!(&m.ram.0.get_mut()[64..72], &(DATA + 4096).to_ne_bytes());
    }
    #[test]
    fn reduce_unsigned_bytes_at_max_and_wrap() {
        let mut m = Map::new(true, DATA, 4096);
        m.writable = false;
        let mut r = inputs();
        assert_eq!(m.run(HEAD, &mut r), Some(0x1018));
        assert_eq!(
            (r[1], r[7], r[8], r[9], r[10], r[14], r[15]),
            (
                0x100c,
                255,
                DATA + 4095,
                DATA + 4096,
                DATA + 4096,
                0,
                4096 * 255 - 1
            )
        );
    }
    #[test]
    fn leave_page_tail_and_slow_edge_to_guest() {
        let mut m = Map::new(false, DATA + 37, 5000);
        let mut r = inputs();
        assert_eq!(m.run(HEAD, &mut r), Some(HEAD));
        assert_eq!(r[14], 37);
        let b = m.ram.0.get_mut();
        assert_eq!(&b[64..72], &(DATA + 4096).to_ne_bytes());
        assert_eq!(b[4096 + 36], 255);
        assert!(b[4096 + 37..].iter().all(|&x| x == 0xab));
        m.decline(HEAD, r);
        let mut m = Map::new(false, DATA, 333);
        let mut r = inputs();
        assert_eq!(m.run(HEAD, &mut r), Some(HEAD));
        assert_eq!(r[14], 4096 - 333);
        assert_eq!(m.ram.0.get_mut()[4096 + 333], 255);
        m.decline(HEAD, r);
    }
    #[test]
    fn fail_closed_without_partial_commit() {
        let r = inputs();
        Map::new(false, OBJ, 1024).decline(HEAD, r);
        Map::new(true, DATA, 255).decline(HEAD, r);
        Map::new(true, DATA + 10, 0).decline(HEAD, r);
        Map::new(false, DATA + 4096, 2048).decline(HEAD, r);
        let mut m = Map::new(false, DATA, 4096);
        m.writable = false;
        m.decline(HEAD, r);
        m.writable = true;
        m.body[1] = 1;
        m.decline(HEAD, r);
        m.body[1] = 0;
        let mut rr = r;
        rr[1] = 0x100c;
        rr[6] = OBJ;
        rr[7] = 0xab;
        rr[8] = DATA + 1;
        m.decline(BODY + 4, rr); // interrupted load no longer matches memory
        rr[8] = DATA;
        assert_eq!(m.run(BODY + 4, &mut rr), Some(0x1014));
    }
}

#[path = "../kernel/src/dbo/prefix.rs"]
mod prefix;
#[path = "../kernel/src/dbo/runs.rs"]
mod runs;

// The cache-hit path borrows the trap frame instead of copying it. A rejected
// probe may not expose scratch updates or overwrite the reserved r0 slot.
#[test]
fn in_place_reduction_preserves_trap_frame_on_every_short_restart() {
    let base = 0x3000usize;
    for pair in [6, 8] {
        let b = reduce::Block {
            head: 0x9000,
            words: 16,
            pair,
            ptr: 5,
            bound: 6,
            acc: 7,
            sum: 8,
            tmp: 9,
        };
        let step = b.words * 8;
        let mut data = [0xff; 1024];
        for pc in 0..=2 * b.words + 1 {
            let mut r = core::array::from_fn(|i| usize::MAX - i * 17);
            r[b.ptr] = base + step + usize::from(pc == 2 * b.words + 1) * step;
            r[b.bound] = base + data.len();
            let saved = r;
            let mut m = Memory::new(base, &mut data[..step + 8]);
            assert_eq!(b.execute(pc, &mut r, &mut m), None);
            assert_eq!(r, saved);
            let mut m = Memory::new(base, &mut data);
            assert!(b.execute(pc, &mut r, &mut m).is_some());
            for i in 0..32 {
                if ![b.ptr, b.acc, b.sum, b.tmp].contains(&i) {
                    assert_eq!(r[i], saved[i]);
                }
            }
        }
    }
}
