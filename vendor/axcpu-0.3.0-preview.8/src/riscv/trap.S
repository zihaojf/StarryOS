.section .text
.balign 4
.global trap_vector_base
.macro SAVE_TRAP_FRAME
    PUSH_GENERAL_REGS

    csrrw   t0, sscratch, zero  // save sscratch (sp) and zero it
    csrr    t1, sepc
    csrr    t2, sstatus
    STR     t0, sp, 2           // tf.regs.sp
    STR     t1, sp, 32          // tf.sepc
    STR     t2, sp, 33          // tf.sstatus

.endm

trap_vector_base:
    csrrw sp, sscratch, sp
    bnez sp, .Lexit_user_base
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user_base:
    STR     t0, sp, 5
    STR     t1, sp, 6
    csrr    t0, scause
    addi    t1, t0, -15
    beqz    t1, .Lbase_try_anon
    addi    t1, t0, -8
    bnez    t1, .Lbase_not_store_pf
    // Ultra-fast in-assembly __NR_rt_sigprocmask (135) with sigsetsize == 8.
    addi    t0, a7, -135
    bnez    t0, .Lbase_not_store_pf
    addi    t0, a3, -8
    bnez    t0, .Lbase_not_store_pf
    la      t0, AXCPU_SIGMASK_FAST
    ld      t1, 0(t0)
    beqz    t1, .Lbase_not_store_pf
    STR     t2, sp, 7
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    // Validate optional set (a1) and oldset (a2) are 8B-aligned low user addresses.
    beqz    a1, 20f
    andi    t1, a1, 7
    bnez    t1, .Lbase_anon_miss
    srli    t1, a1, 38
    bnez    t1, .Lbase_anon_miss
20:
    beqz    a2, 21f
    andi    t1, a2, 7
    bnez    t1, .Lbase_anon_miss
    srli    t1, a2, 38
    bnez    t1, .Lbase_anon_miss
21:
    // Load old blocked mask.
    ld      t4, 8(t0)          // blocked_ptr
    ld      t5, 0(t4)          // old
    // Prepare fault-safe user-access frame (keep sscratch in sp[2], sepc/sstatus in sp[32/33]).
    csrrw   t1, sscratch, zero
    STR     t1, sp, 2
    csrr    t1, sepc
    STR     t1, sp, 32
    csrr    t1, sstatus
    STR     t1, sp, 33
    mv      t2, sp             // save UserContext* in t2
    LDR     sp, sp, 0          // switch sp to kernel stack for __ex_table safety
    // Read *set if non-null.
    mv      t3, t5             // default new = old
    beqz    a1, 22f
201:
    ld      t1, 0(a1)
    // Compute new mask based on how (a0).
    beqz    a0, 23f            // SIG_BLOCK = 0
    addi    t3, a0, -1
    beqz    t3, 24f            // SIG_UNBLOCK = 1
    addi    t3, a0, -2
    beqz    t3, 25f            // SIG_SETMASK = 2
    // Unknown how -> bail to Rust.
    j       .Lbase_sigmask_fault
23:
    or      t3, t5, t1
    j       26f
24:
    not     t1, t1
    and     t3, t5, t1
    j       26f
25:
    mv      t3, t1
26:
    // Clear SIGKILL (bit 8) and SIGSTOP (bit 18).
    li      t1, 0x40100
    not     t1, t1
    and     t3, t3, t1
    // A newly unblocked signal may be on either queue. Retry in Rust
    // before committing the mask or writing the old mask to user memory.
    not     t1, t3
    and     t1, t5, t1
    beqz    t1, 22f
    ld      t1, 16(t0)         // pending_ptr
    lbu     t1, 0(t1)
    bnez    t1, .Lbase_sigmask_fault
    ld      t1, 24(t0)         // process_pending_ptr
    lbu     t1, 0(t1)
    bnez    t1, .Lbase_sigmask_fault
22:
    // Write old mask to *oldset if non-null.
    beqz    a2, 27f
202:
    sd      t5, 0(a2)
27:
    // Commit new mask if set != NULL and new != old.
    beqz    a1, 28f
    beq     t3, t5, 28f
    sd      t3, 0(t4)
28:
    // Restore sscratch, advance sepc, return 0.
    mv      sp, t2
    LDR     t0, sp, 2
    csrr    t1, sepc
    addi    t1, t1, 4
    csrw    sepc, t1
    li      a0, 0
    csrw    sscratch, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    csrrw   sp, sscratch, sp
    sret
.Lbase_sigmask_fault:
    // A nested user-copy fault overwrites scause. The original user SP,
    // sepc and sstatus are already in the frame and sscratch is zero.
    // Complete that frame and return the original U-mode ecall to Rust.
    mv      sp, t2
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    PUSH_GENERAL_REGS_NO_T0_T1
    li      a0, 8
    LDR     sp, sp, 0
    j       .Lpop_kernel_regs
.pushsection __ex_table, "a"
.balign 8
.quad 201b, .Lbase_sigmask_fault
.quad 202b, .Lbase_sigmask_fault
.popsection

.Lbase_try_anon:
    la      t0, AXCPU_ANON_FAULT_FAST
    ld      t1, 0(t0)
    beqz    t1, .Lbase_not_store_pf
    STR     t2, sp, 7
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    // Verify hardware satp matches armed pt_root.
    csrr    t1, satp
    ld      t2, 8(t0)
    bne     t1, t2, .Lbase_anon_miss
    // Check ring_len > 0.
    ld      t3, 24(t0)
    beqz    t3, .Lbase_anon_miss
    // Compute 8-way slot pointer t5 = &slots[(stval >> 21) & 7].
    csrr    t1, stval
    srli    t2, t1, 21
    andi    t5, t2, 7
    slli    t5, t5, 6
    add     t5, t5, t0
    addi    t5, t5, 32
    // Check slot.region == (stval >> 21).
    ld      t4, 16(t5)
    bne     t2, t4, .Lbase_anon_miss
    // Check slot.vma_start <= stval < slot.vma_end.
    ld      t2, 0(t5)
    bltu    t1, t2, .Lbase_anon_miss
    ld      t2, 8(t5)
    bgeu    t1, t2, .Lbase_anon_miss
    // Check leaf_ptr[idx] == 0.
    srli    t1, t1, 12
    andi    t1, t1, 511
    ld      t2, 24(t5)
    slli    t4, t1, 3
    add     t4, t2, t4
    ld      t2, 0(t4)
    bnez    t2, .Lbase_anon_miss
    // Pop pre-zeroed frame pa from ring.
    addi    t3, t3, -1
    sd      t3, 24(t0)
    ld      t2, 16(t0)
    slli    t3, t3, 3
    add     t2, t2, t3
    ld      t2, 0(t2)
    // Compose RV64 leaf PTE: ((pa >> 12) << 10) | slot.pte_flags.
    srli    t2, t2, 2
    ld      t3, 40(t5)
    or      t2, t2, t3
    sd      t2, 0(t4)
    // Update TableFrame.dirty bit if slot.dirty_ptr != 0.
    ld      t2, 32(t5)
    beqz    t2, 1f
    srli    t1, t1, 4
    li      t3, 1
    sll     t1, t3, t1
    lw      t3, 0(t2)
    or      t3, t3, t1
    sw      t3, 0(t2)
1:
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    csrrw   sp, sscratch, sp
    sret
.Lbase_anon_miss:
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
.Lbase_not_store_pf:
    PUSH_GENERAL_REGS_NO_T0_T1
    csrrw   t0, sscratch, zero
    csrr    t1, sepc
    csrr    t2, sstatus
    STR     t0, sp, 2
    STR     t1, sp, 32
    STR     t2, sp, 33
    csrr    a0, scause
    LDR     sp, sp, 0
    j       .Lpop_kernel_regs

