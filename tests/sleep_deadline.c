#define _GNU_SOURCE
#include <errno.h>
#include <inttypes.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static unsigned failures;
static volatile sig_atomic_t signaled;

static void check(int condition, const char *what)
{
    if (!condition) {
        printf("FAIL %s\n", what);
        ++failures;
    }
}

static uint64_t ns(clockid_t clock)
{
    struct timespec t;
    if (syscall(SYS_clock_gettime, clock, &t) < 0)
        exit(2);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static struct timespec as_ts(uint64_t n)
{
    return (struct timespec){n / 1000000000, n % 1000000000};
}

static uint64_t gcd(uint64_t a, uint64_t b)
{
    while (b) {
        uint64_t r = a % b;
        a = b;
        b = r;
    }
    return a;
}

static void received(int signal_number)
{
    (void)signal_number;
    signaled = 1;
}

static void check_signal(int absolute)
{
    signaled = 0;
    int ready[2];
    if (pipe(ready) < 0)
        exit(2);
    pid_t child = fork();
    if (child < 0)
        exit(2);
    if (child == 0) {
        char c;
        close(ready[1]);
        if (read(ready[0], &c, 1) != 1)
            _exit(2);
        close(ready[0]);
        struct timespec delay = as_ts(20000000);
        if (nanosleep(&delay, NULL) || kill(getppid(), SIGUSR1))
            _exit(2);
        _exit(0);
    }
    close(ready[0]);
    uint64_t before = ns(CLOCK_MONOTONIC);
    struct timespec req = as_ts((absolute ? before : 0) + 1000000000);
    struct timespec rem = {42, 99};
    if (write(ready[1], "w", 1) != 1)
        exit(2);
    close(ready[1]);
    errno = 0;
    long ret = syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC,
                       absolute ? TIMER_ABSTIME : 0, &req, &rem);
    check(ret == -1 && errno == EINTR && signaled, "signal interrupts sleep");
    if (absolute)
        check(rem.tv_sec == 42 && rem.tv_nsec == 99, "absolute sleep leaves rem untouched");
    else
        check(rem.tv_sec == 0 && rem.tv_nsec > 0 && rem.tv_nsec < 1000000000,
              "relative sleep returns remaining time");
    int status;
    check(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status),
          "signal sender exited");
}

static int reaches_deadline(uint64_t deadline)
{
    struct timespec req = as_ts(deadline);
    return syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, &req, NULL) == 0
        && ns(CLOCK_MONOTONIC) >= deadline;
}

static void check_realtime_waits(void)
{
    struct sched_param param = {.sched_priority = 1};
    if (syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &param)) {
        check(0, "set real-time scheduling policy");
        return;
    }
    check_signal(0);
    check_signal(1);
    check(reaches_deadline(ns(CLOCK_MONOTONIC) + 120000), "short real-time sleep");

    uint64_t deadline = ns(CLOCK_MONOTONIC) + 50000000;
    pid_t child = fork();
    if (child < 0)
        exit(2);
    if (!child)
        _exit(reaches_deadline(deadline) ? 0 : 2);
    check(reaches_deadline(deadline), "parent reaches shared deadline");
    int status;
    check(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status),
          "child reaches shared deadline");
    param.sched_priority = 0;
    check(syscall(SYS_sched_setscheduler, 0, SCHED_OTHER, &param) == 0,
          "restore normal scheduling policy");
}

static void check_resolution(clockid_t clock)
{
    struct timespec res;
    if (syscall(SYS_clock_getres, clock, &res))
        exit(2);
    uint64_t increment = 0, prev = ns(clock);
    for (unsigned i = 0; i < 2000; ++i) {
        uint64_t next = ns(clock);
        check(next >= prev, "monotonic clock");
        increment = gcd(increment, next - prev);
        prev = next;
    }
    printf("CLOCK id=%d quantum observed=%" PRIu64 "ns reported=%ldns\n", clock, increment, res.tv_nsec);
    check(res.tv_sec == 0 && increment > 0 && res.tv_nsec > 0 &&
          increment == (uint64_t)res.tv_nsec, "reported resolution matches measured quantum");
}

int main(void)
{
    const clockid_t measured[] = {CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_REALTIME_COARSE,
                                  CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID};
    for (unsigned i = 0; i < sizeof(measured)/sizeof(measured[0]); ++i)
        check_resolution(measured[i]);
    struct timespec zero = {0, 0}, rem = {77, 98};
    for (int trial = 0; trial < 5; ++trial) {
        uint64_t start = ns(CLOCK_MONOTONIC);
        for (unsigned i = 0; i < 1024; ++i)
            if (syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, &zero, NULL) < 0)
                return 2;
        uint64_t mid = ns(CLOCK_MONOTONIC);
        for (unsigned i = 0; i < 1024; ++i)
            if (syscall(SYS_nanosleep, &zero, &rem) < 0)
                return 2;
        printf("SLEEP empty batch past_ns=%" PRIu64 " zero_ns=%" PRIu64 "\n",
               (mid-start)/1024, (ns(CLOCK_MONOTONIC)-mid)/1024);
    }
    check(rem.tv_sec == 77 && rem.tv_nsec == 98, "zero sleep leaves rem untouched");
    const clockid_t clock_ids[] = {CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_BOOTTIME};
    for (unsigned c = 0; c < sizeof(clock_ids)/sizeof(clock_ids[0]); ++c) {
        for (int absolute = 0; absolute <= 1; ++absolute) {
            uint64_t start = ns(clock_ids[c]);
            uint64_t goal = start + 1200000;
            struct timespec req = as_ts(absolute ? goal : goal - start);
            long result = syscall(SYS_clock_nanosleep, clock_ids[c],
                                  absolute ? TIMER_ABSTIME : 0, &req, NULL);
            if (result != 0)
                printf("clock=%d absolute=%d errno=%d\n", clock_ids[c], absolute, errno);
            check(result == 0 && ns(clock_ids[c]) >= goal, "sleep reaches requested deadline");
        }
    }
    struct sigaction sa = {0};
    sa.sa_handler = received;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL))
        return 2;
    check_signal(0);
    check_signal(1);
    check_realtime_waits();
    printf("SLEEP verification failures=%u\n", failures);
    return !!failures;
}
