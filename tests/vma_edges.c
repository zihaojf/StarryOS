#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum { P = 4096, RW = PROT_READ | PROT_WRITE, ANON = MAP_PRIVATE | MAP_ANONYMOUS };
static const unsigned char zero[P];

static void readonly(unsigned char *p, int value)
{
    assert(p[0] == value && p[P - 1] == value);
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, p) == -1 && errno == EFAULT);
}

static void hole(unsigned char *p)
{
    unsigned char vec;
    assert(mincore(p, P, &vec) == -1 && errno == ENOMEM);
}

static void replace(unsigned char *p, int count)
{
    assert(mmap(p, count * P, RW, ANON | MAP_FIXED, -1, 0) == p);
    for (int i = 0; i < count; i++)
        assert(!memcmp(p + i * P, zero, P));
}

int main(void)
{
    unsigned char *p = mmap(NULL, 9 * P, RW, ANON, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < 9; i++)
        memset(p + i * P, i + 1, P);

    // Split one VMA, then extend across both neighbours with a rounded length.
    assert(!mprotect(p + 3 * P, 3 * P, PROT_READ));
    readonly(p + 3 * P, 4);
    assert(!mprotect(p + 2 * P, 5 * P - 1, PROT_READ));
    readonly(p + 2 * P, 3);
    readonly(p + 6 * P, 7);
    p[2 * P - 1] = 21;
    p[7 * P] = 22;
    assert(!mprotect(p + 2 * P, 5 * P, RW));
    for (int i = 2; i < 7; i++) {
        assert(p[i * P] == i + 1);
        p[i * P] = 99;
    }

    replace(p + 2 * P, 5);
    assert(p[2 * P - 1] == 21 && p[7 * P] == 22);
    memset(p + 2 * P, 41, 5 * P);
    assert(!mprotect(p + 2 * P, P, PROT_READ));
    assert(!mprotect(p + 6 * P, P, PROT_READ));
    readonly(p + 2 * P, 41);
    readonly(p + 6 * P, 41);

    // Remove one interior page, then unmap several VMAs across the hole.
    assert(!munmap(p + 4 * P, P));
    hole(p + 4 * P);
    assert(p[4 * P - 1] == 41 && p[5 * P] == 41);
    assert(!munmap(p + 2 * P, 4 * P));
    for (int i = 2; i < 6; i++) hole(p + i * P);
    assert(p[2 * P - 1] == 21);
    readonly(p + 6 * P, 41);

    // Replace both live edges and the gap. Alternate clean and dirty releases.
    replace(p + P, 7);
    for (int i = 0; i < 32; i++) {
        if (i & 1) memset(p + 2 * P, i, 5 * P);
        assert(!munmap(p + 2 * P, 5 * P));
        hole(p + 2 * P);
        hole(p + 6 * P);
        replace(p + 2 * P, 5);
        assert(p[P - 1] == 1 && p[P] == 0 && p[8 * P - 1] == 0 && p[8 * P] == 9);
    }
    assert(!munmap(p, 9 * P));
    hole(p);
    hole(p + 8 * P);
    puts("PASS VMA edges and anonymous page reuse");
    return 0;
}
