//! LoongArch64 specific page table structures.

use core::arch::asm;

use crate::local_asid;
use memory_addr::{PhysAddr, VirtAddr};
use page_table_entry::loongarch64::LA64PTE;

use crate::{PageTable64, PageTable64Cursor, PagingMetaData};

/// Metadata of LoongArch64 page tables.
#[derive(Copy, Clone, Debug)]
pub struct LA64MetaData;

impl LA64MetaData {
    /// PWCL(Page Walk Controller for Lower Half Address Space) CSR flags
    ///
    /// <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#page-walk-controller-for-lower-half-address-space>
    ///
    /// | BitRange | Name      | Value |
    /// | ----     | ----      | ----  |
    /// | 4:0      | PTBase    |    12 |
    /// | 9:5      | PTWidth   |     9 |
    /// | 14:10    | Dir1Base  |    21 |
    /// | 19:15    | Dir1Width |     9 |
    /// | 24:20    | Dir2Base  |    30 |
    /// | 29:25    | Dir2Width |     9 |
    /// | 31:30    | PTEWidth  |     0 |
    pub const PWCL_VALUE: u32 = 12 | (9 << 5) | (21 << 10) | (9 << 15) | (30 << 20) | (9 << 25);

    /// PWCH(Page Walk Controller for Higher Half Address Space) CSR flags
    ///
    /// <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#page-walk-controller-for-higher-half-address-space>
    ///
    /// | BitRange | Name                            | Value |
    /// | ----     | ----                            | ----  |
    /// | 5:0      | Dir3Base                        |    39 |
    /// | 11:6     | Dir3Width                       |     9 |
    /// | 17:12    | Dir4Base                        |     0 |
    /// | 23:18    | Dir4Width                       |     0 |
    /// | 24       | 0                               |     0 |
    /// | 24       | HPTW_En(CPUCFG.2.HPTW(bit24)=1) |     0 |
    /// | 31:25    | 0                               |     0 |
    pub const PWCH_VALUE: u32 = 39 | (9 << 6);
}

impl PagingMetaData for LA64MetaData {
    const LEVELS: usize = 4;
    const PA_MAX_BITS: usize = 48;
    const VA_MAX_BITS: usize = 48;
    const FLUSH_ON_MAP: bool = false;

    type VirtAddr = VirtAddr;

    fn root_released(root: PhysAddr) {
        local_asid::release(root);
    }

    fn flush_root(root: PhysAddr, vaddr: Option<VirtAddr>) {
        if !local_asid::enabled() {
            return Self::flush_tlb(vaddr);
        }
        if root.as_usize() == 0 {
            return Self::flush_tlb(None);
        }
        // Ordinary leaf edits (including 2 MiB split/merge) leave the PMD
        // itself in place. Refill rereads its entry and both PTEs every time.
        #[cfg(feature = "la-walk-cache")]
        let tag = if vaddr.is_none() {
            local_asid::revoke_walks(root)
        } else {
            local_asid::tag(root)
        };
        #[cfg(not(feature = "la-walk-cache"))]
        let tag = local_asid::tag(root);
        // Rootless/kernel changes and shared kernel mappings need a full flush.
        // A low user VA must instead invalidate the tag of its *own* table;
        // an unclaimed root (tag == 0) has no active translations in hardware.
        match vaddr {
            Some(va) if va.as_usize() < (1usize << 47) => {
                if tag == 0 {
                    return;
                }
                #[cfg(feature = "profile")]
                crate::profile::inc_flush_page();
                unsafe {
                    asm!("dbar 0; invtlb 0x06, {tag}, {va}", tag=in(reg) tag, va=in(reg) va.as_usize());
                }
            }
            None => {
                if tag == 0 {
                    return;
                }
                #[cfg(feature = "profile")]
                crate::profile::inc_flush_page();
                unsafe {
                    asm!("dbar 0; invtlb 0x04, {tag}, $r0", tag=in(reg) tag);
                }
            }
            _ => Self::flush_tlb(None),
        }
    }

