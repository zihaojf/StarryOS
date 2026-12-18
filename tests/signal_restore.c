/* A second signal queued under the handler's mask must be deliverable
 * when sigreturn restores the mask, before the next user instruction. */
#define _GNU_SOURCE
#include <assert.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

static volatile sig_atomic_t order, failed;
static sigset_t second;
static int tid;

static void handler(int signo) {
    if (signo == SIGUSR1) {
        if (order != 0) failed = 1;
        order = 1;
        if (sigprocmask(SIG_BLOCK, &second, NULL) != 0) failed = 1;
        if (syscall(SYS_tkill, tid, SIGUSR2) || order != 1) failed = 1;
        order = 2;
    } else {
        if (order != 2) failed = 1;
        order = 3;
    }
}

int main(void) {
    struct sigaction sa = { .sa_handler = handler };
    tid = syscall(SYS_gettid);
    assert(sigemptyset(&second) == 0 && sigaddset(&second, SIGUSR2) == 0);
    assert(sigemptyset(&sa.sa_mask) == 0);
    assert(sigaction(SIGUSR1, &sa, NULL) == 0);
    assert(sigaction(SIGUSR2, &sa, NULL) == 0);
    int late = 0;
    for (int i = 0; i < 128; ++i) {
        order = 0;
        assert(syscall(SYS_tkill, tid, SIGUSR1) == 0);
        if (order != 3) ++late;
        syscall(SYS_getppid);
    }
    printf("restore mask late=%d failed=%d\n", late, failed);
    return late != 0 || failed != 0;
}
