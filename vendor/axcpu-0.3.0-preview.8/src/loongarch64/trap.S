.section .text
.balign 4096
.global exception_entry_base
exception_entry_base:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, .Ltrap_entry

    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}

.Ltrap_entry:
    PUSH_GENERAL_REGS

    csrrd   $t0, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    csrrd   $t1, LA_CSR_PRMD
    csrrd   $t2, LA_CSR_ERA
    STD     $t0, $sp, 3
    STD     $t1, $sp, 32    // prmd
    STD     $t2, $sp, 33    // era

    .if {lazy_fp}
    csrrd   $t0, 0x5
    bstrpick.d $t0, $t0, 21, 16
    addi.d  $t0, $t0, -15
    sltui   $t0, $t0, 2       // FPD or SXD
    beqz    $t0, .Lordinary_trap
    csrrd   $a0, 0x31          // Pending task FP image in KS1
    beqz    $a0, .Lordinary_trap
    csrwr   $zero, 0x31
    li.w    $t0, 3
    li.w    $t2, 3
    csrxchg $t0, $t2, 0x2
    bl      axcpu_la_restore_fp
    LDD     $t1, $sp, 32
    andi    $t1, $t1, 3
    beqz    $t1, .Ltrap_return
    move    $t0, $sp
    csrwr   $t0, KSAVE_KSP
    b       .Ltrap_return
.Lordinary_trap:
    .endif
    move    $a0, $sp

    andi    $t1, $t1, 0x3
    bnez    $t1, .Lexit_user

    la.abs  $ra, .Ltrap_return
    b       loongarch64_trap_handler

.Lexit_user:
    LDD     $sp, $a0, 0
    STD     $r0, $a0, 0
    LDD     $ra, $sp, 0
    LDD     $tp, $sp, 1
    LDD     $fp, $sp, 2
    LDD     $r21,$sp, 3
    LDD     $s0, $sp, 4
    LDD     $s1, $sp, 5
    LDD     $s2, $sp, 6
    LDD     $s3, $sp, 7
    LDD     $s4, $sp, 8
    LDD     $s5, $sp, 9
    LDD     $s6, $sp, 10
    LDD     $s7, $sp, 11
    LDD     $s8, $sp, 12

    addi.d  $sp, $sp, 14 * 8
    ret

.global enter_user
enter_user:
    addi.d  $sp, $sp, -14 * 8
    STD     $ra, $sp, 0
    STD     $tp, $sp, 1
    STD     $fp, $sp, 2
    STD     $r21,$sp, 3
    STD     $s0, $sp, 4
    STD     $s1, $sp, 5
    STD     $s2, $sp, 6
    STD     $s3, $sp, 7
    STD     $s4, $sp, 8
    STD     $s5, $sp, 9
    STD     $s6, $sp, 10
    STD     $s7, $sp, 11
    STD     $s8, $sp, 12

    STD     $sp, $a0, 0
    move    $sp, $a0
    csrwr   $a0, KSAVE_KSP

.Ltrap_return:
    LDD     $t0, $sp, 32    // prmd
    LDD     $t1, $sp, 33    // era
    csrwr   $t0, LA_CSR_PRMD
    csrwr   $t1, LA_CSR_ERA

    POP_GENERAL_REGS
    LDD     $sp, $sp, 3

    ertn

.balign 4096
.global handle_tlb_refill
handle_tlb_refill:
    csrwr   $t0, LA_CSR_TLBRSAVE
    csrrd   $t0, LA_CSR_PGD

    lddir   $t0, $t0, 3
    beqz    $t0, .Ltlb_invalid

    lddir   $t0, $t0, 2
    beqz    $t0, .Ltlb_invalid

    lddir   $t0, $t0, 1
    beqz    $t0, .Ltlb_invalid

    ldpte   $t0, 0
    ldpte   $t0, 1

.Ltlb_refill:
    // PGDH contains the kernel mappings shared by all address spaces.
    // Keep PGDL translations tagged with the current user ASID. Set G in
    // both hardware halves without changing any permission or valid bits.
    csrrd   $t0, LA_CSR_TLBRBADV
    bltz    $t0, .Ltlb_kernel_pair
.Ltlb_fill_pair:
    tlbfill
    csrrd   $t0, LA_CSR_TLBRSAVE
    ertn

.Ltlb_kernel_pair:
    csrrd   $t0, LA_CSR_TLBRELO0
    ori     $t0, $t0, 0x40
    csrwr   $t0, LA_CSR_TLBRELO0
    csrrd   $t0, LA_CSR_TLBRELO1
    ori     $t0, $t0, 0x40
    csrwr   $t0, LA_CSR_TLBRELO1
    b       .Ltlb_fill_pair

