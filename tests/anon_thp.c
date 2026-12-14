#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

enum { P = 4096, H = 512 * P, RW = PROT_READ | PROT_WRITE,
       ANON = MAP_PRIVATE | MAP_ANONYMOUS };

static void resident(void *base) {
    unsigned char vec[512];
    assert(mincore(base, H, vec) == 0);
    for (int i = 0; i < 512; ++i)
        assert(vec[i] & 1);
}

static void wait_child(pid_t pid, int sig) {
    int status;
    assert(waitpid(pid, &status, 0) == pid);
    if (sig)
        assert(WIFSIGNALED(status) && WTERMSIG(status) == sig);
    else
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void inaccessible(unsigned char *ptr, int write_access) {
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        if (write_access)
            *(volatile unsigned char *)ptr = 42;
        else
            (void)*(volatile unsigned char *)ptr;
        _exit(77);
    }
    wait_child(pid, SIGSEGV);
}

static void split_and_share(void) {
    unsigned char *p = mmap(NULL, H + P, RW, ANON, -1, 0);
    assert(p != MAP_FAILED && !((uintptr_t)p % H));
    p[17 * P] = 91;
    resident(p);
    unsigned char vec[2];
    assert(mincore(p + H - P, 2 * P, vec) == 0 && (vec[0] & 1) && !(vec[1] & 1));
    assert(p[0] == 0 && p[H - 1] == 0);
    p[0] = 13;
    p[H - 1] = 37;
    p[H] = 19;
    assert(!mprotect(p, H, PROT_NONE));
    puts("THP no read");
    inaccessible(p + 17 * P, 0);
    assert(!mprotect(p, H, RW));
    assert(p[17 * P] == 91);
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        assert(!mprotect(p, H, PROT_READ) && !mprotect(p, H, RW));
        p[17 * P] = 55;
        p[H - 1] = 77;
        assert(!munmap(p, P));
        assert(p[17 * P] == 55 && p[H - 1] == 77 && p[H] == 19);
        _exit(0);
    }
    wait_child(pid, 0);
    assert(p[0] == 13 && p[17 * P] == 91 && p[H - 1] == 37);
    p[0] = 23;
    assert(!mprotect(p + 17 * P, P, PROT_READ));
    puts("THP no write");
    inaccessible(p + 17 * P, 1);
    assert(!mprotect(p + 17 * P, P, RW));
    assert(!munmap(p + 17 * P, P));
    assert(mincore(p + 17 * P, P, vec) == -1 && errno == ENOMEM);
    assert(mmap(p + 17 * P, P, RW, ANON | MAP_FIXED, -1, 0) == p + 17 * P);
    assert(p[17 * P] == 0 && p[0] == 23 && p[H - 1] == 37 && p[H] == 19);
    assert(!munmap(p, H + P));
}

static void heap(void) {
    uintptr_t old = syscall(SYS_brk, 0);
    uintptr_t start = (old + H - 1) & ~(uintptr_t)(H - 1);
    uintptr_t end = start + H;
    assert((uintptr_t)syscall(SYS_brk, end) == end);
    unsigned char *p = (void *)start;
    p[0] = 7;
    resident(p);
    p[H - 1] = 41;
    assert((uintptr_t)syscall(SYS_brk, end - P) == end - P);
    assert((uintptr_t)syscall(SYS_brk, end) == end);
    assert(p[0] == 7 && p[H - 1] == 0);
    assert((uintptr_t)syscall(SYS_brk, old) == old);
}

// Drop an intact parent mapping while its child retains a mix of private
// and shared base pages. Reusing the original extent must not corrupt either.
static void mixed_owners(void) {
    unsigned char *p = mmap(NULL, H, RW, ANON, -1, 0);
    assert(p != MAP_FAILED);
    p[0] = 21;
    p[H - 1] = 81;
    int ready[2], go[2];
    char token;
    assert(!pipe(ready) && !pipe(go));
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        close(ready[0]);
        close(go[1]);
        p[0] = 45;
        assert(!munmap(p + 7 * P, P));
        assert(write(ready[1], "a", 1) == 1);
        assert(read(go[0], &token, 1) == 1);
        assert(p[0] == 45 && p[H - 1] == 81);
        p[H - 1] = 99;
        _exit(0);
    }
    close(ready[1]);
    close(go[0]);
    assert(read(ready[0], &token, 1) == 1);
    assert(p[0] == 21 && p[H - 1] == 81);
    assert(!munmap(p, H));
    assert(mmap(p, H, RW, ANON | MAP_FIXED, -1, 0) == p);
    p[H - 1] = 1;
    assert(write(go[1], "b", 1) == 1);
    wait_child(pid, 0);
    assert(p[0] == 0 && p[H - 1] == 1);
    assert(!munmap(p, H));
    close(ready[0]);
    close(go[1]);
}

static void stride_and_sparse(void) {
    unsigned char *p = mmap(NULL, 5 * H, RW, ANON, -1, 0);
    assert(p != MAP_FAILED && !((uintptr_t)p % H));
    unsigned char vec[2];
    p[0] = 23;
    resident(p);
    p[H + 3 * P] = 45;
    resident(p + H);
    p[4 * H + 17 * P] = 67;
    assert(!mincore(p + 4 * H + 17 * P, 2 * P, vec));
    assert((vec[0] & 1) && !(vec[1] & 1));
    assert(p[0] == 23 && p[H + 3 * P] == 45 && p[4 * H + 17 * P] == 67);
    assert(!munmap(p, 5 * H));
}

int main(void) {
    setbuf(stdout, NULL);
    puts("THP heap");
    heap();
    puts("THP fork and protect");
    split_and_share();
    puts("THP partial unmap and reuse");
    unsigned char *p = mmap(NULL, 2 * H, RW, ANON | MAP_POPULATE, -1, 0);
    assert(p != MAP_FAILED);
    resident(p);
    resident(p + H);
    p[0] = 12;
    p[2 * H - 1] = 34;
    assert(!munmap(p + H - P, 2 * P));
    assert(p[0] == 12 && p[2 * H - 1] == 34);
    assert(!munmap(p, 2 * H));
    for (int i = 0; i < 32; ++i) {
        assert(mmap(p, H, RW, ANON | MAP_FIXED, -1, 0) == p);
        p[0] = i;
        resident(p);
        assert(p[H - 1] == 0);
        p[H - 1] = 99;
        assert(!munmap(p, H));
    }
    stride_and_sparse();
    mixed_owners();
    puts("PASS anonymous THP");
    return 0;
}