.balign 4
trap_vector_unlink:
    csrrw sp, sscratch, sp
    bnez sp, .Lexit_unlink_check
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_unlink_check:
    STR     t0, sp, 5
    STR     t1, sp, 6
    STR     t2, sp, 7
    csrr    t0, scause
    addi    t1, t0, -8
    bnez    t1, .Lexit_user_slow
    LDR     t1, sp, 0
    addi    t0, a7, -35
    bnez    t0, .Lfast_call
.Lfast_unlink_body:
    // Compare the signed low fd word, the full flags and path alignment.
    // Both p-1 and p+56 must be below 2^38. The first rejects NULL
    // and high addresses even if the final word address would wrap.
    addiw   t2, a0, 100
    or      t2, t2, a2
    andi    t0, a1, 7
    or      t2, t2, t0
    bnez    t2, .Lfast_call
    addi    t0, a1, -1
    addi    t2, a1, 56
    or      t2, t2, t0
    srli    t2, t2, 38
    bnez    t2, .Lfast_call
    LDR     t0, t1, 16
    // From here a0 == -100 and a2 == 0 are guaranteed; reuse a0/a2 as scratch.
    // The next slot lies in the live, pinned arena. Check the limit
    // before any user load. A retired view has next_slot == end_slot.
    LDR     a0, t0, 13
    LDR     a2, t0, 14
    bgeu    a0, a2, .Lfast_unlink_bail
    // Switch to kernel stack without touching sepc/sstatus until hit commit.
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    mv      t2, sp
    mv      sp, t1
    // Unrolled full-prefix word comparison for tail_off in [0,8,16,24,32,40,48] (48 requires shift==0).
    // Hot order from probe: p3 (48%), p5 (34%), p4 (15%), p2 (3%), p6 (PID overflow), p1 (0%).
    LDR     a0, t0, 15
    li      t1, 24
    beq     a0, t1, .Lfast_unl_p3
    li      t1, 40
    beq     a0, t1, .Lfast_unl_p5
    li      t1, 32
    beq     a0, t1, .Lfast_unl_p4
    li      t1, 16
    beq     a0, t1, .Lfast_unl_p2
    li      t1, 48
    beq     a0, t1, .Lfast_unl_p6
    li      t1, 8
    beq     a0, t1, .Lfast_unl_p1
    bnez    a0, .Lfast_unlink_fault
    j       .Lfast_unl_last
.Lfast_unl_p6:
116: ld     t1, 40(a1)
    LDR     a2, t0, 27
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_p5:
115: ld     t1, 32(a1)
    LDR     a2, t0, 26
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_p4:
114: ld     t1, 24(a1)
    LDR     a2, t0, 25
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_p3:
113: ld     t1, 16(a1)
    LDR     a2, t0, 24
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_p2:
112: ld     t1, 8(a1)
    LDR     a2, t0, 23
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_p1:
111: ld     t1, 0(a1)
    LDR     a2, t0, 22
    bne     t1, a2, .Lfast_unlink_fault
.Lfast_unl_last:
    add     t1, a1, a0
.Lfast_unl_last_ptr:
12: ld      a0, 0(t1)
.Lfast_unl_last_loaded:
    LDR     a2, t0, 20
    beqz    a2, .Lfast_unl_cmp
    // XOR cancels the expected prefix without changing the leaf bits.
    LDR     t1, t0, 16
    xor     a0, a0, t1
    LDR     t1, t0, 21
    and     t1, a0, t1
    bnez    t1, .Lfast_unlink_fault
    srl     a0, a0, a2
    LDR     a2, t0, 17
    beqz    a2, .Lfast_unl_cmp
    // Do not cross the page if a one-byte leaf and its NUL
    // already fit in the final two bytes of the first word.
    andi    t1, a0, 255
    beqz    t1, .Lfast_unlink_fault
    addi    t1, a2, -16
    bnez    t1, .Lfast_unl_cross
    srli    t1, a0, 8
    beqz    t1, .Lfast_unl_cmp
.Lfast_unl_cross:
    LDR     t1, t0, 15
    add     t1, a1, t1
13: ld      t1, 8(t1)
    sll     t1, t1, a2
    or      a0, a0, t1
.Lfast_unl_cmp:
    LDR     t1, t0, 13
    ld      a2, 0(t1)
    beqz    a2, .Lfast_unlink_fault
    bne     a2, a0, .Lfast_unl_norm
.Lfast_unl_seq_hit:
    // Keep the checked slot in t1. Once equal, a0 is free to verify
    // that the terminating NUL was observed before clearing this slot.
    LDR     a0, t0, 18
    bgeu    a2, a0, .Lfast_unlink_fault
    sd      zero, 0(t1)
    addi    t1, t1, 16
    STR     t1, t0, 13
    mv      sp, t2
    csrw    sscratch, sp
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    li      a0, 0
    li      a2, 0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     sp, sp, 2
    sret
.Lfast_unl_norm:
    // Ignore bytes *after* the checked NUL only.
    srli    t1, a2, 8
    beqz    t1, .Lfast_unl_norm1
    srli    t1, a2, 16
    bnez    t1, .Lfast_unlink_fault
    slli    a0, a0, 40
    srli    a0, a0, 40
    j       .Lfast_unl_norm_done
.Lfast_unl_norm1:
    slli    a0, a0, 48
    srli    a0, a0, 48
.Lfast_unl_norm_done:
    LDR     t1, t0, 13
    beq     a2, a0, .Lfast_unl_seq_hit
.Lfast_unlink_fault:
    mv      sp, t2
    LDR     t0, sp, 2
    csrw    sscratch, t0
.Lfast_unlink_bail:
    li      a0, -100
    li      a2, 0
    LDR     t1, sp, 0
    j       .Lfast_call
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
.balign 4
\name:
    csrrw sp, sscratch, sp
    bnez sp, 91f
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler
91:
    STR     t0, sp, 5
    STR     t1, sp, 6
    STR     t2, sp, 7
    csrr    t0, scause
    addi    t1, t0, -8
    bnez    t1, .Lexit_user_slow
    LDR     t1, sp, 0
    addi    t0, a7, -35
    bnez    t0, .Lfast_call
    // Same descriptor and full user-word range as .Lfast_unlink_body.
    addiw   t2, a0, 100
    or      t2, t2, a2
    andi    t0, a1, 7
    or      t2, t2, t0
    bnez    t2, .Lfast_call
    addi    t0, a1, -1
    addi    t2, a1, 56
    or      t2, t2, t0
    srli    t2, t2, 38
    bnez    t2, .Lfast_call
    LDR     t0, t1, 16
    // The next slot lies in the live, pinned arena. Check the limit
    // before any user load. A retired view has next_slot == end_slot.
    LDR     a0, t0, 13
    LDR     a2, t0, 14
    bgeu    a0, a2, .Lfast_unlink_bail
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    mv      t2, sp
    mv      sp, t1
    .if \tail_off == 40
92: ld      a0, 32(a1)
    LDR     a2, t0, 26
    bne     a0, a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 92b, .Lfast_unlink_fault
    .popsection
    .endif
    .if \tail_off >= 32
93: ld      a0, 24(a1)
    LDR     a2, t0, 25
    bne     a0, a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 93b, .Lfast_unlink_fault
    .popsection
    .endif
94: ld      a0, 16(a1)
    LDR     a2, t0, 24
    bne     a0, a2, .Lfast_unlink_fault
95: ld      a0, 8(a1)
    LDR     a2, t0, 23
    bne     a0, a2, .Lfast_unlink_fault
96: ld      a0, 0(a1)
    LDR     a2, t0, 22
    bne     a0, a2, .Lfast_unlink_fault
    .pushsection __ex_table, "a"
    .balign 8
    .quad 94b, .Lfast_unlink_fault
    .quad 95b, .Lfast_unlink_fault
    .quad 96b, .Lfast_unlink_fault
    .popsection
    // The offset is already constant in this entry. Keep the same
    // exception fixup on the final user word as the variable-offset path.
