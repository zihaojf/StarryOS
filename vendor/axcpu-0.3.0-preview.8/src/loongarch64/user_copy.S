.section .text
.global user_copy
user_copy:
    addi.d  $t1, $zero, 1
    bne     $a2, $t1, .Lselect_copy
.Lsingle_load:
    ld.b    $t0, $a1, 0
.Lsingle_store:
    st.b    $t0, $a0, 0
    move    $a0, $zero
    jr      $ra
    _asm_extable .Lsingle_load, .Ltiny_fault1
    _asm_extable .Lsingle_store, .Ltiny_fault1
.Lselect_copy:
	or	$t3, $a0, $a1
	andi	$t1, $t3, 7
	sltui	$t2, $a2, 256
	or	$t1, $t1, $t2
	beqz	$t1, .Lvector_aligned
	beqz	$a2, 3f
	sltui	$t1, $a2, 8
	bnez	$t1, .Ltiny_bytes

	or	$t1, $a0, $a1
	andi	$t1, $t1, 7
	bnez	$t1, .Lunaligned

	// Group 4 loads before 4 stores to reduce translation thrashing and
	// amortize TCG loop overhead on 256-byte bulk transfers.
	.macro copy_four base
.Lload4_0_\@:
	ld.d	$t0, $a1, \base
.Lload4_1_\@:
	ld.d	$t1, $a1, (\base+8)
.Lload4_2_\@:
	ld.d	$t2, $a1, (\base+16)
.Lload4_3_\@:
	ld.d	$t3, $a1, (\base+24)
.Lstore4_0_\@:
	st.d	$t0, $a0, \base
.Lstore4_1_\@:
	st.d	$t1, $a0, (\base+8)
.Lstore4_2_\@:
	st.d	$t2, $a0, (\base+16)
.Lstore4_3_\@:
	st.d	$t3, $a0, (\base+24)
	_asm_extable .Lload4_0_\@, .Lretry_g\base
	_asm_extable .Lload4_1_\@, .Lretry_g\base
	_asm_extable .Lload4_2_\@, .Lretry_g\base
	_asm_extable .Lload4_3_\@, .Lretry_g\base
	_asm_extable .Lstore4_0_\@, .Lfault4_0_\@
	_asm_extable .Lstore4_1_\@, .Lfault4_1_\@
	_asm_extable .Lstore4_2_\@, .Lfault4_2_\@
	_asm_extable .Lstore4_3_\@, .Lfault4_3_\@
	.pushsection .text.unlikely,"ax"
.Lfault4_0_\@:
	addi.d	$a0, $a2, -\base
	jr	$ra
.Lfault4_1_\@:
	addi.d	$a0, $a2, -(\base+8)
	jr	$ra
.Lfault4_2_\@:
	addi.d	$a0, $a2, -(\base+16)
	jr	$ra
.Lfault4_3_\@:
	addi.d	$a0, $a2, -(\base+24)
	jr	$ra
	.popsection
	.endm

.Laligned:
	sltui	$t4, $a2, 256
	bnez	$t4, .Laligned64
	sltui	$t4, $a2, 512
	bnez	$t4, .Lbulk256
	// Use LASX (256-bit) or LSX (128-bit) vector loads/stores when available
	// to cut guest instructions and QEMU TCG softmmu TLB probes by 2x-4x.
	// Only borrow the vector registers while IRQs are already masked.
	// A fault in this interval restores the registers and retries the
	// uncopied suffix with scalar instructions before entering the VM.
	csrrd	$t4, 0
	andi	$t4, $t4, 4
	bnez	$t4, .Lbulk256
	or	$t3, $a0, $a1
	andi	$t5, $t3, 15
	bnez	$t5, .Lbulk256
	li.w	$t4, 2
	cpucfg	$t4, $t4
	andi	$t5, $t3, 31
	bnez	$t5, .Lcheck_lsx
	andi	$t5, $t4, 0x80
	bnez	$t5, .Llasx_copy
.Lcheck_lsx:
	andi	$t5, $t4, 0x40
	bnez	$t5, .Llsx_copy
.Lbulk256:
	.irp base,0,32,64,96,128,160,192,224
	copy_four \base
	.endr
	addi.d	$a0, $a0, 256
	addi.d	$a1, $a1, 256
	addi.d	$a2, $a2, -256
	sltui	$t4, $a2, 256
	beqz	$t4, .Lbulk256
	beqz	$a2, 3f
	b	.Laligned64

.Lvector_aligned:
	csrrd	$t4, 0
	andi	$t4, $t4, 4
	bnez	$t4, .Lbulk256
	li.w	$t4, 2
	cpucfg	$t4, $t4
	andi	$t5, $t4, 0x80
	beqz	$t5, .Lcheck_lsx
.global __user_vec_begin
__user_vec_begin:
.Llasx_copy:
	csrrd	$t6, 0x2
	ori	$t7, $t6, 0x7
	beq	$t6, $t7, 10f
	csrwr	$t7, 0x2
