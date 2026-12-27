// Ref: https://elixir.bootlin.com/linux/v6.16/source/arch/riscv/lib/uaccess.S

.macro fixup op rs2 rs1 off
100:
    \op \rs2, \rs1, \off
    _asm_extable 100b, .Lerr_copy_user
.endm

.macro LB rd, rs, off
    lb \rd, \off(\rs)
.endm
.macro SB rs, rd, off
    sb \rs, \off(\rd)
.endm

.section .text

// Private trap.S ABI. Both ranges are aligned, confined to a page,
// at least 256 bytes with word granularity. t4 is kernel, a1 user.
// Clobber only t2-t5, preserving t0 (context), t1 (kernel stack) and a0-a7.
// t2 returns zero on success. Re-enter the regular syscall on any fault.
.balign 4
.global __ax_file_blocks
.hidden __ax_file_blocks
__ax_file_blocks:
    mv      t5, a1
    andi    t2, a7, 1
    beqz    t2, 1f
    mv      t5, t4
    mv      t4, a1
1:
    // File bursts already determined the direction for write-proof
    // invalidation. The ring entry above still sets up its own pointers.
    // t5 = source, t4 = destination. Same length, ABI and fixups.
.global __ax_file_blocks_ready
.hidden __ax_file_blocks_ready
__ax_file_blocks_ready:
    // Each pair copies one word. Non-KiB counts start at the exact
    // suffix of this same block, retaining a fixup on every load/store.
    andi    t2, a2, 1023
    bnez    t2, .Lfb_partial
    srli    t2, a2, 10
    beqz    t2, .Lfb_ret
    .option push
    .option norvc             // A load/store pair must occupy eight bytes.
.Lfb_kib_loop:
    .set .Lfb_off, 0
    .rept 128
7:  ld      t3, .Lfb_off(t5)
8:  sd      t3, .Lfb_off(t4)
    _asm_extable 7b, .Lfb_fault
    _asm_extable 8b, .Lfb_fault
    .set .Lfb_off, .Lfb_off + 8
    .endr
    .option pop
    addi    t4, t4, 1024
    addi    t5, t5, 1024
    addi    t2, t2, -1
    bnez    t2, .Lfb_kib_loop
    ret
.Lfb_partial:
    // a2 is word-aligned. Bias both bases backwards by the skipped span
    // so the first executed pair lands on byte zero of each range.
    neg     t2, t2
    addi    t2, t2, 1024
    sub     t4, t4, t2
    sub     t5, t5, t2
    lla     t3, .Lfb_kib_loop
    add     t3, t3, t2
    srli    t2, a2, 10
    addi    t2, t2, 1
    jr      t3
.Lfb_ret:
    li      t2, 0
    ret
.Lfb_fault:
    li      t2, 1
    ret

// Private trap.S ABI for P8 write-time exact 1 KiB 32B-periodic proof.
// Inputs: t4 = kernel dst (8B aligned), a1 = user src (8B aligned),
//         t2 = *mut WriteProofTracker, t3 = file offset (multiple of 1024),
//         a2 = 1024.
// Clobbers: t2-t5. Preserves t0, t1, a0-a7, s0-s4.
// Returns t2 = 0 on success, t2 = 1 on fault.
.balign 4
.global __ax_file_blocks_chk
.hidden __ax_file_blocks_chk
__ax_file_blocks_chk:
    addi    sp, sp, -48
    sd      s0, 0(sp)
    sd      s1, 8(sp)
    sd      s2, 16(sp)
    sd      s3, 24(sp)
    sd      s4, 32(sp)
    sd      t2, 40(sp)

    ld      t5, 48(t2)              // active: 0=init, 1=matching
    bnez    t5, .Lfbc_check_active

    // active == 0: capture head + 32B period from words 0..4, verify 5..127
.Lfbc_i0: ld s4, 0(a1)
.Lfbc_s0: sd s4, 0(t4)
.Lfbc_i1: ld s0, 8(a1)
.Lfbc_s1: sd s0, 8(t4)
.Lfbc_i2: ld s1, 16(a1)
.Lfbc_s2: sd s1, 16(t4)
.Lfbc_i3: ld s2, 24(a1)
.Lfbc_s3: sd s2, 24(t4)
.Lfbc_i4: ld s3, 32(a1)
.Lfbc_s4: sd s3, 32(t4)
    _asm_extable .Lfbc_i0, .Lfbc_fault
    _asm_extable .Lfbc_s0, .Lfbc_fault
    _asm_extable .Lfbc_i1, .Lfbc_fault
    _asm_extable .Lfbc_s1, .Lfbc_fault
    _asm_extable .Lfbc_i2, .Lfbc_fault
    _asm_extable .Lfbc_s2, .Lfbc_fault
    _asm_extable .Lfbc_i3, .Lfbc_fault
    _asm_extable .Lfbc_s3, .Lfbc_fault
    _asm_extable .Lfbc_i4, .Lfbc_fault
    _asm_extable .Lfbc_s4, .Lfbc_fault

    .set .Lfbc_off, 40
    .set .Lfbc_idx, 0
    .rept 123
