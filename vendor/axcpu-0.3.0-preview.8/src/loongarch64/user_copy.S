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
	beqz	$a2, 3f
	sltui	$t1, $a2, 8
	bnez	$t1, .Ltiny_bytes

	or	$t1, $a0, $a1
	andi	$t1, $t1, 7
	bnez	$t1, .Lunaligned

// Advance only after a successful store so fixups return the uncopied count.
	// Each fixup accounts for exactly the stores completed in this batch.
	.macro copy_word offset
.Lload\@:
	ld.d	$t0, $a1, \offset
.Lstore\@:
	st.d	$t0, $a0, \offset
	_asm_extable .Lload\@, .Lfault\@
	_asm_extable .Lstore\@, .Lfault\@
	.pushsection .text.unlikely,"ax"
.Lfault\@:
	addi.d	$a0, $a2, -\offset
	jr	$ra
	.popsection
	.endm

.Laligned:
	sltui	$t1, $a2, 64
	bnez	$t1, 4f
.Lbulk:
	.irp offset,0,8,16,24,32,40,48,56
	copy_word \offset
	.endr
	addi.d	$a0, $a0, 64
	addi.d	$a1, $a1, 64
	addi.d	$a2, $a2, -64
	sltui	$t1, $a2, 64
	beqz	$t1, .Lbulk
	beqz	$a2, 3f
	sltui	$t1, $a2, 8
	bnez	$t1, 1f
4:	ld.d	$t0, $a1, 0
5:	st.d	$t0, $a0, 0
	addi.d	$a0, $a0, 8
	addi.d	$a1, $a1, 8
	addi.d	$a2, $a2, -8
	sltui	$t1, $a2, 8
	beqz	$t1, 4b
	beqz	$a2, 3f

1:	ld.b	$t0, $a1, 0
2:	st.b	$t0, $a0, 0
	addi.d	$a0, $a0, 1
	addi.d	$a1, $a1, 1
	addi.d	$a2, $a2, -1
	bgtz	$a2, 1b

3:	move	$a0, $a2
	jr	$ra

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