10:
	addi.d	$sp, $sp, -128
	xvst	$xr0, $sp, 0
	xvst	$xr1, $sp, 32
	xvst	$xr2, $sp, 64
	xvst	$xr3, $sp, 96
	// Amortize loop control for long copies. Each group keeps the same
	// four loads followed by four stores. On a load fault replay the
	// group, on a store fault resume at the first uncommitted vector.
	sltui	$t4, $a2, 1024
	bnez	$t4, .Llasx_loop
.Llasx_large:
	.irp grp,0,128,256,384,512,640,768,896
.Llasx_large_ld0_\grp:
	xvld	$xr0, $a1, \grp
.Llasx_large_ld1_\grp:
	xvld	$xr1, $a1, (\grp+32)
.Llasx_large_ld2_\grp:
	xvld	$xr2, $a1, (\grp+64)
.Llasx_large_ld3_\grp:
	xvld	$xr3, $a1, (\grp+96)
.Llasx_large_st0_\grp:
	xvst	$xr0, $a0, \grp
.Llasx_large_st1_\grp:
	xvst	$xr1, $a0, (\grp+32)
.Llasx_large_st2_\grp:
	xvst	$xr2, $a0, (\grp+64)
.Llasx_large_st3_\grp:
	xvst	$xr3, $a0, (\grp+96)
	_asm_extable .Llasx_large_ld0_\grp, .Llasx_large_fault_\grp
	_asm_extable .Llasx_large_ld1_\grp, .Llasx_large_fault_\grp
	_asm_extable .Llasx_large_ld2_\grp, .Llasx_large_fault_\grp
	_asm_extable .Llasx_large_ld3_\grp, .Llasx_large_fault_\grp
	_asm_extable .Llasx_large_st0_\grp, .Llasx_large_fault_\grp
	_asm_extable .Llasx_large_st1_\grp, .Llasx_large_one_\grp
	_asm_extable .Llasx_large_st2_\grp, .Llasx_large_two_\grp
	_asm_extable .Llasx_large_st3_\grp, .Llasx_large_three_\grp
	.endr
	addi.d	$a0, $a0, 1024
	addi.d	$a1, $a1, 1024
	addi.d	$a2, $a2, -1024
	sltui	$t4, $a2, 1024
	beqz	$t4, .Llasx_large
	sltui	$t4, $a2, 256
	bnez	$t4, .Llasx_tail
.Llasx_loop:
.Llasx_ld0:
	xvld	$xr0, $a1, 0
.Llasx_ld1:
	xvld	$xr1, $a1, 32
.Llasx_ld2:
	xvld	$xr2, $a1, 64
.Llasx_ld3:
	xvld	$xr3, $a1, 96
.Llasx_st0:
	xvst	$xr0, $a0, 0
.Llasx_st1:
	xvst	$xr1, $a0, 32
.Llasx_st2:
	xvst	$xr2, $a0, 64
.Llasx_st3:
	xvst	$xr3, $a0, 96
.Llasx_ld4:
	xvld	$xr0, $a1, 128
.Llasx_ld5:
	xvld	$xr1, $a1, 160
.Llasx_ld6:
	xvld	$xr2, $a1, 192
.Llasx_ld7:
	xvld	$xr3, $a1, 224
.Llasx_st4:
	xvst	$xr0, $a0, 128
.Llasx_st5:
	xvst	$xr1, $a0, 160
.Llasx_st6:
	xvst	$xr2, $a0, 192
.Llasx_st7:
	xvst	$xr3, $a0, 224
	addi.d	$a0, $a0, 256
	addi.d	$a1, $a1, 256
	addi.d	$a2, $a2, -256
	sltui	$t4, $a2, 256
	beqz	$t4, .Llasx_loop
.Llasx_tail:
	// The complete LASX blocks use the same instructions regardless of
	// alignment. Finish 128/64/32/16 byte tails before restoring the
	// borrowed registers, with a fixup at the first uncopied vector.
	beqz	$a2, .Llasx_done
	.irp n,128,64,32,16
	andi	$t4, $a2, \n
	beqz	$t4, .Ltail_next\n
	.irp off,0,32,64,96
	.if \off < \n
.Ltail_load\n\()_\off:
	.if \n == 16
	vld	$vr0, $a1, \off
	.else
	xvld	$xr0, $a1, \off
	.endif
.Ltail_store\n\()_\off:
	.if \n == 16
	vst	$vr0, $a0, \off
	.else
	xvst	$xr0, $a0, \off
	.endif
	_asm_extable .Ltail_load\n\()_\off, .Llasx_fault_\off
	_asm_extable .Ltail_store\n\()_\off, .Llasx_fault_\off
	.endif
	.endr
	addi.d	$a0, $a0, \n
	addi.d	$a1, $a1, \n
	addi.d	$a2, $a2, -\n
.Ltail_next\n:
	.endr
.Llasx_done:
	xvld	$xr0, $sp, 0
	xvld	$xr1, $sp, 32
	xvld	$xr2, $sp, 64
	xvld	$xr3, $sp, 96
	addi.d	$sp, $sp, 128
	ori	$t7, $t6, 0x7
	beq	$t6, $t7, 11f
	csrwr	$t6, 0x2
11:
	beqz	$a2, 3f