97: ld      a0, \tail_off(a1)
    .pushsection __ex_table, "a"
    .balign 8
    .quad 97b, .Lfast_unlink_fault
    .popsection
    j       .Lfast_unl_last_loaded
.endm

DEFINE_UNLINK_TAIL_VECTOR trap_vector_unlink_p3, 24
DEFINE_UNLINK_TAIL_VECTOR trap_vector_unlink_p4, 32
DEFINE_UNLINK_TAIL_VECTOR trap_vector_unlink_p5, 40

.balign 4
trap_vector_create:
    csrrw sp, sscratch, sp
    bnez sp, .Lexit_create_check
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_create_check:
    STR     t0, sp, 5
    STR     t1, sp, 6
    STR     t2, sp, 7
    csrr    t0, scause
    addi    t1, t0, -8
    bnez    t1, .Lexit_user_slow
    LDR     t1, sp, 0
    LDR     t0, t1, 16
    addi    t2, a7, -56
    beqz    t2, .Lfast_create_body
    addi    t2, a7, -64
    beqz    t2, .Lfast_create_write_body
    addi    t2, a7, -57
    beqz    t2, .Lfast_close_body
    j       .Lfast_call

.balign 4
trap_vector_fast_ppid:
    // FastSyscallCtx is immutable while in this vector. Its PPID
    // is already valid; an interrupt still exits through the normal path.
    csrrw   sp, sscratch, sp
    beqz    sp, .Lfast_kernel_trap
    STR     t0, sp, 5
    csrr    t0, scause
    addi    t0, t0, -8
    bnez    t0, .Lfast_save_slow

    addi    t0, a7, -173
    bnez    t0, .Lfast_check_write
    LDR     t0, sp, 0
    LDR     t0, t0, 16
    LDR     a0, t0, 0
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    csrrw   sp, sscratch, sp
    sret

.balign 4
trap_vector_fast:
    csrrw sp, sscratch, sp
    bnez sp, .Lexit_user_check
.Lfast_kernel_trap:
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user_check:
    STR     t0, sp, 5
    // Keep t1 and t2 live until a path that needs them. The cached
    // getppid probe reads only resident kernel data and uses t0 alone.
    csrr    t0, scause
    addi    t0, t0, -8
    bnez    t0, .Lfast_save_slow

    // Ultra-fast in-assembly __NR_getppid (173) when ctx[0] >= 0.
    addi    t0, a7, -173
    bnez    t0, .Lfast_check_write
    LDR     t0, sp, 0
    LDR     t0, t0, 16
    LDR     t0, t0, 0
    bltz    t0, .Lfast_miss_ppid
    mv      a0, t0
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    csrrw   sp, sscratch, sp
    sret

.Lfast_save_slow:
    STR     t1, sp, 6
    STR     t2, sp, 7
    j       .Lexit_user_slow
.Lfast_miss_ppid:
    STR     t1, sp, 6
    STR     t2, sp, 7
    LDR     t1, sp, 0
    j       .Lfast_call
.Lfast_check_write:
    STR     t1, sp, 6
    STR     t2, sp, 7
    LDR     t1, sp, 0
    // Ultra-fast in-assembly __NR_write (64) to /dev/null or /dev/zero (len <= 64).
    addi    t0, a7, -64
    bnez    t0, .Lfast_check_read
    // An unarmed device slot is -1, never a valid descriptor.
    bltz    a0, .Lfast_call
    LDR     t0, t1, 16
    LDR     t0, t0, 1
    bne     a0, t0, .Lfast_check_create_write
    sltiu   t0, a2, 65
    beqz    t0, .Lfast_call
    beqz    a1, .Lfast_call
    srli    t0, a1, 38
    bnez    t0, .Lfast_call
    mv      a0, a2
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    // The discard-device hit never changed t2.
    csrrw   sp, sscratch, sp
    sret

.Lfast_check_read:
    // Ultra-fast in-assembly __NR_read (63) from /dev/zero (len == 1).
    addi    t0, a7, -63
    bnez    t0, .Lfast_check_close
    // An unarmed device slot is -1, never a valid descriptor.
    bltz    a0, .Lfast_call
    LDR     t0, t1, 16
    LDR     t2, t0, 2
    bne     a0, t2, .Lfast_read_burst
    addi    t0, a2, -1
    bnez    t0, .Lfast_call
    srli    t0, a1, 38
    bnez    t0, .Lfast_call
    csrrw   t0, sscratch, zero
    STR     t0, sp, 2
    // The single store calls no code. The exception fixup changes only
    // the nested PC, so keep the outer PC/status in t0/t1 until a fault.
    csrr    t0, sepc
    mv      t2, sp
    mv      sp, t1
    csrr    t1, sstatus
2:
    sb      zero, 0(a1)
    li      a0, 1
.Lfast_short_return:
    mv      sp, t2
    csrw    sscratch, sp
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     sp, sp, 2
    sret
.Lfast_zero_fault:
    STR     t0, t2, 32
    STR     t1, t2, 33
.Lfast_read_fault:
    mv      sp, t2
    LDR     t0, sp, 32
    csrw    sepc, t0
    LDR     t0, sp, 33
    csrw    sstatus, t0
    LDR     t0, sp, 2
    csrw    sscratch, t0
    LDR     t1, sp, 0
    j       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 2b, .Lfast_zero_fault
.popsection

.Lfast_check_close:
    // Ultra-fast in-assembly __NR_close (57) for active CreateBurst fd.
    addi    t0, a7, -57
    // All remaining in-vector handlers above close go to sigaction.
    // Check __NR_unlinkat (35) for active FlatArena unlink burst.
    bgtz    t0, .Lfast_check_sigaction
    bltz    t0, .Lfast_check_unlink
    LDR     t0, t1, 16
.Lfast_close_body:
    // The inactive slot uses -1, which must never match close(-1).
    bltz    a0, .Lfast_call
    LDR     t2, t0, 3
    bne     a0, t2, .Lfast_call
    li      t2, -1
    STR     t2, t0, 3
    li      a0, 0
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    csrrw   sp, sscratch, sp
    sret

.Lfast_check_unlink:
    // Ultra-fast in-assembly __NR_unlinkat (35) for active FlatArena burst.
    // Sequential hits only clear slot.word and advance cursor; sectors/dir_bytes/
    // removed/remaining are settled once on burst exit in commit_flat_asm_view.
    addi    t0, a7, -35
    bnez    t0, .Lfast_check_create
    LDR     t0, t1, 16
    LDR     t2, t0, 11
    addi    t2, t2, 2
    bnez    t2, .Lfast_call
    j       .Lfast_unlink_body

.Lfast_check_create:
    // Ultra-fast in-assembly __NR_openat (56) for active FlatArena create burst.
    addi    t0, a7, -56
    bnez    t0, .Lfast_call
    LDR     t0, t1, 16
    LDR     t2, t0, 11
    addi    t2, t2, 3
    bnez    t2, .Lfast_call
.Lfast_create_body:
    LDR     t2, t0, 3
    addi    t2, t2, 1
    bnez    t2, .Lfast_call
    addiw   t2, a0, 100
    bnez    t2, .Lfast_call
    LDR     t2, t0, 20
    bne     a2, t2, .Lfast_call
    beqz    a1, .Lfast_call
    andi    t2, a1, 7
    bnez    t2, .Lfast_call
    addi    t2, a1, 56
    bltu    t2, a1, .Lfast_call
    srli    t2, t2, 38
    bnez    t2, .Lfast_call
    LDR     t2, t0, 15
    beqz    t2, .Lfast_call
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    STR     t6, sp, 31
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    mv      t2, sp
    mv      sp, t1
    // Unrolled full-prefix word comparison for prefix_idx in [0..=6] (6 requires shift==0).
    LDR     t6, t0, 23
    li      t1, 4
    beq     t6, t1, .Lfast_crt_p4
    li      t1, 3
    beq     t6, t1, .Lfast_crt_p3
    li      t1, 5
    beq     t6, t1, .Lfast_crt_p5
    li      t1, 2
    beq     t6, t1, .Lfast_crt_p2
    li      t1, 6
    beq     t6, t1, .Lfast_crt_p6
    li      t1, 1
    beq     t6, t1, .Lfast_crt_p1
    bnez    t6, .Lfast_create_fault
    li      t1, 0
    j       .Lfast_crt_last
