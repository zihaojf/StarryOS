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
    csrrd   $t0, LA_CSR_TLBRBADV
    bstrins.d $t0, $zero, 12, 0
    ori     $t0, $t0, 12
    csrwr   $t0, LA_CSR_TLBREHI

    // A missing page-table level must produce two invalid, non-global
    // entries. No bits of the faulting VPN belong in either EntryLo.
    csrwr   $zero, LA_CSR_TLBRELO0
    csrwr   $zero, LA_CSR_TLBRELO1
    b       .Ltlb_refill

// Validate one aligned half. Comparing full PTEs also checks attributes.
.macro half16 fail
    ld.d    $t2, $t1, 0
    li.d    $t3, 0x304d
    and     $t3, $t2, $t3
    xori    $t3, $t3, 0xd
    bnez    $t3, \fail
    lu12i.w $t3, 1
    add.d   $t3, $t2, $t3
    ld.d    $t4, $t1, 8
    bne     $t4, $t3, \fail
    lu12i.w $t3, 2
    add.d   $t3, $t2, $t3
    ld.d    $t4, $t1, 16
    bne     $t4, $t3, \fail
    lu12i.w $t3, 3
    add.d   $t3, $t2, $t3
    ld.d    $t4, $t1, 24
    bne     $t4, $t3, \fail
.endm

// Only installed on UP, after the last switch from the base handler.
// A slot proves that a particular (ASID, 32 KiB region) had no base pairs
// left after promotion. It never stores a translation or PTE permissions.
// Every subsequent small fill (including invalid pairs) revokes the slot.
// TLB invalidation and ASID recycling can only remove entries; the next
// small fill for that tag still revokes it. Hash collisions only cause misses.
// Refill runs in direct address mode: use PC-relative, image-local storage.
.pushsection .bss,"aw",@nobits
.balign 64
.Lpromoted_pairs:
    .zero 8192
.popsection

// t1 = aligned region, t2 = ASID. Clobber t0, return t3 = slot, t4 = key.
.macro pair_slot
    srli.d  $t4, $t1, 5
    or      $t4, $t4, $t2
    srli.d  $t0, $t1, 15
    xor     $t0, $t0, $t2
    slli.d  $t3, $t2, 4
    xor     $t0, $t0, $t3
    andi    $t0, $t0, 1023
    la.pcrel $t3, .Lpromoted_pairs
    alsl.d  $t3, $t0, $t3, 3
.endm

.macro count_refill offset
    .if {profile_refill}
    la.pcrel $t3, AXCPU_LA_REFILLS
    ld.d    $t4, $t3, \offset
    addi.d  $t4, $t4, 1
    st.d    $t4, $t3, \offset
    .endif
.endm

.balign 4096
.global handle_large_tlb_refill
handle_large_tlb_refill:
    csrwr   $t0, LA_CSR_TLBRSAVE
    csrrd   $t0, LA_CSR_PGD
    lddir   $t0, $t0, 3
    beqz    $t0, .Llarge_invalid
    lddir   $t0, $t0, 2
    beqz    $t0, .Llarge_invalid
    lddir   $t0, $t0, 1
    beqz    $t0, .Llarge_invalid
    csrwr   $t1, 0x32
    csrrd   $t1, LA_CSR_TLBRBADV
    bltz    $t1, .Llarge_kernel
    csrwr   $t2, 0x33
    csrwr   $t3, 0x34
    csrwr   $t4, 0x35
    andi    $t1, $t0, 0x40
    bnez    $t1, .Llarge_small
mtlb16_attempt:
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrpick.d $t1, $t1, 20, 14
    slli.d  $t1, $t1, 5
    add.d   $t1, $t1, $t0
    half16  .Llarge_small
    // t0 no longer needs to hold the leaf table on this path.
    csrwr   $t2, LA_CSR_TLBRELO0
    xori    $t1, $t1, 32
    half16  .Linvalid_sibling
    b       .Lplace_halves