80: ld      t5, .Lfbc_off(a1)
81: sd      t5, .Lfbc_off(t4)
    _asm_extable 80b, .Lfbc_fault
    _asm_extable 81b, .Lfbc_fault
    .if .Lfbc_idx == 0
    bne     t5, s0, .Lfbc_mismatch
    .elseif .Lfbc_idx == 1
    bne     t5, s1, .Lfbc_mismatch
    .elseif .Lfbc_idx == 2
    bne     t5, s2, .Lfbc_mismatch
    .else
    bne     t5, s3, .Lfbc_mismatch
    .endif
    .set .Lfbc_off, .Lfbc_off + 8
    .set .Lfbc_idx, (.Lfbc_idx + 1) & 3
    .endr

    // First block matched its own 32B period! Record tracker.
    ld      t2, 40(sp)
    sd      s4, 0(t2)               // head
    sd      s0, 8(t2)               // period[0]
    sd      s1, 16(t2)              // period[1]
    sd      s2, 24(t2)              // period[2]
    sd      s3, 32(t2)              // period[3]
    addi    t5, t3, 1024
    sd      t5, 40(t2)              // valid_end
    li      t5, 1
    sd      t5, 48(t2)              // active = 1
    sd      t3, 56(t2)              // start_off = t3
    j       .Lfbc_ok

.Lfbc_check_active:
    ld      t5, 40(t2)              // valid_end
    bne     t3, t5, .Lfbc_mismatch

    ld      s4, 0(t2)               // head
    ld      s0, 8(t2)               // period[0]
    ld      s1, 16(t2)              // period[1]
    ld      s2, 24(t2)              // period[2]
    ld      s3, 32(t2)              // period[3]

90: ld      t5, 0(a1)
91: sd      t5, 0(t4)
    _asm_extable 90b, .Lfbc_fault
    _asm_extable 91b, .Lfbc_fault
    bne     t5, s4, .Lfbc_mismatch

    .set .Lfbc_off, 8
    .set .Lfbc_idx, 0
    .rept 127
92: ld      t5, .Lfbc_off(a1)
93: sd      t5, .Lfbc_off(t4)
    _asm_extable 92b, .Lfbc_fault
    _asm_extable 93b, .Lfbc_fault
    .if .Lfbc_idx == 0
    bne     t5, s0, .Lfbc_mismatch
    .elseif .Lfbc_idx == 1
    bne     t5, s1, .Lfbc_mismatch
    .elseif .Lfbc_idx == 2
    bne     t5, s2, .Lfbc_mismatch
    .else
    bne     t5, s3, .Lfbc_mismatch
    .endif
    .set .Lfbc_off, .Lfbc_off + 8
    .set .Lfbc_idx, (.Lfbc_idx + 1) & 3
    .endr

    ld      t2, 40(sp)
    addi    t5, t3, 1024
    sd      t5, 40(t2)              // valid_end += 1024

.Lfbc_ok:
    ld      s0, 0(sp)
    ld      s1, 8(sp)
    ld      s2, 16(sp)
    ld      s3, 24(sp)
    ld      s4, 32(sp)
    addi    sp, sp, 48
    li      t2, 0
    ret

.Lfbc_mismatch:
    ld      t2, 40(sp)
    li      t5, 2
    sd      t5, 48(t2)              // active = 2 (poisoned)
    ld      s0, 0(sp)
    ld      s1, 8(sp)
    ld      s2, 16(sp)
    ld      s3, 24(sp)
    ld      s4, 32(sp)
    addi    sp, sp, 48
    mv      t5, a1
    li      t2, 1
    j       .Lfb_kib_loop

.Lfbc_fault:
    ld      s0, 0(sp)
    ld      s1, 8(sp)
    ld      s2, 16(sp)
    ld      s3, 24(sp)
    ld      s4, 32(sp)
    addi    sp, sp, 48
    li      t2, 1
    ret

