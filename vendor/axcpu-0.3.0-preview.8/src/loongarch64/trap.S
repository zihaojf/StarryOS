.section .text
.balign 4096
.global exception_entry_base
exception_entry_base:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, .Ltrap_entry_user

    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}
    b       .Ltrap_entry

.Ltrap_entry_user:
    STD     $t0, $sp, 12
    STD     $t1, $sp, 13
    csrrd   $t0, 0x5
    bstrpick.d $t1, $t0, 21, 16
    addi.d  $t0, $t1, -2       // PIS: Store page invalid
    beqz    $t0, .Lbase_try_anon
    addi.d  $t0, $t1, -11      // Syscall
    bnez    $t0, .Lbase_not_store_pf
    // Ultra-fast in-assembly __NR_rt_sigprocmask (135) with sigsetsize == 8.
    addi.d  $t0, $a7, -135
    bnez    $t0, .Lbase_not_store_pf
    addi.d  $t0, $a3, -8
    bnez    $t0, .Lbase_not_store_pf
    la.abs  $t0, AXCPU_SIGMASK_FAST
    ld.d    $t1, $t0, 0
    beqz    $t1, .Lbase_not_store_pf
    STD     $t2, $sp, 14
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    // Validate optional set ($a1) and oldset ($a2) are 8B-aligned low user addresses.
    beqz    $a1, 20f
    andi    $t1, $a1, 7
    bnez    $t1, .Lbase_anon_miss
    srli.d  $t1, $a1, 38
    bnez    $t1, .Lbase_anon_miss
20:
    beqz    $a2, 21f
    andi    $t1, $a2, 7
    bnez    $t1, .Lbase_anon_miss
    srli.d  $t1, $a2, 38
    bnez    $t1, .Lbase_anon_miss
21:
    ld.d    $t4, $t0, 8        // blocked_ptr
    ld.d    $t5, $t4, 0        // old
    // Prepare fault-safe user-access frame (save KSAVE_KSP in sp[3], PRMD/ERA in sp[32/33]).
    csrrd   $t1, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t1, $sp, 3
    csrrd   $t1, LA_CSR_PRMD
    STD     $t1, $sp, 32
    csrrd   $t1, LA_CSR_ERA
    STD     $t1, $sp, 33
    move    $t2, $sp           // UserContext*
    LDD     $sp, $sp, 0        // kernel stack for __ex_table safety
    move    $t3, $t5           // default new = old
    beqz    $a1, 22f
201:
    ld.d    $t1, $a1, 0
    beqz    $a0, 23f           // SIG_BLOCK = 0
    addi.d  $t3, $a0, -1
    beqz    $t3, 24f           // SIG_UNBLOCK = 1
    addi.d  $t3, $a0, -2
    beqz    $t3, 25f           // SIG_SETMASK = 2
    b       .Lbase_sigmask_fault
23:
    or      $t3, $t5, $t1
    b       26f
24:
    andn    $t3, $t5, $t1
    b       26f
25:
    move    $t3, $t1
26:
    // Clear SIGKILL (bit 8) and SIGSTOP (bit 18).
    lu12i.w $t1, 0x40
    ori     $t1, $t1, 0x100
    andn    $t3, $t3, $t1
    // A newly unblocked signal may be on either queue. Retry in Rust
    // before committing the mask or writing the old mask to user memory.
    andn    $t1, $t5, $t3
    beqz    $t1, 22f
    ld.d    $t1, $t0, 16       // pending_ptr
    ld.bu   $t1, $t1, 0
    bnez    $t1, .Lbase_sigmask_fault
    ld.d    $t1, $t0, 24       // process_pending_ptr
    ld.bu   $t1, $t1, 0
    bnez    $t1, .Lbase_sigmask_fault
22:
    beqz    $a2, 27f
202:
    st.d    $t5, $a2, 0
27:
    beqz    $a1, 28f
    beq     $t3, $t5, 28f
    st.d    $t3, $t4, 0
28:
    move    $sp, $t2
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    csrrd   $t1, LA_CSR_ERA
    addi.d  $t1, $t1, 4
    csrwr   $t1, LA_CSR_ERA
    move    $a0, $zero
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    csrwr   $sp, KSAVE_KSP
    ertn
.Lbase_sigmask_fault:
    // A nested user-copy fault overwrites ESTAT. The original user SP,
    // PRMD and ERA are already in the frame and KSAVE_KSP is zero.
    // Complete that frame and use the same syscall marker as enter_user_fast.
    move    $sp, $t2
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    PUSH_GENERAL_REGS_NO_T0_T1
    move    $t0, $sp
    LDD     $sp, $t0, 0
    STD     $r0, $t0, 0
    addi.d  $a0, $zero, 1
    b       .Lpop_kernel_regs
.pushsection __ex_table, "a"
.balign 8
.quad 201b, .Lbase_sigmask_fault
.quad 202b, .Lbase_sigmask_fault
.popsection

.Lbase_try_anon:
    la.abs  $t0, AXCPU_ANON_FAULT_FAST
    ld.d    $t1, $t0, 0
    beqz    $t1, .Lbase_not_store_pf
    STD     $t2, $sp, 14
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    // Verify hardware PGDL (0x19) matches armed pt_root.
    csrrd   $t1, 0x19
    ld.d    $t2, $t0, 8
    bne     $t1, $t2, .Lbase_anon_miss
    // Check ring_len > 0.
    ld.d    $t3, $t0, 24
    beqz    $t3, .Lbase_anon_miss
    // Compute 8-way slot pointer $t5 = &slots[(badv >> 21) & 7].
    csrrd   $t1, 0x7
    srli.d  $t2, $t1, 21
    andi    $t5, $t2, 7
    slli.d  $t5, $t5, 6
    add.d   $t5, $t5, $t0
    addi.d  $t5, $t5, 32
    // Check slot.region == (badv >> 21).
    ld.d    $t4, $t5, 16
    bne     $t2, $t4, .Lbase_anon_miss
    // Check slot.vma_start <= badv < slot.vma_end.
    ld.d    $t2, $t5, 0
    bltu    $t1, $t2, .Lbase_anon_alt
    ld.d    $t2, $t5, 8
    bgeu    $t1, $t2, .Lbase_anon_alt
.Lbase_anon_in_range:
    // Check leaf_ptr[idx] == 0.
    srli.d  $t2, $t1, 12
    andi    $t2, $t2, 511
    ld.d    $t4, $t5, 24
    slli.d  $t2, $t2, 3
    add.d   $t4, $t4, $t2
    ld.d    $t2, $t4, 0
    bnez    $t2, .Lbase_anon_miss
    // Pop pre-zeroed frame pa from ring.
    addi.d  $t3, $t3, -1
    st.d    $t3, $t0, 24
    ld.d    $t2, $t0, 16
    slli.d  $t3, $t3, 3
    add.d   $t2, $t2, $t3
    ld.d    $t2, $t2, 0
    // Compose LA64 leaf PTE: pa | slot.pte_flags (PFN starts at bit 12).
    ld.d    $t3, $t5, 40
    or      $t2, $t2, $t3
    st.d    $t2, $t4, 0
    // Update TableFrame.dirty bit if slot.dirty_ptr != 0.
    ld.d    $t2, $t5, 32
    beqz    $t2, 1f
    srli.d  $t4, $t1, 16
    andi    $t4, $t4, 31
    ori     $t3, $zero, 1
    sll.d   $t4, $t3, $t4
    ld.w    $t3, $t2, 0
    or      $t3, $t3, $t4
    st.w    $t3, $t2, 0
1:
    // Drop the invalid TLB pair for (current ASID, badv).
    dbar    0
    csrrd   $t4, 0x18
    andi    $t4, $t4, 0x3ff
    invtlb  0x06, $t4, $t1
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    csrwr   $sp, KSAVE_KSP
    ertn
.Lbase_anon_alt:
    // A second disjoint VMA may share this leaf and its permissions.
    // An empty alternate has end == 0 and can never match.
    ld.d    $t2, $t5, 56
    bgeu    $t1, $t2, .Lbase_anon_miss
    ld.d    $t2, $t5, 48
    bgeu    $t1, $t2, .Lbase_anon_in_range
.Lbase_anon_miss:
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
.Lbase_not_store_pf:
    PUSH_GENERAL_REGS_NO_T0_T1
    csrrd   $t0, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    csrrd   $t1, LA_CSR_PRMD
    csrrd   $t2, LA_CSR_ERA
    STD     $t0, $sp, 3
    STD     $t1, $sp, 32
    STD     $t2, $sp, 33
    b       .Ltrap_after_save

.balign 4096
.balign 64
exception_entry_unlink:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, .Lexit_unlink_check

    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}
    b       .Ltrap_entry

.Lexit_unlink_check:
    STD     $t0, $sp, 12
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    csrrd   $t0, 0x5
    bstrpick.d $t1, $t0, 21, 16
    addi.d  $t1, $t1, -11
    bnez    $t1, .Lexit_user_slow
    LDD     $t1, $sp, 0
    addi.d  $t0, $a7, -35
    bnez    $t0, .Lfast_call
.Lfast_unlink_body:
    // Compare the signed low fd word, the full flags and path alignment.
    // Both p-1 and p+56 must be below 2^38. The first rejects NULL
    // and high addresses even if the final word address would wrap.
    addi.w  $t2, $a0, 100
    or      $t2, $t2, $a2
    andi    $t0, $a1, 7
    or      $t2, $t2, $t0
    bnez    $t2, .Lfast_call
    addi.d  $t0, $a1, -1
    addi.d  $t2, $a1, 56
    or      $t2, $t2, $t0
    srli.d  $t2, $t2, 38
    bnez    $t2, .Lfast_call
    LDD     $t0, $t1, 14
    // From here a0 == -100 and a2 == 0 are guaranteed; reuse a0/a2 as scratch.
    // The next slot lies in the live, pinned arena. Check the limit
    // before any user load. A retired view has next_slot == end_slot.
    LDD     $a0, $t0, 13
    LDD     $a2, $t0, 14
    bgeu    $a0, $a2, .Lfast_unlink_bail
    // Switch to kernel stack without touching ERA/PRMD until hit commit.
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    move    $t2, $sp
    move    $sp, $t1
    // Unrolled full-prefix word comparison for tail_off in [0,8,16,24,32,40,48] (48 requires shift==0).
    // Hot order from probe: p3 (48%), p5 (34%), p4 (15%), p2 (3%), p6 (PID overflow), p1 (0%).
    LDD     $a0, $t0, 15
    addi.d  $t1, $zero, 24
    beq     $a0, $t1, .Lfast_unl_p3
    addi.d  $t1, $zero, 40
    beq     $a0, $t1, .Lfast_unl_p5
    addi.d  $t1, $zero, 32
    beq     $a0, $t1, .Lfast_unl_p4
    addi.d  $t1, $zero, 16
    beq     $a0, $t1, .Lfast_unl_p2
    addi.d  $t1, $zero, 48
    beq     $a0, $t1, .Lfast_unl_p6
    addi.d  $t1, $zero, 8
    beq     $a0, $t1, .Lfast_unl_p1
    bnez    $a0, .Lfast_unlink_fault
    b       .Lfast_unl_last
