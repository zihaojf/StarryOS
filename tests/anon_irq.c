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

int main(void)
{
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
