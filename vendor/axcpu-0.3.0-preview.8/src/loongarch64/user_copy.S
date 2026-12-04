.section .text
.global user_copy
user_copy:
	beqz	$a2, 3f

	or	$t1, $a0, $a1
	andi	$t1, $t1, 7
	bnez	$t1, 1f
	sltui	$t1, $a2, 8
	bnez	$t1, 1f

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
