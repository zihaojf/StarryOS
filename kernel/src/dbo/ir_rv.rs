//! RV64I/C subset used by the trace builder. Loads/stores keep their exact
//! widths, and every relative target is based on the instruction's own PC.
//! Hints, unsupported operations and page-straddling fetches stop decoding.
use super::ir::{Cond, Op};

fn sx(raw: u32, width: u32) -> i32 {
    ((raw << (32 - width)) as i32) >> (32 - width)
}

fn branch(pc: usize, delta: i32, cond: Cond, a: u8, b: u8) -> Option<Op> {
    Some(Op::Branch(
        cond,
        a,
        b,
        pc.checked_add_signed(delta as isize)?,
    ))
}

fn wide(i: u32, pc: usize) -> Option<Op> {
    let d = ((i >> 7) & 31) as u8;
    let a = ((i >> 15) & 31) as u8;
    let b = ((i >> 20) & 31) as u8;
    let imm = (i as i32 >> 20) as i16;
    match i & 0x7f {
        0x63 => {
            let cond = match i >> 12 & 7 {
                0 => Cond::Eq,
                1 => Cond::Ne,
                4 => Cond::Lt,
                5 => Cond::Ge,
                6 => Cond::Ltu,
                7 => Cond::Geu,
                _ => return None,
            };
            let raw = (i >> 31) << 12 | (i << 4 & 0x800) | (i >> 20 & 0x7e0) | (i >> 7 & 0x1e);
            return branch(pc, sx(raw, 13), cond, a, b);
        }
        0x23 => {
            let off = sx((i >> 25) << 5 | d as u32, 12) as i16;
            return match i >> 12 & 7 {
                0 => Some(Op::Sb(b, a, off)),
                3 => Some(Op::Sd(b, a, off)),
                _ => None,
            };
        }
        0x6f if d == 1 => {
            let raw = (i >> 31) << 20 | (i & 0xff000) | (i >> 9 & 0x800) | (i >> 20 & 0x7fe);
            return Some(Op::Call(pc.checked_add_signed(sx(raw, 21) as isize)?));
        }
        0x67 if i == 0x8067 => return Some(Op::Ret),
        _ if d == 0 => return None,
        0x37 => return Some(Op::Li(d, (i & !0xfff) as i32 as usize)),
        _ => {}
    }
    Some(match i & 0x707f {
        0x13 if a == 0 => Op::Li(d, imm as usize),
        0x13 if imm == 0 => Op::Mov(d, a),
        0x13 => Op::AddI(d, a, imm),
        0x7013 => Op::AndI(d, a, imm as usize),
        0x1b if imm == 0 => Op::SextW(d, a),
        0x33 if i >> 25 == 0 => Op::Add(d, a, b),
        0x3003 => Op::Ld(d, a, imm),
        0x2003 => Op::Lw(d, a, imm),
        0x4003 => Op::Lbu(d, a, imm),
        _ => return None,
    })
}

