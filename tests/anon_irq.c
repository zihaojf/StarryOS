#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

enum { P = 4096, RW = PROT_READ | PROT_WRITE, PRIV = MAP_PRIVATE | MAP_ANONYMOUS };

static void heap(void)
{
    uintptr_t old = syscall(SYS_brk, 0);
    uintptr_t base = (old + P - 1) & ~(uintptr_t)(P - 1);
    uintptr_t top = base + 64 * P + 9;
    assert((uintptr_t)syscall(SYS_brk, top) == top);
    volatile unsigned char *p = (void *)base;
    for (int i = 0; i <= 64; ++i) p[i * P] = 0x91;
    assert((uintptr_t)syscall(SYS_brk, top - 12 * P) == top - 12 * P);
    assert((uintptr_t)syscall(SYS_brk, top) == top);
    for (int i = 0; i <= 64; ++i) assert(p[i * P] == (i <= 52 ? 0x91 : 0));
    assert((uintptr_t)syscall(SYS_brk, old) == old);
    _exit(0);
}

// Scatter writes across more leaves than the inline ownership list holds.
// Repeat the same 4K offsets in distinct leaves and cross dirty groups.
static void sparse_reuse(void)
{
    enum { H = 512 * P, N = 36, SIZE = N * H + P };
    unsigned char *p = mmap(NULL, SIZE, RW, PRIV, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < N; ++i) {
        p[i * H + 33 * P] = i + 1;
        p[i * H + 129 * P] = i + 2;
    }
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        for (int i = N - 1; i >= 0; --i) {
            unsigned char *q = p + i * H;
            q[257 * P] = 0x57;
            q[33 * P] = 0x33;
            assert(q[129 * P] == i + 2);
            assert(!madvise(q + 129 * P, P, MADV_DONTNEED));
            q[129 * P + 1] = 0xaa;
            assert(!q[129 * P] && q[33 * P] == 0x33 && q[257 * P] == 0x57);
        }
        _exit(0);
    }
    int status;
    assert(waitpid(pid, &status, 0) == pid && !status);
    for (int i = 0; i < N; ++i) {
        unsigned char *q = p + i * H;
        assert(q[33 * P] == i + 1 && q[129 * P] == i + 2 && !q[257 * P]);
    }
    assert(!munmap(p, SIZE));
}

// Exceed both free stacks, then recycle a mix of dirty and cold frames.
// The first access after discard must be a store, not a zero-page read.
static void refill(void)
{
    enum { PAGES = 16384, SIZE = PAGES * P };
    unsigned char *p = mmap(NULL, SIZE + P, RW, PRIV, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < PAGES; ++i) {
        unsigned char *q = p + ((i * 97) % PAGES) * P;
        q[0] = 0x73;
        q[P / 2] = 0x45;
        q[P - 1] = 0xf1;
    }
    assert(!madvise(p, SIZE, MADV_DONTNEED));
    for (int i = 0; i < PAGES; ++i) {
        unsigned char *q = p + i * P;
        q[1] = 1 + i % 251;
        assert(!q[0] && !q[P / 2] && !q[P - 1]);
    }
    for (int i = 0; i < PAGES; ++i)
        assert(p[i * P + 1] == 1 + i % 251);
    assert(!munmap(p, SIZE + P));
}

int main(void)
{
    sparse_reuse();
    refill();
    int status;
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) heap();
    assert(waitpid(pid, &status, 0) == pid && !status);
    for (int k = 0; k < 100; ++k) {
        size_t n = 5 + k % 60;
        unsigned char *p = mmap(NULL, n * P - 23, RW, PRIV, -1, 0);
        assert(p != MAP_FAILED);
        for (size_t i = 0; i < n; ++i) {
            if (k & 1) assert(!p[i * P]);
            p[i * P + 1] = 1 + i;
            assert(!p[i * P] && !p[(i + 1) * P - 1]);
        }
        assert(!madvise(p + P, (n - 2) * P, MADV_DONTNEED));
        assert(p[1] == 1 && p[(n - 1) * P + 1] == n);
        for (size_t i = 1; i < n - 1; ++i) assert(p[i * P + 1] == 0);
        assert(!munmap(p + P, P));
        assert(mmap(p + P, P, RW, PRIV | MAP_FIXED, -1, 0) == p + P);
        assert(p[1] == 1 && p[P + 1] == 0 && p[(n - 1) * P + 1] == n);
        assert(!munmap(p, n * P));
    }
    puts("PASS brk, anonymous batch clearing, split and discard");
    return 0;
}
