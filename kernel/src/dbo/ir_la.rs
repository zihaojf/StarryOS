//! Strict scalar LoongArch decoder. Relative targets use this instruction's
//! PC. Never approximate word arithmetic or accept a different JIRL as RET.
use super::ir::{Cond, Op};

fn relative(pc: usize, words: u32, bits: u32) -> Option<usize> {
    let displacement = ((words << (32 - bits)) as i32) >> (32 - bits);
    pc.checked_add_signed(displacement as isize * 4)
}

fn instruction(i: u32, pc: usize) -> Option<Op> {
    let d = (i & 31) as u8;
    let j = ((i >> 5) & 31) as u8;
    let k = ((i >> 10) & 31) as u8;
    let lo = (i >> 10) & 0xffff;
    let opcode = i >> 26;
    match opcode {
        0x10 | 0x11 => {
            // BEQZ/BNEZ: the high five offset bits occupy the rd field.
            let cond = if opcode == 0x10 { Cond::Eq } else { Cond::Ne };
            let target = relative(pc, ((d as u32) << 16) | lo, 21)?;
            return Some(Op::Branch(cond, j, 0, target));
        }
        0x15 => {
            let target = relative(pc, ((i & 1023) << 16) | lo, 26)?;
            return Some(Op::Call(target));
        }
        0x16..=0x1b => {
            let cond = match opcode {
                0x16 => Cond::Eq,
                0x17 => Cond::Ne,
                0x18 => Cond::Lt,
                0x19 => Cond::Ge,
                0x1a => Cond::Ltu,
                _ => Cond::Geu,
            };
            return Some(Op::Branch(cond, j, d, relative(pc, lo, 16)?));
        }
        _ if i == 0x4c00_0020 => return Some(Op::Ret),
        _ => {}
    }

    let off = ((i << 10) as i32 >> 20) as i16; // signed si12
    let scaled = ((i >> 8) & 0xfffc) as i16; // signed si14 << 2
    match i & 0xffc0_0000 {
        0x2900_0000 => return Some(Op::Sb(d, j, off)),
        0x29c0_0000 => return Some(Op::Sd(d, j, off)),
        _ if i >> 24 == 0x27 => return Some(Op::Sd(d, j, scaled)),
        _ if d == 0 => return None, // stores use rd as a source
        0x2800_0000 | 0x2840_0000 => return None, // signed byte/halfword
        0x2880_0000 => return Some(Op::Lw(d, j, off)),
        0x28c0_0000 => return Some(Op::Ld(d, j, off)),
        0x2a00_0000 => return Some(Op::Lbu(d, j, off)),
        _ if i >> 24 == 0x24 => return Some(Op::Lw(d, j, scaled)),
        _ if i >> 24 == 0x26 => return Some(Op::Ld(d, j, scaled)),
        0x0280_0000 | 0x02c0_0000 if j == 0 => return Some(Op::Li(d, off as usize)),
        0x0280_0000 if off == 0 => return Some(Op::SextW(d, j)),
        0x02c0_0000 if off == 0 => return Some(Op::Mov(d, j)),
        0x02c0_0000 => return Some(Op::AddI(d, j, off)),
        0x0340_0000 => return Some(Op::AndI(d, j, (lo & 4095) as usize)),
        0x0380_0000 if j == 0 => return Some(Op::Li(d, (lo & 4095) as usize)),
        _ => {}
    }
    match i & 0xffff_fc00 {
        0x0040_8000 => Some(Op::SextW(d, j)), // SLLI.W with shift zero only
        0x0067_8000 => Some(Op::AndI(d, j, 255)), // BSTRPICK.W rd,rj,7,0
        0x0015_0000 => Some(Op::Mov(d, j)), // OR rd,rj,r0
        _ if i & 0xffff_8000 == 0x0010_8000 => Some(Op::Add(d, j, k)),
        _ => None,
    }
}

