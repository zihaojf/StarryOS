#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

/* Run with each target libc. SIGALRM bounds a wait on a misinterpreted deadline. */
enum { WAIT = 0, WAIT_BITSET = 9, WAKE_BITSET = 10, PRIVATE = 128, REALTIME = 256 };
static unsigned word;
static int failures;

static void alarm_handler(int signo) { (void)signo; }

static int64_t now(clockid_t clock)
{
    struct timespec ts;
    if (clock_gettime(clock, &ts))
        _exit(2);
    return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static struct timespec timestamp(int64_t ns)
{
    return (struct timespec){ ns / 1000000000, ns % 1000000000 };
}

static void check(const char *name, int ok)
{
    printf("%s %s\n", ok ? "ok" : "FAIL", name);
    failures += !ok;
}

static void check_wait(const char *name, int op, clockid_t clock, int relative)
{
    const int64_t delay = 20000000;
    int64_t start = now(CLOCK_MONOTONIC);
    struct timespec end = timestamp(relative ? delay : now(clock) + delay);
    alarm(1);
    long rc = syscall(SYS_futex, &word, op | PRIVATE, 0, &end, NULL, 1u);
    int error = errno;
    int64_t elapsed = now(CLOCK_MONOTONIC) - start;
    alarm(0);
    check(name, rc == -1 && error == ETIMEDOUT && elapsed >= delay && elapsed < 1000000000);
}

static void check_libc_timeouts(void)
{
    pthread_condattr_t attr;
    pthread_cond_t cond;
    pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
    sem_t sem;
    if (pthread_condattr_init(&attr) || pthread_condattr_setclock(&attr, CLOCK_MONOTONIC) ||
        pthread_cond_init(&cond, &attr) || pthread_mutex_lock(&mutex) || sem_init(&sem, 0, 0))
        _exit(2);
    struct timespec end = timestamp(now(CLOCK_MONOTONIC) + 20000000);
    check("monotonic pthread_cond_timedwait", pthread_cond_timedwait(&cond, &mutex, &end) == ETIMEDOUT);
    end = timestamp(now(CLOCK_REALTIME) + 20000000);
    check("realtime sem_timedwait", sem_timedwait(&sem, &end) == -1 && errno == ETIMEDOUT);
    pthread_mutex_unlock(&mutex);
    pthread_mutex_destroy(&mutex);
    pthread_cond_destroy(&cond);
    pthread_condattr_destroy(&attr);
    sem_destroy(&sem);
}

int main(void)
{
    struct sigaction sa = { .sa_handler = alarm_handler };
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGALRM, &sa, NULL))
        return 2;
    setvbuf(stdout, NULL, _IONBF, 0);
    check_wait("relative WAIT", WAIT, CLOCK_MONOTONIC, 1);
    check_wait("absolute monotonic WAIT_BITSET", WAIT_BITSET, CLOCK_MONOTONIC, 0);
    check_wait("absolute realtime WAIT_BITSET", WAIT_BITSET | REALTIME, CLOCK_REALTIME, 0);
    struct timespec expired = {0};
    check("realtime flag on relative wait", syscall(SYS_futex, &word, WAIT | PRIVATE | REALTIME,
          0, &expired, NULL, 0u) == -1 && errno == ENOSYS);
    check("expired matching wait", syscall(SYS_futex, &word, WAIT_BITSET | PRIVATE, 0,
          &expired, NULL, 1u) == -1 && errno == ETIMEDOUT);
    check("expired mismatched wait", syscall(SYS_futex, &word, WAIT_BITSET | PRIVATE, 1,
          &expired, NULL, 1u) == -1 && errno == EAGAIN);
    check("empty wait mask", syscall(SYS_futex, &word, WAIT_BITSET | PRIVATE, 0,
          &expired, NULL, 0u) == -1 && errno == EINVAL);
    check("empty wake mask", syscall(SYS_futex, &word, WAKE_BITSET | PRIVATE, 1,
          NULL, NULL, 0u) == -1 && errno == EINVAL);
    /* Some libcs restart interrupted waits internally. Keep a separate process
       deadline for these wrappers so regressions cannot hang the test runner. */
    signal(SIGALRM, SIG_DFL);
    alarm(2);
    check_libc_timeouts();
    alarm(0);
    return failures != 0;
}