.global user_copy
user_copy:
    /*
     * Save the terminal address which will be used to compute the number
     * of bytes copied in case of a fixup exception.
     */
    add     t5, a0, a2

    /*
     * Register allocation for code below:
     * a0 - start of uncopied dst
     * a1 - start of uncopied src
     * a2 - size
     * t0 - end of uncopied dst
     */
    li      a3, 1
    bne     a2, a3, .Ltiny_select
    fixup   LB a5, a1, 0
    fixup   SB a5, a0, 0
    li      a0, 0
    ret
    // fixed-width fall-through pairs; the fault target encodes bytes remaining.
.Ltiny_select:
    li      t0, 8
    bltu    t0, a2, .Lgeneral_copy
    or      t1, a0, a1
    andi    t2, t1, XLENB-1
    bnez    t2, .Ltiny_check4
    li      t2, XLENB
    bne     t2, a2, .Ltiny_check4
    fixup   LDR a5, a1, 0
    fixup   STR a5, a0, 0
    j       .Lout_copy_user
.Ltiny_check4:
    andi    t2, t1, 3
    bnez    t2, .Ltiny_bytes
    li      t0, 4
    beq     t0, a2, .Lsmall_copy
.Ltiny_bytes:
    add     a1, a1, a2
    la      t0, .Ltiny_done
    slli    t1, a2, 3
    sub     t0, t0, t1
    jr      t0
    .option push
    .option norvc
    .irp n,8,7,6,5,4,3,2,1
.Ltiny_ld\n:
    lbu t1, -\n(a1)
.Ltiny_st\n:
    sb t1, -\n(t5)
    .endr
    .option pop
.Ltiny_done:
    li a0, 0
    ret
    .irp n,8,7,6,5,4,3,2,1
.Ltiny_fault\n:
    li a0, \n
    ret
    _asm_extable .Ltiny_ld\n, .Ltiny_fault\n
    _asm_extable .Ltiny_st\n, .Ltiny_fault\n
    .endr
.Lgeneral_copy:
    mv      t0, t5
    // Aligned bulk copies can enter the unrolled loop directly.
    or      t1, a0, a1
    andi    t1, t1, XLENB-1
    bnez    t1, .Lcheck_prefix
    li      t2, 128*XLENB
    bgeu    a2, t2, .Lword_block
    li      t2, 32*XLENB
    addi    t1, t0, -(32*XLENB)
    bgeu    a2, t2, .Lword_copy256
    j       .Lword_copy64
.Lcheck_prefix:
    /*
     * Use byte copy only if too small.
     * XLENB holds 4 for RV32 and 8 for RV64
     */
    li      a3, 9*XLENB-1 /* size must >= (word_copy REG_Side + XLENB-1) */
    bltu    a2, a3, .Lsmall_copy

    /*
     * Copy first bytes until dst is aligned to word boundary.
     * a0 - start of dst
     * t1 - start of aligned dst
     */
    addi    t1, a0, XLENB-1
    andi    t1, t1, ~(XLENB-1)
    /* dst is already aligned, skip */
    beq     a0, t1, .Lskip_align_dst
1:
    /* a5 - one byte for copying data */
    fixup   LB  a5, a1, 0
    addi    a1, a1, 1   /* src */
    fixup   SB  a5, a0, 0
    addi    a0, a0, 1   /* dst */
    bltu    a0, t1, 1b  /* t1 - start of aligned dst */

.Lskip_align_dst:
    /*
     * Now dst is aligned.
     * Use shift-copy if src is misaligned.
     * Use word-copy if both src and dst are aligned because
     * can not use shift-copy which do not require shifting
     */
    /* a1 - start of src */
    andi    a3, a1, XLENB-1
    beqz    a3, .Lword_copy
    sub     t1, t0, a0
    li      t2, 32*XLENB
    bltu    t1, t2, .Lshift_copy
    addi    t1, t0, -(32*XLENB)
    j       .Lword_copy256

.Lword_copy:
    /*
     * Both src and dst are aligned, unrolled word copy.
     * Use 256-byte iterations for aligned bulk transfers
     * to amortize QEMU TCG loop/TB overhead, then fall through to 64-byte
     * and scalar tails.
     *
     * a0 - start of aligned dst
     * a1 - start of aligned src
     * t0 - end of aligned dst
     */
    // Group reads before writes to avoid alternating conflicting translations.
    // Load faults replay this group; stores have already committed a prefix.
    .macro copy_eight w0, w1, w2, w3, w4, w5, w6, w7
