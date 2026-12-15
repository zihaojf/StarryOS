// Disposable LoongArch UP profile build only. Enable the kernel's copy-from
// dependency for LoongArch in kernel/Cargo.toml. In kernel/src/entry.rs add
// include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/loongarch/walk_cache.rs"));
// and call check_walk_lifetime() immediately after enabling large refills.
// Build with make LA_WALK_CACHE=1 la-profile. To also stress ASID eviction,
// limit the local ASID pool to three tags in that copy and run lat_ctx.
#[cfg(target_arch = "loongarch64")]
fn check_walk_lifetime() {
    use axhal::paging::{MappingFlags, PageSize, PageTable};
    use memory_addr::VirtAddr;

    #[repr(align(4096))]
    struct Pattern([u8; 4096]);
    static P: [Pattern; 3] = [
        Pattern([17; 4096]),
        Pattern([22; 4096]),
        Pattern([76; 4096]),
    ];
    let va = VirtAddr::from_usize(0x4000_0000);
    let new_pt = |i: usize| {
        let mut p = PageTable::try_new().unwrap();
        let pa = axhal::mem::virt_to_phys(VirtAddr::from_usize(P[i].0.as_ptr() as usize));
        p.cursor()
            .map(va, pa, PageSize::Size4K, MappingFlags::USER | MappingFlags::READ)
            .unwrap();
        p
    };
    let _critical = kernel_guard::NoPreemptIrqSave::new();
    let previous = axhal::asm::read_user_page_table();
    // The two owners must outlive the destination borrowing their subtrees.
    let a = new_pt(1);
    let b = new_pt(2);
    let mut dst = new_pt(0);
    unsafe { axhal::asm::write_user_page_table(dst.root_paddr()) };
    let before = axhal::profile::la_walk_cache();
    let check = |v| {
        for _ in 0..3 {
            // Hardware only. The cursor's deferred software fence hasn't run.
            axhal::asm::flush_tlb(None);
            let ptr = va.as_usize() as *const u8;
            assert_eq!(unsafe { ptr.read_volatile() }, v);
        }
    };
    check(17);
    for _ in 0..20 {
        let mut cursor = dst.cursor();
        cursor.copy_from(&a, va, 4096);
        check(22);
        cursor.copy_from(&b, va, 4096);
        check(76);
    }
    let after = axhal::profile::la_walk_cache();
    unsafe { axhal::asm::write_user_page_table(previous) };
    assert!(after[0] - before[0] >= 82 && after[1] - before[1] >= 41);
    assert_eq!(after[2], before[2]);
    axhal::console::write_bytes(b"PASS immediate PMD subtree replacement\n");
}