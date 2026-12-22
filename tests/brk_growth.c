// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

enum { P = 4096, H = 512 * P, RW = PROT_READ | PROT_WRITE };
#define BYTE(a) (*(volatile unsigned char *)(uintptr_t)(a))

static uintptr_t raw_brk(uintptr_t top)
{
    return (uintptr_t)syscall(SYS_brk, top);
}

static void set_top(uintptr_t top)
{
    assert(raw_brk(top) == top);
}

static void expect_hole(uintptr_t addr)
{
    unsigned char vec;
    assert(mincore((void *)addr, P, &vec) == -1 && errno == ENOMEM);
}

static void wait_child(pid_t child, int sig)
{
    int status;
    assert(waitpid(child, &status, 0) == child);
    if (sig)
        assert(WIFSIGNALED(status) && WTERMSIG(status) == sig);
    else
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void exercise(void)
{
    uintptr_t old = raw_brk(0);
    assert(old && old != (uintptr_t)-1);
    // Start past the loader's initial heap and cross into a fresh leaf table.
    uintptr_t edge = (old + 2 * H - 1) & ~(uintptr_t)(H - 1);
    uintptr_t top = edge - 4 * P;
    set_top(top);
    BYTE(top - 1) = 1;
    for (unsigned i = 1; i <= 40; ++i) {
        uintptr_t prev = top;
        top += (i % 7 ? 1 : 6) * P;
        set_top(top - 17);
        BYTE(top - 18) = i + 1;  // first access is a write to the new tail
        assert(BYTE(top - P) == 0 && BYTE(top - 19) == 0);
        assert(BYTE(prev - 1) == i);
        set_top(top);            // same-page change preserves the old bytes
        assert(BYTE(top - 18) == i + 1 && BYTE(top - 1) == 0);
        BYTE(top - 1) = i + 1;
    }
    expect_hole(top);

    // A stream of untouched reservations must eventually stay demand-paged.
    enum { IDLE = 64 };
    unsigned char vec[IDLE];
    for (unsigned i = 1; i <= IDLE; ++i)
        set_top(top + i * P);
    assert(!mincore((void *)top, IDLE * P, vec));
    for (unsigned i = IDLE / 2; i < IDLE; ++i)
        assert(!(vec[i] & 1));
    BYTE(top + IDLE * P - 1) = 0x55;
    set_top(top);
    expect_hole(top);
    set_top(top + IDLE * P);
    assert(!BYTE(top + IDLE * P - 1) && BYTE(top - 1) == 41);
    set_top(top);

    // Repeated sparse growth can train metadata page prefetch. Changing
    // the footprint or reserving VA alone must not keep it enabled.
    enum { STRIDE = 12, STEPS = 20 };
    for (unsigned i = 0; i < STEPS; ++i) {
        uintptr_t base = top + i * STRIDE * P;
        set_top(base + STRIDE * P);
        if (i < 7) {
            BYTE(base + P + 7) = (unsigned char)(i + 1);
            BYTE(base + 6 * P) = 0x51;
            assert(!BYTE(base + P + 8) && !BYTE(base + 6 * P + 1));
        } else if (i == 7) {
            BYTE(base + 9 * P) = 0x19;
        }
    }
    assert(!mincore((void *)(top + (STEPS - 1) * STRIDE * P), STRIDE * P, vec));
    for (int i = 0; i < STRIDE; ++i) assert(!(vec[i] & 1));
    for (unsigned i = 0; i < 7; ++i) {
        uintptr_t base = top + i * STRIDE * P;
        assert(BYTE(base + P + 7) == i + 1 && BYTE(base + 6 * P) == 0x51);
    }
    set_top(top);
    expect_hole(top);
    set_top(top + 2 * STRIDE * P);
    assert(!BYTE(top + P + 7) && !BYTE(top + 6 * P));
    set_top(top);

    // A differently protected predecessor forces creation of a separate VMA.
    assert(!mprotect((void *)(top - P), P, PROT_READ));
    set_top(top + P);
    BYTE(top) = 0x62;
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        BYTE(top - 1) = 0;
        _exit(77);
    }
    wait_child(pid, SIGSEGV);
    assert(!mprotect((void *)(top - P), P, RW));
    assert(BYTE(top - 1) == 41 && BYTE(top) == 0x62);
    top += P;

    // A successor strictly inside the request or exactly at its start
    // blocks growth. Ending immediately before the successor is valid.
    uintptr_t guard = top + 3 * P;
    int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE;
    assert(mmap((void *)guard, P, RW, flags, -1, 0) == (void *)guard);
    BYTE(guard) = 0x74;
    assert(raw_brk(guard + 2 * P) == top && raw_brk(0) == top);
    expect_hole(top);
    set_top(guard);
    BYTE(guard - 1) = 0x6d;
    assert(raw_brk(guard + P) == guard && BYTE(guard) == 0x74);
    assert(!munmap((void *)guard, P));
    set_top(guard + P);
    assert(BYTE(guard) == 0 && BYTE(guard - 1) == 0x6d);
    BYTE(guard) = 0x3b;

    // A forked child can dirty, shrink and re-grow without stale translations
    // or accidental reuse of a frame that still belongs to its parent.
    pid = fork();
    assert(pid >= 0);
    if (!pid) {
        BYTE(guard - 1) = 0xcc;
        set_top(guard);
        expect_hole(guard);
        set_top(guard + P);
        assert(!BYTE(guard) && BYTE(guard - 1) == 0xcc);
        BYTE(guard) = 0xdd;
        _exit(0);
    }
    wait_child(pid, 0);
    assert(raw_brk(0) == guard + P);
    assert(BYTE(guard) == 0x3b && BYTE(guard - 1) == 0x6d);
    set_top(old);
    expect_hole(edge);
}

int main(void)
{
    // Keep raw brk manipulation separate from the test driver's libc heap.
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        exercise();
        _exit(0);
    }
    wait_child(pid, 0);
    puts("PASS brk growth, lazy fallback, protection, overlap and fork");
    return 0;
}