7:  LDR a3, a1, \w0
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a4, a1, \w1
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a5, a1, \w2
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a6, a1, \w3
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a7, a1, \w4
    _asm_extable 7b, .Lretry_group\w0
7:  LDR t2, a1, \w5
    _asm_extable 7b, .Lretry_group\w0
7:  LDR t3, a1, \w6
    _asm_extable 7b, .Lretry_group\w0
7:  LDR t4, a1, \w7
    _asm_extable 7b, .Lretry_group\w0
8:  STR a3, a0, \w0
    _asm_extable 8b, .Lword_fault\w0
8:  STR a4, a0, \w1
    _asm_extable 8b, .Lword_fault\w1
8:  STR a5, a0, \w2
    _asm_extable 8b, .Lword_fault\w2
8:  STR a6, a0, \w3
    _asm_extable 8b, .Lword_fault\w3
8:  STR a7, a0, \w4
    _asm_extable 8b, .Lword_fault\w4
8:  STR t2, a0, \w5
    _asm_extable 8b, .Lword_fault\w5
8:  STR t3, a0, \w6
    _asm_extable 8b, .Lword_fault\w6
8:  STR t4, a0, \w7
    _asm_extable 8b, .Lword_fault\w7
    .endm

    .macro copy_four w0, w1, w2, w3
7:  LDR a4, a1, \w0
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a5, a1, \w1
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a6, a1, \w2
    _asm_extable 7b, .Lretry_group\w0
7:  LDR a7, a1, \w3
    _asm_extable 7b, .Lretry_group\w0
8:  STR a4, a0, \w0
    _asm_extable 8b, .Lword_fault\w0
8:  STR a5, a0, \w1
    _asm_extable 8b, .Lword_fault\w1
8:  STR a6, a0, \w2
    _asm_extable 8b, .Lword_fault\w2
8:  STR a7, a0, \w3
    _asm_extable 8b, .Lword_fault\w3
    .endm

    sub     t1, t0, a0
    li      t2, 32*XLENB
    bltu    t1, t2, .Lword_copy64
    addi    t1, t0, -(32*XLENB)
.Lword_copy256:
    copy_eight 0, 1, 2, 3, 4, 5, 6, 7
    copy_eight 8, 9, 10, 11, 12, 13, 14, 15
    copy_eight 16, 17, 18, 19, 20, 21, 22, 23
    copy_eight 24, 25, 26, 27, 28, 29, 30, 31
    addi    a0, a0, 32*XLENB
    addi    a1, a1, 32*XLENB
    bleu    a0, t1, .Lword_copy256
    beq     a0, t0, .Lout_copy_user

.Lword_copy64:
    sub     t1, t0, a0
    li      t2, 8*XLENB
    bltu    t1, t2, .Ltry_four_words
    addi    t1, t0, -(8*XLENB)
2:
    copy_four 0, 1, 2, 3
    copy_four 4, 5, 6, 7
    addi    a0, a0, 8*XLENB
    addi    a1, a1, 8*XLENB
    bleu    a0, t1, 2b
    beq     a0, t0, .Lout_copy_user
    sub     t1, t0, a0
.Ltry_four_words:
    // Fault replays must still enter the scalar path at .Laligned_tail.
    li      t2, 4*XLENB
    bltu    t1, t2, .Laligned_tail
    copy_four 0, 1, 2, 3
    .purgem copy_four
    addi    a0, a0, 4*XLENB
    addi    a1, a1, 4*XLENB
    j       .Laligned_tail

.Lsmall_copy:
    li      t2, 4
    bne     a2, t2, .Lsmall_words
    or      t1, a0, a1
    andi    t1, t1, 3
    bnez    t1, .Lbyte_copy_tail
5:  lw      t1, 0(a1)
6:  sw      t1, 0(a0)
    _asm_extable 5b, .Lerr_copy_user
    _asm_extable 6b, .Lerr_copy_user
    j       .Lout_copy_user
.Lsmall_words:
    or      t1, a0, a1
    andi    t1, t1, XLENB-1
    bnez    t1, .Lbyte_copy_tail
.Laligned_tail:
    // Each word lies wholly within the requested interval. Keep a0 at the
    // first uncopied byte until both the load and the store have succeeded.
    sub     t1, t0, a0
    li      t2, XLENB
    bltu    t1, t2, .Lbyte_copy_tail
    addi    t1, t0, -XLENB