.Llasx_scalar:
	or	$t4, $a0, $a1
	andi	$t4, $t4, 7
	bnez	$t4, .Lunaligned_small
	b	.Laligned8

	_asm_extable .Llasx_ld0, .Llasx_fault_0
	_asm_extable .Llasx_ld1, .Llasx_fault_0
	_asm_extable .Llasx_ld2, .Llasx_fault_0
	_asm_extable .Llasx_ld3, .Llasx_fault_0
	_asm_extable .Llasx_st0, .Llasx_fault_0
	_asm_extable .Llasx_st1, .Llasx_fault_32
	_asm_extable .Llasx_st2, .Llasx_fault_64
	_asm_extable .Llasx_st3, .Llasx_fault_96
	_asm_extable .Llasx_ld4, .Llasx_fault_128
	_asm_extable .Llasx_ld5, .Llasx_fault_128
	_asm_extable .Llasx_ld6, .Llasx_fault_128
	_asm_extable .Llasx_ld7, .Llasx_fault_128
	_asm_extable .Llasx_st4, .Llasx_fault_128
	_asm_extable .Llasx_st5, .Llasx_fault_160
	_asm_extable .Llasx_st6, .Llasx_fault_192
	_asm_extable .Llasx_st7, .Llasx_fault_224

.Llsx_copy:
	csrrd	$t6, 0x2
	ori	$t7, $t6, 0x3
	beq	$t6, $t7, 12f
	csrwr	$t7, 0x2
12:
	addi.d	$sp, $sp, -64
	vst	$vr0, $sp, 0
	vst	$vr1, $sp, 16
	vst	$vr2, $sp, 32
	vst	$vr3, $sp, 48
.Llsx_loop:
	.irp grp,0,64,128,192
.Llsx_ld0_\grp:
	vld	$vr0, $a1, \grp
.Llsx_ld1_\grp:
	vld	$vr1, $a1, (\grp+16)
.Llsx_ld2_\grp:
	vld	$vr2, $a1, (\grp+32)
.Llsx_ld3_\grp:
	vld	$vr3, $a1, (\grp+48)
.Llsx_st0_\grp:
	vst	$vr0, $a0, \grp
.Llsx_st1_\grp:
	vst	$vr1, $a0, (\grp+16)
.Llsx_st2_\grp:
	vst	$vr2, $a0, (\grp+32)
.Llsx_st3_\grp:
	vst	$vr3, $a0, (\grp+48)
	_asm_extable .Llsx_ld0_\grp, .Llsx_fault_\grp
	_asm_extable .Llsx_ld1_\grp, .Llsx_fault_\grp
	_asm_extable .Llsx_ld2_\grp, .Llsx_fault_\grp
	_asm_extable .Llsx_ld3_\grp, .Llsx_fault_\grp
	_asm_extable .Llsx_st0_\grp, .Llsx_fault_\grp
	_asm_extable .Llsx_st1_\grp, .Llsx_partial1_\grp
	_asm_extable .Llsx_st2_\grp, .Llsx_partial2_\grp
	_asm_extable .Llsx_st3_\grp, .Llsx_partial3_\grp
	.endr
	addi.d	$a0, $a0, 256
	addi.d	$a1, $a1, 256
	addi.d	$a2, $a2, -256
	sltui	$t4, $a2, 256
	beqz	$t4, .Llsx_loop
	vld	$vr0, $sp, 0
	vld	$vr1, $sp, 16
	vld	$vr2, $sp, 32
	vld	$vr3, $sp, 48
	addi.d	$sp, $sp, 64
	ori	$t7, $t6, 0x3
	beq	$t6, $t7, 13f
	csrwr	$t6, 0x2
13:
	beqz	$a2, 3f
	// Finish LSX-only copies here. The next text symbol requires LASX and the trap ABI.
	b	.Laligned64

	.pushsection .text.unlikely,"ax"
	.irp grp,0,128,256,384,512,640,768,896
.Llasx_large_three_\grp:
	addi.d	$a0, $a0, 32
	addi.d	$a1, $a1, 32
	addi.d	$a2, $a2, -32
.Llasx_large_two_\grp:
	addi.d	$a0, $a0, 32
	addi.d	$a1, $a1, 32
	addi.d	$a2, $a2, -32
.Llasx_large_one_\grp:
	addi.d	$a0, $a0, 32
	addi.d	$a1, $a1, 32
	addi.d	$a2, $a2, -32
.Llasx_large_fault_\grp:
	.if \grp != 0
	addi.d	$a0, $a0, \grp
	addi.d	$a1, $a1, \grp
	addi.d	$a2, $a2, -\grp
	.endif
	b	.Llasx_fault_restore
	.endr

	.irp off,0,32,64,96,128,160,192,224
.Llasx_fault_\off:
	.if \off != 0
	addi.d	$a0, $a0, \off
	addi.d	$a1, $a1, \off
	addi.d	$a2, $a2, -\off
	.endif
	b	.Llasx_fault_restore
	.endr
.Llasx_fault_restore:
	xvld	$xr0, $sp, 0
	xvld	$xr1, $sp, 32
	xvld	$xr2, $sp, 64
	xvld	$xr3, $sp, 96
	addi.d	$sp, $sp, 128
	ori	$t7, $t6, 0x7
	beq	$t6, $t7, .Llasx_scalar
	csrwr	$t6, 0x2
	b	.Llasx_scalar

	.irp off,0,64,128,192
