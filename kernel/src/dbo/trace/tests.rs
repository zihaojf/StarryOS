//! Synthetic integer windows with fresh register assignments. They load
//! one byte per probe step and contain no library or application code.
use super::*;
use std::boxed::Box;
const CODE: usize = 0x4000;
const DATA: usize = 0x9000;
const BASE: usize = 0x120;
const HEAD: usize = CODE + BASE;
const CALLEE: usize = 20;
const LINK: usize = HEAD + 6 * 4;

#[repr(align(4096))]
struct Buf([u8; 12288]);

struct Guest {
    loong: bool,
    text: [u8; 4096],
    buf: Box<Buf>,
    last: usize,
    mapped: bool,
}

unsafe impl Pages for Guest {
    fn text(&self, p: usize) -> Option<&[u8; 4096]> {
        (p == CODE && self.mapped).then_some(&self.text)
    }
    fn data(&self, p: usize, write: bool) -> Option<usize> {
        let off = p.checked_sub(DATA)?;
        (!write && off % 4096 == 0 && off < self.last).then(|| self.buf.0.as_ptr() as usize + off)
    }
}
impl Stream for Guest {
    fn verified(&mut self, p: usize, n: usize, t: &Tile) -> usize {
        let Some(off) = p.checked_sub(DATA) else {
            return 0;
        };
        (0..n)
            .take_while(|i| off + i < self.last && self.buf.0[off + i] == t.data[(p + i) % t.len])
            .count()
    }
}

