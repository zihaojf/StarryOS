// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { SERIAL = 4096, N = 96 };
static _Thread_local uintptr_t cookie = 7;
static pthread_barrier_t ready;
static long tids[N];

static void *worker(void *arg)
{
    uintptr_t i = (uintptr_t)arg;
    assert(cookie == 7);
    cookie = i + 100;
    long tid = syscall(SYS_gettid);
    assert(tid > 0);
    if (i < N) {
        tids[i] = tid;
        pthread_barrier_wait(&ready);
    } else {
        tids[0] = tid;
    }
    assert(cookie == i + 100 && syscall(SYS_gettid) == tid);
    return (void *)cookie;
}

int main(void)
{
    pthread_t threads[N];
    void *ret;
    long prev = 0;
    for (uintptr_t i = N; i < N + SERIAL; i++) {
        assert(!pthread_create(threads, NULL, worker, (void *)i));
        assert(!pthread_join(threads[0], &ret));
        assert((uintptr_t)ret == i + 100 && tids[0] != prev);
        prev = tids[0];
    }
    assert(!pthread_barrier_init(&ready, NULL, N + 1));
    for (int round = 0; round < 4; round++) {
        for (uintptr_t i = 0; i < N; i++)
            assert(!pthread_create(&threads[i], NULL, worker, (void *)i));
        pthread_barrier_wait(&ready);
        for (int i = N - 1; i >= 0; i--) {
            assert(!pthread_join(threads[i], &ret));
            assert((uintptr_t)ret == i + 100);
            for (int j = i + 1; j < N; j++)
                assert(tids[i] != tids[j]);
        }
    }
    assert(cookie == 7);
    assert(!pthread_barrier_destroy(&ready));
    puts("PASS thread reuse");
    return 0;
}