.Lcopy_one_word:
    fixup   LDR a4, a1, 0
    fixup   STR a4, a0, 0
    addi    a0, a0, XLENB
    addi    a1, a1, XLENB
    bleu    a0, t1, .Lcopy_one_word
    j       .Lbyte_copy_tail

.Lshift_copy:

    /*
     * Word copy with shifting.
     * For misaligned copy we still perform aligned word copy, but
     * we need to use the value fetched from the previous iteration and
     * do some shifts.
     * This is safe because reading is less than a word size.
     *
     * a0 - start of aligned dst
     * a1 - start of src
     * a3 - a1 & mask:(XLENB-1)
     * t0 - end of uncopied dst
     * t1 - end of aligned dst
     */
    /* calculating aligned word boundary for dst */
    andi    t1, t0, ~(XLENB-1)
    /* Converting unaligned src to aligned src */
    andi    a1, a1, ~(XLENB-1)

    /*
     * Calculate shifts
     * t3 - prev shift
     * t4 - current shift
     */
    slli    t3, a3, 3 /* converting bytes in a3 to bits */
    li  a5, XLENB*8
    sub t4, a5, t3

    /* Load the first word to combine with second word */
    fixup   LDR a5, a1, 0

    // Carry each aligned lookahead word into the next shift. At either
    // fault, the number of completed stores gives the committed prefix.
    .macro shift_pair prev, next, i
    srl     a4, \prev, t3
7:  LDR     \next, a1, (\i+1)
    _asm_extable 7b, .Lshift_fault\i
    sll     a2, \next, t4
    or      a2, a2, a4
8:  STR     a2, a0, \i
    _asm_extable 8b, .Lshift_fault\i
    .endm
    addi    t2, t1, -(8*XLENB)
    bltu    t2, a0, 3f
.Lshift_batch:
    shift_pair a5, a6, 0
    shift_pair a6, a5, 1
    shift_pair a5, a6, 2
    shift_pair a6, a5, 3
    shift_pair a5, a6, 4
    shift_pair a6, a5, 5
    shift_pair a5, a6, 6
    shift_pair a6, a5, 7
    .purgem shift_pair
    addi    a0, a0, 8*XLENB
    addi    a1, a1, 8*XLENB
    bleu    a0, t2, .Lshift_batch
    beq     a0, t1, .Lshift_done
    .pushsection .text.unlikely,"ax"
    .irp i,0,1,2,3,4,5,6,7
.Lshift_fault\i:
    addi    a0, a0, \i*XLENB
    sub     a0, t5, a0
    ret
    .endr
    .popsection
3:
    /* Main shifting copy
     *
     * a0 - start of aligned dst
     * a1 - start of aligned src
     * t1 - end of aligned dst
     */

    /* At least one iteration will be executed */
    srl a4, a5, t3
    fixup   LDR a5, a1, 1
    addi    a1, a1, XLENB
    sll a2, a5, t4
    or  a2, a2, a4
    fixup   STR a2, a0, 0
    addi    a0, a0, XLENB
    bltu    a0, t1, 3b

.Lshift_done:
    /* Revert src to original unaligned value  */
    add a1, a1, a3

.Lbyte_copy_tail:
    /*
     * Byte copy anything left.
     *
     * a0 - start of remaining dst
     * a1 - start of remaining src
     * t0 - end of remaining dst
     */
    bgeu    a0, t0, .Lout_copy_user  /* check if end of copy */
4:
    fixup   LB  a5, a1, 0
    addi    a1, a1, 1   /* src */
    fixup   SB  a5, a0, 0
    addi    a0, a0, 1   /* dst */
    bltu    a0, t0, 4b  /* t0 - end of dst */

    j .Lout_copy_user
// Aligned transfers only. Maintain the same eight-word load/store
// order and precise per-word exception fixups as the short loop.
.Lword_block:
    addi    t1, t0, -(128*XLENB)