// Registers 19/22/23/24 hold chunk size, cursor, upper bound and step.
// The stop byte in x28 changes independently of the stream contents.
impl Guest {
    fn put(&mut self, k: usize, w: u32) {
        self.text[BASE + k * 4..BASE + k * 4 + 4].copy_from_slice(&w.to_le_bytes())
    }
    fn new(la: bool) -> Self {
        let mut s = Self {
            loong: la,
            text: [0; 4096],
            buf: Box::new(Buf([0; 12288])),
            last: 12288,
            mapped: true,
        };
        let arg = if la { 4u32 } else { 10 };
        let rr = |op: u32, rd: u32, rj: u32, rk: u32| {
            if la {
                (if op == 0 { 0x00108000u32 } else { 0x00118000 }) | rd | rj << 5 | rk << 10
            } else {
                0x33 | rd << 7 | rj << 15 | rk << 20 | op << 30
            }
        };
        let add = |rd: u32, rj: u32, imm: i32| {
            if la {
                0x02c00000 | rd | rj << 5 | (imm as u32 & 4095) << 10
            } else {
                0x13 | rd << 7 | rj << 15 | (imm as u32) << 20
            }
        };
        let byte = |rd: u32, rj: u32, k: i32| {
            if la {
                0x2a000000 | rd | rj << 5 | (k as u32 & 4095) << 10
            } else {
                0x4003 | rd << 7 | rj << 15 | (k as u32) << 20
            }
        };
        let jump = |k: i32| {
            if la {
                0x54000000 | ((k as u32 & 0xffff) << 10)
            } else {
                0xef | ((k as u32 * 4) << 20)
            }
        };
        let cond = |f: u32, x: u32, y: u32, k: i32| {
            if la {
                let op = match f {
                    0 => 0x16,
                    1 => 0x17,
                    6 => 0x1a,
                    7 => 0x1b,
                    _ => panic!(),
                };
                (op << 26) | ((k as u32 & 0xffff) << 10) | x << 5 | y
            } else {
                let off = (k * 4) as u32;
                0x63 | ((off >> 11 & 1) << 7)
                    | ((off >> 1 & 15) << 8)
                    | (f << 12)
                    | (x << 15)
                    | (y << 20)
                    | ((off >> 5 & 63) << 25)
                    | ((off >> 12 & 1) << 31)
            }
        };
        s.put(0, rr(1, 25, 23, 22));
        s.put(1, cond(7, 25, 24, 7));
        s.put(2, add(arg + 1, 0, 0));
        s.put(3, add(arg, 23, 0));
        s.put(4, add(arg + 2, 19, 0));
        s.put(5, jump(CALLEE as i32 - 5));
        s.put(6, cond(1, arg, 0, 10));
        s.put(7, rr(0, 23, 23, 19));
        s.put(8, rr(0, 26, 22, 24));
        s.put(9, byte(27, 26, -1));
        s.put(10, cond(0, 27, 28, 6));
        s.put(11, add(22, 26, 0));
        s.put(12, add(25, 27, 0));
        s.put(13, cond(0, 0, 0, -13));
        s.put(CALLEE, byte(arg + 3, arg, 0));
        s.put(21, cond(0, arg + 3, 0, 7));
        s.put(22, add(arg, arg, 1));
        s.put(23, add(arg + 2, arg + 2, -1));
        s.put(24, cond(6, 0, arg + 2, -4));
        s.put(25, add(arg, 0, 0));
        s.put(26, if la { 0x4c000020 } else { 0x8067 });
        s
    }
    fn begin(&mut self, step: usize, align: usize) -> Regs {
        for (i, b) in self.buf.0.iter_mut().enumerate() {
            *b = (i % step + 1) as u8
        }
        let mut r = core::array::from_fn(|i| i * 237);
        r[1] = LINK;
        r[19] = 31;
        r[22] = DATA + align;
        r[23] = r[22] + align;
        r[24] = step;
        r[28] = 129;
        r
    }
    fn reject(&mut self, p: &mut Probe, ip: usize, mut r: Regs) {
        let before = r;
        let image = self.buf.0;
        assert_eq!(p.run(self, self.loong, ip, &mut r), None);
        assert_eq!(r, before);
        assert_eq!(self.buf.0, image);
    }
    fn reference(&self, mut r: Regs, to: usize) -> Regs {
        let arg = if self.loong { 4 } else { 10 };
        while r[22] < to {
            if r[23] - r[22] < r[24] {
                r[23] += r[19];
                r[1] = LINK;
                assert!(r[23] <= DATA + self.last);
                assert!(
                    self.buf.0[r[23] - DATA - r[19]..r[23] - DATA]
                        .iter()
                        .all(|b| *b != 0)
                );
                r[arg..arg + 3].fill(0);
                r[arg + 3] = self.buf.0[r[23] - 1 - DATA] as usize;
            }
            r[22] += r[24];
            r[26] = r[22];
            r[27] = self.buf.0[r[22] - DATA - 1] as usize;
            assert_ne!(r[27], r[28]);
            r[25] = r[27];
        }
        r
    }
}
#[test]
fn every_alignment_and_moving_exit_state() {
    let mut probe = Probe::default();
    for la in [false, true] {
        let mut g = Guest::new(la);
        for step in [1, 3, 5, 13, 21, 28, 31] {
            for align in 0..8 {
                let r = g.begin(step, align);
                let mut q = r;
                assert_eq!(probe.run(&mut g, la, HEAD, &mut q), Some(HEAD));
                assert!(q[22] > r[22] + 10000);
                assert_eq!(q, g.reference(r, q[22]));
            }
        }
    }
}
#[test]
fn side_exits_and_inaccessible_suffix() {
    for la in [false, true] {
        let mut g = Guest::new(la);
        let mut probe = Probe::default();
        for n in [2047, 2051, 4095, 4096, 4097, 8191, 9124] {
            let r = g.begin(13, 1);
            g.buf.0[n] = 0;
            let mut q = r;
            if probe.run(&mut g, la, HEAD, &mut q).is_some() {
                assert!(q[23] <= DATA + n);
                assert_eq!(q, g.reference(r, q[22]));
            } else {
                assert!(n < 2100);
                assert_eq!(q, r)
            }
        }
        g.last = 4096;
        let mut q = g.begin(31, 5);
        assert_eq!(probe.run(&mut g, la, HEAD, &mut q), Some(HEAD));
        assert!(q[23] <= DATA + g.last);
        let mut r = g.begin(1, 0);
        r[28] = 1;
        g.reject(&mut probe, HEAD, r);
        r[28] = 2;
        g.buf.0[113] = 17;
        g.reject(&mut probe, HEAD, r);
        g.buf.0[5] = 0;
        g.reject(&mut probe, HEAD, r);
    }
}