.Llsx_partial3_\off:
	addi.d	$a0, $a0, 16
	addi.d	$a1, $a1, 16
	addi.d	$a2, $a2, -16
.Llsx_partial2_\off:
	addi.d	$a0, $a0, 16
	addi.d	$a1, $a1, 16
	addi.d	$a2, $a2, -16
.Llsx_partial1_\off:
	addi.d	$a0, $a0, 16
	addi.d	$a1, $a1, 16
	addi.d	$a2, $a2, -16
.Llsx_fault_\off:
	.if \off != 0
	addi.d	$a0, $a0, \off
	addi.d	$a1, $a1, \off
	addi.d	$a2, $a2, -\off
	.endif
	b	.Llsx_fault_restore
	.endr
.Llsx_fault_restore:
	vld	$vr0, $sp, 0
	vld	$vr1, $sp, 16
	vld	$vr2, $sp, 32
	vld	$vr3, $sp, 48
	addi.d	$sp, $sp, 64
	ori	$t7, $t6, 0x3
	beq	$t6, $t7, .Laligned8
	csrwr	$t6, 0x2
	b	.Laligned8
	.popsection

// Private trap.S ABI. Both ranges are aligned and stay in one page.
// IRQs are masked and LASX is available. Both pointers and length have
// word granularity; a2 is at least 256 bytes. No loads beyond the span.
// Preserve t0 (context), t1 (kernel stack) and all user argument registers.
// Stay within the vector fixup range until EUEN and xr0 are restored.
.balign 4
.global __ax_file_blocks
.hidden __ax_file_blocks
__ax_file_blocks:
    move    $t5, $a1
    andi    $t2, $a7, 1
    beqz    $t2, 1f
    move    $t5, $t4
    move    $t4, $a1
1:
    csrrd   $t3, 0x2
    ori     $t2, $t3, 7
    csrwr   $t2, 0x2
    addi.d  $sp, $sp, -32
    xvst    $xr0, $sp, 0
    // Private trap ABI: both callers put the kernel stack in t1 and
    // move it to sp before the call. Restore t1 from sp on every exit.
    andi    $t2, $a2, 1023
    bnez    $t2, .Lfb_partial
.Lfb_whole:
    srli.d  $t2, $a2, 10
    beqz    $t2, .Lfb_restore
.Lfb_kib_loop:
    .set .Lfb_off, 0
    .rept 32
7:  xvld    $xr0, $t5, .Lfb_off
8:  xvst    $xr0, $t4, .Lfb_off
    _asm_extable 7b, .Lfb_fault
    _asm_extable 8b, .Lfb_fault
    .set .Lfb_off, .Lfb_off + 32
    .endr
    addi.d  $t4, $t4, 1024
    addi.d  $t5, $t5, 1024
    addi.d  $t2, $t2, -1
    bnez    $t2, .Lfb_kib_loop
    b       .Lfb_restore
.Lfb_partial:
    // Copy the scalar/vector prefix first. Every access has a fixup
    // inside the EUEN/xr0 restore range. Neither range is overread.
    andi    $t2, $a2, 8
    beqz    $t2, .Lfb_prefix16
.Lfb_prefix8_load:
    ld.d    $t2, $t5, 0
.Lfb_prefix8_store:
    st.d    $t2, $t4, 0
    _asm_extable .Lfb_prefix8_load, .Lfb_fault
    _asm_extable .Lfb_prefix8_store, .Lfb_fault
    addi.d  $t5, $t5, 8
    addi.d  $t4, $t4, 8
.Lfb_prefix16:
    andi    $t2, $a2, 16
    beqz    $t2, .Lfb_vectors
.Lfb_prefix16_load:
    vld     $vr0, $t5, 0
.Lfb_prefix16_store:
    vst     $vr0, $t4, 0
    _asm_extable .Lfb_prefix16_load, .Lfb_fault
    _asm_extable .Lfb_prefix16_store, .Lfb_fault
    addi.d  $t5, $t5, 16
    addi.d  $t4, $t4, 16
.Lfb_vectors:
    // The suffix of the unrolled block handles the remaining fraction.
    // Each pair of 4-byte instructions transfers 32 bytes. Bias both
    // bases so the first executed pair addresses the next uncopied byte.
    andi    $t2, $a2, 992
    beqz    $t2, .Lfb_whole
    sub.d   $t2, $zero, $t2
    addi.d  $t2, $t2, 1024
    sub.d   $t4, $t4, $t2
    sub.d   $t5, $t5, $t2
    srli.d  $t2, $t2, 2
    la.local $t1, .Lfb_kib_loop
    add.d   $t1, $t1, $t2
    srli.d  $t2, $a2, 10
    addi.d  $t2, $t2, 1
    jr      $t1
.Lfb_fault:
    li.w    $t2, 1
.Lfb_restore:
    xvld    $xr0, $sp, 0
    addi.d  $sp, $sp, 32
    move    $t1, $sp
    csrwr   $t3, 0x2
    jr      $ra

.global __user_vec_end
__user_vec_end:
.Laligned64:
	sltui	$t4, $a2, 64
	bnez	$t4, .Laligned8