    fn flush_root_batch(root: PhysAddr, addrs: &[VirtAddr]) {
        if addrs.is_empty() {
            return;
        }
        if !local_asid::enabled() {
            for vaddr in addrs {
                Self::flush_tlb(Some(*vaddr));
            }
            return;
        }
        if root.as_usize() == 0 {
            Self::flush_tlb(None);
            return;
        }
        let tag = local_asid::tag(root);
        if tag == 0 {
            for vaddr in addrs {
                if vaddr.as_usize() >= (1usize << 47) {
                    Self::flush_tlb(None);
                    return;
                }
            }
            return;
        }
        if addrs.len() > 8 && addrs.iter().all(|va| va.as_usize() < (1usize << 47)) {
            Self::flush_root(root, None);
            return;
        }
        let mut last_pair = None;
        for vaddr in addrs {
            if vaddr.as_usize() < (1usize << 47) {
                // An invalidation covers both EntryLo halves. Even the
                // smallest supported pair spans two 4 KiB pages. All PTE
                // updates in this cursor precede the barrier below.
                let pair = vaddr.as_usize() >> 13;
                if last_pair == Some(pair) {
                    continue;
                }
                #[cfg(feature = "profile")]
                crate::profile::inc_flush_page();
                if last_pair.is_none() {
                    unsafe { asm!("dbar 0") };
                }
                last_pair = Some(pair);
                unsafe {
                    asm!(
                        "invtlb 0x06, {tag}, {va}",
                        tag = in(reg) tag,
                        va = in(reg) vaddr.as_usize(),
                    );
                }
            } else {
                Self::flush_tlb(None);
                return;
            }
        }
    }

    #[inline]
    fn flush_tlb(vaddr: Option<VirtAddr>) {
        unsafe {
            if let Some(vaddr) = vaddr.filter(|_| !local_asid::enabled()) {
                #[cfg(feature = "profile")]
                crate::profile::inc_flush_page();
                // <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#_dbar>
                //
                // Only after all previous load/store access operations are completely
                // executed, the DBAR 0 instruction can be executed; and only after the
                // execution of DBAR 0 is completed, all subsequent load/store access
                // operations can be executed.
                //
                // <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#_invtlb>
                //
                // formats: invtlb op, asid, addr
                //
                // Without user ASIDs, a VA can match an ASID-zero entry or
                // a global translation from the shared kernel page table.
                asm!("dbar 0; invtlb 0x06, $r0, {reg}", reg = in(reg) vaddr.as_usize());
            } else {
                #[cfg(feature = "profile")]
                crate::profile::inc_flush_all();
                // op 0x0: Clear all page table entries
                asm!("dbar 0; invtlb 0x00, $r0, $r0");
            }
        }
    }
}

