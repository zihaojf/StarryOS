#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { perror(#x); _exit(1); } } while (0)

static volatile sig_atomic_t interrupted;

static void on_signal(int signo)
{
    interrupted = signo;
}

static uint64_t now(void)
{
    struct timespec t;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static long sleep_to(uint64_t deadline)
{
    struct timespec t = {deadline / 1000000000, deadline % 1000000000};
    return syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, &t, NULL);
}

static void reap(pid_t pid)
{
    int status;
    CHECK(waitpid(pid, &status, 0) == pid);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

/* Put an ordinary timer ahead of, behind, or level with a FIFO timer.
 * Keep a third task runnable and crossing the user/kernel boundary. */
static void exercise(int ordinary_first, int cancel)
{
    int p[2];
    printf("timers first=%s cancel=%d\n", ordinary_first ? "normal" : "fifo", cancel);
    fflush(stdout);
    CHECK(pipe(p) == 0);
    const uint64_t start = now();
    const uint64_t early = start + 30000000, late = start + 60000000;
    pid_t children[2];
    for (int i = 0; i < 2; ++i) {
        int rt = i == ordinary_first;
        uint64_t deadline = i == 0 ? early : late;
        children[i] = fork();
        CHECK(children[i] >= 0);
        if (children[i] == 0) {
            close(p[0]);
            if (rt) {
                struct sched_param param = {.sched_priority = 2};
                CHECK(syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &param) == 0);
            }
            CHECK(write(p[1], "r", 1) == 1);
            close(p[1]);
            if (cancel && i == 0) {
                CHECK(sleep_to(start + 1000000000) == -1 && errno == EINTR);
                CHECK(interrupted == SIGUSR1);
                deadline = late;
            }
            CHECK(sleep_to(deadline) == 0);
            CHECK(now() >= deadline);
            _exit(0);
        }
        char ready;
        CHECK(read(p[0], &ready, 1) == 1 && ready == 'r');
    }
    close(p[0]);
    close(p[1]);
    if (cancel) {
        CHECK(sleep_to(now() + 5000000) == 0);
        CHECK(kill(children[0], SIGUSR1) == 0);
    }
    while (now() < late)
        CHECK(syscall(SYS_getpid) > 0);
    reap(children[0]);
    reap(children[1]);
    uint64_t end = now() + 300000;
    CHECK(sleep_to(end) == 0 && now() >= end);
}

int main(void)
{
    struct sigaction sa = {.sa_handler = on_signal};
    sigemptyset(&sa.sa_mask);
    CHECK(sigaction(SIGUSR1, &sa, NULL) == 0);
    for (int cancel = 0; cancel <= 1; ++cancel)
        for (int first = 0; first <= 1; ++first)
            exercise(first, cancel);
    puts("mixed timers passed");
    return 0;
}