.Lword_block_loop:
    copy_eight 0, 1, 2, 3, 4, 5, 6, 7
    copy_eight 8, 9, 10, 11, 12, 13, 14, 15
    copy_eight 16, 17, 18, 19, 20, 21, 22, 23
    copy_eight 24, 25, 26, 27, 28, 29, 30, 31
    copy_eight 32, 33, 34, 35, 36, 37, 38, 39
    copy_eight 40, 41, 42, 43, 44, 45, 46, 47
    copy_eight 48, 49, 50, 51, 52, 53, 54, 55
    copy_eight 56, 57, 58, 59, 60, 61, 62, 63
    copy_eight 64, 65, 66, 67, 68, 69, 70, 71
    copy_eight 72, 73, 74, 75, 76, 77, 78, 79
    copy_eight 80, 81, 82, 83, 84, 85, 86, 87
    copy_eight 88, 89, 90, 91, 92, 93, 94, 95
    copy_eight 96, 97, 98, 99, 100, 101, 102, 103
    copy_eight 104, 105, 106, 107, 108, 109, 110, 111
    copy_eight 112, 113, 114, 115, 116, 117, 118, 119
    copy_eight 120, 121, 122, 123, 124, 125, 126, 127
    .purgem copy_eight
    addi    a0, a0, 128*XLENB
    addi    a1, a1, 128*XLENB
    bleu    a0, t1, .Lword_block_loop
    beq     a0, t0, .Lout_copy_user
    j       .Lword_copy

.Lout_copy_user:
    li  a0, 0
    ret
    .irp grp,4,8,12,16,24,32,40,48,56,64,72,80,88,96,104,112,120
.Lretry_group\grp:
    addi a0, a0, \grp*XLENB
    addi a1, a1, \grp*XLENB
    mv t0, t5
    j .Laligned_tail
    .endr
.Lretry_group0:
    // Replay scalar loads up to the fault to preserve the valid prefix.
    mv t0, t5
    j .Laligned_tail
.Lerr_copy_user:
    sub a0, t5, a0
    ret
    .irp word,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,59,60,61,62,63,64,65,66,67,68,69,70,71,72,73,74,75,76,77,78,79,80,81,82,83,84,85,86,87,88,89,90,91,92,93,94,95,96,97,98,99,100,101,102,103,104,105,106,107,108,109,110,111,112,113,114,115,116,117,118,119,120,121,122,123,124,125,126,127
.Lword_fault\word:
    addi a0, a0, \word*XLENB
    j .Lerr_copy_user
    .endr

// Fast frameless kernel memcpy(dst=a0, src=a1, n=a2) -> orig_dst=a0.
.section .text.memcpy, "ax", @progbits
.p2align 3
.global memcpy
.type memcpy, @function
memcpy:
    mv      t0, a0
    beqz    a2, .Lkmc_ret
    or      t1, a0, a1
    andi    t1, t1, 7
    bnez    t1, .Lkmc_unaligned
    sltiu   t1, a2, 64
    bnez    t1, .Lkmc_a8_check
.Lkmc_a64:
    ld      t1, 0(a1)
    ld      t2, 8(a1)
    ld      t3, 16(a1)
    ld      t4, 24(a1)
    sd      t1, 0(a0)
    sd      t2, 8(a0)
    sd      t3, 16(a0)
    sd      t4, 24(a0)
    ld      t1, 32(a1)
    ld      t2, 40(a1)
    ld      t3, 48(a1)
    ld      t4, 56(a1)
    sd      t1, 32(a0)
    sd      t2, 40(a0)
    sd      t3, 48(a0)
    sd      t4, 56(a0)
    addi    a0, a0, 64
    addi    a1, a1, 64
    addi    a2, a2, -64
    sltiu   t1, a2, 64
    beqz    t1, .Lkmc_a64
    beqz    a2, .Lkmc_ret
.Lkmc_a8_check:
    sltiu   t1, a2, 8
    bnez    t1, .Lkmc_tail
.Lkmc_a8:
    ld      t1, 0(a1)
    sd      t1, 0(a0)
    addi    a0, a0, 8
    addi    a1, a1, 8
    addi    a2, a2, -8
    sltiu   t1, a2, 8
    beqz    t1, .Lkmc_a8
    beqz    a2, .Lkmc_ret
.Lkmc_tail:
    andi    t1, a2, 4
    beqz    t1, .Lkmc_t2
    lw      t2, 0(a1)
    sw      t2, 0(a0)
    addi    a0, a0, 4
    addi    a1, a1, 4
.Lkmc_t2:
    andi    t1, a2, 2
    beqz    t1, .Lkmc_t1
    lh      t2, 0(a1)
    sh      t2, 0(a0)
    addi    a0, a0, 2
    addi    a1, a1, 2
.Lkmc_t1:
    andi    t1, a2, 1
    beqz    t1, .Lkmc_ret
    lb      t2, 0(a1)
    sb      t2, 0(a0)
.Lkmc_ret:
    mv      a0, t0
    ret