.Lfast_crt_p6:
186: ld     t4, 40(a1)
    LDR     t5, t0, 31
    bne     t4, t5, .Lfast_create_fault
.Lfast_crt_p5:
185: ld     t4, 32(a1)
    LDR     t5, t0, 30
    bne     t4, t5, .Lfast_create_fault
.Lfast_crt_p4:
184: ld     t4, 24(a1)
    LDR     t5, t0, 29
    bne     t4, t5, .Lfast_create_fault
.Lfast_crt_p3:
183: ld     t4, 16(a1)
    LDR     t5, t0, 28
    bne     t4, t5, .Lfast_create_fault
.Lfast_crt_p2:
182: ld     t4, 8(a1)
    LDR     t5, t0, 27
    bne     t4, t5, .Lfast_create_fault
.Lfast_crt_p1:
181: ld     t4, 0(a1)
    LDR     t5, t0, 26
    bne     t4, t5, .Lfast_create_fault
    slli    t1, t6, 3
.Lfast_crt_last:
    add     t1, a1, t1
19: ld      t4, 0(t1)
    LDR     t6, t0, 24
    beqz    t6, .Lfast_crt_leaf
    // A short leaf occupies at most three bytes including NUL. Only
    // shifts of 48/56 can require a second load. At 48, a one-byte
    // name may end exactly at a page boundary.
    LDR     t5, t0, 16
    LDR     t3, t0, 25
    and     t3, t4, t3
    bne     t3, t5, .Lfast_create_fault
    srl     t4, t4, t6
    LDR     t5, t0, 18
    beqz    t5, .Lfast_crt_leaf
    andi    t3, t4, 255
    beqz    t3, .Lfast_create_fault
    addi    t3, t5, -16
    bnez    t3, 20f
    srli    t3, t4, 8
    beqz    t3, .Lfast_crt_leaf
20: ld      t3, 8(t1)
    sll     t3, t3, t5
    or      t4, t4, t3
.Lfast_crt_leaf:
    // First byte in 1..=127, except the adjacent '.' and '/'.
    andi    t3, t4, 255
    addi    t1, t3, -1
    sltiu   t1, t1, 127
    beqz    t1, .Lfast_create_fault
    addi    t1, t3, -46
    sltiu   t1, t1, 2
    bnez    t1, .Lfast_create_fault
    // tail = byte[1] | (byte[2] << 8). A tail below 128 proves
    // ASCII and a terminator. After an earlier NUL ignore byte[2].
    slli    t4, t4, 40
    srli    t4, t4, 40
    srli    t6, t4, 8
    addi    t1, t6, -47
    beqz    t1, .Lfast_create_fault
    sltiu   t1, t6, 128
    bnez    t1, .Lfast_crt_hash
    andi    t1, t6, 255
    bnez    t1, .Lfast_create_fault
    mv      t4, t3
.Lfast_crt_hash:
    // Reject if the single existing bucket entry matches this short name.
    LDR     t1, t0, 32
    beq     t4, t1, .Lfast_create_fault
    // Probe compact 256B index table (max 8 probes).
    LDR     t1, t0, 22
    mul     t6, t4, t1
    srli    t1, t6, 32
    xor     t6, t6, t1
    andi    t6, t6, 255
    li      t3, 8
.Lfast_crt_probe:
    LDR     t1, t0, 13
    add     t1, t1, t6
    lbu     t5, 0(t1)
    beqz    t5, .Lfast_crt_insert
    slli    t5, t5, 4
    LDR     t1, t0, 12
    add     t5, t1, t5
    ld      t5, -16(t5)  // Index entries are one-based.
    beq     t5, t4, .Lfast_create_fault
    addi    t6, t6, 1
    andi    t6, t6, 255
    addi    t3, t3, -1
    bnez    t3, .Lfast_crt_probe
    j       .Lfast_create_fault
.Lfast_crt_insert:
    // Insert FlatFile at files[files_len] and 1-based slot into index[t6].
    LDR     t5, t0, 14
    addi    t3, t5, 1
    sb      t3, 0(t1)
    STR     t3, t0, 14
    LDR     t1, t0, 12
    slli    t6, t5, 4
    add     t1, t1, t6
    sd      t4, 0(t1)
    // FlatFile bytes 8..16: size=0, masked mode, sectors=0, dir_bytes=12.
    LDR     t3, t0, 21
    and     t3, a3, t3
    lui     t5, 0xc000
    or      t3, t3, t5
    slli    t3, t3, 32
    sd      t3, 8(t1)
    // Settle the inode and directory counts once on commit.
    LDR     t3, t0, 15
    addi    t3, t3, -1
    STR     t3, t0, 15
    LDR     t3, t0, 17
    addi    t3, t3, 1
    STR     t3, t0, 17
    LDR     a0, t0, 19
    STR     a0, t0, 3
    mv      sp, t2
    csrw    sscratch, sp
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     sp, sp, 2
    sret
.Lfast_create_fault:
    mv      sp, t2
    LDR     t0, sp, 2
    csrw    sscratch, t0
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     t1, sp, 0
    j       .Lfast_call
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
    addi    t0, a7, -134
    bnez    t0, .Lfast_check_clock_gettime
    addi    t0, a3, -8
    bnez    t0, .Lfast_call
    LDR     t0, t1, 16
    LDR     t2, t0, 4
    // Zero denotes an inactive snapshot, never a valid signal number.
    beqz    t2, .Lfast_call
    bne     a0, t2, .Lfast_call
    // OR combines the zero-high-bits and alignment tests for two
    // optional pointers. Null passes both checks and is never accessed.
    // Check each start offset separately: both 24-byte objects must fit.
    or      t2, a1, a2
    andi    t2, t2, 7
    bnez    t2, .Lfast_call
    or      t2, a1, a2
    srli    t2, t2, 38
    bnez    t2, .Lfast_call
    slli    t2, a1, 52
    srli    t2, t2, 55
    sltiu   t2, t2, 510
    beqz    t2, .Lfast_call
    slli    t2, a2, 52
    srli    t2, t2, 55
    sltiu   t2, t2, 510
    beqz    t2, .Lfast_call
.Lfast_sig_run:
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    csrr    t2, sepc
    STR     t2, sp, 32
    csrr    t2, sstatus
    STR     t2, sp, 33
    mv      t2, sp
    mv      sp, t1
    // t1 is already spilled and sp now holds the kernel stack.
    // a0 matched the complete snapshot signal word. It becomes the
    // return value on success, and is reconstructed on every miss.
    beqz    a1, .Lfast_sig_write
3:  ld      t1, 0(a1)
    LDR     a0, t0, 5
    bne     t1, a0, .Lfast_sig_fault
4:  ld      t1, 8(a1)
    LDR     a0, t0, 6
    bne     t1, a0, .Lfast_sig_fault
5:  ld      t1, 16(a1)
    LDR     a0, t0, 7
    bne     t1, a0, .Lfast_sig_fault
.Lfast_sig_write:
    beqz    a2, .Lfast_sig_done
    LDR     t1, t0, 8
6:  sd      t1, 0(a2)
    LDR     t1, t0, 9
7:  sd      t1, 8(a2)
    LDR     t1, t0, 10
8:  sd      t1, 16(a2)
.Lfast_sig_done:
    mv      sp, t2
    csrw    sscratch, sp
    LDR     t0, sp, 32
    addi    t0, t0, 4
    csrw    sepc, t0
    li      a0, 0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     sp, sp, 2
    sret
