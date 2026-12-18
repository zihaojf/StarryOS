/* On one CPU a FIFO task keeps its place when a higher priority
 * task preempts it. Wakeups and voluntary yields join the tail. */
#define _GNU_SOURCE
#include <assert.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void policy(pid_t pid, int priority)
{
    struct sched_param param = { .sched_priority = priority };
    assert(syscall(SYS_sched_setscheduler, pid, priority ? SCHED_FIFO : SCHED_OTHER,
                   &param) == 0);
}

static void put(int fd, char c)
{
    assert(write(fd, &c, 1) == 1);
}

static char get(int fd)
{
    char c;
    assert(read(fd, &c, 1) == 1);
    return c;
}

static int run(int change_priority)
{
    int log[2], wake[3];
    pid_t child[3];
    assert(pipe(log) == 0);
    for (int i = 0; i < 3; i++) {
        int start[2];
        assert(pipe(start) == 0);
        child[i] = fork();
        assert(child[i] >= 0);
        if (!child[i]) {
            close(log[0]);
            close(start[1]);
            policy(0, i == 2 ? 40 : 20);
            put(log[1], 'r');
            assert(get(start[0]) == 'g');
            put(log[1], "BCH"[i]);
            _exit(0);
        }
        close(start[0]);
        wake[i] = start[1];
        assert(get(log[0]) == 'r');
    }
    policy(0, 20);
    put(wake[0], 'g');
    put(wake[1], 'g');
    if (change_priority) {
        /* Relocate a queued peer, exercising both head and bucket removal. */
        policy(child[0], 10);
        policy(child[0], 20);
    }
    put(wake[2], 'g');
    put(log[1], 'A');
    assert(sched_yield() == 0);
    put(log[1], 'Y');
    policy(0, 0);
    char order[6] = {0};
    for (int i = 0; i < 5; i++) order[i] = get(log[0]);
    printf("FIFO order %s\n", order);
    for (int i = 0; i < 3; i++) {
        int st;
        assert(waitpid(child[i], &st, 0) == child[i]);
        assert(WIFEXITED(st) && WEXITSTATUS(st) == 0);
        close(wake[i]);
    }
    close(log[0]);
    close(log[1]);
    return strcmp(order, change_priority ? "HACBY" : "HABCY") != 0;
}

int main(void)
{
    int failures = run(0);
    failures += run(1);
    return failures != 0;
}