.Lbulk:
	copy_four 0
	copy_four 32
	addi.d	$a0, $a0, 64
	addi.d	$a1, $a1, 64
	addi.d	$a2, $a2, -64
	sltui	$t4, $a2, 64
	beqz	$t4, .Lbulk
	beqz	$a2, 3f
.Laligned8:
	sltui	$t4, $a2, 8
	bnez	$t4, 1f
4:	ld.d	$t0, $a1, 0
5:	st.d	$t0, $a0, 0
	addi.d	$a0, $a0, 8
	addi.d	$a1, $a1, 8
	addi.d	$a2, $a2, -8
	sltui	$t1, $a2, 8
	beqz	$t1, 4b
	beqz	$a2, 3f

.Lretry_bytes:
1:	ld.b	$t0, $a1, 0
2:	st.b	$t0, $a0, 0
	addi.d	$a0, $a0, 1
	addi.d	$a1, $a1, 1
	addi.d	$a2, $a2, -1
	bgtz	$a2, 1b

3:	move	$a0, $a2
	jr	$ra

	.pushsection .text.unlikely,"ax"
	.irp base,0,32,64,96,128,160,192,224
.Lretry_g\base:
	addi.d	$a0, $a0, \base
	addi.d	$a1, $a1, \base
	addi.d	$a2, $a2, -\base
	b	.Laligned8
	.endr
	.popsection

	_asm_extable 4b, 3b
	_asm_extable 5b, 3b
	_asm_extable 1b, 3b
	_asm_extable 2b, 3b

.Lunaligned:
	sltui	$t1, $a2, 256
	bnez	$t1, .Lunaligned_small
	csrrd	$t4, 0
	andi	$t4, $t4, 4
	bnez	$t4, .Lunaligned_small
	li.w	$t4, 2
	cpucfg	$t4, $t4
	andi	$t5, $t4, 0x80
	bnez	$t5, .Llasx_copy
.Lunaligned_small:
    sltui $t1,$a2,9
    bnez $t1,.Ltiny_bytes
	// Amortize the alignment prologue only on long copies.
	sltui	$t1, $a2, 64
	bnez	$t1, 1b

	// Copy 8..15 bytes so dst is aligned and a subsequent aligned-down
	// source load stays inside the original source interval.
	sub.d	$t1, $zero, $a0
	andi	$t1, $t1, 7
	addi.d	$t1, $t1, 8
.Lprefix_load:
	ld.b	$t0, $a1, 0
.Lprefix_store:
	st.b	$t0, $a0, 0
	addi.d	$a0, $a0, 1
	addi.d	$a1, $a1, 1
	addi.d	$a2, $a2, -1
	addi.d	$t1, $t1, -1
	bnez	$t1, .Lprefix_load
	_asm_extable .Lprefix_load, 3b
	_asm_extable .Lprefix_store, 3b

	andi	$t5, $a1, 7
	beqz	$t5, .Laligned
	sub.d	$t1, $a1, $t5
	slli.d	$t5, $t5, 3
	sub.d	$t6, $zero, $t5	// variable shifts use the low six bits
.Lfirst_word:
	ld.d	$t3, $t1, 0
	// The next aligned load is wholly within the requested range when
	// at least 16 bytes remain. Keep a1/a2 at the first uncommitted byte.
	// Eight joins consume 64 bytes and look ahead by at most seven.
	// On a load fault retry the current word bytewise, preserving the
	// exact prefix. On a store fault return the uncommitted count.
	.macro joined_word prev, next, off
.Ljoin_load_\@:
	ld.d	\next, $t1, (\off+8)
	srl.d	$t0, \prev, $t5
	sll.d	$t2, \next, $t6
	or	$t0, $t0, $t2
.Ljoin_store_\@:
	st.d	$t0, $a0, \off
	_asm_extable .Ljoin_load_\@, .Ljoin_retry_\@
	_asm_extable .Ljoin_store_\@, .Ljoin_stop_\@
	.pushsection .text.unlikely,"ax"
.Ljoin_retry_\@:
	addi.d	$a0, $a0, \off
	addi.d	$a1, $a1, \off
	addi.d	$a2, $a2, -\off
	b	.Lretry_bytes
.Ljoin_stop_\@:
	addi.d	$a0, $a2, -\off
	jr	$ra
	.popsection
	.endm
	sltui	$t7, $a2, 72
	bnez	$t7, .Lnext_word
.Ljoin_batch:
	joined_word $t3, $t4, 0
	joined_word $t4, $t3, 8
	joined_word $t3, $t4, 16
	joined_word $t4, $t3, 24
	joined_word $t3, $t4, 32
	joined_word $t4, $t3, 40
	joined_word $t3, $t4, 48
	joined_word $t4, $t3, 56
	.purgem joined_word
	addi.d	$t1, $t1, 64
	addi.d	$a0, $a0, 64
	addi.d	$a1, $a1, 64
	addi.d	$a2, $a2, -64
	sltui	$t7, $a2, 72
	beqz	$t7, .Ljoin_batch
	sltui	$t7, $a2, 16
	bnez	$t7, .Lretry_bytes
.Lnext_word:
	ld.d	$t4, $t1, 8
	srl.d	$t0, $t3, $t5
	sll.d	$t2, $t4, $t6
	or	$t0, $t0, $t2