.Lfast_unl_p6:
116: ld.d   $t1, $a1, 40
    LDD     $a2, $t0, 27
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_p5:
115: ld.d   $t1, $a1, 32
    LDD     $a2, $t0, 26
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_p4:
114: ld.d   $t1, $a1, 24
    LDD     $a2, $t0, 25
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_p3:
113: ld.d   $t1, $a1, 16
    LDD     $a2, $t0, 24
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_p2:
112: ld.d   $t1, $a1, 8
    LDD     $a2, $t0, 23
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_p1:
111: ld.d   $t1, $a1, 0
    LDD     $a2, $t0, 22
    bne     $t1, $a2, .Lfast_unlink_fault
.Lfast_unl_last:
    add.d   $t1, $a1, $a0
.Lfast_unl_last_ptr:
12: ld.d    $a0, $t1, 0
.Lfast_unl_last_loaded:
    LDD     $a2, $t0, 20
    beqz    $a2, .Lfast_unl_cmp
    // XOR cancels the expected prefix without changing the leaf bits.
    LDD     $t1, $t0, 16
    xor     $a0, $a0, $t1
    LDD     $t1, $t0, 21
    and     $t1, $a0, $t1
    bnez    $t1, .Lfast_unlink_fault
    srl.d   $a0, $a0, $a2
    LDD     $a2, $t0, 17
    beqz    $a2, .Lfast_unl_cmp
    // Do not cross the page if a one-byte leaf and its NUL
    // already fit in the final two bytes of the first word.
    andi    $t1, $a0, 255
    beqz    $t1, .Lfast_unlink_fault
    addi.d  $t1, $a2, -16
    bnez    $t1, .Lfast_unl_cross
    srli.d  $t1, $a0, 8
    beqz    $t1, .Lfast_unl_cmp
.Lfast_unl_cross:
    LDD     $t1, $t0, 15
    add.d   $t1, $a1, $t1
13: ld.d    $t1, $t1, 8
    sll.d   $t1, $t1, $a2
    or      $a0, $a0, $t1
.Lfast_unl_cmp:
    LDD     $t1, $t0, 13
    ld.d    $a2, $t1, 0
    beqz    $a2, .Lfast_unlink_fault
    bne     $a2, $a0, .Lfast_unl_norm
.Lfast_unl_seq_hit:
    // Keep the checked slot in t1. Once equal, a0 is free to verify
    // that the terminating NUL was observed before clearing this slot.
    LDD     $a0, $t0, 18
    bgeu    $a2, $a0, .Lfast_unlink_fault
    st.d    $zero, $t1, 0
    addi.d  $t1, $t1, 16
    STD     $t1, $t0, 13
    move    $sp, $t2
    csrwr   $t2, KSAVE_KSP
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    move    $a0, $zero
    move    $a2, $zero
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $sp, $sp, 3
    ertn
.Lfast_unl_norm:
    // Ignore bytes *after* the checked NUL only.
    srli.d  $t1, $a2, 8
    beqz    $t1, .Lfast_unl_norm1
    srli.d  $t1, $a2, 16
    bnez    $t1, .Lfast_unlink_fault
    bstrpick.d $a0, $a0, 23, 0
    b       .Lfast_unl_norm_done
.Lfast_unl_norm1:
    bstrpick.d $a0, $a0, 15, 0
.Lfast_unl_norm_done:
    LDD     $t1, $t0, 13
    beq     $a2, $a0, .Lfast_unl_seq_hit
.Lfast_unlink_fault:
    move    $sp, $t2
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
.Lfast_unlink_bail:
    addi.d  $a0, $zero, -100
    move    $a2, $zero
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 111b, .Lfast_unlink_fault
.quad 112b, .Lfast_unlink_fault
.quad 113b, .Lfast_unlink_fault
.quad 114b, .Lfast_unlink_fault
.quad 115b, .Lfast_unlink_fault
.quad 116b, .Lfast_unlink_fault
.quad 12b, .Lfast_unlink_fault
.quad 13b, .Lfast_unlink_fault
.popsection

.macro DEFINE_UNLINK_TAIL_VECTOR name, tail_off
.balign 4096
\name:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, 91f
    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}
    b       .Ltrap_entry
91:
    STD     $t0, $sp, 12
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    csrrd   $t0, 0x5
    bstrpick.d $t1, $t0, 21, 16
    addi.d  $t1, $t1, -11
    bnez    $t1, .Lexit_user_slow
    LDD     $t1, $sp, 0
    addi.d  $t0, $a7, -35
    bnez    $t0, .Lfast_call
    // Same descriptor and full user-word range as .Lfast_unlink_body.
    addi.w  $t2, $a0, 100
    or      $t2, $t2, $a2
    andi    $t0, $a1, 7
    or      $t2, $t2, $t0
    bnez    $t2, .Lfast_call
    addi.d  $t0, $a1, -1
    addi.d  $t2, $a1, 56
    or      $t2, $t2, $t0
    srli.d  $t2, $t2, 38
    bnez    $t2, .Lfast_call
    LDD     $t0, $t1, 14
    // The next slot lies in the live, pinned arena. Check the limit
    // before any user load. A retired view has next_slot == end_slot.
    LDD     $a0, $t0, 13
    LDD     $a2, $t0, 14
    bgeu    $a0, $a2, .Lfast_unlink_bail
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    move    $t2, $sp
    move    $sp, $t1
    .if \tail_off == 40
92: ld.d    $a0, $a1, 32
    LDD     $a2, $t0, 26
    bne     $a0, $a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 92b, .Lfast_unlink_fault
    .popsection
    .endif
    .if \tail_off >= 32
93: ld.d    $a0, $a1, 24
    LDD     $a2, $t0, 25
    bne     $a0, $a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 93b, .Lfast_unlink_fault
    .popsection
    .endif
94: ld.d    $a0, $a1, 16
    LDD     $a2, $t0, 24
    bne     $a0, $a2, .Lfast_unlink_fault
95: ld.d    $a0, $a1, 8
    LDD     $a2, $t0, 23
    bne     $a0, $a2, .Lfast_unlink_fault
96: ld.d    $a0, $a1, 0
    LDD     $a2, $t0, 22
    bne     $a0, $a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 94b, .Lfast_unlink_fault
    .quad 95b, .Lfast_unlink_fault
    .quad 96b, .Lfast_unlink_fault
    .popsection
    // The offset is already constant in this entry. Keep the same
    // exception fixup on the final user word as the variable-offset path.
97: ld.d    $a0, $a1, \tail_off
    .pushsection __ex_table, "a"
    .balign 8
    .quad 97b, .Lfast_unlink_fault
    .popsection
    b       .Lfast_unl_last_loaded
.endm

DEFINE_UNLINK_TAIL_VECTOR exception_entry_unlink_p3, 24
DEFINE_UNLINK_TAIL_VECTOR exception_entry_unlink_p4, 32
DEFINE_UNLINK_TAIL_VECTOR exception_entry_unlink_p5, 40

.balign 4096
exception_entry_create:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, .Lexit_create_check

    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}
    b       .Ltrap_entry

.Lexit_create_check:
    STD     $t0, $sp, 12
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    csrrd   $t0, 0x5
    bstrpick.d $t1, $t0, 21, 16
    addi.d  $t1, $t1, -11
    bnez    $t1, .Lexit_user_slow
    LDD     $t1, $sp, 0
    LDD     $t0, $t1, 14
    addi.d  $t2, $a7, -56
    beqz    $t2, .Lfast_create_body
    addi.d  $t2, $a7, -64
    beqz    $t2, .Lfast_create_write_body
    addi.d  $t2, $a7, -57
    beqz    $t2, .Lfast_close_body
    b       .Lfast_call

.balign 4096
exception_entry_fast_ppid:
    // FastSyscallCtx is immutable while in this vector. Its PPID
    // is already valid; an interrupt still exits through the normal path.
    csrwr   $sp, KSAVE_KSP
    beqz    $sp, .Lfast_kernel_trap
    STD     $t0, $sp, 12
    csrrd   $t0, 0x5
    bstrpick.d $t0, $t0, 21, 16
    addi.d  $t0, $t0, -11
    bnez    $t0, .Lfast_save_slow

    addi.d  $t0, $a7, -173
    bnez    $t0, .Lfast_check_write
    LDD     $t0, $sp, 0
    LDD     $t0, $t0, 14
    LDD     $a0, $t0, 0
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    csrwr   $sp, KSAVE_KSP
    ertn

.balign 4096
exception_entry_fast:
    csrwr   $sp, KSAVE_KSP
    bnez    $sp, .Lexit_user_check
.Lfast_kernel_trap:

    csrrd   $sp, KSAVE_KSP
    addi.d  $sp, $sp, -{trapframe_size}
    b       .Ltrap_entry

.Lexit_user_check:
    STD     $t0, $sp, 12
    // Keep t1 and t2 live until a path that needs them. The cached
    // getppid probe reads only resident kernel data and uses t0 alone.
    csrrd   $t0, 0x5
    bstrpick.d $t0, $t0, 21, 16
    addi.d  $t0, $t0, -11
    bnez    $t0, .Lfast_save_slow

    // Ultra-fast in-assembly __NR_getppid (173) when ctx[0] >= 0.
    addi.d  $t0, $a7, -173
    bnez    $t0, .Lfast_check_write
    LDD     $t0, $sp, 0
    LDD     $t0, $t0, 14
    LDD     $t0, $t0, 0
    blt     $t0, $zero, .Lfast_miss_ppid
    move    $a0, $t0
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    csrwr   $sp, KSAVE_KSP
    ertn