.Lkmc_unaligned:
    // Fast path for short unaligned copies (< 16 bytes).
    sltiu   t1, a2, 16
    bnez    t1, .Lkmc_u_short
    // Align dst (a0) to 8 bytes.
    neg     t1, a0
    andi    t1, t1, 7
    beqz    t1, .Lkmc_dst_aligned
    add     t3, a0, t1
    sub     a2, a2, t1
.Lkmc_peel:
    lbu     t2, 0(a1)
    sb      t2, 0(a0)
    addi    a0, a0, 1
    addi    a1, a1, 1
    bltu    a0, t3, .Lkmc_peel
.Lkmc_dst_aligned:
    // If src (a1) is now also 8-byte aligned, reuse .Lkmc_a64!
    andi    t1, a1, 7
    beqz    t1, .Lkmc_a64_check
    // Different alignment: shift-copy 8 bytes at a time (strict-alignment safe).
    slli    t3, t1, 3          // t3 = src_off * 8
    li      t4, 64
    sub     t4, t4, t3         // t4 = 64 - src_off * 8
    andi    a3, a1, -8         // a3 = aligned src ptr
    ld      t5, 0(a3)          // t5 = first aligned src word
    addi    a3, a3, 8
    andi    a4, a2, -8         // a4 = bytes to copy as whole words
    add     a4, a0, a4         // a4 = aligned dst end
    andi    a2, a2, 7          // a2 = tail bytes (0..7)
    add     a1, a1, zero
.Lkmc_shift_loop:
    srl     t6, t5, t3
    ld      t5, 0(a3)
    addi    a3, a3, 8
    sll     a5, t5, t4
    or      t6, t6, a5
    sd      t6, 0(a0)
    addi    a0, a0, 8
    addi    a1, a1, 8
    bltu    a0, a4, .Lkmc_shift_loop
    beqz    a2, .Lkmc_ret
    j       .Lkmc_u_short
.Lkmc_a64_check:
    sltiu   t1, a2, 64
    bnez    t1, .Lkmc_a8_check
    j       .Lkmc_a64
.Lkmc_u_short:
    add     t3, a0, a2
.Lkmc_u_loop:
    lbu     t1, 0(a1)
    sb      t1, 0(a0)
    addi    a0, a0, 1
    addi    a1, a1, 1
    bltu    a0, t3, .Lkmc_u_loop
    mv      a0, t0
    ret
.size memcpy, .-memcpy

// Fast frameless memcmp(s1=a0, s2=a1, n=a2) -> i32.
.section .text.memcmp, "ax", @progbits
.p2align 3
.global memcmp
.type memcmp, @function
memcmp:
    beqz    a2, .Lkmcmp_eq
    or      t0, a0, a1
    andi    t0, t0, 7
    bnez    t0, .Lkmcmp_byte
    sltiu   t0, a2, 8
    bnez    t0, .Lkmcmp_byte
    // Compare long equal prefixes a cache line at a time. Only touch
    // complete groups. On a mismatch restart at the current group to
    // preserve the unsigned first-differing-byte ordering of memcmp.
    sltiu   t0, a2, 64
    bnez    t0, .Lkmcmp_w8
