// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise direct TID slots, hash-table collisions and the thread-group window.
// Build as a standalone userspace test with -O2 -static -pthread.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { N = 288, SLOTS = 256 };
/* Empty Linux robust_list_head, independent of the libc's internal layout. */
struct head {
    void *next;
    long futex_offset;
    void *pending;
};
struct worker {
    pthread_t thread;
    sem_t ready, leave;
    struct head head;
    int tid, expected;
};
static struct worker batch[N], extra;
static _Thread_local volatile sig_atomic_t hits;

static void on_usr1(int signo)
{
    if (signo == SIGUSR1)
        hits++;
}

static void wait_for(sem_t *s)
{
    while (sem_wait(s) != 0)
        assert(errno == EINTR);
}

static void *worker_main(void *arg)
{
    struct worker *w = arg;
    sigset_t usr1;
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    assert(!pthread_sigmask(SIG_BLOCK, &usr1, NULL));
    assert(hits == 0);
    w->tid = syscall(SYS_gettid);
    assert(w->tid > 0);

    void *saved;
    size_t size;
    assert(syscall(SYS_get_robust_list, 0, &saved, &size) == 0);
    assert(size == sizeof(w->head));
    w->head.next = &w->head;
    assert(syscall(SYS_set_robust_list, &w->head, size) == 0);
    assert(syscall(SYS_set_robust_list, NULL, size - 1) == -1 && errno == EINVAL);
    assert(!sem_post(&w->ready));
    wait_for(&w->leave);

    assert(hits == 0);
    assert(!pthread_sigmask(SIG_UNBLOCK, &usr1, NULL));
    assert(hits == w->expected);
    assert(syscall(SYS_gettid) == w->tid);
    assert(syscall(SYS_set_robust_list, saved, size) == 0);
    return w;
}

static void live(struct worker *w)
{
    void *ptr = NULL;
    size_t len = 0;
    assert(syscall(SYS_tgkill, getpid(), w->tid, 0) == 0);
    assert(syscall(SYS_get_robust_list, w->tid, &ptr, &len) == 0);
    assert(ptr == &w->head && len == sizeof(w->head));
}

static void start(struct worker *w)
{
    w->expected = 0;
    assert(!sem_init(&w->ready, 0, 0));
    assert(!sem_init(&w->leave, 0, 0));
    assert(!pthread_create(&w->thread, NULL, worker_main, w));
    wait_for(&w->ready);
    live(w);
}

static void mark(struct worker *w)
{
    assert(syscall(SYS_tgkill, getpid(), w->tid, SIGUSR1) == 0);
    w->expected = 1;
}

static void gone(int tid)
{
    /* clear_child_tid can wake a joiner just before unregistration. */
    for (int i = 0; i < 128; ++i) {
        if (syscall(SYS_tgkill, getpid(), tid, 0) == -1) {
            assert(errno == ESRCH);
            void *ptr;
            size_t len;
            assert(syscall(SYS_get_robust_list, tid, &ptr, &len) == -1 && errno == ESRCH);
            return;
        }
        sched_yield();
    }
    assert(!"stale TID");
}

static void finish(struct worker *w)
{
    void *result = NULL;
    assert(!sem_post(&w->leave));
    assert(!pthread_join(w->thread, &result));
    assert(result == w);
    gone(w->tid);
    assert(!sem_destroy(&w->ready));
    assert(!sem_destroy(&w->leave));
}

static void check_count(int n)
{
    char buf[1024], *tail = NULL;
    int fd = open("/proc/self/stat", O_RDONLY);
    assert(fd >= 0);
    ssize_t bytes = read(fd, buf, sizeof(buf) - 1);
    assert(bytes > 0);
    buf[bytes] = 0;
    assert(close(fd) == 0);
    char *end = strrchr(buf, ')');
    assert(end);
    char *word = strtok_r(end + 1, " ", &tail);
    for (int field = 3; field < 20; ++field) {
        assert(word);
        word = strtok_r(NULL, " ", &tail);
    }
    assert(word && atoi(word) == n);
}

static void check_alias(void)
{
    /* The kernel must fetch the input mask before writing oldset. */
    _Alignas(8) unsigned char buf[16];
    uint64_t bit = UINT64_C(1) << (SIGUSR1 - 1), saved, old, observed;
    assert(syscall(SYS_rt_sigprocmask, SIG_UNBLOCK, &bit, &saved, sizeof(bit)) == 0);
    memcpy(buf + 1, &bit, sizeof(bit));
    assert(syscall(SYS_rt_sigprocmask, SIG_BLOCK, buf + 1, buf + 1, sizeof(bit)) == 0);
    memcpy(&old, buf + 1, sizeof(old));
    assert(syscall(SYS_rt_sigprocmask, SIG_SETMASK, &saved, &observed, sizeof(bit)) == 0);
    assert(!(old & bit) && (observed & bit));
}

int main(void)
{
    struct sigaction action = { .sa_handler = on_usr1 };
    sigemptyset(&action.sa_mask);
    assert(!sigaction(SIGUSR1, &action, NULL));
    check_count(1);
    for (int i = 0; i < N; ++i)
        start(&batch[i]);
    check_count(N + 1);

    int first[SLOTS] = {0}, a = -1, b = -1;
    for (int i = 0; i < N; ++i) {
        live(&batch[i]);
        int index = batch[i].tid & (SLOTS - 1);
        if (!first[index])
            first[index] = i + 1;
        else if (a < 0) {
            a = first[index] - 1;
            b = i;
        }
    }
    assert(a >= 0 && b > a && batch[a].tid != batch[b].tid);
    struct worker *primary = &batch[a], *collision = &batch[b];
    mark(primary);
    finish(primary);
    live(collision);
    for (int i = 0; i < N; ++i) {
        if (i != a && i != b)
            finish(&batch[i]);
    }
    /* The bitmap is empty, but a worker in the sparse set remains. */
    check_count(2);
    live(collision);

    /* Reuse a vacated direct slot while the overflow entry is alive. */
    for (int i = 0; ; ++i) {
        assert(i < SLOTS * 4);
        start(&extra);
        if (((extra.tid ^ collision->tid) & (SLOTS - 1)) == 0)
            break;
        finish(&extra);
    }
    assert(extra.tid != collision->tid && extra.tid != primary->tid);
    check_count(3);
    gone(primary->tid);
    live(collision);
    live(&extra);
    mark(collision);
    finish(collision);
    live(&extra);
    check_count(2);
    mark(&extra);
    finish(&extra);
    check_count(1);

    /* The next first worker establishes an independent bitmap window. */
    start(&extra);
    check_count(2);
    finish(&extra);
    check_count(1);
    puts("PASS TID collisions and thread counts");
    check_alias();
    puts("PASS thread directory and signal masks");
    return 0;
}