.Lfast_save_slow:
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    b       .Lexit_user_slow
.Lfast_miss_ppid:
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    LDD     $t1, $sp, 0
    b       .Lfast_call
.Lfast_check_write:
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    LDD     $t1, $sp, 0
    // Ultra-fast in-assembly __NR_write (64) to /dev/null or /dev/zero (len <= 64).
    addi.d  $t0, $a7, -64
    bnez    $t0, .Lfast_check_read
    // An unarmed device slot is -1, never a valid descriptor.
    blt     $a0, $zero, .Lfast_call
    LDD     $t0, $t1, 14
    LDD     $t0, $t0, 1
    bne     $a0, $t0, .Lfast_check_create_write
    sltui   $t0, $a2, 65
    beqz    $t0, .Lfast_call
    beqz    $a1, .Lfast_call
    srli.d  $t0, $a1, 38
    bnez    $t0, .Lfast_call
    move    $a0, $a2
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    // The discard-device hit never changed t2.
    csrwr   $sp, KSAVE_KSP
    ertn

.Lfast_check_read:
    // Ultra-fast in-assembly __NR_read (63) from /dev/zero (len == 1).
    addi.d  $t0, $a7, -63
    bnez    $t0, .Lfast_check_close
    // An unarmed device slot is -1, never a valid descriptor.
    blt     $a0, $zero, .Lfast_call
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 2
    bne     $a0, $t2, .Lfast_read_burst
    addi.d  $t0, $a2, -1
    bnez    $t0, .Lfast_call
    srli.d  $t0, $a1, 38
    bnez    $t0, .Lfast_call
    // t0 is zero after the range check. Swap it for the user stack.
    csrwr   $t0, KSAVE_KSP
    STD     $t0, $sp, 3
    // The single store calls no code. The exception fixup changes only
    // the nested PC, so keep the outer ERA/PRMD in t0/t1 until a fault.
    csrrd   $t0, LA_CSR_ERA
    move    $t2, $sp
    move    $sp, $t1
    csrrd   $t1, LA_CSR_PRMD
2:
    st.b    $zero, $a1, 0
    addi.d  $a0, $zero, 1
.Lfast_short_return:
    move    $sp, $t2
    csrwr   $t2, KSAVE_KSP
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $sp, $sp, 3
    ertn
.Lfast_zero_fault:
    STD     $t1, $t2, 32
    STD     $t0, $t2, 33
.Lfast_read_fault:
    move    $sp, $t2
    LDD     $t0, $sp, 32
    csrwr   $t0, LA_CSR_PRMD
    LDD     $t0, $sp, 33
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 2b, .Lfast_zero_fault
.popsection

.Lfast_check_close:
    // Ultra-fast in-assembly __NR_close (57) for active CreateBurst fd.
    addi.d  $t0, $a7, -57
    // All remaining in-vector handlers above close go to sigaction.
    // Check __NR_unlinkat (35) for active FlatArena unlink burst.
    blt     $zero, $t0, .Lfast_check_sigaction
    blt     $t0, $zero, .Lfast_check_unlink
    LDD     $t0, $t1, 14
.Lfast_close_body:
    // The inactive slot uses -1, which must never match close(-1).
    bltz    $a0, .Lfast_call
    LDD     $t2, $t0, 3
    bne     $a0, $t2, .Lfast_call
    addi.d  $t2, $zero, -1
    STD     $t2, $t0, 3
    move    $a0, $zero
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    csrwr   $sp, KSAVE_KSP
    ertn

.Lfast_check_unlink:
    // Ultra-fast in-assembly __NR_unlinkat (35) for active FlatArena burst.
    // Sequential hits only clear slot.word and advance cursor; sectors/dir_bytes/
    // removed/remaining are settled once on burst exit in commit_flat_asm_view.
    addi.d  $t0, $a7, -35
    bnez    $t0, .Lfast_check_create
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 11
    addi.d  $t2, $t2, 2
    bnez    $t2, .Lfast_call
    b       .Lfast_unlink_body

.Lfast_check_create:
    // Ultra-fast in-assembly __NR_openat (56) for active FlatArena create burst.
    addi.d  $t0, $a7, -56
    bnez    $t0, .Lfast_call
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 11
    addi.d  $t2, $t2, 3
    bnez    $t2, .Lfast_call
.Lfast_create_body:
    LDD     $t2, $t0, 3
    addi.d  $t2, $t2, 1
    bnez    $t2, .Lfast_call
    addi.w  $t2, $a0, 100
    bnez    $t2, .Lfast_call
    LDD     $t2, $t0, 20
    bne     $a2, $t2, .Lfast_call
    beqz    $a1, .Lfast_call
    andi    $t2, $a1, 7
    bnez    $t2, .Lfast_call
    addi.d  $t2, $a1, 56
    bltu    $t2, $a1, .Lfast_call
    srli.d  $t2, $t2, 38
    bnez    $t2, .Lfast_call
    LDD     $t2, $t0, 15
    beqz    $t2, .Lfast_call
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    STD     $t6, $sp, 18
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    move    $t2, $sp
    move    $sp, $t1
    // Unrolled full-prefix word comparison for prefix_idx in [0..=6] (6 requires shift==0).
    LDD     $t6, $t0, 23
    addi.d  $t1, $zero, 4
    beq     $t6, $t1, .Lfast_crt_p4
    addi.d  $t1, $zero, 3
    beq     $t6, $t1, .Lfast_crt_p3
    addi.d  $t1, $zero, 5
    beq     $t6, $t1, .Lfast_crt_p5
    addi.d  $t1, $zero, 2
    beq     $t6, $t1, .Lfast_crt_p2
    addi.d  $t1, $zero, 6
    beq     $t6, $t1, .Lfast_crt_p6
    addi.d  $t1, $zero, 1
    beq     $t6, $t1, .Lfast_crt_p1
    bnez    $t6, .Lfast_create_fault
    move    $t1, $zero
    b       .Lfast_crt_last
.Lfast_crt_p6:
186: ld.d   $t4, $a1, 40
    LDD     $t5, $t0, 31
    bne     $t4, $t5, .Lfast_create_fault
.Lfast_crt_p5:
185: ld.d   $t4, $a1, 32
    LDD     $t5, $t0, 30
    bne     $t4, $t5, .Lfast_create_fault
.Lfast_crt_p4:
184: ld.d   $t4, $a1, 24
    LDD     $t5, $t0, 29
    bne     $t4, $t5, .Lfast_create_fault
.Lfast_crt_p3:
183: ld.d   $t4, $a1, 16
    LDD     $t5, $t0, 28
    bne     $t4, $t5, .Lfast_create_fault
.Lfast_crt_p2:
182: ld.d   $t4, $a1, 8
    LDD     $t5, $t0, 27
    bne     $t4, $t5, .Lfast_create_fault
.Lfast_crt_p1:
181: ld.d   $t4, $a1, 0
    LDD     $t5, $t0, 26
    bne     $t4, $t5, .Lfast_create_fault
    slli.d  $t1, $t6, 3
.Lfast_crt_last:
    add.d   $t1, $a1, $t1
19: ld.d    $t4, $t1, 0
    LDD     $t6, $t0, 24
    beqz    $t6, .Lfast_crt_leaf
    // A short leaf occupies at most three bytes including NUL. Only
    // shifts of 48/56 can require a second load. At 48, a one-byte
    // name may end exactly at a page boundary.
    LDD     $t5, $t0, 16
    LDD     $t3, $t0, 25
    and     $t3, $t4, $t3
    bne     $t3, $t5, .Lfast_create_fault
    srl.d   $t4, $t4, $t6
    LDD     $t5, $t0, 18
    beqz    $t5, .Lfast_crt_leaf
    andi    $t3, $t4, 255
    beqz    $t3, .Lfast_create_fault
    addi.d  $t3, $t5, -16
    bnez    $t3, 20f
    srli.d  $t3, $t4, 8
    beqz    $t3, .Lfast_crt_leaf
20: ld.d    $t3, $t1, 8
    sll.d   $t3, $t3, $t5
    or      $t4, $t4, $t3
.Lfast_crt_leaf:
    // First byte in 1..=127, except the adjacent '.' and '/'.
    andi    $t3, $t4, 255
    addi.d  $t1, $t3, -1
    sltui   $t1, $t1, 127
    beqz    $t1, .Lfast_create_fault
    addi.d  $t1, $t3, -46
    sltui   $t1, $t1, 2
    bnez    $t1, .Lfast_create_fault
    // tail = byte[1] | (byte[2] << 8). A tail below 128 proves
    // ASCII and a terminator. After an earlier NUL ignore byte[2].
    bstrpick.d $t4, $t4, 23, 0
    srli.d  $t6, $t4, 8
    addi.d  $t1, $t6, -47
    beqz    $t1, .Lfast_create_fault
    sltui   $t1, $t6, 128
    bnez    $t1, .Lfast_crt_hash
    andi    $t1, $t6, 255
    bnez    $t1, .Lfast_create_fault
    move    $t4, $t3
.Lfast_crt_hash:
    LDD     $t1, $t0, 32
    beq     $t4, $t1, .Lfast_create_fault
    LDD     $t1, $t0, 22
    mul.d   $t6, $t4, $t1
    srli.d  $t1, $t6, 32
    xor     $t6, $t6, $t1
    andi    $t6, $t6, 255
    addi.d  $t3, $zero, 8
.Lfast_crt_probe:
    LDD     $t1, $t0, 13
    add.d   $t1, $t1, $t6
    ld.bu   $t5, $t1, 0
    beqz    $t5, .Lfast_crt_insert
    slli.d  $t5, $t5, 4
    LDD     $t1, $t0, 12
    add.d   $t5, $t1, $t5
    ld.d    $t5, $t5, -16  // Index entries are one-based.
    beq     $t5, $t4, .Lfast_create_fault
    addi.d  $t6, $t6, 1
    andi    $t6, $t6, 255
    addi.d  $t3, $t3, -1
    bnez    $t3, .Lfast_crt_probe
    b       .Lfast_create_fault