pub(super) fn decode(code: &[u8; 4096], pc: usize) -> Option<(Op, usize)> {
    if pc & 3 != 0 {
        return None;
    }
    let p = pc & 4095;
    let i = u32::from_le_bytes(code[p..p + 4].try_into().ok()?);
    Some((instruction(i, pc)?, pc.checked_add(4)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_forms_preserve_width_and_signedness() {
        assert!(matches!(instruction(0x0015_02e5, 0), Some(Op::Mov(5, 23))));
        assert!(matches!(instruction(0x0010_9339, 0), Some(Op::Add(25, 25, 4))));
        assert!(matches!(instruction(0x02ff_4063, 0), Some(Op::AddI(3, 3, -48))));
        assert!(matches!(instruction(0x02c0_058d, 0), Some(Op::AddI(13, 12, 1))));
        assert!(matches!(instruction(0x0281_e004, 0), Some(Op::Li(4, 120))));
        assert!(matches!(instruction(0x02ff_fc05, 0), Some(Op::Li(5, usize::MAX))));
        assert!(matches!(instruction(0x03bf_fc06, 0), Some(Op::Li(6, 4095))));
        assert!(matches!(instruction(0x037f_fd8c, 0), Some(Op::AndI(12, 12, 4095))));
        assert!(matches!(instruction(0x0067_8085, 0), Some(Op::AndI(5, 4, 255))));
        assert!(matches!(instruction(0x0040_818c, 0), Some(Op::SextW(12, 12))));
    }

    #[test]
    fn stack_and_pointer_access_widths() {
        assert!(matches!(instruction(0x2400_74ac, 0), Some(Op::Lw(12, 5, 116))));
        assert!(matches!(instruction(0x24ff_f88c, 0), Some(Op::Lw(12, 4, -8))));
        assert!(matches!(instruction(0x2680_008c, 0), Some(Op::Ld(12, 4, -32768))));
        assert!(matches!(instruction(0x2700_0077, 0), Some(Op::Sd(23, 3, 0))));
        assert!(matches!(instruction(0x28c0_6061, 0), Some(Op::Ld(1, 3, 24))));
        assert!(matches!(instruction(0x29c0_a061, 0), Some(Op::Sd(1, 3, 40))));
        assert!(matches!(instruction(0x2a00_0184, 0), Some(Op::Lbu(4, 12, 0))));
        assert!(matches!(instruction(0x2900_0184, 0), Some(Op::Sb(4, 12, 0))));
        assert!(matches!(instruction(0x293f_fd80, 0), Some(Op::Sb(0, 12, -1))));
    }

    #[test]
    fn signed_branch_offsets_and_fallthrough() {
        assert!(matches!(instruction(0x47ff_f31f, 0x4000), Some(Op::Branch(Cond::Ne, 24, 0, 0x3ff0))));
        assert!(matches!(instruction(0x4000_b980, 0x4000), Some(Op::Branch(Cond::Eq, 12, 0, 0x40b8))));
        assert!(matches!(instruction(0x6000_2580, 0x4000), Some(Op::Branch(Cond::Lt, 12, 0, 0x4024))));
        assert!(matches!(instruction(0x6c00_998d, 0x4000), Some(Op::Branch(Cond::Geu, 12, 13, 0x4098))));
        assert!(matches!(instruction(0x5fff_ed8d, 0x4000), Some(Op::Branch(Cond::Ne, 12, 13, 0x3fec))));
        assert!(matches!(instruction(0x57ff_ffff, 0x4000), Some(Op::Call(0x3ffc))));
        assert!(matches!(instruction(0x5400_0001, 0x4000), Some(Op::Call(0x44000))));
        let mut page = [0; 4096];
        page[4092..].copy_from_slice(&0x4c00_0020u32.to_le_bytes());
        assert!(matches!(decode(&page, 0x4ffc), Some((Op::Ret, 0x5000))));
        assert!(decode(&page, 0x4ffd).is_none());
        assert!(decode(&page, usize::MAX - 3).is_none());
        assert!(instruction(0x57ff_ffff, 0).is_none());
    }

    #[test]
    fn reject_unsupported_and_lookalikes() {
        // r0 destinations, nonzero word increments/shifts, different bit
        // extracts, OR with a second operand, non-return JIRL, LD.WU.
        for op in [
            0x0015_02e0, 0x2400_7480, 0x0040_8180, 0x0280_058c, 0x0040_858c,
            0x0067_8485, 0x0066_8085, 0x0015_06e5, 0x4c00_0420, 0x2a80_0184,
            0x0010_1339, 0, u32::MAX,
        ] {
            assert!(instruction(op, 0x4000).is_none(), "{op:08x}");
        }
    }
}