fn compact(h: u32, pc: usize) -> Option<Op> {
    let d = (h >> 7 & 31) as u8;
    let b = (h >> 2 & 31) as u8;
    let a8 = 8 + (d & 7);
    let b8 = 8 + (b & 7);
    let imm = sx((h >> 7 & 32) | b as u32, 6) as i16;
    let offset = (h >> 7 & 0x38) | (h << 1 & 0xc0);
    Some(match h & 0xe003 {
        0x0000 => {
            // C.ADDI4SPN: nzuimm[5:4|9:6|2|3].
            let n = (h >> 7 & 0x30) | (h >> 1 & 0x3c0) | (h >> 4 & 4) | (h >> 2 & 8);
            if n == 0 {
                return None;
            }
            Op::AddI(b8, 2, n as i16)
        }
        0x4000 => {
            let off = (h >> 7 & 0x38) | (h >> 4 & 4) | (h << 1 & 0x40);
            Op::Lw(b8, a8, off as i16)
        }
        0x6000 => Op::Ld(b8, a8, offset as i16),
        0xe000 => Op::Sd(b8, a8, offset as i16),
        0x0001 if d != 0 && imm != 0 => Op::AddI(d, d, imm),
        0x2001 if d != 0 && imm == 0 => Op::SextW(d, d),
        0x4001 if d != 0 => Op::Li(d, imm as usize),
        0x6001 if d == 2 && imm != 0 => {
            // C.ADDI16SP: nzimm[9|4|6|8:7|5].
            let raw = (h >> 3 & 0x200)
                | (h >> 2 & 0x10)
                | (h << 1 & 0x40)
                | (h << 4 & 0x180)
                | (h << 3 & 0x20);
            Op::AddI(2, 2, sx(raw, 10) as i16)
        }
        0x6001 if d != 0 && imm != 0 => Op::Li(d, (imm as usize) << 12),
        0x8001 if h & 0xc00 == 0x800 => Op::AndI(a8, a8, imm as usize),
        0xc001 | 0xe001 => {
            let cond = if h & 0x2000 == 0 { Cond::Eq } else { Cond::Ne };
            let raw = (h >> 4 & 0x100)
                | (h >> 7 & 0x18)
                | (h << 1 & 0xc0)
                | (h >> 2 & 6)
                | (h << 3 & 0x20);
            return branch(pc, sx(raw, 9), cond, a8, 0);
        }
        0x4002 if d != 0 => {
            let off = (h >> 7 & 32) | (h >> 2 & 0x1c) | (h << 4 & 0xc0);
            Op::Lw(d, 2, off as i16)
        }
        0x6002 if d != 0 => {
            let off = (h >> 7 & 32) | (h >> 2 & 0x18) | (h << 4 & 0x1c0);
            Op::Ld(d, 2, off as i16)
        }
        0x8002 if h == 0x8082 => Op::Ret,
        0x8002 if d != 0 && b != 0 && h & 0x1000 == 0 => Op::Mov(d, b),
        0x8002 if d != 0 && b != 0 => Op::Add(d, d, b),
        0xe002 => {
            let off = (h >> 7 & 0x38) | (h >> 1 & 0x1c0);
            Op::Sd(b, 2, off as i16)
        }
        _ => return None,
    })
}