.Ltlb_invalid:
    csrrd   $t0, LA_CSR_TLBREHI
    ori     $t0, $t0, 0xC   // 4 KiB
    csrwr   $t0, LA_CSR_TLBREHI

    rotri.d $t0, $t0, 61
    ori     $t0, $t0, 3     // NR NX
    rotri.d $t0, $t0, 3

    csrwr   $t0, LA_CSR_TLBRELO0
    csrrd   $t0, LA_CSR_TLBRELO0
    csrwr   $t0, LA_CSR_TLBRELO1

    b       .Ltlb_refill

// The page table remains a 4 KiB table. Coalesce only complete user pairs
// with contiguous PFNs and exactly identical access and memory attributes.
.macro try_large_pair ps, fail
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrpick.d $t1, $t1, 20, (\ps + 1)
    slli.d  $t1, $t1, (\ps - 8)
    add.d   $t1, $t0, $t1
    ld.d    $t2, $t1, 0
    andi    $t3, $t2, 0x4d
    xori    $t3, $t3, 0x0d
    bnez    $t3, \fail
    bstrpick.d $t3, $t2, (\ps - 1), 12
    bnez    $t3, \fail
    move    $t3, $t2
    li.d    $t4, 4096
    addi.d  $t5, $t1, (1 << (\ps - 8))
1:
    ld.d    $t6, $t1, 0
    bne     $t6, $t3, \fail
    add.d   $t3, $t3, $t4
    addi.d  $t1, $t1, 8
    bne     $t1, $t5, 1b

    // Remove any overlapping small translations for this ASID.
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrins.d $t1, $zero, \ps, 0
    csrrd   $t3, 0x18
    andi    $t3, $t3, 0x3ff
    li.d    $t4, 8192
    li.d    $t5, (2 << \ps)
    add.d   $t5, $t1, $t5
2:
    invtlb  0x5, $t3, $t1
    add.d   $t1, $t1, $t4
    bne     $t1, $t5, 2b
    li.d    $t3, (1 << \ps)
    add.d   $t3, $t2, $t3
    csrwr   $t2, LA_CSR_TLBRELO0
    csrwr   $t3, LA_CSR_TLBRELO1
    csrrd   $t1, LA_CSR_TLBREHI
    li.d    $t2, \ps
    bstrins.d $t1, $t2, 5, 0
    csrwr   $t1, LA_CSR_TLBREHI
    tlbfill
    // The normal refill path expects PS=12 on entry.
    csrrd   $t1, LA_CSR_TLBREHI
    li.d    $t2, 12
    bstrins.d $t1, $t2, 5, 0
    csrwr   $t1, LA_CSR_TLBREHI
    b       .Llarge_done
.endm

.balign 4096
.global handle_large_tlb_refill
handle_large_tlb_refill:
    csrwr   $t0, LA_CSR_TLBRSAVE
    csrrd   $t0, LA_CSR_PGD
    lddir   $t0, $t0, 3
    beqz    $t0, .Ltlb_invalid
    lddir   $t0, $t0, 2
    beqz    $t0, .Ltlb_invalid
    lddir   $t0, $t0, 1
    beqz    $t0, .Ltlb_invalid
    csrwr   $t1, 0x32
    csrrd   $t1, LA_CSR_TLBRBADV
    bltz    $t1, .Llarge_kernel
    andi    $t1, $t0, 0x40
    bnez    $t1, .Llarge_kernel
    csrwr   $t2, 0x33
    csrwr   $t3, 0x34
    csrwr   $t4, 0x35
    csrwr   $t5, 0x36
    csrwr   $t6, 0x37
    try_large_pair 16, .Ltry16k
.Ltry16k:
    try_large_pair 14, .Llarge_small
.Llarge_small:
    ldpte   $t0, 0
    ldpte   $t0, 1
    tlbfill
.Llarge_done:
    csrrd   $t1, 0x32
    csrrd   $t2, 0x33
    csrrd   $t3, 0x34
    csrrd   $t4, 0x35
    csrrd   $t5, 0x36
    csrrd   $t6, 0x37
    csrrd   $t0, LA_CSR_TLBRSAVE
    ertn
.Llarge_kernel:
    csrrd   $t1, 0x32
    ldpte   $t0, 0
    ldpte   $t0, 1
    b       .Ltlb_refill
