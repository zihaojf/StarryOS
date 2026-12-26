// Standalone guest test for direct-call loops over a private byte cursor.
// No dependencies on libc stream layouts. Keep each caller and leaf in one
// aligned region, independent of compiler inlining and linker relaxation.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

struct cursor {
    size_t prefix;
    unsigned char *next;
    size_t middle;
    unsigned char *end;
    size_t slow;
    size_t suffix;
};
_Static_assert(offsetof(struct cursor, next) == 8 &&
               offsetof(struct cursor, end) == 24 &&
               offsetof(struct cursor, slow) == 32, "cursor layout");

#define BYTE 109
#define STR1(x) #x
#define STR(x) STR1(x)

// Both entry points take a positive trip count. The bounds check in each
// leaf handles exhaustion without advancing next, and returns -1 on EOF.
extern size_t read_loop(struct cursor *, size_t);
extern long write_loop(struct cursor *, size_t);

#ifdef __loongarch__
asm(
    ".pushsection .text\n"
    ".balign 256\n"
    ".global read_loop\n"
    "read_loop:\n"
    "move $t5, $ra\n"
    "move $a4, $a0\n"
    "move $a2, $a1\n"
    "move $a3, $zero\n"
    "1: move $a0, $a4\n"
    "bl 2f\n"
    "addi.d $a2, $a2, -1\n"
    "add.d $a3, $a3, $a0\n"
    "bnez $a2, 1b\n"
    "move $a0, $a3\n"
    "jr $t5\n"
    "2: ld.d $t0, $a0, 8\n"
    "ld.d $t1, $a0, 24\n"
    "bgeu $t0, $t1, 3f\n"
    "addi.d $t1, $t0, 1\n"
    "st.d $t1, $a0, 8\n"
    "ld.bu $a0, $t0, 0\n"
    "jr $ra\n"
    "3: ld.d $t1, $a0, 32\n"
    "addi.d $t1, $t1, 1\n"
    "st.d $t1, $a0, 32\n"
    "addi.d $a0, $zero, -1\n"
    "jr $ra\n"

    ".balign 256\n"
    ".global write_loop\n"
    "write_loop:\n"
    "move $t5, $ra\n"
    "move $a4, $a0\n"
    "move $a2, $a1\n"
    "1: move $a1, $a4\n"
    "addi.d $a0, $zero, " STR(BYTE) "\n"
    "addi.d $a2, $a2, -1\n"
    "bl 2f\n"
    "bnez $a2, 1b\n"
    "jr $t5\n"
    "2: ld.d $t0, $a1, 8\n"
    "ld.d $t1, $a1, 24\n"
    "bgeu $t0, $t1, 3f\n"
    "addi.d $t1, $t0, 1\n"
    "st.d $t1, $a1, 8\n"
    "st.b $a0, $t0, 0\n"
    "jr $ra\n"
    "3: ld.d $t1, $a1, 32\n"
    "addi.d $t1, $t1, 1\n"
    "st.d $t1, $a1, 32\n"
    "addi.d $a0, $zero, -1\n"
    "jr $ra\n"
    ".popsection\n");
#elif defined(__riscv) && __riscv_xlen == 64
asm(
    ".pushsection .text\n"
    ".option push\n"
    ".option norelax\n"
    ".balign 256\n"
    ".global read_loop\n"
    "read_loop:\n"
    "mv t5, ra\n"
    "mv a4, a0\n"
    "mv a2, a1\n"
    "li a3, 0\n"
    "1: mv a0, a4\n"
    "jal ra, 2f\n"
    "addi a2, a2, -1\n"
    "add a3, a3, a0\n"
    "bnez a2, 1b\n"
    "mv a0, a3\n"
    "jr t5\n"
    "2: ld t0, 8(a0)\n"
    "ld t1, 24(a0)\n"
    "bgeu t0, t1, 3f\n"
    "addi t1, t0, 1\n"
    "sd t1, 8(a0)\n"
    "lbu a0, 0(t0)\n"
    "ret\n"
    "3: ld t1, 32(a0)\n"
    "addi t1, t1, 1\n"
    "sd t1, 32(a0)\n"
    "li a0, -1\n"
    "ret\n"

    ".balign 256\n"
    ".global write_loop\n"
    "write_loop:\n"
    "mv t5, ra\n"
    "mv a4, a0\n"
    "mv a2, a1\n"
    "1: mv a1, a4\n"
    "li a0, " STR(BYTE) "\n"
    "addi a2, a2, -1\n"
    "jal ra, 2f\n"
    "bnez a2, 1b\n"
    "jr t5\n"
    "2: ld t0, 8(a1)\n"
    "ld t1, 24(a1)\n"
    "bgeu t0, t1, 3f\n"
    "addi t1, t0, 1\n"
    "sd t1, 8(a1)\n"
    "sb a0, 0(t0)\n"
    "ret\n"
    "3: ld t1, 32(a1)\n"
    "addi t1, t1, 1\n"
    "sd t1, 32(a1)\n"
    "li a0, -1\n"
    "ret\n"
    ".option pop\n"
    ".popsection\n");
#else
#error "Requires LoongArch64 or RISC-V64"
#endif

#define CHECK(x) do { if (!(x)) { \
    printf("dbo inline failed at line %d: %s\n", __LINE__, #x); exit(1); \
} } while (0)

static unsigned char pattern(size_t index) {
    return (unsigned char)(index * 29 + (index >> 12));
}

static void exercise(unsigned char *p, size_t length, size_t extra) {
    struct cursor c = {11, p, 22, p + length, 0, 33};
    size_t expected = 0;
    p[-1] = 1;
    p[length] = 2;
    for (size_t i = 0; i < length; ++i) {
        p[i] = pattern(i);
        expected += p[i];
    }
    CHECK(read_loop(&c, length + extra) == expected - extra);
    CHECK(c.next == p + length && c.end == p + length && c.slow == extra);
    CHECK(c.prefix == 11 && c.middle == 22 && c.suffix == 33);
    CHECK(p[-1] == 1 && p[length] == 2);
    for (size_t i = 0; i < length; ++i)
        CHECK(p[i] == pattern(i));

    c.next = p;
    c.slow = 0;
    CHECK(write_loop(&c, length + extra) == (extra ? -1 : BYTE));
    CHECK(c.next == p + length && c.end == p + length && c.slow == extra);
    CHECK(c.prefix == 11 && c.middle == 22 && c.suffix == 33);
    CHECK(p[-1] == 1 && p[length] == 2);
    for (size_t i = 0; i < length; ++i)
        CHECK(p[i] == BYTE);
}

int main(void) {
    const size_t size = 4 * 1024 * 1024;
    unsigned char *storage = malloc(size + 32);
    CHECK(storage);
    exercise(storage + 1, 0, 1);
    exercise(storage + 5, 4097, 1);
    exercise(storage + 8, size, 0);
    exercise(storage + 13, size - 17, 3);
    free(storage);
    puts("DBO-GUEST-PASS");
    return 0;
}
