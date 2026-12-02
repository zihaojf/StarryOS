// Kernel-mode test for the LoongArch QEMU target. In a disposable checkout
// add the following item to kernel/src/entry.rs:
// include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/loongarch/kernel_tlb.rs"));
// In entry::init, call check_kernel_remap() before enable_local_asids() and
// after it (guard both calls with cfg(target_arch = "loongarch64")). Build
// and boot the LoongArch kernel. Both markers should appear twice.
#[cfg(target_arch = "loongarch64")]
fn check_kernel_remap() {
    use axhal::paging::MappingFlags;
    use memory_addr::VirtAddr;
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    static FIRST: Page = Page([0x31; 4096]);
    static SECOND: Page = Page([0x92; 4096]);
    let mut space = axmm::kernel_aspace().lock();
    // A free canonical high-half VA inside this fixture's kernel address space.
    let test = VirtAddr::from(0xffff_d234_5678_0000usize);
    for page in [&FIRST, &SECOND, &FIRST, &SECOND] {
        let physical = axhal::mem::virt_to_phys(VirtAddr::from(page.0.as_ptr() as usize));
        space.map_linear(test, physical, 4096, MappingFlags::READ).unwrap();
        let value = unsafe { (test.as_usize() as *const u8).read_volatile() };
        assert_eq!(value, page.0[0]);
        space.unmap(test, 4096).unwrap();
    }
    let mut alt = axmm::new_kernel_aspace().unwrap();
    let first_pa = axhal::mem::virt_to_phys(VirtAddr::from(FIRST.0.as_ptr() as usize));
    let second_pa = axhal::mem::virt_to_phys(VirtAddr::from(SECOND.0.as_ptr() as usize));
    space.map_linear(test, first_pa, 4096, MappingFlags::READ).unwrap();
    alt.map_linear(test, second_pa, 4096, MappingFlags::READ).unwrap();
    let old_root = space.page_table_root();
    let alt_root = alt.page_table_root();
    assert_ne!(old_root, alt_root);
    // SpinNoIrq on the production address space pins this single-CPU fixture.
    // Reproduce the install-then-full-flush sequence used in axmm.
    let ptr = test.as_usize() as *const u8;
    assert_eq!(unsafe { ptr.read_volatile() }, FIRST.0[0]);
    for _ in 0..3 {
        let other = unsafe {
            axhal::asm::write_kernel_page_table(alt_root);
            axhal::asm::flush_tlb(None);
            let byte = ptr.read_volatile();
            axhal::asm::write_kernel_page_table(old_root);
            axhal::asm::flush_tlb(None);
            byte
        };
        assert_eq!(other, SECOND.0[0]);
        assert_eq!(unsafe { ptr.read_volatile() }, FIRST.0[0]);
    }
    alt.unmap(test, 4096).unwrap();
    space.unmap(test, 4096).unwrap();
    axhal::console::write_bytes(b"PGDH_ROOT_SWITCH_OK\n");
    drop(space);
    axhal::console::write_bytes(b"PGDH_REMAP_OK\n");
}
