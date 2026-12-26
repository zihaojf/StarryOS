//! LASX templates operating only on aligned direct-map slices. The caller
//! holds IRQ exclusion, checks CPUCFG and pins the entire current page.
use core::arch::asm;

pub(super) fn available() -> bool {
    let caps: usize;
    unsafe {
        asm!("li.w {x}, 2", "cpucfg {x}, {x}", x=out(reg) caps, options(nomem,nostack));
    }
    caps & 0xc0 == 0xc0
}

// Save the entire overlapping FP/LSX/LASX register set that we borrow,
// including the condition code used by scan. No Rust call in this interval.
macro_rules! begin {
    () => {
        "csrrd {old}, 0x2
        ori {temp}, {old}, 7
        beq {old}, {temp}, 20f
        csrwr {temp}, 0x2
        20:
        addi.d $sp, $sp, -128
        xvst $xr0, $sp, 0
        xvst $xr1, $sp, 32
        xvst $xr2, $sp, 64
        xvst $xr3, $sp, 96"
    };
}
macro_rules! end {
    () => {
        "xvld $xr0, $sp, 0
        xvld $xr1, $sp, 32
        xvld $xr2, $sp, 64
        xvld $xr3, $sp, 96
        addi.d $sp, $sp, 128
        ori {temp}, {old}, 7
        beq {old}, {temp}, 21f
        csrwr {old}, 0x2
        21:"
    };
}

pub(super) unsafe fn fill(mut addr: usize, len: usize, b: u8, vector: bool) {
    let limit = addr + len;
    let value = usize::from_ne_bytes([b; 8]);
    if vector && len >= 288 {
        while addr & 31 != 0 {
            unsafe { (addr as *mut usize).write(value) };
            addr += 8;
        }
        let stop = addr + ((limit - addr) & !255);
        unsafe {
            asm!(
                begin!(),
                "xvreplgr2vr.b $xr0, {b}",
                "2:",
                ".irp ofs,0,32,64,96,128,160,192,224",
                "xvst $xr0, {p}, \\ofs",
                ".endr",
                "addi.d {p}, {p}, 256",
                "bne {p}, {stop}, 2b",
                end!(),
                old=out(reg) _, temp=out(reg) _, p=inout(reg) addr, stop=in(reg) stop,b=in(reg) b as usize
            )
        };
    }
    while addr < limit {
        unsafe { (addr as *mut usize).write(value) };
        addr += 8;
    }
}

// Reduce eight vectors by unsigned minimum. Zero in any lane means
// the block needs scalar inspection. XOR introduces the second sentinel.
pub(super) fn scan(words: &[usize], other: u8) -> usize {
    let base = words.as_ptr().addr();
    let limit = base + words.len() * 8;
    let pred = |x: usize| {
        let has_zero = |z: usize| z.wrapping_sub(0x0101010101010101) & !z & 0x8080808080808080 != 0;
        has_zero(x) || has_zero(x ^ usize::from_ne_bytes([other; 8]))
    };
    let mut p = base;
    while p & 31 != 0 && p < limit {
        if pred(words[(p - base) / 8]) {
            return p - base;
        }
        p += 8;
    }
    let stop = p + ((limit - p) & !255);
    if p != stop {
        // SAFETY: vector loads stay within the slice. Never count a block
        // until both the zero and optional byte tests have succeeded.
        unsafe {
            asm!(
                begin!(),
                "movcf2gr {fcc}, $fcc0",
                "beqz {needle}, 4f",
                "xvreplgr2vr.b $xr3, {needle}",
                "2:",
                "xvld $xr0, {p}, 0",
                "xvxor.v $xr1, $xr0, $xr3",
                "xvmin.bu $xr0, $xr0, $xr1",
                ".irp ofs,32,64,96,128,160,192,224",
                "xvld $xr1, {p}, \\ofs",
                "xvxor.v $xr2, $xr1, $xr3",
                "xvmin.bu $xr0, $xr0, $xr1",
                "xvmin.bu $xr0, $xr0, $xr2",
                ".endr",
                "xvsetanyeqz.b $fcc0, $xr0",
                "bcnez $fcc0, 6f",
                "addi.d {p}, {p}, 256",
                "bne {p}, {stop}, 2b",
                "b 6f",
                "4:",
                "xvld $xr0, {p}, 0",
                ".irp ofs,32,64,96,128,160,192,224",
                "xvld $xr1, {p}, \\ofs",
                "xvmin.bu $xr0, $xr0, $xr1",
                ".endr",
                "xvsetanyeqz.b $fcc0, $xr0",
                "bcnez $fcc0, 6f",
                "addi.d {p}, {p}, 256",
                "bne {p}, {stop}, 4b",
                "6: movgr2cf $fcc0, {fcc}",
                end!(),
                old=out(reg) _, temp=out(reg) _, fcc=out(reg) _, needle=in(reg) other as usize,
                p=inout(reg) p, stop=in(reg) stop
            )
        };
    }
    while p < limit && !pred(words[(p - base) / 8]) {
        p += 8;
    }
    p - base
}

pub(super) fn sum(words: &[usize]) -> usize {
    let base = words.as_ptr().addr();
    let mut p = base;
    let limit = p + words.len() * 8;
    let mut total = 0usize;
    while p & 31 != 0 && p < limit {
        total = total.wrapping_add(words[(p - base) / 8]);
        p += 8;
    }
    let stop = p + ((limit - p) & !255);
    if p != stop {
        let reduced: usize;
        // SAFETY: the entire aligned span up to stop is inside words.
        unsafe {
            asm!(
                begin!(),
                "xvxor.v $xr0, $xr0, $xr0",
                "2:",
                ".irp ofs,0,32,64,96,128,160,192,224",
                "xvld $xr1, {p}, \\ofs",
                "xvadd.d $xr0, $xr0, $xr1",
                ".endr",
                "addi.d {p}, {p}, 256",
                "bne {p}, {stop}, 2b",
                "xvpickve2gr.d {v}, $xr0, 0",
                ".irp lane,1,2,3",
                "xvpickve2gr.d {temp}, $xr0, \\lane",
                "add.d {v}, {v}, {temp}",
                ".endr",
                end!(),
                old=out(reg) _, temp=out(reg) _, v=out(reg) reduced,
                p=inout(reg) p, stop=in(reg) stop
            )
        };
        total = total.wrapping_add(reduced);
    }
    for w in &words[(p - base) / 8..] {
        total = total.wrapping_add(*w);
    }
    total
}