.Lfast_sig_fault:
    LDR     a0, t0, 4
    mv      sp, t2
    LDR     t0, sp, 32
    csrw    sepc, t0
    LDR     t0, sp, 33
    csrw    sstatus, t0
    LDR     t0, sp, 2
    csrw    sscratch, t0
    LDR     t1, sp, 0
    j       .Lfast_call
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
    addi    t0, a7, -113
    bnez    t0, .Lfast_check_file_burst
    LDR     t0, t1, 16
    LDR     t0, t0, 0
    bltz    t0, .Lfast_call
    sltiu   t0, a0, 7
    beqz    t0, .Lfast_call
    addi    t0, a0, -2
    beqz    t0, .Lfast_call
    addi    t0, a0, -3
    beqz    t0, .Lfast_call
    beqz    a1, .Lfast_call
    andi    t2, a1, 7
    bnez    t2, .Lfast_call
    srli    t2, a1, 38
    bnez    t2, .Lfast_call
    slli    t2, a1, 52
    srli    t2, t2, 55
    sltiu   t2, t2, 511
    beqz    t2, .Lfast_call
    la      t0, FAST_CLOCK_NANOS_PER_TICK
    ld      t0, 0(t0)
    beqz    t0, .Lfast_call
    STR     t3, sp, 28
    STR     t4, sp, 29
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    csrr    t2, sepc
    STR     t2, sp, 32
    csrr    t2, sstatus
    STR     t2, sp, 33
    mv      t2, sp
    mv      sp, t1
    rdtime  t3
    mul     t3, t3, t0
    beqz    a0, .Lfast_clk_wall
    addi    t4, a0, -5
    bnez    t4, .Lfast_clk_div
.Lfast_clk_wall:
    la      t4, FAST_CLOCK_WALL_OFFSET_NS
    ld      t4, 0(t4)
    add     t3, t3, t4
.Lfast_clk_div:
    li      t4, 1000000000
    divu    t0, t3, t4
    remu    t3, t3, t4
9:  sd      t0, 0(a1)
10: sd      t3, 8(a1)
    mv      sp, t2
    csrw    sscratch, sp
    LDR     t0, sp, 32
    addi    t0, t0, 4
    csrw    sepc, t0
    li      a0, 0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     sp, sp, 2
    sret
.Lfast_clk_fault:
    mv      sp, t2
    LDR     t0, sp, 32
    csrw    sepc, t0
    LDR     t0, sp, 33
    csrw    sstatus, t0
    LDR     t0, sp, 2
    csrw    sscratch, t0
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t1, sp, 0
    j       .Lfast_call
.pushsection __ex_table, "a"
.balign 8
.quad 9b, .Lfast_clk_fault
.quad 10b, .Lfast_clk_fault
.popsection

.Lfast_check_create_write:
    // Ultra-fast in-assembly __NR_write (64) for active FlatArena create burst.
    // Verifies the exact cached zero-buffer range with __ex_table protection
    // and writes directly into the uncommitted FlatFile slot (size == 0).
    LDR     t0, t1, 16
    LDR     t2, t0, 11
    bgez    t2, .Lfast_write_burst
    addi    t2, t2, 3
    bnez    t2, .Lfast_call
.Lfast_create_write_body:
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    STR     t6, sp, 31
    LDR     t2, t0, 17
    beqz    t2, .Lfast_cw_bail
    LDR     t2, t0, 3
    addi    t2, t2, 1
    beqz    t2, .Lfast_cw_bail
    LDR     t2, t0, 19
    bne     a0, t2, .Lfast_cw_bail
    LDR     t2, t0, 37
    beqz    t2, .Lfast_cw_bail
    bne     a1, t2, .Lfast_cw_bail
    LDR     t2, t0, 38
    bne     a2, t2, .Lfast_cw_bail
    LDR     t2, t0, 40
    beqz    t2, .Lfast_cw_bail
    // slot_ptr = files_ptr + ((files_len - 1) << 4)
    LDR     t3, t0, 14
    addi    t3, t3, -1
    slli    t3, t3, 4
    LDR     t4, t0, 12
    add     t3, t3, t4
    lwu     t4, 8(t3)
    bnez    t4, .Lfast_cw_bail
    lbu     t4, 14(t3)
    bnez    t4, .Lfast_cw_bail
    // Slot 40 is valid only for this exact length and an empty file.
    // Recheck the live block budget before touching any user bytes.
    andi    t4, t2, 255
    srli    t6, t2, 8
    LDR     t5, t0, 34
    bgtu    t6, t5, .Lfast_cw_bail
    // Check zero_scan_len (multiple of 128 bytes; 0 = proven RO zero frame).
    LDR     t5, t0, 39
    beqz    t5, .Lfast_cw_commit_noscan
    csrrw   t2, sscratch, zero
    STR     t2, sp, 2
    mv      t2, sp
    mv      sp, t1
    mv      t1, a1
    add     t4, a1, t5
.Lfast_cw_loop:
    // Each iteration requires the preceding 128-byte block to be zero.
    // Seed the reduction with the first load, retaining its fault entry.
30: ld      t5, 0(t1)
    .pushsection __ex_table, "a"
    .balign 8
    .quad 30b, .Lfast_cw_fault
    .popsection
    .irp off, 8,16,24,32,40,48,56,64,72,80,88,96,104,112,120
31\@: ld    t6, \off(t1)
    or      t5, t5, t6
    .pushsection __ex_table, "a"
    .balign 8
    .quad 31\@b, .Lfast_cw_fault
    .popsection
    .endr
    bnez    t5, .Lfast_cw_fault
    addi    t1, t1, 128
    bne     t1, t4, .Lfast_cw_loop
    // All zero! Restore trapframe sp and sscratch, then reload the charge.
    mv      sp, t2
    csrw    sscratch, sp
    LDR     t2, t0, 40
    andi    t4, t2, 255
    srli    t6, t2, 8
    sw      a2, 8(t3)
    sb      t4, 14(t3)
    LDR     t5, t0, 41
    beq     t5, t4, 1f
    bltz    t5, 2f
    li      t5, -2
    STR     t5, t0, 41
    j       1f
2:  addi    t5, t5, 1
    bnez    t5, 1f
    STR     t4, t0, 41
1:  LDR     t5, t0, 33
    add     t5, t5, t4
    STR     t5, t0, 33
    LDR     t5, t0, 34
    sub     t5, t5, t6
    STR     t5, t0, 34
    mv      a0, a2
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     sp, sp, 2
    sret
.Lfast_cw_commit_noscan:
    sw      a2, 8(t3)
    sb      t4, 14(t3)
    LDR     t5, t0, 41
    beq     t5, t4, 1f
    bltz    t5, 2f
    li      t5, -2
    STR     t5, t0, 41
    j       1f
2:  addi    t5, t5, 1
    bnez    t5, 1f
    STR     t4, t0, 41
1:  LDR     t5, t0, 33
    add     t5, t5, t4
    STR     t5, t0, 33
    LDR     t5, t0, 34
    sub     t5, t5, t6
    STR     t5, t0, 34
    mv      a0, a2
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    csrrw   sp, sscratch, sp
    sret
.Lfast_cw_fault:
    mv      sp, t2
    LDR     t0, sp, 2
    csrw    sscratch, t0
.Lfast_cw_bail:
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     t1, sp, 0
    j       .Lfast_call