.Linvalid_sibling:
    // A partially present sibling has live base-page translations. An invalid
    // large half would shadow those and force repeated invalid-page traps.
    ld.d    $t2, $t1, 0
    ld.d    $t3, $t1, 8
    or      $t2, $t2, $t3
    ld.d    $t3, $t1, 16
    or      $t2, $t2, $t3
    ld.d    $t3, $t1, 24
    or      $t2, $t2, $t3
    andi    $t2, $t2, 1
    bnez    $t2, .Llarge_small
.Lplace_halves:
    csrrd   $t0, LA_CSR_TLBRELO0
    andi    $t3, $t1, 32
    beqz    $t3, .Lfault_odd
    csrwr   $t0, LA_CSR_TLBRELO0
    csrwr   $t2, LA_CSR_TLBRELO1
    b       .Lpromote16
.Lfault_odd:
    csrwr   $t2, LA_CSR_TLBRELO0
    csrwr   $t0, LA_CSR_TLBRELO1
.Lpromote16:
    // Search the other base-page pairs before invalidating. An invtlb on
    // a missing entry also flushes QEMU's SoftMMU translation cache.
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrins.d $t1, $zero, 14, 0
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    pair_slot
    ld.d    $t0, $t3, 0
    beqz    $t4, .Lprobe_pairs  // zero is the empty slot
    beq     $t0, $t4, .Lreuse_pairs
.Lprobe_pairs:
    // Direct mode, no nested fills, IRQs masked. Commit in this same
    // non-interruptible sequence before reusing the address registers.
    st.d    $t4, $t3, 0
    csrrd   $t0, 0x10
    li.d    $t3, 8192
    .rept 4
    move    $t4, $t1
    csrwr   $t4, LA_CSR_TLBREHI
    tlbsrch
    csrrd   $t4, 0x10
    bstrpick.d $t4, $t4, 31, 31
    bnez    $t4, 1f
    invtlb  0x5, $t2, $t1
1:
    add.d   $t1, $t1, $t3
    .endr
    csrwr   $t0, 0x10
    addi.d  $t2, $zero, 1
    slli.d  $t2, $t2, 15
    sub.d   $t1, $t1, $t2
    count_refill 8
    b       .Linstall16
.Lreuse_pairs:
    count_refill 0
.Linstall16:
    li.d    $t2, 14
    bstrins.d $t1, $t2, 5, 0
    csrwr   $t1, LA_CSR_TLBREHI
mtlb16_fill:
    tlbfill
    csrrd   $t1, LA_CSR_TLBREHI
    li.d    $t2, 12
    bstrins.d $t1, $t2, 5, 0
    csrwr   $t1, LA_CSR_TLBREHI
    b       .Llarge_done
.Llarge_invalid:
    csrwr   $t1, 0x32
    csrwr   $t2, 0x33
    csrwr   $t3, 0x34
    csrwr   $t4, 0x35
    csrrd   $t0, LA_CSR_TLBRBADV
    bstrins.d $t0, $zero, 12, 0
    ori     $t0, $t0, 12
    csrwr   $t0, LA_CSR_TLBREHI
    csrwr   $zero, LA_CSR_TLBRELO0
    csrwr   $zero, LA_CSR_TLBRELO1
    b       .Lrevoke_pair
.Llarge_small:
    ldpte   $t0, 0
    ldpte   $t0, 1
.Lrevoke_pair:
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrins.d $t1, $zero, 14, 0
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    pair_slot
    st.d    $zero, $t3, 0
    count_refill 16
    tlbfill
.Llarge_done:
    csrrd   $t1, 0x32
    csrrd   $t2, 0x33
    csrrd   $t3, 0x34
    csrrd   $t4, 0x35
    csrrd   $t0, LA_CSR_TLBRSAVE
    ertn
.Llarge_kernel:
    csrrd   $t1, 0x32
    ldpte   $t0, 0
    ldpte   $t0, 1
    b       .Ltlb_refill
