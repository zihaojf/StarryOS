// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>

static void *worker(void *unused)
{
    sigset_t mask, before, pending;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    assert(!pthread_sigmask(SIG_BLOCK, &mask, &before));
    assert(!sigismember(&before, SIGUSR1));
    assert(!sigpending(&pending) && !sigismember(&pending, SIGUSR1));
    stack_t stack;
    assert(!sigaltstack(NULL, &stack));
    assert(stack.ss_flags & SS_DISABLE);
    static _Thread_local char storage[16384];
    stack = (stack_t){ .ss_sp = storage, .ss_size = sizeof storage };
    assert(!sigaltstack(&stack, NULL));
    assert(!pthread_kill(pthread_self(), SIGUSR1));
    assert(!sigpending(&pending) && sigismember(&pending, SIGUSR1));
    return unused;
}

int main(void)
{
    for (int i = 0; i < 512; ++i) {
        pthread_t tid;
        assert(!pthread_create(&tid, NULL, worker, NULL));
        assert(!pthread_join(tid, NULL));
    }
    puts("PASS fresh signal masks, pending queues and stacks");
}