.Lfast_crt_insert:
    LDD     $t5, $t0, 14
    addi.d  $t3, $t5, 1
    st.b    $t3, $t1, 0
    STD     $t3, $t0, 14
    LDD     $t1, $t0, 12
    slli.d  $t6, $t5, 4
    add.d   $t1, $t1, $t6
    st.d    $t4, $t1, 0
    // FlatFile bytes 8..16: size=0, masked mode, sectors=0, dir_bytes=12.
    LDD     $t3, $t0, 21
    and     $t3, $a3, $t3
    lu12i.w $t5, 0xc000
    or      $t3, $t3, $t5
    slli.d  $t3, $t3, 32
    st.d    $t3, $t1, 8
    // Settle the inode and directory counts once on commit.
    LDD     $t3, $t0, 15
    addi.d  $t3, $t3, -1
    STD     $t3, $t0, 15
    LDD     $t3, $t0, 17
    addi.d  $t3, $t3, 1
    STD     $t3, $t0, 17
    LDD     $a0, $t0, 19
    STD     $a0, $t0, 3
    move    $sp, $t2
    move    $t0, $sp
    csrwr   $t0, KSAVE_KSP
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $sp, $sp, 3
    ertn
.Lfast_create_fault:
    move    $sp, $t2
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 181b, .Lfast_create_fault
.quad 182b, .Lfast_create_fault
.quad 183b, .Lfast_create_fault
.quad 184b, .Lfast_create_fault
.quad 185b, .Lfast_create_fault
.quad 186b, .Lfast_create_fault
.quad 19b, .Lfast_create_fault
.quad 20b, .Lfast_create_fault
.popsection

.Lfast_check_sigaction:
    // Ultra-fast in-assembly __NR_rt_sigaction (134) for unchanged signal action.
    addi.d  $t0, $a7, -134
    bnez    $t0, .Lfast_check_clock_gettime
    addi.d  $t0, $a3, -8
    bnez    $t0, .Lfast_call
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 4
    // Zero denotes an inactive snapshot, never a valid signal number.
    beqz    $t2, .Lfast_call
    bne     $a0, $t2, .Lfast_call
    // OR combines the zero-high-bits and alignment tests for two
    // optional pointers. Null passes both checks and is never accessed.
    // Check each start offset separately: both 24-byte objects must fit.
    or      $t2, $a1, $a2
    rotri.d $t2, $t2, 3
    srli.d  $t2, $t2, 35
    bnez    $t2, .Lfast_call
    bstrpick.d $t2, $a1, 11, 3
    sltui   $t2, $t2, 510
    beqz    $t2, .Lfast_call
    bstrpick.d $t2, $a2, 11, 3
    sltui   $t2, $t2, 510
    beqz    $t2, .Lfast_call
.Lfast_sig_run:
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    csrrd   $t2, LA_CSR_PRMD
    STD     $t2, $sp, 32
    csrrd   $t2, LA_CSR_ERA
    STD     $t2, $sp, 33
    move    $t2, $sp
    move    $sp, $t1
    // t1 is already spilled and sp now holds the kernel stack.
    // a0 matched the complete snapshot signal word. It becomes the
    // return value on success, and is reconstructed on every miss.
    beqz    $a1, .Lfast_sig_write
3:  ld.d    $t1, $a1, 0
    LDD     $a0, $t0, 5
    bne     $t1, $a0, .Lfast_sig_fault
4:  ld.d    $t1, $a1, 8
    LDD     $a0, $t0, 6
    bne     $t1, $a0, .Lfast_sig_fault
5:  ld.d    $t1, $a1, 16
    LDD     $a0, $t0, 7
    bne     $t1, $a0, .Lfast_sig_fault
.Lfast_sig_write:
    beqz    $a2, .Lfast_sig_done
    LDD     $t1, $t0, 8
6:  st.d    $t1, $a2, 0
    LDD     $t1, $t0, 9
7:  st.d    $t1, $a2, 8
    LDD     $t1, $t0, 10
8:  st.d    $t1, $a2, 16
.Lfast_sig_done:
    move    $sp, $t2
    csrwr   $t2, KSAVE_KSP
    LDD     $t0, $sp, 33
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    move    $a0, $zero
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $sp, $sp, 3
    ertn
.Lfast_sig_fault:
    LDD     $a0, $t0, 4
    move    $sp, $t2
    LDD     $t0, $sp, 32
    csrwr   $t0, LA_CSR_PRMD
    LDD     $t0, $sp, 33
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 3b, .Lfast_sig_fault
.quad 4b, .Lfast_sig_fault
.quad 5b, .Lfast_sig_fault
.quad 6b, .Lfast_sig_fault
.quad 7b, .Lfast_sig_fault
.quad 8b, .Lfast_sig_fault
.popsection

.Lfast_check_clock_gettime:
    // Ultra-fast in-assembly __NR_clock_gettime (113) for monotonic/realtime clocks.
    addi.d  $t0, $a7, -113
    bnez    $t0, .Lfast_check_file_burst
    LDD     $t0, $t1, 14
    LDD     $t0, $t0, 0
    blt     $t0, $zero, .Lfast_call
    sltui   $t0, $a0, 7
    beqz    $t0, .Lfast_call
    addi.d  $t0, $a0, -2
    beqz    $t0, .Lfast_call
    addi.d  $t0, $a0, -3
    beqz    $t0, .Lfast_call
    beqz    $a1, .Lfast_call
    andi    $t2, $a1, 7
    bnez    $t2, .Lfast_call
    srli.d  $t2, $a1, 38
    bnez    $t2, .Lfast_call
    bstrpick.d $t2, $a1, 11, 3
    sltui   $t2, $t2, 511
    beqz    $t2, .Lfast_call
    la.pcrel $t0, FAST_CLOCK_NANOS_PER_TICK
    ld.d    $t0, $t0, 0
    beqz    $t0, .Lfast_call
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    csrrd   $t2, LA_CSR_PRMD
    STD     $t2, $sp, 32
    csrrd   $t2, LA_CSR_ERA
    STD     $t2, $sp, 33
    move    $t2, $sp
    move    $sp, $t1
    rdtime.d $t3, $zero
    mul.d   $t3, $t3, $t0
    beqz    $a0, .Lfast_clk_wall
    addi.d  $t4, $a0, -5
    bnez    $t4, .Lfast_clk_div
.Lfast_clk_wall:
    la.pcrel $t4, FAST_CLOCK_WALL_OFFSET_NS
    ld.d    $t4, $t4, 0
    add.d   $t3, $t3, $t4
.Lfast_clk_div:
    li.d    $t4, 1000000000
    div.du  $t0, $t3, $t4
    mod.du  $t3, $t3, $t4
9:  st.d    $t0, $a1, 0
10: st.d    $t3, $a1, 8
    move    $sp, $t2
    move    $t0, $sp
    csrwr   $t0, KSAVE_KSP
    LDD     $t0, $sp, 33
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    move    $a0, $zero
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $sp, $sp, 3
    ertn
.Lfast_clk_fault:
    move    $sp, $t2
    LDD     $t0, $sp, 32
    csrwr   $t0, LA_CSR_PRMD
    LDD     $t0, $sp, 33
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 9b, .Lfast_clk_fault
.quad 10b, .Lfast_clk_fault
.popsection

.Lfast_check_create_write:
    // Ultra-fast in-assembly __NR_write (64) for active FlatArena create burst.
    // Uses 2 LASX vectors ($xr0, $xr1) with __ex_table protection and skips
    // .Lfast_call, cpucfg, and 3 extra vector saves/restores.
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 11
    bge     $t2, $zero, .Lfast_write_burst
    addi.d  $t2, $t2, 3
    bnez    $t2, .Lfast_call
.Lfast_create_write_body:
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    STD     $t6, $sp, 18
    LDD     $t2, $t0, 17
    beqz    $t2, .Lfast_cw_bail
    LDD     $t2, $t0, 3
    addi.d  $t2, $t2, 1
    beqz    $t2, .Lfast_cw_bail
    LDD     $t2, $t0, 19
    bne     $a0, $t2, .Lfast_cw_bail
    LDD     $t2, $t0, 37
    beqz    $t2, .Lfast_cw_bail
    bne     $a1, $t2, .Lfast_cw_bail
    LDD     $t2, $t0, 38
    bne     $a2, $t2, .Lfast_cw_bail
    LDD     $t2, $t0, 40
    beqz    $t2, .Lfast_cw_bail
    // slot_ptr = files_ptr + ((files_len - 1) << 4)
    LDD     $t3, $t0, 14
    addi.d  $t3, $t3, -1
    slli.d  $t3, $t3, 4
    LDD     $t4, $t0, 12
    add.d   $t3, $t3, $t4
    ld.wu   $t4, $t3, 8
    bnez    $t4, .Lfast_cw_bail
    ld.bu   $t4, $t3, 14
    bnez    $t4, .Lfast_cw_bail
    // Slot 40 is valid only for this exact length and an empty file.
    // Recheck the live block budget before touching any user bytes.
    andi    $t4, $t2, 255
    srli.d  $t6, $t2, 8
    LDD     $t5, $t0, 34
    bltu    $t5, $t6, .Lfast_cw_bail
    // Check zero_scan_len (multiple of 128 bytes; 0 = proven RO zero frame).
    LDD     $t5, $t0, 39
    beqz    $t5, .Lfast_cw_commit_noscan
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $t2, $sp, 3
    move    $t2, $sp
    move    $sp, $t1
    addi.d  $sp, $sp, -80
    csrrd   $t6, 0x2
    st.d    $t6, $sp, 64
    ori     $t4, $t6, 0x7
    beq     $t6, $t4, .Lfast_cw_euen_ok
    csrwr   $t4, 0x2
.Lfast_cw_euen_ok:
    xvst    $xr0, $sp, 0
    xvst    $xr1, $sp, 32
    xvxor.v $xr0, $xr0, $xr0
    move    $t1, $a1
    add.d   $t4, $a1, $t5
.Lfast_cw_loop:
31: xvld    $xr1, $t1, 0
    xvor.v  $xr0, $xr0, $xr1
32: xvld    $xr1, $t1, 32
    xvor.v  $xr0, $xr0, $xr1
33: xvld    $xr1, $t1, 64
    xvor.v  $xr0, $xr0, $xr1