// A pinned file burst has no active device or signal slots. Share the
// normal file handlers for permission, buffer, range and fault checks.
.balign 4
trap_vector_file:
    csrrw   sp, sscratch, sp
    beqz    sp, .Lfast_kernel_trap
    STR     t0, sp, 5
    STR     t1, sp, 6
    STR     t2, sp, 7
    csrr    t0, scause
    addi    t1, t0, -8
    bnez    t1, .Lexit_user_slow
    LDR     t1, sp, 0
    LDR     t0, t1, 16
    LDR     t2, t0, 11
    bne     a0, t2, .Lfast_call
    addi    t2, a7, -63
    beqz    t2, .Lfast_file_is_read
    addi    t2, a7, -64
    beqz    t2, .Lfast_file_is_write
    addi    t2, a7, -62
    beqz    t2, .Lfast_file_seek
    j       .Lfast_file_rw

.Lfast_check_file_burst:
    // Ultra-fast in-assembly lseek(62)/pread64(67)/pwrite64(68)
    // and LocalTcp sendto/recvfrom (206/207) for an active burst (ctx[11] == fd).
    LDR     t0, t1, 16
    LDR     t2, t0, 11
    bltz    a0, .Lfast_call
    bne     a0, t2, .Lfast_call
    addi    t2, a7, -62
    bnez    t2, .Lfast_file_chk_sendto
.Lfast_file_seek:
    // lseek(fd, offset, SEEK_SET=0 or SEEK_CUR=1) on file burst
    LDR     t2, t0, 16
    andi    t2, t2, 3
    beqz    t2, .Lfast_call
    LDR     t2, t0, 12
    beqz    t2, .Lfast_call
    beqz    a2, .Lfast_lseek_set
    addi    t0, a2, -1
    bnez    t0, .Lfast_call
    ld      t0, 0(t2)
    add     t0, t0, a1
    bltz    t0, .Lfast_call
    sd      t0, 0(t2)
    mv      a0, t0
    j       .Lfast_lseek_ret
.Lfast_lseek_set:
    bltz    a1, .Lfast_call
    sd      a1, 0(t2)
    mv      a0, a1
.Lfast_lseek_ret:
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    csrrw   sp, sscratch, sp
    sret

.Lfast_file_chk_sendto:
    addi    t2, a7, -207
    bnez    t2, .Lfast_check_tx
    // Connected recvfrom with no peer output. Never consume PEEK or
    // WAITALL and never continue across the end of this occupied span.
    LDR     t2, t0, 16
    andi    t2, t2, 8
    beqz    t2, .Lfast_call
    bnez    a4, .Lfast_call
    andi    t2, a3, -65
    bnez    t2, .Lfast_call
    j       .Lfast_ring_copy
.Lfast_check_tx:
    addi    t2, a7, -206
    bnez    t2, .Lfast_file_rw
    // LocalTcp sendto(fd, buf, len, flags: MSG_DONTWAIT/MSG_NOSIGNAL, addr==NULL || addrlen==0)
    LDR     t2, t0, 16
    andi    t2, t2, 4
    beqz    t2, .Lfast_call
    li      t2, ~0x4040
    and     t2, a3, t2
    bnez    t2, .Lfast_call
    beqz    a4, 1f
    bnez    a5, .Lfast_call
1:
.Lfast_ring_copy:
    beqz    a2, .Lfast_call
    li      t2, 4096
    bltu    t2, a2, .Lfast_call
    LDR     t2, t0, 13
    bltu    t2, a2, .Lfast_call
    beqz    a1, .Lfast_call
    add     t2, a1, a2
    bltu    t2, a1, .Lfast_call
    srli    t2, t2, 38
    bnez    t2, .Lfast_call
    csrrw   t2, sscratch, zero
    STR     ra, sp, 1
    STR     t2, sp, 2
    csrr    t2, sepc
    STR     t2, sp, 32
    csrr    t2, sstatus
    STR     t2, sp, 33
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    // Both ring directions have already passed flag and span checks.
    // The reserved ring span is contiguous, even across kernel pages.
    // Only the user address needs the single-page test. The combined
    // alignment check still covers both buffers and the transfer length.
    // Both ranges and the length must have word granularity.
    sltiu   t2, a2, 256
    bnez    t2, .Lfast_ring_generic
    LDR     t4, t0, 12
    or      t3, t4, a1
    or      t2, t3, a2
    andi    t2, t2, 7
    bnez    t2, .Lfast_ring_generic
    slli    t3, a1, 52
    srli    t3, t3, 52
    add     t3, t3, a2
    li      t2, 4096
    bltu    t2, t3, .Lfast_ring_generic
    mv      sp, t1
    call    __ax_file_blocks
    bnez    t2, .Lfast_blocks_fault
    LDR     t2, sp, 17
    j       .Lfast_ring_commit
.Lfast_ring_generic:
    STR     a0, sp, 10
    STR     a1, sp, 11
    STR     a2, sp, 12
    STR     a3, sp, 13
    STR     a4, sp, 14
    STR     a5, sp, 15
    STR     a6, sp, 16
    STR     a7, sp, 17
    STR     t6, sp, 31
    mv      sp, t1
    andi    t2, a7, 1
    bnez    t2, .Lfast_ring_rx
    LDR     a0, t0, 12
    j       .Lfast_ring_transfer
.Lfast_ring_rx:
    mv      a0, a1
    LDR     a1, t0, 12
.Lfast_ring_transfer:
    call    user_copy
    bnez    a0, .Lfast_file_fault
    LDR     t2, sp, 17
    LDR     t0, sp, 16
    LDR     a2, t2, 12
    li      t1, 0
.Lfast_ring_commit:
    LDR     t3, t0, 12
    add     t3, t3, a2
    STR     t3, t0, 12
    LDR     t3, t0, 13
    sub     t3, t3, a2
    STR     t3, t0, 13
    bnez    t1, .Lfast_blocks_done
    j       .Lfast_file_done

    // read/write already tested the device slot. Reuse the context
    // and checked syscall number; permissions are still checked below.
.Lfast_read_burst:
    // The device dispatch rejected negative descriptors before this branch.
    LDR     t2, t0, 11
    beq     a0, t2, .Lfast_file_is_read
    j       .Lfast_call
.Lfast_write_burst:
    beq     a0, t2, .Lfast_file_is_write
    j       .Lfast_call

.Lfast_file_rw:
    // Only positioned I/O still needs dispatch here.
    addi    t2, a7, -67
    beqz    t2, .Lfast_file_is_pread
    addi    t2, a7, -68
    bnez    t2, .Lfast_call
.Lfast_file_is_pwrite:
    bltz    a3, .Lfast_call
.Lfast_file_is_write:
    LDR     t2, t0, 16
    andi    t2, t2, 2
    beqz    t2, .Lfast_call
    // Never re-arm an old read proof after an in-burst mutation. The
    // original cache proof is retired only when the burst is released.
    STR     zero, t0, 20
    j       .Lfast_file_chk_buf
.Lfast_file_is_pread:
    bltz    a3, .Lfast_call
.Lfast_file_is_read:
    LDR     t2, t0, 16
    andi    t2, t2, 1
    beqz    t2, .Lfast_call
.Lfast_file_chk_buf:
    beqz    a2, .Lfast_call
    li      t2, 4096
    bltu    t2, a2, .Lfast_call
    beqz    a1, .Lfast_call
    srli    t2, a1, 38
    bnez    t2, .Lfast_call
    slli    t2, a1, 52
    srli    t2, t2, 52
    add     t2, t2, a2
    li      t0, 4096
    bltu    t0, t2, .Lfast_call
    LDR     t0, t1, 16
    // Save only state clobbered by the aligned block leaf first.
    // Keep all original syscall arguments live in case the copy faults.
    csrrw   t2, sscratch, zero
    STR     ra, sp, 1
    STR     t2, sp, 2
    csrr    t2, sepc
    STR     t2, sp, 32
    csrr    t2, sstatus
    STR     t2, sp, 33
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    // Compute offset into t3
    addi    t2, a7, -67
    bgez    t2, .Lfast_file_use_a3
    LDR     t3, t0, 12
    beqz    t3, .Lfast_blocks_fault_tf
    ld      t3, 0(t3)
    j       .Lfast_file_chk_off