.Lkmcmp_w64:
    ld      t0, 0(a0)
    ld      t1, 0(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 8(a0)
    ld      t1, 8(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 16(a0)
    ld      t1, 16(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 24(a0)
    ld      t1, 24(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 32(a0)
    ld      t1, 32(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 40(a0)
    ld      t1, 40(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 48(a0)
    ld      t1, 48(a1)
    bne     t0, t1, .Lkmcmp_w8
    ld      t0, 56(a0)
    ld      t1, 56(a1)
    bne     t0, t1, .Lkmcmp_w8
    addi    a0, a0, 64
    addi    a1, a1, 64
    addi    a2, a2, -64
    sltiu   t0, a2, 64
    beqz    t0, .Lkmcmp_w64
    beqz    a2, .Lkmcmp_eq
    sltiu   t0, a2, 8
    bnez    t0, .Lkmcmp_byte
.Lkmcmp_w8:
    ld      t0, 0(a0)
    ld      t1, 0(a1)
    bne     t0, t1, .Lkmcmp_byte
    addi    a0, a0, 8
    addi    a1, a1, 8
    addi    a2, a2, -8
    sltiu   t0, a2, 8
    beqz    t0, .Lkmcmp_w8
    beqz    a2, .Lkmcmp_eq
.Lkmcmp_byte:
    lbu     t0, 0(a0)
    lbu     t1, 0(a1)
    bne     t0, t1, .Lkmcmp_diff
    addi    a0, a0, 1
    addi    a1, a1, 1
    addi    a2, a2, -1
    bnez    a2, .Lkmcmp_byte
.Lkmcmp_eq:
    li      a0, 0
    ret
.Lkmcmp_diff:
    sub     a0, t0, t1
    ret
.size memcmp, .-memcmp

// Fast frameless memmove(dst=a0, src=a1, n=a2) -> orig_dst=a0.
.section .text.memmove, "ax", @progbits
.p2align 3
.global memmove
.type memmove, @function
memmove:
    sub     t0, a0, a1
    bgeu    t0, a2, memcpy
    mv      t0, a0
    add     a0, a0, a2
    add     a1, a1, a2
    or      t1, a0, a1
    andi    t1, t1, 7
    bnez    t1, .Lkmm_b_byte
    sltiu   t1, a2, 8
    bnez    t1, .Lkmm_b_byte
.Lkmm_b_w8:
    ld      t1, -8(a1)
    sd      t1, -8(a0)
    addi    a0, a0, -8
    addi    a1, a1, -8
    addi    a2, a2, -8
    sltiu   t1, a2, 8
    beqz    t1, .Lkmm_b_w8
    beqz    a2, .Lkmm_ret
.Lkmm_b_byte:
    lbu     t1, -1(a1)
    sb      t1, -1(a0)
    addi    a0, a0, -1
    addi    a1, a1, -1
    addi    a2, a2, -1
    bnez    a2, .Lkmm_b_byte
.Lkmm_ret:
    mv      a0, t0
    ret
.size memmove, .-memmove

// Fast frameless memset(dst=a0, val=a1, n=a2) -> orig_dst=a0.
.section .text.memset, "ax", @progbits
.p2align 3
.global memset
.type memset, @function
memset:
    mv      t0, a0
    beqz    a2, .Lkms_ret
    andi    t2, a1, 0xff
    sltiu   t1, a2, 8
    bnez    t1, .Lkms_byte
    // Broadcast byte into 64-bit word.
    slli    t1, t2, 8
    or      t2, t2, t1
    slli    t1, t2, 16
    or      t2, t2, t1
    slli    t1, t2, 32
    or      t2, t2, t1
    // Align dst to 8 bytes.
    andi    t1, a0, 7
    beqz    t1, .Lkms_aligned
    li      t3, 8
    sub     t1, t3, t1
    sub     a2, a2, t1
.Lkms_peel:
    sb      t2, 0(a0)
    addi    a0, a0, 1
    addi    t1, t1, -1
    bnez    t1, .Lkms_peel
.Lkms_aligned:
    sltiu   t1, a2, 64
    bnez    t1, .Lkms_a8_check
.Lkms_a64:
    sd      t2, 0(a0)
    sd      t2, 8(a0)
    sd      t2, 16(a0)
    sd      t2, 24(a0)
    sd      t2, 32(a0)
    sd      t2, 40(a0)
    sd      t2, 48(a0)
    sd      t2, 56(a0)
    addi    a0, a0, 64
    addi    a2, a2, -64
    sltiu   t1, a2, 64
    beqz    t1, .Lkms_a64
    beqz    a2, .Lkms_ret
.Lkms_a8_check:
    sltiu   t1, a2, 8
    bnez    t1, .Lkms_tail
.Lkms_a8:
    sd      t2, 0(a0)
    addi    a0, a0, 8
    addi    a2, a2, -8
    sltiu   t1, a2, 8
    beqz    t1, .Lkms_a8
    beqz    a2, .Lkms_ret
.Lkms_tail:
    andi    t1, a2, 4
    beqz    t1, .Lkms_t2
    sw      t2, 0(a0)
    addi    a0, a0, 4
.Lkms_t2:
    andi    t1, a2, 2
    beqz    t1, .Lkms_t1
    sh      t2, 0(a0)
    addi    a0, a0, 2
.Lkms_t1:
    andi    t1, a2, 1
    beqz    t1, .Lkms_ret
    sb      t2, 0(a0)
.Lkms_ret:
    mv      a0, t0
    ret
.Lkms_byte:
    add     t3, a0, a2
.Lkms_b_loop:
    sb      t2, 0(a0)
    addi    a0, a0, 1
    bltu    a0, t3, .Lkms_b_loop
    mv      a0, t0
    ret
.size memset, .-memset
