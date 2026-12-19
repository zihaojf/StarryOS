#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static unsigned char stack[65536] __attribute__((aligned(16)));
static volatile int marker;
static volatile unsigned char *area;
static int gate[2];

static void keep_handler(int signo) { (void)signo; }

static int worker(void *arg)
{
    int mode = (intptr_t)arg;
    usleep(18000);
    assert(marker == 0);
    marker = 1;
    area[0] = 83;
    char fd[16];
    snprintf(fd, sizeof(fd), "%d", gate[0]);
    char *const args[] = { "vfork_shared", fd, NULL };
    char *const env[] = { NULL };
    assert(execve("/absent/executable", args, env) == -1 && errno == ENOENT);
    usleep(12000);
    assert(marker == 1);
    marker = 2;
    area[4096] = 42;
    if (mode == 1) {
        close(gate[1]);
        execve("/musl/vfork_shared", args, env);
        _exit(90);
    }
    if (mode == 2) {
        kill(getpid(), SIGKILL);
        _exit(91);
    }
    _exit(17);
}

int main(int argc, char **argv)
{
    if (argc > 1) {
        assert(!marker && !area);
        for (int i = 0; i < 5; ++i) sched_yield();
        char byte;
        assert(read(atoi(argv[1]), &byte, 1) == 1 && byte == 'x');
        _exit(23);
    }
    area = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(area != MAP_FAILED);
    assert(!pipe(gate));
    for (int i = 0; i < 12; ++i) {
        int mode = i % 4;
        marker = 0;
        area[0] = area[4096] = 0;
        int flags = CLONE_VFORK | SIGCHLD;
        if (mode != 3) flags |= CLONE_VM;
        if (mode == 1) {
            struct sigaction sa = { .sa_handler = keep_handler };
            sigemptyset(&sa.sa_mask);
            assert(!sigaction(SIGUSR1, &sa, NULL));
            if (i == 5) flags |= CLONE_SIGHAND;
        }
        int pid = clone(worker, stack + sizeof(stack), flags, (void *)(intptr_t)mode);
        assert(pid > 0);
        if (mode == 3) {
            assert(!marker && !area[0] && !area[4096]);
        } else {
            assert(marker == 2 && area[0] == 83 && area[4096] == 42);
        }
        marker = 9;
        if (mode == 1) {
            struct sigaction sa;
            assert(write(gate[1], "x", 1) == 1);
            assert(!sigaction(SIGUSR1, NULL, &sa));
            assert(sa.sa_handler == keep_handler);
        }
        int status;
        assert(waitpid(pid, &status, 0) == pid);
        if (mode == 2) assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
        else assert(WIFEXITED(status) && WEXITSTATUS(status) == (mode == 1 ? 23 : 17));
    }
    puts("PASS vfork shared VM, failed exec, release on exec/exit and private clone");
    return 0;
}
