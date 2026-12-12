#define _GNU_SOURCE
#include <errno.h>
#include <limits.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { WAIT = 0, WAKE = 1, PRIVATE = 128 };
static int ready[2], private_word;
static char child_stack[65536] __attribute__((aligned(16)));

static long futex(int *word, int op, int value, const struct timespec *timeout)
{
    return syscall(SYS_futex, word, op, value, timeout, NULL, 0);
}

static int waiter(int *word, int flags)
{
    struct timespec limit = {2, 0};
    if (write(ready[1], "r", 1) != 1)
        return 2;
    return futex(word, WAIT | flags, 0, &limit) == 0 ? 0 : 3;
}

static int private_waiter(void *arg)
{
    return waiter(arg, PRIVATE);
}

static int direct_waiter(void *arg)
{
    if (write(ready[1], "r", 1) != 1)
        return 2;
    return futex(arg, WAIT | PRIVATE, 0, NULL) == 0 ? 0 : 3;
}

static int wait_ready(void)
{
    char c;
    return read(ready[0], &c, 1) == 1;
}

static int wake_one(int *word, int flags)
{
    const struct timespec pause = {0, 1000000};
    for (int attempt = 0; attempt < 200; ++attempt) {
        long n = futex(word, WAKE | flags, 1, NULL);
        if (n != 0)
            return n == 1;
        nanosleep(&pause, NULL);
    }
    return 0;
}

static int joined(pid_t pid)
{
    int status;
    return waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

int main(void)
{
    if (pipe(ready) == -1)
        return 1;
    int *shared = mmap(NULL, sizeof(*shared), PROT_READ | PROT_WRITE,
                       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (shared == MAP_FAILED)
        return 1;
    pid_t child = fork();
    if (child < 0)
        return 1;
    if (child == 0)
        _exit(waiter(shared, 0));
    if (!wait_ready())
        return 1;
    // Give the forked child time to enter its wait before testing isolation.
    const struct timespec settle = {0, 30000000};
    nanosleep(&settle, NULL);
    long private_count = futex(shared, WAKE | PRIVATE, 1, NULL);
    int shared_wake = wake_one(shared, 0);
    int child_ok = joined(child);
    printf("fork: private wake=%ld shared wake=%d child=%d\n", private_count, shared_wake, child_ok);

    child = clone(private_waiter, child_stack + sizeof(child_stack), CLONE_VM | SIGCHLD, &private_word);
    if (child < 0 || !wait_ready())
        return 1;
    int vm_wake = wake_one(&private_word, PRIVATE);
    int vm_ok = joined(child);
    printf("CLONE_VM: private wake=%d child=%d\n", vm_wake, vm_ok);
    child = clone(direct_waiter, child_stack + sizeof(child_stack), CLONE_VM | SIGCHLD, &private_word);
    if (child < 0 || !wait_ready())
        return 1;
    int direct = wake_one(&private_word, PRIVATE);
    if (!direct)
        kill(child, SIGKILL);
    int direct_ok = joined(child);
    return !(private_count == 0 && shared_wake && child_ok && vm_wake && vm_ok
             && direct && direct_ok && futex(&private_word, WAKE | PRIVATE, 1, NULL) == 0);
}