impl LA64MetaData {
    // Only the fault entry paths call this, before attempting to map the
    // faulting address. No live translation may change here. Drop a single
    // empty 4 KiB pair; valid neighbours and larger mappings take INVTLB.
    // No index, PTE, or ASID survives across fault handling or a reschedule.
    #[inline(never)]
    fn discard_empty_pair(asid: usize, va: VirtAddr) -> bool {
        let dropped: usize;
        // SAFETY: local_asid requires UP. Require interrupts masked, the
        // ordinary TLB CSR bank, and the same tagged user address space.
        // Keep the probe/read/write in one instruction page with no memory
        // accesses, so a refill cannot replace the probed slot mid-update.
        // TLBSRCH returns an index, not a page size. TLBRD supplies the
        // actual PS and entry contents. Restore all affected scratch CSRs.
        unsafe {
            asm!(
                "b 2f",
                ".balign 256",
                "2:",
                "move {done}, $zero",
                "csrrd {tmp}, 0x0",  // CRMD.IE
                "andi {tmp}, {tmp}, 4",
                "bnez {tmp}, 7f",
                "csrrd {tmp}, 0x8a", // TLBRERA.IsTLBR
                "andi {tmp}, {tmp}, 1",
                "bnez {tmp}, 7f",
                "csrrd {tmp}, 0x18",
                "andi {tmp}, {tmp}, 0x3ff",
                "bne {tmp}, {tag}, 7f",
                "dbar 0",
                "csrrd {old_idx}, 0x10",
                "move {old_hi}, {key}",
                "csrwr {old_hi}, 0x11",
                "tlbsrch",
                "csrrd {idx}, 0x10",
                "srli.w {tmp}, {idx}, 31",
                "bnez {tmp}, 6f",
                "csrrd {old_lo0}, 0x12",
                "csrrd {old_lo1}, 0x13",
                "tlbrd",
                // On unexpected ASID changes restore just the writable tag.
                "csrrd {tmp}, 0x18",
                "andi {tmp}, {tmp}, 0x3ff",
                "beq {tmp}, {tag}, 3f",
                "ori {tmp}, $zero, 0x3ff",
                "move {idx}, {tag}",
                "csrxchg {idx}, {tmp}, 0x18",
                "b 5f",
                "3:",
                "csrrd {idx}, 0x10",
                "srli.w {tmp}, {idx}, 24",
                "xori {tmp}, {tmp}, 12", // NE=0 and PS=12
                "bnez {tmp}, 5f",
                "csrrd {tmp}, 0x11",
                "bne {tmp}, {key}, 5f",
                "csrrd {tmp}, 0x12",
                "andi {tmp}, {tmp}, 0x40", // Non-global (valid user sibling may be dropped and refilled)
                "bnez {tmp}, 5f",
                "csrrd {tmp}, 0x13",
                "andi {tmp}, {tmp}, 0x40",
                "bnez {tmp}, 5f",
                // Keep the exact index, PS and VPPN from TLBRD. NE=1
                // clears E on TLBWR outside a refill (LoongArch 4.2.4.3).
                "ori {done}, $zero, 1",
                "bstrins.d {idx}, {done}, 31, 31",
                "csrwr {idx}, 0x10",
                "tlbwr",
                "5:",
                "csrwr {old_lo1}, 0x13",
                "csrwr {old_lo0}, 0x12",
                "6:",
                "csrwr {old_hi}, 0x11",
                "csrwr {old_idx}, 0x10",
                "7:",
                key = in(reg) va.as_usize() & !0x1fff,
                tag = in(reg) asid,
                done = out(reg) dropped,
                idx = out(reg) _,
                tmp = out(reg) _,
                old_idx = out(reg) _,
                old_hi = out(reg) _,
                old_lo0 = out(reg) _,
                old_lo1 = out(reg) _,
                options(nostack),
            );
        }
        dropped != 0
    }

    /// Invalidates a stale invalid (`V=0`) user-space TLB entry filled by the
    /// software TLB refill handler before a page fault.
    #[inline]
    pub fn flush_invalid_user_page(asid: usize, vaddr: VirtAddr) {
        if vaddr.as_usize() < (1usize << 47) {
            #[cfg(feature = "profile")]
            crate::profile::inc_flush_page();
            unsafe {
                if local_asid::enabled() {
                    if asid != 0 && Self::discard_empty_pair(asid, vaddr) {
                        return;
                    }
                    asm!(
                        "dbar 0; invtlb 0x05, {asid}, {va}",
                        asid = in(reg) asid,
                        va = in(reg) vaddr.as_usize(),
                    );
                } else {
                    asm!(
                        "dbar 0; invtlb 0x06, $r0, {va}",
                        va = in(reg) vaddr.as_usize(),
                    );
                }
            }
        }
    }
}

/// loongarch64 page table
///
/// <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#section-multi-level-page-table-structure-supported-by-page-walking>
///
/// 4 levels:
///
/// using page table dir3, dir2, dir1 and pt, ignore dir4
pub type LA64PageTable<H> = PageTable64<LA64MetaData, LA64PTE, H>;
/// loongarch64 page table cursor.
pub type LA64PageTableCursor<'a, H> = PageTable64Cursor<'a, LA64MetaData, LA64PTE, H>;
