/* Concurrent private mappings of the same virtual ranges must remain
 * isolated while translations change size, permissions and ownership. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum {
    PAGE = 4096, SPAN = 8 * PAGE, PAGES = 24, N = 24, ROUNDS = 96,
    RW = PROT_READ | PROT_WRITE, ANON = MAP_PRIVATE | MAP_ANONYMOUS
};

static void exercise(unsigned char *start, unsigned id, int rx, int tx)
{
    volatile unsigned char *p = start;
    for (unsigned i = 0; i < PAGES; i++) {
        assert(p[i * PAGE] == i);
        p[i * PAGE] = id + i;
    }

    for (unsigned n = 0; n < ROUNDS; n++) {
        unsigned char token;
        assert(read(rx, &token, 1) == 1 && token == n);
        for (unsigned i = 0; i < PAGES; i++) {
            unsigned slot = (i * 5 + n) % PAGES;
            assert(p[slot * PAGE] == id + slot + n);
            p[slot * PAGE]++;
        }
        if (n % 4 == 3) {
            unsigned slot = (n / 4 + id) % PAGES;
            unsigned char *target = start + slot * PAGE;
            unsigned peer = slot ^ 1;
            assert(mprotect(target, PAGE, PROT_READ) == 0);
            errno = 0;
            assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, target) == -1);
            assert(errno == EFAULT);
            assert(p[slot * PAGE] == id + slot + n + 1);
            assert(p[peer * PAGE] == id + peer + n + 1);
            assert(mmap(target, PAGE, RW, ANON | MAP_FIXED, -1, 0) == target);
            assert(p[slot * PAGE] == 0);
            p[slot * PAGE] = id + slot + n + 1;
            assert(p[peer * PAGE] == id + peer + n + 1);
        }
        assert(write(tx, &token, 1) == 1);
    }
}

int main(void)
{
    size_t bytes = PAGES * PAGE + SPAN;
    unsigned char *raw = mmap(NULL, bytes, RW, ANON, -1, 0);
    assert(raw != MAP_FAILED);
    unsigned char *start = raw + (-(uintptr_t)raw & (SPAN - 1));
    for (unsigned i = 0; i < PAGES; i++) start[i * PAGE] = i;

    struct { int tx, rx; pid_t pid; } child[N];
    for (unsigned i = 0; i < N; i++) {
        int a[2], b[2];
        assert(pipe(a) == 0 && pipe(b) == 0);
        pid_t pid = fork();
        assert(pid >= 0);
        if (pid == 0) {
            for (unsigned j = 0; j < i; j++) {
                close(child[j].tx);
                close(child[j].rx);
            }
            close(a[1]);
            close(b[0]);
            exercise(start, i + 1, a[0], b[1]);
            _exit(0);
        }
        close(a[0]);
        close(b[1]);
        child[i].pid = pid;
        child[i].tx = a[1];
        child[i].rx = b[0];
    }
    for (unsigned n = 0; n < ROUNDS; n++) {
        for (unsigned i = 0; i < N; i++) {
            unsigned j = (n + i * 7) % N;
            unsigned char token = n, reply;
            assert(write(child[j].tx, &token, 1) == 1);
            assert(read(child[j].rx, &reply, 1) == 1 && reply == token);
        }
    }
    for (unsigned i = 0; i < N; i++) {
        int st;
        assert(waitpid(child[i].pid, &st, 0) == child[i].pid);
        assert(WIFEXITED(st) && WEXITSTATUS(st) == 0);
        close(child[i].tx);
        close(child[i].rx);
    }
    for (unsigned i = 0; i < PAGES; i++) assert(start[i * PAGE] == i);
    assert(munmap(raw, bytes) == 0);
    puts("PASS concurrent address spaces, protection and page replacement");
    return 0;
}