.Lfast_file_use_a3:
    mv      t3, a3
.Lfast_file_chk_off:
    // P8 read-skip: if read(63)/pread64(67) matches armed RO user page and
    // proven repeated 1 KiB block range, advance pos and return len directly.
    // The only admitted operations are read/pread64 (odd) and writes (even).
    andi    t2, a7, 1
    beqz    t2, .Lfast_file_no_rd_skip
    LDR     t2, t0, 18
    beqz    t2, .Lfast_rd_skip_try_arm
    bne     a1, t2, .Lfast_file_no_rd_skip
    LDR     t2, t0, 19
    bne     a2, t2, .Lfast_file_no_rd_skip
    andi    t2, t3, 1023
    bnez    t2, .Lfast_file_no_rd_skip
    LDR     t2, t0, 21
    bltu    t3, t2, .Lfast_file_no_rd_skip
    add     t4, t3, a2
    LDR     t5, t0, 20
    bltu    t5, t4, .Lfast_file_no_rd_skip
    // No generic copy ran. Keep t1 live so the short return preserves
    // a1-a7 and t6 instead of reloading uninitialized trap-frame slots.
    mv      t2, sp
    j       .Lfast_file_commit
.Lfast_rd_skip_try_arm:
    LDR     t5, t0, 20
    beqz    t5, .Lfast_file_no_rd_skip
    li      t2, 1024
    bne     a2, t2, .Lfast_file_no_rd_skip
    andi    t2, t3, 1023
    bnez    t2, .Lfast_file_no_rd_skip
    LDR     t2, t0, 21
    bltu    t3, t2, .Lfast_file_no_rd_skip
    add     t4, t3, a2
    bltu    t5, t4, .Lfast_file_no_rd_skip
    j       .Lfast_blocks_fault_tf
.Lfast_file_no_rd_skip:
    // Index bound includes EOF: only whole, initialized page slots
    // are published under the cache lock. Check the offset within the
    // chosen page before using its pointer. Holes and tails use Rust.
    srli    t4, t3, 12
    LDR     t5, t0, 15
    bltu    t4, t5, .Lfast_file_page_ok
    // Private EOF write window: strictly contiguous `write(64)` or `pwrite64(68)` at local EOF.
    // Only the two admitted writes (64 and 68) may extend the file.
    andi    t2, a7, 1
    bnez    t2, .Lfast_blocks_fault_tf
    LDR     t2, t0, 13
    bne     t3, t2, .Lfast_blocks_fault_tf
    LDR     t5, t0, 17
    bgeu    t4, t5, .Lfast_blocks_fault_tf
.Lfast_file_page_ok:
    slli    t3, t3, 52
    srli    t3, t3, 52
    add     t2, t3, a2
    li      t5, 4096
    bltu    t5, t2, .Lfast_blocks_fault_tf
    LDR     t5, t0, 14
    slli    t4, t4, 3
    add     t5, t5, t4
    ld      t4, 0(t5)
    beqz    t4, .Lfast_blocks_fault_tf
    add     t4, t4, t3
    andi    t2, a2, 255
    bnez    t2, .Lfast_file_generic
    or      t2, t4, a1
    andi    t2, t2, 7
    bnez    t2, .Lfast_file_generic
    li      t2, 64
    bne     a7, t2, .Lfast_call_blocks
    li      t2, 1024
    bne     a2, t2, .Lfast_call_blocks
    LDR     t2, t0, 22
    beqz    t2, .Lfast_call_blocks
    LDR     t5, t2, 6
    li      t3, 2
    bgeu    t5, t3, .Lfast_call_blocks
    LDR     t3, t0, 12
    ld      t3, 0(t3)
    andi    t5, t3, 1023
    bnez    t5, .Lfast_call_blocks
    srli    t5, t3, 12
    LDR     t2, t0, 15
    bgeu    t5, t2, .Lfast_call_blocks
    LDR     t2, t0, 22
    mv      sp, t1
    call    __ax_file_blocks_chk
    bnez    t2, .Lfast_blocks_fault
    LDR     t2, sp, 17
    j       .Lfast_file_commit
.Lfast_call_blocks:
    // Unchecked writes can alter a run already collected by the checked
    // copy. Reset the tracker before any part of the block is modified.
    andi    t2, a7, 1
    bnez    t2, .Lfast_file_copy_read
    LDR     t2, t0, 22
    beqz    t2, .Lfast_file_copy_write
    STR     zero, t2, 6
.Lfast_file_copy_write:
    mv      t5, a1
    j       .Lfast_file_copy_blocks
.Lfast_file_copy_read:
    mv      t5, t4
    mv      t4, a1
.Lfast_file_copy_blocks:
    // Keep the syscall arguments intact for the common fault exit.
    mv      sp, t1
    call    __ax_file_blocks_ready
    bnez    t2, .Lfast_blocks_fault
    LDR     t2, sp, 17
    j       .Lfast_file_commit
.Lfast_file_generic:
    STR     a0, sp, 10
    STR     a1, sp, 11
    STR     a2, sp, 12
    STR     a3, sp, 13
    STR     a4, sp, 14
    STR     a5, sp, 15
    STR     a6, sp, 16
    STR     a7, sp, 17
    STR     t6, sp, 31
    mv      sp, t1
    // Set up user_copy(dst=a0, src=a1, len=a2)
    andi    t5, a7, 1
    bnez    t5, .Lfast_file_do_read
    // write (64) or pwrite64 (68): dst = kptr(t4), src = ubuf(a1)
    LDR     t2, t0, 22
    beqz    t2, .Lfast_file_generic_store
    STR     zero, t2, 6
.Lfast_file_generic_store:
    mv      a0, t4
    j       .Lfast_file_call_copy
.Lfast_file_do_read:
    // read (63) or pread64 (67): dst = ubuf(a1), src = kptr(t4)
    mv      a0, a1
    mv      a1, t4
.Lfast_file_call_copy:
    call    user_copy
    bnez    a0, .Lfast_file_fault
    // Success! Reload TrapFrame (t2), ctx (t0), len (a2), nr (a7)
    LDR     t2, sp, 17
    LDR     t0, sp, 16
    LDR     a2, t2, 12
    // user_copy uses a3 as scratch. A positioned write must commit
    // precisely its original offset, including an unaligned tail at EOF.
    LDR     a3, t2, 13
    LDR     a7, t2, 17
    li      t1, 0
.Lfast_file_commit:
    // Only non-positioned calls advance the shared file cursor. Dispatch
    // once to the matching access update, with one common write EOF check.
    addi    t3, a7, -67
    bgez    t3, .Lfast_file_positioned
    LDR     t3, t0, 12
    ld      t4, 0(t3)
    add     t4, t4, a2
    sd      t4, 0(t3)
    andi    t3, a7, 1
    bnez    t3, .Lfast_file_dirty_rd
    j       .Lfast_file_write_eof
.Lfast_file_positioned:
    beqz    t3, .Lfast_file_dirty_rd
    add     t4, a3, a2
.Lfast_file_write_eof:
    LDR     t5, t0, 13
    bgeu    t5, t4, .Lfast_file_dirty_wr
    STR     t4, t0, 13
.Lfast_file_dirty_wr:
    LDR     t3, t0, 16
    ori     t3, t3, 0x300
    STR     zero, t0, 18
    j       .Lfast_file_store_dirty
.Lfast_file_dirty_rd:
    LDR     t3, t0, 16
    ori     t3, t3, 0x100
.Lfast_file_store_dirty:
    STR     t3, t0, 16
    bnez    t1, .Lfast_blocks_done
