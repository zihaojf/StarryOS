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
    bnez sp, .Lexit_user
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.balign 4
trap_vector_fast:
    csrrw sp, sscratch, sp
    bnez sp, .Lexit_user_check
    csrr sp, sscratch
    addi sp, sp, -{trapframe_size}
    SAVE_TRAP_FRAME
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user_check:
    STR     t0, sp, 5
    STR     t1, sp, 6
    STR     t2, sp, 7
    csrr    t0, scause
    addi    t1, t0, -8
    bnez    t1, .Lexit_user_slow
    LDR     t1, sp, 0

    // Ultra-fast in-assembly __NR_getppid (173) when ctx[0] >= 0.
    addi    t0, a7, -173
    bnez    t0, .Lfast_check_write
    LDR     t0, t1, 16
    LDR     t0, t0, 0
    bltz    t0, .Lfast_call
    mv      a0, t0
    csrr    t0, sepc
    addi    t0, t0, 4
    csrw    sepc, t0
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    csrrw   sp, sscratch, sp
    sret

.Lfast_check_write:
    // Ultra-fast in-assembly __NR_write (64) to /dev/null or /dev/zero (len <= 64).
    addi    t0, a7, -64
    bnez    t0, .Lfast_check_read
    LDR     t0, t1, 16
    LDR     t0, t0, 1
    bne     a0, t0, .Lfast_call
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
    LDR     t2, sp, 7
    csrrw   sp, sscratch, sp
    sret

.Lfast_check_read:
    // Ultra-fast in-assembly __NR_read (63) from /dev/zero (len == 1).
    addi    t0, a7, -63
    bnez    t0, .Lfast_call
    LDR     t0, t1, 16
    LDR     t0, t0, 2
    bne     a0, t0, .Lfast_call
    addi    t0, a2, -1
    bnez    t0, .Lfast_call
    srli    t0, a1, 38
    bnez    t0, .Lfast_call
    csrrw   t0, sscratch, zero
    STR     t0, sp, 2
    csrr    t0, sepc
    STR     t0, sp, 32
    csrr    t0, sstatus
    STR     t0, sp, 33
    mv      t2, sp
    mv      sp, t1
2:
    sb      zero, 0(a1)
    mv      sp, t2
    csrw    sscratch, sp
    LDR     t0, sp, 32
    addi    t0, t0, 4
    csrw    sepc, t0
    li      a0, 1
    LDR     t0, sp, 5
    LDR     t1, sp, 6
    LDR     t2, sp, 7
    LDR     sp, sp, 2
    sret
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
.quad 2b, .Lfast_read_fault
.popsection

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
