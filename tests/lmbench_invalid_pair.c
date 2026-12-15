/* Static guest regression on RV64 and LA64. Run with assertions enabled. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { page = 4096, pair = 2 * page, span = 8 * page };
enum { anon = MAP_PRIVATE | MAP_ANONYMOUS, rw = PROT_READ | PROT_WRITE };

static void replace(unsigned char *p, size_t len, int prot) {
    assert(mmap(p, len, prot, anon | MAP_FIXED, -1, 0) == p);
}

static void stamp(unsigned char *p) {
    struct timespec *out = (struct timespec *)p;
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, out) == 0);
    assert(out->tv_nsec >= 0 && out->tv_nsec < 1000000000);
}

static void reject(unsigned char *p) {
    errno = 0;
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, p) == -1);
    assert(errno == EFAULT);
}

static void exercise(unsigned char *base, unsigned seed) {
    for (unsigned i = 0; i < 48; ++i) {
        unsigned char *b = base + ((i / 2) % 4) * pair;
        unsigned char *first = b + (i & 1) * page;
        unsigned char *next = b + ((i ^ 1) & 1) * page;
        volatile unsigned char *a = first, *c = next;
        unsigned char token = (unsigned char)(seed + i);
        /* Both halves unavailable. Alternate first touches from PLV3 and
           a kernel copy into a newly mapped page, in both directions. */
        replace(b, pair, PROT_NONE);
        replace(first, page, rw);
        if (i % 3 == 0) {
            stamp(first);
        } else if (i % 3 == 1) {
            assert(a[1] == 0);
        }
        a[page - 1] = token;
        reject(next);
        assert(a[page - 1] == token);
        /* Warm the resident half before touching its newly mapped peer. */
        replace(next, page, rw);
        assert(a[page - 1] == token);
        if (i & 2) stamp(next);
        else assert(c[page - 1] == 0);
        c[page - 1] = token ^ 0x5a;
        assert(a[page - 1] == token);
        assert(mprotect(first, page, PROT_READ) == 0);
        reject(first);
        assert(c[page - 1] == (token ^ 0x5a));
        assert(munmap(first, page) == 0);
        assert(c[page - 1] == (token ^ 0x5a));
        replace(first, page, rw);
        assert(a[page - 1] == 0);
        assert(c[page - 1] == (token ^ 0x5a));
    }
}

int main(void) {
    unsigned char *arena = mmap(NULL, 2 * span, PROT_NONE, anon, -1, 0);
    assert(arena != MAP_FAILED);
    unsigned char *base = arena + (span - (uintptr_t)arena % span) % span;
    volatile unsigned char *p = base;
    exercise(base, 1);
    /* Fully populate both 16 KiB halves, then split and reuse one pair
       in each child while the parent's bytes stay unchanged. */
    replace(base, span, rw);
    for (int i = 0; i < 8; ++i) p[i * page] = (unsigned char)(i + 1);
    for (int j = 0; j < 4; ++j) {
        pid_t pid = fork();
        assert(pid >= 0);
        if (!pid) {
            p[j * pair] = 0x7d;
            assert(p[j * pair + page] == 2 * j + 2);
            exercise(base, 64 + j);
            _exit(0);
        }
        int st;
        assert(waitpid(pid, &st, 0) == pid);
        assert(WIFEXITED(st) && WEXITSTATUS(st) == 0);
        for (int i = 0; i < 8; ++i) assert(p[i * page] == i + 1);
    }
    /* An unresolved user write still faults after lookup and recovery. */
    assert(mprotect(base + page, page, PROT_NONE) == 0);
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        p[page] = 1;
        _exit(1);
    }
    int st;
    assert(waitpid(pid, &st, 0) == pid);
    assert(WIFSIGNALED(st) && WTERMSIG(st) == SIGSEGV);
    assert(p[0] == 1 && p[2 * page] == 3);
    assert(munmap(arena, 2 * span) == 0);
    puts("PASS invalid pair, resident peer, kernel copy, COW and remap");
    return 0;
}
