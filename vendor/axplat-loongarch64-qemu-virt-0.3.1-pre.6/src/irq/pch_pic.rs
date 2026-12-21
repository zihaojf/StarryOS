// Ref: https://elixir.bootlin.com/linux/v6.16/source/drivers/irqchip/irq-loongson-pch-pic.c

use crate::config::{devices::PCH_PIC_PADDR, plat::PHYS_VIRT_OFFSET};

const PIC_COUNT_PER_REG: usize = 32;
const PIC_REG_COUNT: usize = 2;
pub(super) const IRQ_COUNT: usize = PIC_REG_COUNT * PIC_COUNT_PER_REG;

const PCH_PIC_MASK: usize = 0x20;
const PCH_PIC_EDGE: usize = 0x60;
const PCH_PIC_POL: usize = 0x3e0;
const PCH_INT_HTVEC: usize = 0x200;

const MMIO_BASE: usize = PHYS_VIRT_OFFSET + PCH_PIC_PADDR;

fn read_w(addr: usize) -> u32 {
    unsafe { ((MMIO_BASE + addr) as *mut u32).read_volatile() }
}

fn write_w(addr: usize, val: u32) {
    unsafe {
        ((MMIO_BASE + addr) as *mut u32).write_volatile(val);
    }
}

pub fn init() {
    // High level triggered
    for i in 0..PIC_REG_COUNT {
        write_w(PCH_PIC_MASK + 4 * i, u32::MAX);
        write_w(PCH_PIC_EDGE + 4 * i, 0);
        write_w(PCH_PIC_POL + 4 * i, 0);
    }
    // Program the route before the first unmask, including when the PCI
    // device has already asserted its level-triggered completion interrupt.
    for irq in 0..IRQ_COUNT {
        let addr = MMIO_BASE + PCH_INT_HTVEC + irq;
        unsafe { (addr as *mut u8).write_volatile(irq as u8) };
    }
}

fn split_bit(irq: usize) -> (usize, u32) {
    (irq / PIC_COUNT_PER_REG * 4, 1 << (irq % PIC_COUNT_PER_REG))
}

pub fn enable_irq(irq: usize) {
    let (offset, bit) = split_bit(irq);

    let addr = PCH_PIC_MASK + offset;
    write_w(addr, read_w(addr) & !bit);
}

pub fn disable_irq(irq: usize) {
    let (offset, bit) = split_bit(irq);
    let addr = PCH_PIC_MASK + offset;
    write_w(addr, read_w(addr) | bit);
}