34: xvld    $xr1, $t1, 96
    xvor.v  $xr0, $xr0, $xr1
    addi.d  $t1, $t1, 128
    bne     $t1, $t4, .Lfast_cw_loop
    xvpickve2gr.d $t5, $xr0, 0
    xvpickve2gr.d $t6, $xr0, 1
    or      $t5, $t5, $t6
    xvpickve2gr.d $t6, $xr0, 2
    or      $t5, $t5, $t6
    xvpickve2gr.d $t6, $xr0, 3
    or      $t5, $t5, $t6
    b       .Lfast_cw_xv_done
.Lfast_cw_xv_fault:
    addi.d  $t5, $zero, 1
.Lfast_cw_xv_done:
    xvld    $xr0, $sp, 0
    xvld    $xr1, $sp, 32
    ld.d    $t6, $sp, 64
    ori     $t4, $t6, 0x7
    beq     $t6, $t4, .Lfast_cw_euen_rst
    csrwr   $t6, 0x2
.Lfast_cw_euen_rst:
    addi.d  $sp, $sp, 80
    bnez    $t5, .Lfast_cw_fault
    move    $sp, $t2
    move    $t1, $sp
    csrwr   $t1, KSAVE_KSP
    LDD     $t2, $t0, 40
    andi    $t4, $t2, 255
    srli.d  $t6, $t2, 8
    st.w    $a2, $t3, 8
    st.b    $t4, $t3, 14
    LDD     $t5, $t0, 41
    beq     $t5, $t4, 1f
    bltz    $t5, 2f
    addi.d  $t5, $zero, -2
    STD     $t5, $t0, 41
    b       1f
2:  addi.d  $t5, $t5, 1
    bnez    $t5, 1f
    STD     $t4, $t0, 41
1:  LDD     $t5, $t0, 33
    add.d   $t5, $t5, $t4
    STD     $t5, $t0, 33
    LDD     $t5, $t0, 34
    sub.d   $t5, $t5, $t6
    STD     $t5, $t0, 34
    move    $a0, $a2
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $sp, $sp, 3
    ertn
.Lfast_cw_commit_noscan:
    st.w    $a2, $t3, 8
    st.b    $t4, $t3, 14
    LDD     $t5, $t0, 41
    beq     $t5, $t4, 1f
    bltz    $t5, 2f
    addi.d  $t5, $zero, -2
    STD     $t5, $t0, 41
    b       1f
2:  addi.d  $t5, $t5, 1
    bnez    $t5, 1f
    STD     $t4, $t0, 41
1:  LDD     $t5, $t0, 33
    add.d   $t5, $t5, $t4
    STD     $t5, $t0, 33
    LDD     $t5, $t0, 34
    sub.d   $t5, $t5, $t6
    STD     $t5, $t0, 34
    move    $a0, $a2
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    csrwr   $sp, KSAVE_KSP
    ertn
.Lfast_cw_fault:
    move    $sp, $t2
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
.Lfast_cw_bail:
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $t1, $sp, 0
    b       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 31b, .Lfast_cw_xv_fault
.quad 32b, .Lfast_cw_xv_fault
.quad 33b, .Lfast_cw_xv_fault
.quad 34b, .Lfast_cw_xv_fault
.popsection

// A pinned file burst has no active device or signal slots. Share the
// normal file handlers for permission, buffer, range and fault checks.
// EENTRY[11:0] is read-only zero; a separate vector needs a page boundary.
.balign 4096
exception_entry_file:
    csrwr   $sp, KSAVE_KSP
    beqz    $sp, .Lfast_kernel_trap
    STD     $t0, $sp, 12
    STD     $t1, $sp, 13
    STD     $t2, $sp, 14
    csrrd   $t0, 0x5
    bstrpick.d $t1, $t0, 21, 16
    addi.d  $t1, $t1, -11
    bnez    $t1, .Lexit_user_slow
    LDD     $t1, $sp, 0
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 11
    bne     $a0, $t2, .Lfast_call
    addi.d  $t2, $a7, -63
    beqz    $t2, .Lfast_file_is_read
    addi.d  $t2, $a7, -64
    beqz    $t2, .Lfast_file_is_write
    addi.d  $t2, $a7, -62
    beqz    $t2, .Lfast_file_seek
    b       .Lfast_file_rw

.Lfast_check_file_burst:
    // Ultra-fast in-assembly lseek(62)/pread64(67)/pwrite64(68)
    // and LocalTcp sendto/recvfrom (206/207) for an active burst (ctx[11] == fd).
    LDD     $t0, $t1, 14
    LDD     $t2, $t0, 11
    blt     $a0, $zero, .Lfast_call
    bne     $a0, $t2, .Lfast_call
    addi.d  $t2, $a7, -62
    bnez    $t2, .Lfast_file_chk_sendto
.Lfast_file_seek:
    // lseek(fd, offset, SEEK_SET=0 or SEEK_CUR=1) on file burst
    LDD     $t2, $t0, 16
    andi    $t2, $t2, 3
    beqz    $t2, .Lfast_call
    LDD     $t2, $t0, 12
    beqz    $t2, .Lfast_call
    beqz    $a2, .Lfast_lseek_set
    addi.d  $t0, $a2, -1
    bnez    $t0, .Lfast_call
    ld.d    $t0, $t2, 0
    add.d   $t0, $t0, $a1
    blt     $t0, $zero, .Lfast_call
    st.d    $t0, $t2, 0
    move    $a0, $t0
    b       .Lfast_lseek_ret
.Lfast_lseek_set:
    blt     $a1, $zero, .Lfast_call
    st.d    $a1, $t2, 0
    move    $a0, $a1
.Lfast_lseek_ret:
    csrrd   $t0, LA_CSR_ERA
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    csrwr   $sp, KSAVE_KSP
    ertn

.Lfast_file_chk_sendto:
    addi.d  $t2, $a7, -207
    bnez    $t2, .Lfast_check_tx
    // Connected recvfrom with no peer output. Only MSG_DONTWAIT may
    // be set. PEEK, WAITALL and other flags go to the ordinary path.
    LDD     $t2, $t0, 16
    andi    $t2, $t2, 8
    beqz    $t2, .Lfast_call
    bnez    $a4, .Lfast_call
    li.d    $t2, -65
    and     $t2, $a3, $t2
    bnez    $t2, .Lfast_call
    b       .Lfast_ring_copy
.Lfast_check_tx:
    addi.d  $t2, $a7, -206
    bnez    $t2, .Lfast_file_rw
    // LocalTcp sendto(fd, buf, len, flags: MSG_DONTWAIT/MSG_NOSIGNAL, addr==NULL || addrlen==0)
    LDD     $t2, $t0, 16
    andi    $t2, $t2, 4
    beqz    $t2, .Lfast_call
    li.d    $t2, ~0x4040
    and     $t2, $a3, $t2
    bnez    $t2, .Lfast_call
    beqz    $a4, 1f
    bnez    $a5, .Lfast_call
1:
.Lfast_ring_copy:
    beqz    $a2, .Lfast_call
    li.d    $t2, 4096
    bltu    $t2, $a2, .Lfast_call
    LDD     $t2, $t0, 13
    bltu    $t2, $a2, .Lfast_call
    beqz    $a1, .Lfast_call
    add.d   $t2, $a1, $a2
    bltu    $t2, $a1, .Lfast_call
    srli.d  $t2, $t2, 38
    bnez    $t2, .Lfast_call
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $ra, $sp, 1
    STD     $t2, $sp, 3
    csrrd   $t2, LA_CSR_PRMD
    STD     $t2, $sp, 32
    csrrd   $t2, LA_CSR_ERA
    STD     $t2, $sp, 33
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    // Both ring directions have already passed flag and span checks.
    // The reserved ring span is contiguous, even across kernel pages.
    // Only the user address needs the single-page test. The combined
    // alignment check still covers both buffers and the transfer length.
    // Use word granularity like the ordinary LASX user_copy path.
    sltui   $t2, $a2, 256
    bnez    $t2, .Lfast_ring_generic
    LDD     $t4, $t0, 12
    or      $t3, $t4, $a1
    or      $t2, $t3, $a2
    andi    $t2, $t2, 7
    bnez    $t2, .Lfast_ring_generic
    andi    $t3, $a1, 4095
    add.d   $t3, $t3, $a2
    li.d    $t2, 4096
    bltu    $t2, $t3, .Lfast_ring_generic
    li.w    $t2, 2
    cpucfg  $t2, $t2
    andi    $t2, $t2, 0x80
    beqz    $t2, .Lfast_ring_generic
    move    $sp, $t1
    bl      __ax_file_blocks
    bnez    $t2, .Lfast_blocks_fault
    LDD     $t2, $sp, 15
    b       .Lfast_ring_commit
.Lfast_ring_generic:
    STD     $a0, $sp, 4
    STD     $a1, $sp, 5
    STD     $a2, $sp, 6
    STD     $a3, $sp, 7
    STD     $a4, $sp, 8
    STD     $a5, $sp, 9
    STD     $a6, $sp, 10
    STD     $a7, $sp, 11
    STD     $t6, $sp, 18
    STD     $t7, $sp, 19
    STD     $t8, $sp, 20
    move    $sp, $t1
    andi    $t2, $a7, 1
    bnez    $t2, .Lfast_ring_rx
    LDD     $a0, $t0, 12
    b       .Lfast_ring_transfer
.Lfast_ring_rx:
    move    $a0, $a1
    LDD     $a1, $t0, 12
.Lfast_ring_transfer:
    bl      user_copy
    bnez    $a0, .Lfast_file_fault
    LDD     $t2, $sp, 15
    LDD     $t0, $sp, 14
    LDD     $a2, $t2, 6
    move    $t1, $zero
.Lfast_ring_commit:
    LDD     $t3, $t0, 12
    add.d   $t3, $t3, $a2
    STD     $t3, $t0, 12
    LDD     $t3, $t0, 13
    sub.d   $t3, $t3, $a2
    STD     $t3, $t0, 13
    bnez    $t1, .Lfast_blocks_done
    b       .Lfast_file_done

    // read/write already tested the device slot. Reuse the context
    // and checked syscall number; permissions are still checked below.
.Lfast_read_burst:
    // The device dispatch rejected negative descriptors before this branch.
    LDD     $t2, $t0, 11
    beq     $a0, $t2, .Lfast_file_is_read
    b       .Lfast_call
