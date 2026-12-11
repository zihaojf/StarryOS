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

.Lexit_user:
    SAVE_TRAP_FRAME
    csrr a0, scause            // return cause alongside the saved frame
    LDR     sp, sp, 0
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
    addi    sp, sp, 16 * XLENB
    ret

.global enter_user
enter_user:
    addi    sp, sp, -16 * XLENB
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

    STR     sp, a0, 0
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
