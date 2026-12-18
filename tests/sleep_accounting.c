/* Exercise wall-clock and CPU timers across both ordinary and FIFO waits. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t alarm_seen, prof_seen;

static void handler(int signo) {
    if (signo == SIGALRM) ++alarm_seen;
    if (signo == SIGPROF) prof_seen = 1;
}

static uint64_t ns(clockid_t clock) {
    struct timespec ts;
    assert(clock_gettime(clock, &ts) == 0);
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static int measure(int rt, int active, unsigned usec, int iterations) {
    struct sched_param sched = { .sched_priority = rt };
    struct timespec req = { 0, usec * 1000L };
    assert(syscall(SYS_sched_setscheduler, 0, rt ? SCHED_FIFO : SCHED_OTHER, &sched) == 0);
    uint64_t wall0 = ns(CLOCK_MONOTONIC);
    uint64_t cpu0 = ns(CLOCK_THREAD_CPUTIME_ID);
    for (int i = 0; i < iterations; ++i) {
        if (i % 2) {
            assert(nanosleep(&req, NULL) == 0);
        } else {
            uint64_t end = ns(CLOCK_MONOTONIC) + req.tv_nsec;
            struct timespec abs = { end / 1000000000, end % 1000000000 };
            assert(clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &abs, NULL) == 0);
            assert(ns(CLOCK_MONOTONIC) >= end);
        }
    }
    uint64_t cpu = ns(CLOCK_THREAD_CPUTIME_ID) - cpu0;
    uint64_t wall = ns(CLOCK_MONOTONIC) - wall0;
    printf("sleep cpu rt=%d active=%d us=%u n=%d cpu=%" PRIu64 " wall=%" PRIu64 "\n",
           rt, active, usec, iterations, cpu, wall);
    assert(wall >= (uint64_t)iterations * req.tv_nsec);
    return cpu * 2 >= wall;
}

int main(void) {
    int failed = measure(0, 0, 50000, 2);
    failed += measure(1, 0, 1000, 80);
    int fd = open("/dev/cpu_dma_latency", O_RDWR);
    int32_t val = 0;
    assert(fd >= 0 && write(fd, &val, sizeof(val)) == sizeof(val));
    failed += measure(1, 1, 1000, 80);
    failed += measure(1, 1, 50000, 2);
    struct sigaction sa = {.sa_handler = handler};
    assert(sigemptyset(&sa.sa_mask) == 0);
    assert(sigaction(SIGALRM, &sa, NULL) == 0);
    assert(sigaction(SIGPROF, &sa, NULL) == 0);
    struct itimerval timer = {.it_value = {0, 20000}};
    assert(setitimer(ITIMER_PROF, &timer, NULL) == 0);
    timer.it_value.tv_usec = 60000;
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    struct timespec req = {1, 0}, rem = {};
    int ret = nanosleep(&req, &rem);
    int error = errno;
    printf("sleep signal ret=%d errno=%d remaining=%ld alarm=%d prof=%d\n",
           ret, error, rem.tv_nsec, alarm_seen, prof_seen);
    failed += ret != -1 || error != EINTR || !alarm_seen || prof_seen || rem.tv_nsec == 0;
    struct itimerval pending;
    assert(getitimer(ITIMER_PROF, &pending) == 0);
    assert(pending.it_value.tv_usec > 0 && !prof_seen);
    uint64_t start = ns(CLOCK_MONOTONIC);
    while (!prof_seen && ns(CLOCK_MONOTONIC) - start < 500000000)
        syscall(SYS_getpid);
    assert(prof_seen);
    alarm_seen = 0;
    timer.it_interval.tv_usec = timer.it_value.tv_usec = 20000;
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    for (int i = 1; i <= 4; ++i) {
        assert(nanosleep(&req, &rem) == -1 && errno == EINTR);
        assert(getitimer(ITIMER_REAL, &pending) == 0);
        assert(alarm_seen >= i && pending.it_interval.tv_usec == 20000);
    }
    timer = (struct itimerval){0};
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    int alarms = alarm_seen;
    req = (struct timespec){0, 40000000};
    assert(nanosleep(&req, NULL) == 0 && alarms == alarm_seen);
    assert(close(fd) == 0);
    printf("sleep accounting failures=%d\n", failed);
    return failed != 0;
}