.Lfast_write_burst:
    beq     $a0, $t2, .Lfast_file_is_write
    b       .Lfast_call

.Lfast_file_rw:
    // Only positioned I/O still needs dispatch here.
    addi.d  $t2, $a7, -67
    beqz    $t2, .Lfast_file_is_pread
    addi.d  $t2, $a7, -68
    bnez    $t2, .Lfast_call
.Lfast_file_is_pwrite:
    blt     $a3, $zero, .Lfast_call
.Lfast_file_is_write:
    LDD     $t2, $t0, 16
    andi    $t2, $t2, 2
    beqz    $t2, .Lfast_call
    b       .Lfast_file_chk_buf
.Lfast_file_is_pread:
    blt     $a3, $zero, .Lfast_call
.Lfast_file_is_read:
    LDD     $t2, $t0, 16
    andi    $t2, $t2, 1
    beqz    $t2, .Lfast_call
.Lfast_file_chk_buf:
    beqz    $a2, .Lfast_call
    li.d    $t2, 4096
    bltu    $t2, $a2, .Lfast_call
    beqz    $a1, .Lfast_call
    srli.d  $t2, $a1, 38
    bnez    $t2, .Lfast_call
    bstrpick.d $t2, $a1, 11, 0
    add.d   $t2, $t2, $a2
    li.d    $t0, 4096
    bltu    $t0, $t2, .Lfast_call
    LDD     $t0, $t1, 14
    // Save only state clobbered by the aligned block leaf first.
    // Keep all original syscall arguments live in case the copy faults.
    csrrd   $t2, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $ra, $sp, 1
    STD     $t2, $sp, 3
    csrrd   $t2, LA_CSR_PRMD
    STD     $t2, $sp, 32
    csrrd   $t2, LA_CSR_ERA
    STD     $t2, $sp, 33
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    // Compute offset into $t3
    addi.d  $t2, $a7, -67
    bge     $t2, $zero, .Lfast_file_use_a3
    LDD     $t3, $t0, 12
    beqz    $t3, .Lfast_blocks_fault_tf
    ld.d    $t3, $t3, 0
    b       .Lfast_file_chk_off
.Lfast_file_use_a3:
    move    $t3, $a3
.Lfast_file_chk_off:
    // Index bound includes EOF: only whole, initialized page slots
    // are published under the cache lock. Check the offset within the
    // chosen page before using its pointer. Holes and tails use Rust.
    srli.d  $t4, $t3, 12
    LDD     $t5, $t0, 15
    bltu    $t4, $t5, .Lfast_file_page_ok
    // Private EOF write window: strictly contiguous `write(64)` or `pwrite64(68)` at local EOF.
    // Only the two admitted writes (64 and 68) may extend the file.
    andi    $t2, $a7, 1
    bnez    $t2, .Lfast_blocks_fault_tf
    LDD     $t2, $t0, 13
    bne     $t3, $t2, .Lfast_blocks_fault_tf
    LDD     $t5, $t0, 17
    bgeu    $t4, $t5, .Lfast_blocks_fault_tf
.Lfast_file_page_ok:
    bstrpick.d $t3, $t3, 11, 0
    add.d   $t2, $t3, $a2
    li.d    $t5, 4096
    bltu    $t5, $t2, .Lfast_blocks_fault_tf
    LDD     $t5, $t0, 14
    alsl.d  $t5, $t4, $t5, 3
    ld.d    $t4, $t5, 0
    beqz    $t4, .Lfast_blocks_fault_tf
    add.d   $t4, $t4, $t3
    andi    $t2, $a2, 255
    bnez    $t2, .Lfast_file_generic
    or      $t2, $t4, $a1
    andi    $t2, $t2, 31
    bnez    $t2, .Lfast_file_generic
    li.w    $t2, 2
    cpucfg  $t2, $t2
    andi    $t2, $t2, 0x80
    beqz    $t2, .Lfast_file_generic
    move    $sp, $t1
    bl      __ax_file_blocks
    bnez    $t2, .Lfast_blocks_fault
    LDD     $t2, $sp, 15
    b       .Lfast_file_commit
.Lfast_file_generic:
    STD     $a0, $sp, 4
    STD     $a1, $sp, 5
    STD     $a2, $sp, 6
    STD     $a3, $sp, 7
    STD     $a4, $sp, 8
    STD     $a5, $sp, 9
    STD     $a6, $sp, 10
    STD     $a7, $sp, 11
    STD     $t6, $sp, 18
    STD     $t7, $sp, 19
    STD     $t8, $sp, 20
    move    $sp, $t1
    // Set up user_copy(dst=$a0, src=$a1, len=$a2)
    andi    $t5, $a7, 1
    bnez    $t5, .Lfast_file_do_read
    // write (64) or pwrite64 (68): dst = kptr($t4), src = ubuf($a1)
    move    $a0, $t4
    b       .Lfast_file_call_copy
.Lfast_file_do_read:
    // read (63) or pread64 (67): dst = ubuf($a1), src = kptr($t4)
    move    $a0, $a1
    move    $a1, $t4
.Lfast_file_call_copy:
    bl      user_copy
    bnez    $a0, .Lfast_file_fault
    // Success! Reload TrapFrame ($t2), ctx ($t0), len ($a2), nr ($a7)
    LDD     $t2, $sp, 15
    LDD     $t0, $sp, 14
    LDD     $a2, $t2, 6
    LDD     $a7, $t2, 11
    move    $t1, $zero
.Lfast_file_commit:
    // Only non-positioned calls advance the shared file cursor. Dispatch
    // once to the matching access update, with one common write EOF check.
    addi.d  $t3, $a7, -67
    bge     $t3, $zero, .Lfast_file_positioned
    LDD     $t3, $t0, 12
    ld.d    $t4, $t3, 0
    add.d   $t4, $t4, $a2
    st.d    $t4, $t3, 0
    andi    $t3, $a7, 1
    bnez    $t3, .Lfast_file_dirty_rd
    b       .Lfast_file_write_eof
.Lfast_file_positioned:
    beqz    $t3, .Lfast_file_dirty_rd
    add.d   $t4, $a3, $a2
.Lfast_file_write_eof:
    LDD     $t5, $t0, 13
    bgeu    $t5, $t4, .Lfast_file_dirty_wr
    STD     $t4, $t0, 13
.Lfast_file_dirty_wr:
    LDD     $t3, $t0, 16
    ori     $t3, $t3, 0x300
    b       .Lfast_file_store_dirty
.Lfast_file_dirty_rd:
    LDD     $t3, $t0, 16
    ori     $t3, $t3, 0x100
.Lfast_file_store_dirty:
    STD     $t3, $t0, 16
    bnez    $t1, .Lfast_blocks_done
.Lfast_file_done:
    // Return len in $a0, advance ERA by 4, restore saved regs
    move    $a0, $a2
    move    $sp, $t2
    move    $t0, $sp
    csrwr   $t0, KSAVE_KSP
    LDD     $t0, $sp, 32
    csrwr   $t0, LA_CSR_PRMD
    LDD     $t0, $sp, 33
    addi.d  $t0, $t0, 4
    csrwr   $t0, LA_CSR_ERA
    LDD     $ra, $sp, 1
    LDD     $a1, $sp, 5
    LDD     $a2, $sp, 6
    LDD     $a3, $sp, 7
    LDD     $a4, $sp, 8
    LDD     $a5, $sp, 9
    LDD     $a6, $sp, 10
    LDD     $a7, $sp, 11
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $t7, $sp, 19
    LDD     $t8, $sp, 20
    LDD     $sp, $sp, 3
    ertn
    // Generic calls zero t1. The block leaf keeps the kernel stack in t1.
.Lfast_blocks_fault:
    LDD     $sp, $sp, 15
.Lfast_blocks_fault_tf:
    LDD     $ra, $sp, 1
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    move    $t2, $sp
    b       .Lfast_read_fault
.Lfast_blocks_done:
    LDD     $ra, $t2, 1
    LDD     $t3, $t2, 15
    LDD     $t4, $t2, 16
    LDD     $t5, $t2, 17
    move    $a0, $a2
    LDD     $t0, $t2, 33
    b       .Lfast_short_return

.Lfast_file_fault:
    LDD     $t2, $sp, 15
    move    $sp, $t2
    LDD     $t0, $sp, 32
    csrwr   $t0, LA_CSR_PRMD
    LDD     $t0, $sp, 33
    csrwr   $t0, LA_CSR_ERA
    LDD     $t0, $sp, 3
    csrwr   $t0, KSAVE_KSP
    LDD     $ra, $sp, 1
    LDD     $a0, $sp, 4
    LDD     $a1, $sp, 5
    LDD     $a2, $sp, 6
    LDD     $a3, $sp, 7
    LDD     $a4, $sp, 8
    LDD     $a5, $sp, 9
    LDD     $a6, $sp, 10
    LDD     $a7, $sp, 11
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $t7, $sp, 19
    LDD     $t8, $sp, 20
    LDD     $t1, $sp, 0
    b       .Lfast_call

