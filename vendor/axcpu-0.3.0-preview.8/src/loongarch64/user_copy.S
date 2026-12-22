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
	andi	$t1, $t3, 31
	sltui	$t2, $a2, 512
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
	b	.Laligned64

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

	.pushsection .text.unlikely,"ax"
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
	beq	$t6, $t7, .Laligned8
	csrwr	$t6, 0x2
	b	.Laligned8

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