.Ljoined_store:
	st.d	$t0, $a0, 0
	move	$t3, $t4
	addi.d	$t1, $t1, 8
	addi.d	$a0, $a0, 8
	addi.d	$a1, $a1, 8
	addi.d	$a2, $a2, -8
	sltui	$t7, $a2, 16
	beqz	$t7, .Lnext_word
	b	1b

	// A look-ahead load may fault while a prefix of this word is still
	// readable. Retry bytewise to report exactly how much was copied.
	_asm_extable .Lfirst_word, 1b
	_asm_extable .Lnext_word, 1b
	_asm_extable .Ljoined_store, 3b

.Ltiny_bytes:
    add.d $a0,$a0,$a2
    add.d $a1,$a1,$a2
    la.local $t0,.Ltiny_done
    slli.d $t1,$a2,3
    sub.d $t0,$t0,$t1
    jr $t0
    .irp n,8,7,6,5,4,3,2,1
.Ltiny_ld\n:
    ld.b $t1, $a1, -\n
.Ltiny_st\n:
    st.b $t1, $a0, -\n
    .endr
.Ltiny_done:
    move $a0,$zero
    jr $ra
    .irp n,8,7,6,5,4,3,2,1
.Ltiny_fault\n:
    addi.d $a0, $zero, \n
    jr $ra
    _asm_extable .Ltiny_ld\n, .Ltiny_fault\n
    _asm_extable .Ltiny_st\n, .Ltiny_fault\n
    .endr

// Fast kernel memcpy(dst=$a0, src=$a1, n=$a2) -> orig_dst=$a0.
// Uses unaligned hardware ld.d/st.d for <128B and IRQ-guarded LASX 128B/iter for >=128B.
.section .text.memcpy, "ax", @progbits
.p2align 4
.global memcpy
.type memcpy, @function
memcpy:
    move    $t0, $a0
    beqz    $a2, .Lkmc_ret
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkmc_small
    sltui   $t1, $a2, 128
    bnez    $t1, .Lkmc_med

    // len >= 128: check LASX (CPUCFG 2 bit 7).
    li.w    $t4, 2
    cpucfg  $t4, $t4
    andi    $t5, $t4, 0x80
    beqz    $t5, .Lkmc_scalar64

    // Disable CRMD.IE (bit 2) around $xr0-$xr3 use since IRQ handlers do not save vector regs.
    csrrd   $t8, 0
    andi    $t8, $t8, 4
    li.w    $t7, 4
    csrxchg $zero, $t7, 0
    csrrd   $t6, 0x2
    ori     $t7, $t6, 0x7
    beq     $t6, $t7, 1f
    csrwr   $t7, 0x2
1:
    addi.d  $sp, $sp, -128
    xvst    $xr0, $sp, 0
    xvst    $xr1, $sp, 32
    xvst    $xr2, $sp, 64
    xvst    $xr3, $sp, 96
.Lkmc_lasx128:
    xvld    $xr0, $a1, 0
    xvld    $xr1, $a1, 32
    xvld    $xr2, $a1, 64
    xvld    $xr3, $a1, 96
    xvst    $xr0, $a0, 0
    xvst    $xr1, $a0, 32
    xvst    $xr2, $a0, 64
    xvst    $xr3, $a0, 96
    addi.d  $a0, $a0, 128
    addi.d  $a1, $a1, 128
    addi.d  $a2, $a2, -128
    sltui   $t4, $a2, 128
    beqz    $t4, .Lkmc_lasx128

    // Copy remaining 32B chunks with LASX.
    sltui   $t4, $a2, 32
    bnez    $t4, .Lkmc_lasx_done
.Lkmc_lasx32:
    xvld    $xr0, $a1, 0
    xvst    $xr0, $a0, 0
    addi.d  $a0, $a0, 32
    addi.d  $a1, $a1, 32
    addi.d  $a2, $a2, -32
    sltui   $t4, $a2, 32
    beqz    $t4, .Lkmc_lasx32
.Lkmc_lasx_done:
    xvld    $xr0, $sp, 0
    xvld    $xr1, $sp, 32
    xvld    $xr2, $sp, 64
    xvld    $xr3, $sp, 96
    addi.d  $sp, $sp, 128
    ori     $t7, $t6, 0x7
    beq     $t6, $t7, 2f
    csrwr   $t6, 0x2
2:
    beqz    $t8, 3f
    li.w    $t7, 4
    csrxchg $t7, $t7, 0
3:
    beqz    $a2, .Lkmc_ret
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkmc_small
    b       .Lkmc_med

.Lkmc_scalar64:
    sltui   $t1, $a2, 64
    bnez    $t1, .Lkmc_med