.Lfast_call:
    LDD     $t2, $t1, 13
    // Fast syscall path: save only caller-saved user registers + sp/tp/r21 + prmd/era.
    // Saving prmd/era before calling handler preserves them across nested __ex_table faults.
    // User callee-saved fp, s0..s8 remain live and are preserved by C ABI.
    csrrd   $t0, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    STD     $ra, $sp, 1
    STD     $tp, $sp, 2
    STD     $t0, $sp, 3
    csrrd   $t0, LA_CSR_PRMD
    STD     $t0, $sp, 32
    csrrd   $t0, LA_CSR_ERA
    STD     $t0, $sp, 33
    STD     $a0, $sp, 4
    STD     $a1, $sp, 5
    STD     $a2, $sp, 6
    STD     $a3, $sp, 7
    STD     $a4, $sp, 8
    STD     $a5, $sp, 9
    STD     $a6, $sp, 10
    STD     $a7, $sp, 11
    STD     $t3, $sp, 15
    STD     $t4, $sp, 16
    STD     $t5, $sp, 17
    STD     $t6, $sp, 18
    STD     $t7, $sp, 19
    STD     $t8, $sp, 20
    STD     $r21, $sp, 21

    move    $sp, $t1
    LDD     $tp, $sp, 1
    LDD     $r21, $sp, 3
    move    $a6, $a7
    LDD     $a7, $sp, 14
    jirl    $ra, $t2, 0
    beqz    $a1, .Lfast_fallback

    // Handled in place: restore saved prmd, advance saved era, and resume user.
    LDD     $t0, $sp, 15
    move    $sp, $t0
    csrwr   $t0, KSAVE_KSP
    LDD     $t1, $sp, 32
    csrwr   $t1, LA_CSR_PRMD
    LDD     $t1, $sp, 33
    addi.d  $t1, $t1, 4
    csrwr   $t1, LA_CSR_ERA
    LDD     $ra, $sp, 1
    LDD     $tp, $sp, 2
    LDD     $a1, $sp, 5
    LDD     $a2, $sp, 6
    LDD     $a3, $sp, 7
    LDD     $a4, $sp, 8
    LDD     $a5, $sp, 9
    LDD     $a6, $sp, 10
    LDD     $a7, $sp, 11
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14
    LDD     $t3, $sp, 15
    LDD     $t4, $sp, 16
    LDD     $t5, $sp, 17
    LDD     $t6, $sp, 18
    LDD     $t7, $sp, 19
    LDD     $t8, $sp, 20
    LDD     $r21, $sp, 21
    LDD     $sp, $sp, 3
    ertn

.Lfast_fallback:
    la.abs  $t0, exception_entry_base
    csrwr   $t0, 0xc
    LDD     $t0, $sp, 15
    STD     $fp, $t0, 22
    STD     $s0, $t0, 23
    STD     $s1, $t0, 24
    STD     $s2, $t0, 25
    STD     $s3, $t0, 26
    STD     $s4, $t0, 27
    STD     $s5, $t0, 28
    STD     $s6, $t0, 29
    STD     $s7, $t0, 30
    STD     $s8, $t0, 31
    STD     $r0, $t0, 0
    addi.d  $a0, $zero, 1
    b       .Lpop_kernel_regs

.Lexit_user_slow:
    la.abs  $t0, exception_entry_base
    csrwr   $t0, 0xc
    LDD     $t0, $sp, 12
    LDD     $t1, $sp, 13
    LDD     $t2, $sp, 14

.Ltrap_entry:
    PUSH_GENERAL_REGS

    csrrd   $t0, KSAVE_KSP
    csrwr   $r0, KSAVE_KSP
    csrrd   $t1, LA_CSR_PRMD
    csrrd   $t2, LA_CSR_ERA
    STD     $t0, $sp, 3
    STD     $t1, $sp, 32    // prmd
    STD     $t2, $sp, 33    // era
.Ltrap_after_save:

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
    move    $a0, $zero
.Lpop_kernel_regs:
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

    addi.d  $sp, $sp, 16 * 8
    ret

.global loongarch_idle_once
loongarch_idle_once:
    ori     $t0, $zero, 4
    csrxchg $t0, $t0, 0       // CRMD.IE
.global loongarch_idle_pc
loongarch_idle_pc:
    idle    0
    ori     $t0, $zero, 4
    csrxchg $zero, $t0, 0
    ret

.global enter_user
enter_user:
    addi.d  $sp, $sp, -16 * 8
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
    b       .Ltrap_return

.global enter_user_fast
enter_user_fast:
    addi.d  $sp, $sp, -16 * 8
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
    STD     $a1, $sp, 13
    STD     $a2, $sp, 14
    STD     $a0, $sp, 15

    STD     $sp, $a0, 0
    la.abs  $t0, exception_entry_fast
    beqz    $a2, 2f
    LDD     $t1, $a2, 11
    bge     $t1, $zero, .Lpick_file_vector
    // A callback-only context (-4) has no armed direct operations. The
    // pinned vector jumps to the Rust handler on any ordinary fd. Even a
    // matching negative argument fails its zero file-permission mask.
    addi.d  $t2, $t1, 4
    bnez    $t2, .Lpick_regular_tag
    la.abs  $t0, exception_entry_file
    b       2f
.Lpick_regular_tag:
    addi.d  $t1, $t1, 2
    bnez    $t1, 3f
    la.abs  $t0, exception_entry_unlink
    LDD     $t1, $a2, 15
    addi.d  $t1, $t1, -24
    bnez    $t1, 4f
    la.abs  $t0, exception_entry_unlink_p3
    b       2f
4:
    addi.d  $t1, $t1, -16
    bnez    $t1, 5f
    la.abs  $t0, exception_entry_unlink_p5
    b       2f
5:
    addi.d  $t1, $t1, 8
    bnez    $t1, 2f
    la.abs  $t0, exception_entry_unlink_p4
    b       2f
3:
    addi.d  $t1, $t1, 1
    bnez    $t1, .Lpick_ppid_vector
    la.abs  $t0, exception_entry_create
    b       2f
.Lpick_ppid_vector:
    // Slot 11 was -1 for a normal fast context (now offset by 3).
    addi.d  $t1, $t1, -2
    bnez    $t1, 2f
    LDD     $t1, $a2, 0
    blt     $t1, $zero, 2f
    la.abs  $t0, exception_entry_fast_ppid
    b       2f
.Lpick_file_vector:
    // A nonnegative fd has flags at slot 16. Socket bursts use bits 2..3.
    LDD     $t1, $a2, 16
    andi    $t1, $t1, 3
    beqz    $t1, 2f
    la.abs  $t0, exception_entry_file
2:
    csrwr   $t0, 0xc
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

// t0 points into one 4 KiB leaf table. Both checks preserve t1 (pair
// slot). Only candidates passing the first PTE check need to spill t4.
.macro half16_head fail
    ld.d    $t2, $t0, 0
    li.d    $t3, 0x304d
    and     $t3, $t2, $t3
    xori    $t3, $t3, 0xd
    bnez    $t3, \fail
.endm

// Compare complete PTEs: both the frame sequence and attributes must match.
.macro half16_tail fail
    .irp n,1,2,3
    lu12i.w $t3, \n
    add.d   $t3, $t2, $t3
    ld.d    $t4, $t0, (\n * 8)
    bne     $t4, $t3, \fail
    .endr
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
// Direct-mode UP placement hints, indexed by base-page pair. Each holds
// the last exact virtual pair and the set learned
// from a completed hardware fill. There is no PFN, permission or ASID here.
.Lsmall_placement:
    .zero 2048
.popsection

// t1 = BADV, t2 = ASID. Revoke only needs the index, not the key.
.macro pair_slot index=$t0
    srli.d  $t3, $t1, 15
    slli.d  $t3, $t3, 10
    or      \index, $t3, $t2
    li.d    $t3, 0x9e3779b97f4a7c15
    mul.d   \index, \index, $t3
    srli.d  \index, \index, 54
    la.pcrel $t3, .Lpromoted_pairs
    alsl.d  $t3, \index, $t3, 3
.endm

.macro count_refill offset, ptr, val
    .if {profile_refill}
    la.pcrel \ptr, AXCPU_LA_REFILLS
    ld.d    \val, \ptr, \offset
    addi.d  \val, \val, 1
    st.d    \val, \ptr, \offset
    .endif
.endm

.balign 4096
.global handle_large_tlb_refill
handle_large_tlb_refill:
    csrwr   $t0, LA_CSR_TLBRSAVE
    .if {walk_cache}
    csrwr   $t1, 0x32
    csrwr   $t2, 0x33
    csrwr   $t3, 0x34
    csrrd   $t1, LA_CSR_TLBRBADV

    // UP, ASID-tagged user roots only. One slot covers a 1 GiB interval.
    // Key = (BADV[46:30] << 10) | ASID[9:0], value = PMD PA[47:12].
    // Index = ((ASID & 63) << 3) | BADV[32:30]. An empty slot cannot
    // match a nonzero ASID. The pool revokes all eight slots on reuse.
    srli.d  $t3, $t1, 47
    bnez    $t3, .Lwalk_plain
    csrrd   $t0, 0x18
    andi    $t0, $t0, 1023
    beqz    $t0, .Lwalk_plain
    srli.d  $t3, $t1, 30
    slli.d  $t2, $t0, 3
    bstrins.d $t2, $t3, 2, 0
    andi    $t2, $t2, 511
    slli.d  $t3, $t3, 10
    or      $t0, $t3, $t0
    la.pcrel $t3, LA_WALK_CACHE
    alsl.d  $t2, $t2, $t3, 3
    ld.d    $t3, $t2, 0
    srli.d  $t3, $t3, 36
    bne     $t3, $t0, .Lwalk_miss

    ld.d    $t0, $t2, 0
    bstrpick.d $t0, $t0, 35, 0
    slli.d  $t0, $t0, 12
    .if {profile_refill}
    // Check every hit against a fresh walk before dereferencing the PMD.
    // Never consume the suspect address if a lifecycle check fails.
    csrrd   $t2, LA_CSR_PGD
    lddir   $t2, $t2, 3
    beqz    $t2, .Lwalk_mismatch
    lddir   $t2, $t2, 2
    bne     $t0, $t2, .Lwalk_mismatch
    count_refill 56, $t2, $t3
    .endif
.Lwalk_leaf:
    // A cached PMD never implies a valid mapping or a particular page size.
    lddir   $t0, $t0, 1
    beqz    $t0, .Llarge_invalid
    bltz    $t1, .Llarge_kernel
    .else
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
    .endif
    // Only plain aligned page-table pointers can be indexed this way.
    // Huge descriptors and any other decorated pointers go to ldpte intact.
    andi    $t3, $t0, 0xfff
    bnez    $t3, .Llarge_small
mtlb16_attempt:
    // Negative slots are a bounded hint to defer a failed promotion.
    // No translation is cached. Even a collision or recycled ASID only
    // delays a promotion. Always read the current pair from the leaf.
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    pair_slot $t2
    ld.d    $t2, $t3, 0
    bltz    $t2, .Lbase_hint
    bstrpick.d $t2, $t1, 20, 14
    bstrins.d $t0, $t2, 11, 5
    // Reuse the slot address, never the translation. The 32 KiB region
    // and ASID are stable throughout this non-nested direct-mode refill.
    // LDPTE uses TLBRBADV, so only a successful promotion needs BADV back.
    move    $t1, $t3
    half16_head .Lreject_head
    csrwr   $t4, 0x35
    half16_tail .Lreject_tail
    // Put the first half directly in its final register. ldpte overwrites
    // both halves if the sibling is empty or incomplete.
    andi    $t3, $t0, 32
    bnez    $t3, .Lfirst_odd
    csrwr   $t2, LA_CSR_TLBRELO0
    b       .Lsibling