#[test]
fn edited_code_unsupported_effects_and_invalid_registers() {
    for la in [false, true] {
        let mut g = Guest::new(la);
        let mut probe = Probe::default();
        let r = g.begin(15, 2);
        let mut q = r;
        assert_eq!(probe.run(&mut g, la, HEAD, &mut q), Some(HEAD));
        for i in [0, 1, 3, 5, 7, 8, 9, 10, 11, 12, 13, 20, 21, 23, 26] {
            let old = g.text;
            g.put(i, if la { 0x29c00021 } else { 0x00103023 });
            g.reject(&mut probe, HEAD, r);
            g.text = old;
        }
        // Return-address writes in the body cannot be replaced by the
        // link of the last extension call.
        let original = g.text;
        g.put(10, if la { 0x02c01c01 } else { 0x00700093 });
        g.reject(&mut probe, HEAD, r);
        g.text = original;
        for (reg, bad) in [
            (0, 2),
            (1, 0),
            (19, 0),
            (19, 200),
            (22, usize::MAX),
            (23, 0),
            (24, 0),
            (24, 32),
        ] {
            let mut invalid = r;
            invalid[reg] = bad;
            g.reject(&mut probe, HEAD, invalid);
        }
        for pc in [HEAD + 1, 0, usize::MAX] {
            g.reject(&mut probe, pc, r)
        }
        g.mapped = false;
        g.reject(&mut probe, HEAD, r);
    }
}
#[test]
fn multi_step_period_and_mid_function_restart() {
    for la in [false, true] {
        let mut g = Guest::new(la);
        let mut p = Probe::default();
        let a = if la { 4 } else { 10 };
        let mut r = g.begin(9, 2);
        r[24] = 3;
        let mut q = r;
        assert_eq!(p.run(&mut g, la, HEAD, &mut q), Some(HEAD));
        assert!(q[22] > r[22] + 10000);
        assert_eq!(q, g.reference(r, q[22]));
        // Interrupt after the first byte has been consumed by the leaf.
        let mut mid = r;
        mid[25] = 2;
        mid[a] = r[23] + 1;
        mid[a + 1] = 0;
        mid[a + 2] = r[19] - 1;
        mid[a + 3] = g.buf.0[r[23] - DATA] as usize;
        let sub = HEAD + CALLEE * 4;
        assert_eq!(p.run(&mut g, la, sub, &mut mid), Some(HEAD));
        assert_eq!(mid, g.reference(r, mid[22]));
        // A side exit on the second substep must veto the entire replay.
        r[28] = g.buf.0[2 + 2 * 3 - 1] as usize;
        g.reject(&mut p, HEAD, r);
    }
}

#[test]
fn word_pattern_matches_scalar_through_page_boundaries() {
    for len in 1..=64 {
        let t = Tile {
            len,
            data: core::array::from_fn(|i| i as u8 + 1),
        };
        for phase in 0..len {
            let start = phase * 8;
            let mut words: [usize; 145] = core::array::from_fn(|i| {
                usize::from_ne_bytes(core::array::from_fn(|j| t.data[(start + i * 8 + j) % len]))
            });
            for cut in [0, 1, 17, 63, 71, 128, 144, 145] {
                let mut check = WordPattern::at(&t, start);
                let split = 41.min(cut);
                assert_eq!(check.consume(&words[..split]), split * 8);
                if cut < words.len() {
                    words[cut] ^= 1 << 58
                }
                assert_eq!(check.consume(&words[split..]), (cut - split) * 8);
                if cut < words.len() {
                    words[cut] ^= 1 << 58
                }
            }
        }
    }
}

#[test]
fn rv_changing_gp_is_not_a_constant() {
    // The setup and post-call increment update gp as the moving limit.
    // A callee copying gp must observe each new value. A proof treating gp
    // as an ELF constant must therefore decline this guard.
    let mut g = Guest::new(false);
    let mut r = g.begin(13, 1);
    r[3] = r[23];
    g.put(0, 0x40000033 | (25 << 7) | (3 << 15) | (22 << 20)); // sub x25,gp,x22
    g.put(3, 0x13 | (10 << 7) | (3 << 15)); // mv a0,gp
    g.put(7, 0x33 | (3 << 7) | (3 << 15) | (19 << 20)); // add gp,gp,x19
    g.put(CALLEE, 0x13 | (13 << 7) | (3 << 15)); // mv a3,gp
    g.reject(&mut Probe::default(), HEAD, r);
}