pub(super) fn decode(code: &[u8; 4096], pc: usize) -> Option<(Op, usize)> {
    if pc & 1 != 0 {
        return None;
    }
    let at = pc & 4095;
    let h = u16::from_le_bytes([code[at], code[at + 1]]) as u32;
    if h & 3 != 3 {
        Some((compact(h, pc)?, pc.checked_add(2)?))
    } else {
        let i = u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?);
        Some((wide(i, pc)?, pc.checked_add(4)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_registers_and_offsets() {
        assert!(matches!(compact(0x7179, 0), Some(Op::AddI(2, 2, -48))));
        assert!(matches!(compact(0x6145, 0), Some(Op::AddI(2, 2, 48))));
        assert!(matches!(compact(0x7101, 0), Some(Op::AddI(2, 2, -512))));
        assert!(matches!(compact(0x14fd, 0), Some(Op::AddI(9, 9, -1))));
        assert!(matches!(compact(0x1ffc, 0), Some(Op::AddI(15, 2, 1020))));
        assert!(matches!(compact(0x747e, 0), Some(Op::Ld(8, 2, 504))));
        assert!(matches!(compact(0xffa6, 0), Some(Op::Sd(9, 2, 504))));
        assert!(matches!(compact(0x59fc, 0), Some(Op::Lw(15, 11, 116))));
        assert!(matches!(compact(0x57fe, 0), Some(Op::Lw(15, 2, 252))));
        assert!(matches!(compact(0x7594, 0), Some(Op::Ld(13, 11, 40))));
        assert!(matches!(compact(0xf590, 0), Some(Op::Sd(12, 11, 40))));
        assert!(matches!(compact(0x852e, 0), Some(Op::Mov(10, 11))));
        assert!(matches!(compact(0x5501, 0), Some(Op::Li(10, n)) if n == -32isize as usize));
        assert!(matches!(compact(0x9b81, 0), Some(Op::AndI(15, 15, n)) if n == -32isize as usize));
        assert!(matches!(compact(0x992a, 0), Some(Op::Add(18, 18, 10))));
        assert!(matches!(compact(0x8082, 0), Some(Op::Ret)));
        assert!(matches!(compact(0x2781, 0), Some(Op::SextW(15, 15))));
    }

    #[test]
    fn wide_immediates_and_registers() {
        assert!(matches!(wide(0x8007b883, 0), Some(Op::Ld(17, 15, -2048))));
        assert!(matches!(wide(0x7ff4a283, 0), Some(Op::Lw(5, 9, 2047))));
        assert!(matches!(wide(0xf9c54683, 0), Some(Op::Lbu(13, 10, -100))));
        assert!(matches!(wide(0xfef58ca3, 0), Some(Op::Sb(15, 11, -7))));
        assert!(matches!(wide(0xfec5bc23, 0), Some(Op::Sd(12, 11, -8))));
        assert!(matches!(wide(0xf9c00613, 0), Some(Op::Li(12, n)) if n == -100isize as usize));
        assert!(matches!(wide(0x00050413, 0), Some(Op::Mov(8, 10))));
        assert!(matches!(wide(0x0007071b, 0), Some(Op::SextW(14, 14))));
        assert!(matches!(wide(0x01170733, 0), Some(Op::Add(14, 14, 17))));
        assert!(
            matches!(wide(0xc007f793, 0), Some(Op::AndI(15, 15, n)) if n == -1024isize as usize)
        );
        assert!(matches!(wide(0x8067, 0), Some(Op::Ret)));
    }

    #[test]
    fn relative_targets_and_page_edges() {
        assert!(matches!(
            compact(0xf8f5, 0x4000),
            Some(Op::Branch(Cond::Ne, 9, 0, 0x3ff4))
        ));
        assert!(matches!(
            compact(0xc7bd, 0x4000),
            Some(Op::Branch(Cond::Eq, 15, 0, 0x406e))
        ));
        assert!(matches!(
            wide(0xfe0498e3, 0x4000),
            Some(Op::Branch(Cond::Ne, 9, 0, 0x3ff0))
        ));
        assert!(matches!(
            wide(0x02074063, 0x4000),
            Some(Op::Branch(Cond::Lt, 14, 0, 0x4020))
        ));
        assert!(matches!(
            wide(0x04e7f263, 0x4000),
            Some(Op::Branch(Cond::Geu, 15, 14, 0x4044))
        ));
        assert!(matches!(wide(0xffdff0ef, 0x4000), Some(Op::Call(0x3ffc))));
        let mut code = [0; 4096];
        code[4090..4094].copy_from_slice(&0x285070efu32.to_le_bytes());
        code[4094..].copy_from_slice(&0x8082u16.to_le_bytes());
        assert!(matches!(
            decode(&code, 0x4ffa),
            Some((Op::Call(0xca7e), 0x4ffe))
        ));
        assert!(matches!(decode(&code, 0x4ffe), Some((Op::Ret, 0x5000))));
        assert!(decode(&code, 0x4fff).is_none());
        code[4094..].copy_from_slice(&0x8067u16.to_le_bytes());
        assert!(decode(&code, 0x4ffe).is_none());
    }

    #[test]
    fn reject_reserved_unsupported_and_zero_destinations() {
        for h in [0, 1, 0x6002, 0x6101, 0x8002, 0x9002, 0x9082, 0x8fed] {
            assert!(compact(h, 0).is_none());
        }
        for i in [0x13, 0x3003, 0x6f, 0xe7, 0x2063, 0x0017071b, 0x41170733] {
            assert!(wide(i, 0).is_none());
        }
    }
}
