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

static volatile sig_atomic_t received;

static void handler(int signo)
{
    received = signo;
}

static void clocks(void)
{
    size_t len = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, 2 * len, PROT_READ | PROT_WRITE,
                      MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    assert(area != MAP_FAILED);
    struct timespec *ts = (void *)(area + len - sizeof(*ts) / 2);
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, ts) == 0);
    assert(ts->tv_nsec >= 0 && ts->tv_nsec < 1000000000L);
    assert(mprotect(area + len, len, PROT_READ) == 0);
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, ts) == -1 && errno == EFAULT);
    assert(syscall(SYS_clock_gettime, CLOCK_REALTIME, area + len) == -1 && errno == EFAULT);
    assert(syscall(SYS_clock_gettime, CLOCK_REALTIME, NULL) == -1 && errno == EFAULT);
    assert(syscall(SYS_clock_gettime, 1234567, NULL) == -1 && errno == EINVAL);
    assert(munmap(area, 2 * len) == 0);
}

int main(void)
{
    clocks();
    assert(syscall(9999) == -1 && errno == ENOSYS);
    struct sigaction sa = {.sa_handler = handler};
    sigemptyset(&sa.sa_mask);
    assert(sigaction(SIGUSR1, &sa, NULL) == 0);
    pid_t self = getpid(), parent = getppid();
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        assert(syscall(SYS_getppid) == self);
        struct timespec delay = {.tv_nsec = 5000000};
        assert(nanosleep(&delay, NULL) == 0);
        assert(kill(self, SIGUSR1) == 0);
        _exit(0);
    }
    for (int i = 0; i < 1000000 && !received; ++i) {
        assert(syscall(SYS_gettid) == self);
        assert(syscall(SYS_getpid) == self);
        assert(syscall(SYS_getppid) == parent);
    }
    assert(received == SIGUSR1);
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int i = 0; i < 4096; ++i) {
        struct timespec t;
        assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &t) == 0);
        assert(t.tv_nsec >= 0 && t.tv_nsec < 1000000000L);
    }
    puts("syscall return passed");
    return 0;
}