.Lfast_file_done:
    // Return len in a0, advance sepc by 4, restore saved regs
    mv      a0, a2
    mv      sp, t2
    csrw    sscratch, sp
    LDR     t0, sp, 32
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 33
    csrw    sstatus, t0
    LDR     ra, sp, 1
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     a1, sp, 11
    LDR     a2, sp, 12
    LDR     a3, sp, 13
    LDR     a4, sp, 14
    LDR     a5, sp, 15
    LDR     a6, sp, 16
    LDR     a7, sp, 17
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     sp, sp, 2
    sret
    // Generic calls zero t1. The block leaf keeps the kernel stack in t1.
.Lfast_blocks_fault:
    LDR     sp, sp, 17
.Lfast_blocks_fault_tf:
    LDR     ra, sp, 1
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    mv      t2, sp
    j       .Lfast_read_fault
.Lfast_blocks_done:
    LDR     ra, t2, 1
    LDR     t3, t2, 28
    LDR     t4, t2, 29
    LDR     t5, t2, 30
    mv      a0, a2
    LDR     t0, t2, 32
    j       .Lfast_short_return

.Lfast_file_fault:
    LDR     t2, sp, 17
    mv      sp, t2
    LDR     t0, sp, 32
    csrw    sepc, t0
    LDR     t0, sp, 33
    csrw    sstatus, t0
    LDR     t0, sp, 2
    csrw    sscratch, t0
    LDR     ra, sp, 1
    LDR     a0, sp, 10
    LDR     a1, sp, 11
    LDR     a2, sp, 12
    LDR     a3, sp, 13
    LDR     a4, sp, 14
    LDR     a5, sp, 15
    LDR     a6, sp, 16
    LDR     a7, sp, 17
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     t1, sp, 0
    j       .Lfast_call

.Lfast_call:
    LDR     t2, t1, 15
    // Fast syscall path: save only caller-saved user registers + sp/gp/tp + sepc/sstatus.
    // Saving sepc/sstatus before calling handler preserves them across nested __ex_table faults.
    // User callee-saved s0..s11 remain live and are preserved by C ABI.
    csrrw   t0, sscratch, zero
    STR     ra, sp, 1
    STR     t0, sp, 2
    csrr    t0, sepc
    STR     t0, sp, 32
    csrr    t0, sstatus
    STR     t0, sp, 33
    STR     gp, sp, 3
    STR     tp, sp, 4
    STR     a0, sp, 10
    STR     a1, sp, 11
    STR     a2, sp, 12
    STR     a3, sp, 13
    STR     a4, sp, 14
    STR     a5, sp, 15
    STR     a6, sp, 16
    STR     a7, sp, 17
    STR     t3, sp, 28
    STR     t4, sp, 29
    STR     t5, sp, 30
    STR     t6, sp, 31

    mv      sp, t1
    LDR     gp, sp, 13
    LDR     tp, sp, 14
    mv      a6, a7
    LDR     a7, sp, 16
    jalr    ra, t2, 0
    beqz    a1, .Lfast_fallback

    // Handled in place: advance saved sepc, restore saved sstatus, and resume user.
    LDR     t0, sp, 17
    csrw    sscratch, t0
    mv      sp, t0
    LDR     t1, sp, 32
    addi    t1, t1, 4
    csrw    sepc, t1
    LDR     t1, sp, 33
    csrw    sstatus, t1
    LDR     ra, sp, 1
    LDR     gp, sp, 3
    LDR     tp, sp, 4
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     a1, sp, 11
    LDR     a2, sp, 12
    LDR     a3, sp, 13
    LDR     a4, sp, 14
    LDR     a5, sp, 15
    LDR     a6, sp, 16
    LDR     a7, sp, 17
    LDR     t3, sp, 28
    LDR     t4, sp, 29
    LDR     t5, sp, 30
    LDR     t6, sp, 31
    LDR     sp, sp, 2
    sret

.Lfast_fallback:
    la      t0, trap_vector_base
    csrw    stvec, t0
    LDR     t0, sp, 17
    STR     s0, t0, 8
    STR     s1, t0, 9
    STR     s2, t0, 18
    STR     s3, t0, 19
    STR     s4, t0, 20
    STR     s5, t0, 21
    STR     s6, t0, 22
    STR     s7, t0, 23
    STR     s8, t0, 24
    STR     s9, t0, 25
    STR     s10, t0, 26
    STR     s11, t0, 27
    li      a0, 8
    j       .Lpop_kernel_regs

.Lexit_user_slow:
    la      t0, trap_vector_base
    csrw    stvec, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7

.Lexit_user:
    SAVE_TRAP_FRAME
    csrr a0, scause            // return cause alongside the saved frame
    LDR     sp, sp, 0
.Lpop_kernel_regs:
    LDR     s0, sp, 0
    LDR     s1, sp, 1
    LDR     s2, sp, 2
    LDR     s3, sp, 3
    LDR     s4, sp, 4
    LDR     s5, sp, 5
    LDR     s6, sp, 6
    LDR     s7, sp, 7
    LDR     s8, sp, 8
    LDR     s9, sp, 9
    LDR     s10, sp, 10
    LDR     s11, sp, 11
    LDR     ra, sp, 12
    LDR     gp, sp, 13
    LDR     tp, sp, 14
    addi    sp, sp, 18 * XLENB
    ret

.global enter_user
enter_user:
    li      a1, 0
    li      a2, 0
.global enter_user_fast
enter_user_fast:
    addi    sp, sp, -18 * XLENB
    STR     s0, sp, 0
    STR     s1, sp, 1
    STR     s2, sp, 2
    STR     s3, sp, 3
    STR     s4, sp, 4
    STR     s5, sp, 5
    STR     s6, sp, 6
    STR     s7, sp, 7
    STR     s8, sp, 8
    STR     s9, sp, 9
    STR     s10, sp, 10
    STR     s11, sp, 11
    STR     ra, sp, 12
    STR     gp, sp, 13
    STR     tp, sp, 14
    STR     a1, sp, 15
    STR     a2, sp, 16
    STR     a0, sp, 17

    STR     sp, a0, 0
    beqz    a1, 1f
    la      t0, trap_vector_fast
    beqz    a2, 2f
    LDR     t1, a2, 11
    bgez    t1, .Lpick_file_vector
    // A callback-only context (-4) has no armed direct operations. The
    // pinned vector jumps to the Rust handler on any ordinary fd. Even a
    // matching negative argument fails its zero file-permission mask.
    addi    t2, t1, 4
    bnez    t2, .Lpick_regular_tag
    la      t0, trap_vector_file
    j       2f
.Lpick_regular_tag:
    addi    t1, t1, 2
    bnez    t1, 3f
    la      t0, trap_vector_unlink
    LDR     t1, a2, 15
    addi    t1, t1, -24
    bnez    t1, 4f
    la      t0, trap_vector_unlink_p3
    j       2f
4:
    addi    t1, t1, -16
    bnez    t1, 5f
    la      t0, trap_vector_unlink_p5
    j       2f
5:
    addi    t1, t1, 8
    bnez    t1, 2f
    la      t0, trap_vector_unlink_p4
    j       2f
3:
    addi    t1, t1, 1
    bnez    t1, .Lpick_ppid_vector
    la      t0, trap_vector_create
    j       2f
.Lpick_ppid_vector:
    // Slot 11 was -1 for a normal fast context (now offset by 3).
    addi    t1, t1, -2
    bnez    t1, 2f
    LDR     t1, a2, 0
    bltz    t1, 2f
    la      t0, trap_vector_fast_ppid
    j       2f
.Lpick_file_vector:
    // A nonnegative fd has flags at slot 16. Socket bursts use bits 2..3.
    LDR     t1, a2, 16
    andi    t1, t1, 3
    beqz    t1, 2f
    la      t0, trap_vector_file
2:
    csrw    stvec, t0
1:
    mv      sp, a0
    csrw    sscratch, sp

.Ltrap_return:
    LDR     t0, sp, 32
    LDR     t1, sp, 33
    csrw    sepc, t0
    csrw    sstatus, t1

    POP_GENERAL_REGS
    LDR     sp, sp, 2           // restore sp

    sret