.Lfirst_odd:
    csrwr   $t2, LA_CSR_TLBRELO1
.Lsibling:
    xori    $t0, $t0, 32
    // Reserve a large TLB entry for a full pair. A lone 16 KiB
    // half can use the base-page TLB without displacing dense pairs.
    half16_head .Lreject_sibling
    half16_tail .Lreject_sibling
    andi    $t3, $t0, 32
    beqz    $t3, .Lsibling_even
    csrwr   $t2, LA_CSR_TLBRELO1
    b       .Lpromote16
.Lsibling_even:
    csrwr   $t2, LA_CSR_TLBRELO0
.Lpromote16:
    // Search the other base-page pairs before invalidating. An invtlb on
    // a missing entry also flushes QEMU's SoftMMU translation cache.
    move    $t3, $t1
    csrrd   $t1, LA_CSR_TLBRBADV
    bstrins.d $t1, $zero, 14, 0
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    srli.d  $t4, $t1, 5
    or      $t4, $t4, $t2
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
    count_refill 8, $t3, $t4
    b       .Linstall16
.Lreuse_pairs:
    count_refill 0, $t3, $t4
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
    csrrd   $t4, 0x35
    b       .Llarge_done
    .if {walk_cache}
.Lwalk_miss:
    // Keep the slot address in t2 and the full key in t3. Never cache
    // absent entries, huge descriptors or unrepresentable physical pointers.
    move    $t3, $t0
    csrrd   $t0, LA_CSR_PGD
    lddir   $t0, $t0, 3
    beqz    $t0, .Llarge_invalid
    lddir   $t0, $t0, 2
    beqz    $t0, .Llarge_invalid
    rotri.d $t1, $t0, 12
    srli.d  $t1, $t1, 36
    bnez    $t1, .Lwalk_descriptor
    slli.d  $t3, $t3, 36
    srli.d  $t0, $t0, 12
    or      $t3, $t3, $t0
    st.d    $t3, $t2, 0
    slli.d  $t0, $t0, 12
    count_refill 64, $t2, $t3
.Lwalk_descriptor:
    csrrd   $t1, LA_CSR_TLBRBADV
    b       .Lwalk_leaf
    .if {profile_refill}
.Lwalk_mismatch:
    count_refill 72, $t2, $t3
    .endif
.Lwalk_plain:
    csrrd   $t0, LA_CSR_PGD
    lddir   $t0, $t0, 3
    beqz    $t0, .Llarge_invalid
    lddir   $t0, $t0, 2
    beqz    $t0, .Llarge_invalid
    b       .Lwalk_leaf
.Llarge_invalid:
    .else
.Llarge_invalid:
    csrwr   $t1, 0x32
    csrwr   $t2, 0x33
    csrwr   $t3, 0x34
    csrrd   $t1, LA_CSR_TLBRBADV
    .endif
    move    $t0, $t1
    bstrins.d $t0, $zero, 12, 0
    ori     $t0, $t0, 12
    csrwr   $t0, LA_CSR_TLBREHI
    csrwr   $zero, LA_CSR_TLBRELO0
    csrwr   $zero, LA_CSR_TLBRELO1
    b       .Lrevoke_pair

.Lreject_sibling:
    count_refill 48, $t3, $t4
    .if {profile_refill}
    b       .Lrestore_t4
    .endif
.Lreject_tail:
    .if {profile_refill}
    // A missing or invalid PTE is not evidence of frame fragmentation.
    andi    $t2, $t4, 1
    beqz    $t2, .Lrestore_t4
    xor     $t3, $t3, $t4
    bstrpick.d $t3, $t3, 47, 12
    beqz    $t3, .Lattr_mismatch
    count_refill 32, $t3, $t4
    b       .Lrestore_t4
.Lattr_mismatch:
    count_refill 40, $t3, $t4
.Lrestore_t4:
    .endif
    csrrd   $t4, 0x35
    .if {profile_refill}
    b       .Lrestore_leaf
    .endif
.Lreject_head:
    .if {profile_refill}
    andi    $t3, $t2, 0x4d
    xori    $t3, $t3, 0xd
    bnez    $t3, .Lrestore_leaf
    count_refill 24, $t3, $t2
.Lrestore_leaf:
    .endif
    // Discard the offset for either half before the hardware PTE loads.
    bstrins.d $t0, $zero, 11, 0
    ldpte   $t0, 0
    ldpte   $t0, 1
    move    $t3, $t1
    b       .Lmark_small
.Llarge_small:
    // Decorated descriptors bypassed the slot lookup. Preserve BADV here.
    ldpte   $t0, 0
    ldpte   $t0, 1
.Lrevoke_pair:
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    pair_slot
.Lmark_small:
    // A negative slot can never match a positive promotion proof.
    addi.d  $t2, $zero, -7
.Lrecord_small:
    st.d    $t2, $t3, 0
    count_refill 16, $t3, $t2
    tlbfill
.Llarge_done:
    csrrd   $t1, 0x32
    csrrd   $t2, 0x33
    csrrd   $t3, 0x34
    csrrd   $t0, LA_CSR_TLBRSAVE
    ertn
.Lbase_hint:
    ldpte   $t0, 0
    ldpte   $t0, 1
    addi.d  $t2, $t2, 1
    st.d    $t2, $t3, 0
    count_refill 16, $t3, $t2

    // Only a repeated base fill may reuse placement. LDPTE above has
    // already loaded BOTH fresh PTEs. Large pages, unrecognised layouts
    // and mismatches never use a software-selected index.
    csrrd   $t1, LA_CSR_TLBREHI
    andi    $t2, $t1, 63
    xori    $t2, $t2, 12
    bnez    $t2, .Lrandom_small
    bstrpick.d $t0, $t1, 20, 13
    la.pcrel $t3, .Lsmall_placement
    alsl.d  $t3, $t0, $t3, 3
    ld.d    $t0, $t3, 0
    beqz    $t0, .Llearn_set
    bstrins.d $t1, $t0, 12, 0
    bne     $t1, $t0, .Llearn_set

    // Preserve seven private ways under contention. A tag gets a slot
    // only on a repeated base-page refill, never simply by being created.
    csrrd   $t2, 0x18
    andi    $t2, $t2, 1023
    beqz    $t2, .Lrandom_small
    la.pcrel $t3, LA_BASE_SLOTS
    add.d   $t3, $t3, $t2
    ld.bu   $t2, $t3, 0
    beqz    $t2, .Lreserve_way
.Lplaced:
    sltui   $t1, $t2, 8
    beqz    $t1, .Lbase_mtlb
    addi.d  $t2, $t2, -1
.Lprivate_way:
    andi    $t0, $t0, 255
    bstrins.d $t0, $t2, 10, 8
    lu12i.w $t2, 0xc000
    or      $t0, $t0, $t2
    csrwr   $t0, 0x10
small_indexed_write:
    tlbwr
    csrwr   $t0, 0x10
    b       .Llarge_done

.Lbase_mtlb:
    // Six eight-entry groups. Leave sixteen entries outside this range
    // for promoted pairs. Advance only the low three cursor bits.
    addi.d  $t1, $t2, 1
    move    $t0, $t2
    bstrins.d $t0, $t1, 2, 0
    st.b    $t0, $t3, 0
    addi.d  $t0, $t2, 2040
    lu12i.w $t2, 0xc000
    or      $t0, $t0, $t2
    csrwr   $t0, 0x10
small_associative_fill:
    tlbwr
    csrwr   $t0, 0x10
    b       .Llarge_done

.Lreserve_way:
    // No nested refills or scheduling in direct mode. The ASID owner
    // returns this bit on release or replacement, with IRQs disabled.
    csrwr   $t4, 0x35
    la.pcrel $t4, LA_BASE_FREE
    ld.wu   $t2, $t4, 0
    bstrpick.d $t1, $t2, 13, 0
    beqz    $t1, .Lshared_way
    sub.w   $t1, $zero, $t2
    and     $t1, $t1, $t2
    xor     $t2, $t2, $t1
    st.w    $t2, $t4, 0
    csrrd   $t4, 0x35
    ctz.w   $t2, $t1
    addi.w  $t2, $t2, 1
    sltui   $t1, $t2, 8
    bnez    $t1, .Lsave_way
    addi.w  $t2, $t2, -7
    slli.w  $t2, $t2, 3
.Lsave_way:
    st.b    $t2, $t3, 0
    b       .Lplaced
.Lshared_way:
    csrrd   $t4, 0x35
    csrrd   $t2, 0x18
    andi    $t2, $t2, 3
    addi.d  $t2, $t2, 4
    b       .Lprivate_way

.Llearn_set:
    // PRCFG3: split TLB, 8 ways of 256 sets, 64 MTLB entries. The STLB
    // size is fixed at 4 KiB after boot. Verify the true set via TLBSRCH
    // on TLBREHI after an ordinary TLBFILL. Restore the caller's TLBIDX.
    tlbfill
    la.pcrel $t0, LA_BASE_FREE
    ld.wu   $t0, $t0, 0
    beqz    $t0, .Llarge_done
    csrrd   $t0, 0x1e
    xori    $t0, $t0, 12
    bnez    $t0, .Llarge_done
    csrrd   $t0, 0x10
    tlbsrch
    csrwr   $t0, 0x10
    bstrpick.d $t2, $t0, 31, 31
    bnez    $t2, .Llarge_done
    bstrpick.d $t2, $t0, 15, 11
    bnez    $t2, .Llarge_done
    bstrins.d $t1, $zero, 12, 0
    bstrins.d $t1, $t0, 7, 0
    st.d    $t1, $t3, 0
    b       .Llarge_done
.Lrandom_small:
    tlbfill
    b       .Llarge_done
.Llarge_kernel:
    .if {walk_cache}
    csrrd   $t3, 0x34
    csrrd   $t2, 0x33
    .endif
    csrrd   $t1, 0x32
    ldpte   $t0, 0
    ldpte   $t0, 1
    b       .Ltlb_kernel_pair
