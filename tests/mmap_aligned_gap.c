// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

enum { P = 4096, ANON = MAP_PRIVATE | MAP_ANONYMOUS, RW = PROT_READ | PROT_WRITE };

static void check_gap(size_t align)
{
    // Establish a clean, aligned search hint without assuming a load address.
    size_t span = 5 * align;
    unsigned char *base = mmap(NULL, span, PROT_NONE, ANON, -1, 0);
    assert(base != MAP_FAILED && (uintptr_t)base % align == 0);
    assert(!munmap(base, span));
    assert(mmap(NULL, P, RW, ANON, -1, 0) == base);
    assert(mmap(NULL, P, RW, ANON, -1, 0) == base + P);

    // The aligned hint lands in the left VMA. Rounding its end up again
    // lands inside the right VMA, whose start lies in the skipped padding.
    unsigned char *left = base + 2 * P;
    unsigned char *right = left + align;
    int flags = ANON | MAP_FIXED_NOREPLACE;
    assert(mmap(left, align - P, RW, flags, -1, 0) == left);
    assert(mmap(right, align - P, RW, flags, -1, 0) == right);
    base[align] = 0x19;
    base[2 * align] = 0x73;

    // Reserve a loader-style window, then install a page and change its flags.
    unsigned char *window = mmap(NULL, align - 1, PROT_NONE, ANON, -1, 0);
    assert(window != MAP_FAILED && window == base + 3 * align);
    assert(mmap(window, P, RW, ANON | MAP_FIXED, -1, 0) == window);
    window[0] = 42;
    assert(!mprotect(window, P, PROT_READ) && window[0] == 42);
    assert(base[align] == 0x19 && base[2 * align] == 0x73);
    assert(!munmap(base, span));
}

int main(void)
{
#ifdef __loongarch__
    check_gap(32 * 1024);
#endif
    check_gap(2 * 1024 * 1024);
    puts("PASS aligned mmap gap");
    return 0;
}