.Lkmc_sc64_loop:
    ld.d    $t1, $a1, 0
    ld.d    $t2, $a1, 8
    ld.d    $t3, $a1, 16
    ld.d    $t4, $a1, 24
    st.d    $t1, $a0, 0
    st.d    $t2, $a0, 8
    st.d    $t3, $a0, 16
    st.d    $t4, $a0, 24
    ld.d    $t1, $a1, 32
    ld.d    $t2, $a1, 40
    ld.d    $t3, $a1, 48
    ld.d    $t4, $a1, 56
    st.d    $t1, $a0, 32
    st.d    $t2, $a0, 40
    st.d    $t3, $a0, 48
    st.d    $t4, $a0, 56
    addi.d  $a0, $a0, 64
    addi.d  $a1, $a1, 64
    addi.d  $a2, $a2, -64
    sltui   $t1, $a2, 64
    beqz    $t1, .Lkmc_sc64_loop
    beqz    $a2, .Lkmc_ret
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkmc_small

.Lkmc_med:
    // 16 <= len < 128: unaligned 16B steps + overlapping tail.
    ld.d    $t1, $a1, 0
    ld.d    $t2, $a1, 8
    st.d    $t1, $a0, 0
    st.d    $t2, $a0, 8
    addi.d  $a0, $a0, 16
    addi.d  $a1, $a1, 16
    addi.d  $a2, $a2, -16
    sltui   $t1, $a2, 16
    beqz    $t1, .Lkmc_med
    beqz    $a2, .Lkmc_ret

.Lkmc_small:
    // 1 <= len < 16
    andi    $t1, $a2, 8
    beqz    $t1, .Lkmc_s4
    ld.d    $t2, $a1, 0
    st.d    $t2, $a0, 0
    addi.d  $a0, $a0, 8
    addi.d  $a1, $a1, 8
.Lkmc_s4:
    andi    $t1, $a2, 4
    beqz    $t1, .Lkmc_s2
    ld.w    $t2, $a1, 0
    st.w    $t2, $a0, 0
    addi.d  $a0, $a0, 4
    addi.d  $a1, $a1, 4
.Lkmc_s2:
    andi    $t1, $a2, 2
    beqz    $t1, .Lkmc_s1
    ld.h    $t2, $a1, 0
    st.h    $t2, $a0, 0
    addi.d  $a0, $a0, 2
    addi.d  $a1, $a1, 2
.Lkmc_s1:
    andi    $t1, $a2, 1
    beqz    $t1, .Lkmc_ret
    ld.b    $t2, $a1, 0
    st.b    $t2, $a0, 0
.Lkmc_ret:
    move    $a0, $t0
    jr      $ra
.size memcpy, .-memcpy

// Fast frameless memcmp(s1=$a0, s2=$a1, n=$a2) -> i32.
.section .text.memcmp, "ax", @progbits
.p2align 4
.global memcmp
.type memcmp, @function
memcmp:
    beqz    $a2, .Lkmcmp_eq
    sltui   $t0, $a2, 8
    bnez    $t0, .Lkmcmp_byte
    // Compare long equal prefixes a cache line at a time. Only touch
    // complete groups. On a mismatch restart at the current group to
    // preserve the unsigned first-differing-byte ordering of memcmp.
    sltui   $t0, $a2, 64
    bnez    $t0, .Lkmcmp_w8
.Lkmcmp_w64:
    ld.d    $t0, $a0, 0
    ld.d    $t1, $a1, 0
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 8
    ld.d    $t1, $a1, 8
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 16
    ld.d    $t1, $a1, 16
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 24
    ld.d    $t1, $a1, 24
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 32
    ld.d    $t1, $a1, 32
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 40
    ld.d    $t1, $a1, 40
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 48
    ld.d    $t1, $a1, 48
    bne     $t0, $t1, .Lkmcmp_w8
    ld.d    $t0, $a0, 56
    ld.d    $t1, $a1, 56
    bne     $t0, $t1, .Lkmcmp_w8
    addi.d  $a0, $a0, 64
    addi.d  $a1, $a1, 64
    addi.d  $a2, $a2, -64
    sltui   $t0, $a2, 64
    beqz    $t0, .Lkmcmp_w64
    beqz    $a2, .Lkmcmp_eq
    sltui   $t0, $a2, 8
    bnez    $t0, .Lkmcmp_byte
.Lkmcmp_w8:
    ld.d    $t0, $a0, 0
    ld.d    $t1, $a1, 0
    bne     $t0, $t1, .Lkmcmp_byte
    addi.d  $a0, $a0, 8
    addi.d  $a1, $a1, 8
    addi.d  $a2, $a2, -8
    sltui   $t0, $a2, 8
    beqz    $t0, .Lkmcmp_w8
    beqz    $a2, .Lkmcmp_eq
.Lkmcmp_byte:
    ld.bu   $t0, $a0, 0
    ld.bu   $t1, $a1, 0
    bne     $t0, $t1, .Lkmcmp_diff
    addi.d  $a0, $a0, 1
    addi.d  $a1, $a1, 1
    addi.d  $a2, $a2, -1
    bnez    $a2, .Lkmcmp_byte
.Lkmcmp_eq:
    move    $a0, $zero
    jr      $ra
.Lkmcmp_diff:
    sub.d   $a0, $t0, $t1
    jr      $ra
.size memcmp, .-memcmp

// Fast frameless memmove(dst=$a0, src=$a1, n=$a2) -> orig_dst=$a0.
.section .text.memmove, "ax", @progbits
.p2align 4
.global memmove
.type memmove, @function
memmove:
    sub.d   $t0, $a0, $a1
    bgeu    $t0, $a2, memcpy
    move    $t0, $a0
    add.d   $a0, $a0, $a2
    add.d   $a1, $a1, $a2
    sltui   $t1, $a2, 8
    bnez    $t1, .Lkmm_b_byte
