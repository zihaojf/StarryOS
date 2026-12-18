/* Exercise the idle-to-task transition after a sleep and after an exit.
 * Both tasks use the same virtual address and independent page contents. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { Page = 4096, Size = Page * 4, Rounds = 96 };
static const int flags = MAP_PRIVATE | MAP_ANONYMOUS;

static long long now(void)
{
    struct timespec t;
    assert(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static void nap(long long ns)
{
    long long end = now() + ns;
    struct timespec t = {end / 1000000000, end % 1000000000};
    assert(clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, NULL) == 0);
    assert(now() >= end);
}

int main(void)
{
    unsigned char *p = mmap(NULL, Size, PROT_READ | PROT_WRITE, flags, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < Rounds; ++i) {
        int pair[2], status;
        // A display name inherited at fork must not select the idle role.
        if (i == Rounds / 2)
            assert(prctl(PR_SET_NAME, "idle", 0, 0, 0) == 0);
        assert(pipe(pair) == 0);
        for (int j = 0; j < 4; ++j)
            p[j * Page] = i + j;
        pid_t pid = fork();
        assert(pid >= 0);
        if (!pid) {
            assert(close(pair[0]) == 0);
            for (int j = 0; j < 4; ++j) {
                assert(p[j * Page] == i + j);
                p[j * Page] += 100;
            }
            nap(250000);
            assert(write(pair[1], p, 1) == 1);
            // Let the reader park while the writer is asleep.
            nap(1500000);
            assert(write(pair[1], p + Page, 1) == 1);
            nap(500000);
            assert(mprotect(p, Page, PROT_READ) == 0);
            assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, p) == -1 && errno == EFAULT);
            for (int j = 0; j < 4; ++j)
                assert(p[j * Page] == i + j + 100);
            assert(munmap(p, Size) == 0);
            _exit(0);
        }
        assert(close(pair[1]) == 0);
        unsigned char token;
        assert(read(pair[0], &token, 1) == 1 && token == i + 100);
        assert(read(pair[0], &token, 1) == 1 && token == i + 101);
        assert(close(pair[0]) == 0);
        nap(2000000);
        assert(waitpid(pid, &status, 0) == pid && status == 0);
        for (int j = 0; j < 4; ++j)
            assert(p[j * Page] == i + j);
        assert(mmap(p, Size, PROT_READ | PROT_WRITE, flags | MAP_FIXED, -1, 0) == p);
        nap(125000);
        for (int j = 0; j < 4; ++j)
            assert(!p[j * Page]);
    }
    assert(munmap(p, Size) == 0);
    puts("idle translations passed");
    return 0;
}