.Lkmm_b_w8:
    ld.d    $t1, $a1, -8
    st.d    $t1, $a0, -8
    addi.d  $a0, $a0, -8
    addi.d  $a1, $a1, -8
    addi.d  $a2, $a2, -8
    sltui   $t1, $a2, 8
    beqz    $t1, .Lkmm_b_w8
    beqz    $a2, .Lkmm_ret
.Lkmm_b_byte:
    ld.bu   $t1, $a1, -1
    st.b    $t1, $a0, -1
    addi.d  $a0, $a0, -1
    addi.d  $a1, $a1, -1
    addi.d  $a2, $a2, -1
    bnez    $a2, .Lkmm_b_byte
.Lkmm_ret:
    move    $a0, $t0
    jr      $ra
.size memmove, .-memmove

// Fast frameless memset(dst=$a0, val=$a1, n=$a2) -> orig_dst=$a0.
.section .text.memset, "ax", @progbits
.p2align 4
.global memset
.type memset, @function
memset:
    move    $t0, $a0
    beqz    $a2, .Lkms_ret
    bstrpick.d $t2, $a1, 7, 0
    slli.d  $t1, $t2, 8
    or      $t2, $t2, $t1
    slli.d  $t1, $t2, 16
    or      $t2, $t2, $t1
    bstrins.d $t2, $t2, 63, 32
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkms_small
    sltui   $t1, $a2, 128
    bnez    $t1, .Lkms_med

    li.w    $t4, 2
    cpucfg  $t4, $t4
    andi    $t5, $t4, 0x80
    beqz    $t5, .Lkms_sc64

    csrrd   $t8, 0
    andi    $t8, $t8, 4
    li.w    $t7, 4
    csrxchg $zero, $t7, 0
    csrrd   $t6, 0x2
    ori     $t7, $t6, 0x7
    beq     $t6, $t7, 1f
    csrwr   $t7, 0x2
1:
    addi.d  $sp, $sp, -32
    xvst    $xr0, $sp, 0
    xvreplgr2vr.d $xr0, $t2
.Lkms_lasx128:
    xvst    $xr0, $a0, 0
    xvst    $xr0, $a0, 32
    xvst    $xr0, $a0, 64
    xvst    $xr0, $a0, 96
    addi.d  $a0, $a0, 128
    addi.d  $a2, $a2, -128
    sltui   $t4, $a2, 128
    beqz    $t4, .Lkms_lasx128
    sltui   $t4, $a2, 32
    bnez    $t4, .Lkms_lasx_done
.Lkms_lasx32:
    xvst    $xr0, $a0, 0
    addi.d  $a0, $a0, 32
    addi.d  $a2, $a2, -32
    sltui   $t4, $a2, 32
    beqz    $t4, .Lkms_lasx32
.Lkms_lasx_done:
    xvld    $xr0, $sp, 0
    addi.d  $sp, $sp, 32
    ori     $t7, $t6, 0x7
    beq     $t6, $t7, 2f
    csrwr   $t6, 0x2
2:
    beqz    $t8, 3f
    li.w    $t7, 4
    csrxchg $t7, $t7, 0
3:
    beqz    $a2, .Lkms_ret
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkms_small
    b       .Lkms_med

.Lkms_sc64:
    st.d    $t2, $a0, 0
    st.d    $t2, $a0, 8
    st.d    $t2, $a0, 16
    st.d    $t2, $a0, 24
    st.d    $t2, $a0, 32
    st.d    $t2, $a0, 40
    st.d    $t2, $a0, 48
    st.d    $t2, $a0, 56
    addi.d  $a0, $a0, 64
    addi.d  $a2, $a2, -64
    sltui   $t1, $a2, 64
    beqz    $t1, .Lkms_sc64
    beqz    $a2, .Lkms_ret
    sltui   $t1, $a2, 16
    bnez    $t1, .Lkms_small
.Lkms_med:
    st.d    $t2, $a0, 0
    st.d    $t2, $a0, 8
    addi.d  $a0, $a0, 16
    addi.d  $a2, $a2, -16
    sltui   $t1, $a2, 16
    beqz    $t1, .Lkms_med
    beqz    $a2, .Lkms_ret
.Lkms_small:
    andi    $t1, $a2, 8
    beqz    $t1, .Lkms_s4
    st.d    $t2, $a0, 0
    addi.d  $a0, $a0, 8
.Lkms_s4:
    andi    $t1, $a2, 4
    beqz    $t1, .Lkms_s2
    st.w    $t2, $a0, 0
    addi.d  $a0, $a0, 4
.Lkms_s2:
    andi    $t1, $a2, 2
    beqz    $t1, .Lkms_s1
    st.h    $t2, $a0, 0
    addi.d  $a0, $a0, 2
.Lkms_s1:
    andi    $t1, $a2, 1
    beqz    $t1, .Lkms_ret
    st.b    $t2, $a0, 0
.Lkms_ret:
    move    $a0, $t0
    jr      $ra
.size memset, .-memset
