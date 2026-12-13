#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sys/time.h>
#include <sched.h>
#include <signal.h>
#include <sys/mman.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_registers(uint64_t value) {
    uint64_t actual;
    for (int i = 0; i < 500; ++i) {
#if defined(__loongarch__)
        uint64_t upper;
        __asm__ volatile(
            "movgr2fr.d $f24, %[value]\n\t"
            "vinsgr2vr.d $vr24, %[high], 1\n\t"
            "li.d $a7, %[nr]\n\tsyscall 0\n\t"
            "movfr2gr.d %[actual], $f24\n\t"
            "vpickve2gr.d %[upper], $vr24, 1"
            : [actual] "=&r"(actual), [upper] "=&r"(upper)
            : [value] "r"(value), [high] "r"(~value), [nr] "i"(SYS_sched_yield)
            : "$a0", "$a7", "$f24", "memory");
        assert(upper == ~value);
#elif defined(__riscv)
        __asm__ volatile(
            "fmv.d.x fs0, %[value]\n\tli a7, %[nr]\n\tecall\n\tfmv.x.d %[actual], fs0"
            : [actual] "=r"(actual) : [value] "r"(value), [nr] "i"(SYS_sched_yield)
            : "a0", "a7", "fs0", "memory");
#endif
        assert(actual == value);
        ++value;
    }
}

// Alternating wakeups must preserve separate mappings of the same VA.
// Split a candidate large translation, use a base pair, then restore its
// permissions and touch both halves again. Repeat after the child exits.
static void verify_switch_mappings(void) {
    enum { page = 4096, region = 8 * page };
    unsigned char *raw = mmap(NULL, 2 * region, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(raw != MAP_FAILED);
    volatile unsigned char *base = (void *)(((uintptr_t)raw + region - 1) &
                                            ~(uintptr_t)(region - 1));
    for (unsigned i = 0; i < 8; ++i) base[i * page] = 0x10 + i;
    for (unsigned round = 0; round < 12; ++round) {
        int request[2], reply[2];
        assert(pipe(request) == 0 && pipe(reply) == 0);
        pid_t pid = fork();
        assert(pid >= 0);
        int child = pid == 0;
        int rx = child ? request[0] : reply[0];
        int tx = child ? reply[1] : request[1];
        close(child ? request[1] : reply[1]);
        close(child ? reply[0] : request[0]);
        unsigned char marker = child ? 0x40 + round : 0x10;
        for (unsigned i = 0; i < 8; ++i) {
            assert(base[i * page] == 0x10 + i);
            if (child) base[i * page] = marker + i;
        }
        for (uint32_t n = 0; n < 32; ++n) {
            uint32_t token = n;
            if (!child) assert(write(tx, &token, sizeof(token)) == sizeof(token));
            assert(read(rx, &token, sizeof(token)) == sizeof(token) && token == n);
            void *split = (void *)(base + (n % 8) * page);
            assert(mprotect(split, page, PROT_READ) == 0);
            for (unsigned i = 0; i < 8; ++i) assert(base[i * page] == marker + i);
            assert(mprotect(split, page, PROT_READ | PROT_WRITE) == 0);
            base[(n % 8) * page] = marker + n % 8;
            if (child) assert(write(tx, &token, sizeof(token)) == sizeof(token));
            if (n % 4 == 0) assert(sched_yield() == 0);
        }
        close(rx);
        close(tx);
        if (child) _exit(0);
        int status;
        assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
        for (unsigned i = 0; i < 8; ++i) assert(base[i * page] == 0x10 + i);
    }
    assert(munmap(raw, 2 * region) == 0);
}

static volatile sig_atomic_t interrupted;

static void on_alarm(int signo) {
    interrupted = signo;
}

// Interrupt a local wait with no writer activity. Reuse the same pipe
// afterward: the cancelled waiter must not consume the next token.
static void verify_interrupted_wait(void) {
    int fds[2];
    struct sigaction sa = { .sa_handler = on_alarm }, old;
    sigemptyset(&sa.sa_mask);
    sigset_t mask, saved;
    sigemptyset(&mask);
    sigaddset(&mask, SIGALRM);
    assert(pipe(fds) == 0);
    assert(sigaction(SIGALRM, &sa, &old) == 0);
    assert(sigprocmask(SIG_UNBLOCK, &mask, &saved) == 0);
    struct itimerval timer = {
        .it_value = { .tv_usec = 50000 }, .it_interval = { .tv_usec = 50000 }
    };
    uint32_t token = 0;
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    ssize_t n = read(fds[0], &token, sizeof(token));
    int err = errno;
    timer = (struct itimerval){0};
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    assert(n == -1 && err == EINTR && interrupted == SIGALRM);
    assert(sigprocmask(SIG_SETMASK, &saved, NULL) == 0);
    assert(sigaction(SIGALRM, &old, NULL) == 0);
    uint32_t sent = 0x3456789a;
    assert(write(fds[1], &sent, sizeof(sent)) == sizeof(sent));
    assert(read(fds[0], &token, sizeof(token)) == sizeof(token) && token == sent);
    assert(close(fds[1]) == 0 && read(fds[0], &token, sizeof(token)) == 0);
    assert(close(fds[0]) == 0);
}

// Remove one base page at a time and fault first on the opposite half.
// Neighboring pages must retain their data and the new page must be zero.
static void verify_split_pairs(void) {
    enum { page = 4096, region = page * 8 };
    int flags = MAP_PRIVATE | MAP_ANONYMOUS;
    void *raw = mmap(NULL, 2 * region, PROT_READ | PROT_WRITE, flags, -1, 0);
    assert(raw != MAP_FAILED);
    volatile unsigned char *base = (void *)(((uintptr_t)raw + region - 1) &
                                            ~(uintptr_t)(region - 1));
    for (unsigned i = 0; i < 8; ++i) base[i * page] = 0x70 + i;
    for (unsigned i = 0; i < 8; ++i) {
        void *hole = (void *)(base + i * page);
        assert(munmap(hole, page) == 0);
        unsigned other = i ^ 4;
        assert(base[other * page] == 0x70 + other);
        assert(mmap(hole, page, PROT_READ | PROT_WRITE, flags | MAP_FIXED, -1, 0) == hole);
        assert(base[i * page] == 0);
        base[i * page] = 0x70 + i;
        for (unsigned j = 0; j < 8; ++j) assert(base[j * page] == 0x70 + j);
    }
    assert(munmap(raw, 2 * region) == 0);
}

int main(void) {
    verify_interrupted_wait();
    verify_split_pairs();
    verify_switch_mappings();
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    assert(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    assert(kill(getpid(), SIGUSR1) == 0 && kill(getpid(), SIGUSR1) == 0);
    siginfo_t info;
    assert(sigwaitinfo(&mask, &info) == SIGUSR1);
    assert(info.si_code == SI_USER && info.si_pid == getpid());
    sigset_t pending;
    assert(sigpending(&pending) == 0 && !sigismember(&pending, SIGUSR1));

    int fds[2];
    static unsigned char bytes[256 * 1024];
    assert(pipe(fds) == 0);
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        close(fds[1]);
        check_registers(0xface0000);
        size_t consumed = 0;
        while (consumed < sizeof(bytes)) {
            ssize_t n = read(fds[0], bytes + consumed, 4096);
            assert(n > 0);
            consumed += n;
        }
        for (size_t i = 0; i < consumed; ++i) assert(bytes[i] == (unsigned char)i);
        _exit(0);
    }
    close(fds[0]);
    check_registers(0xabcd0000);
    for (size_t i = 0; i < sizeof(bytes); ++i) bytes[i] = (unsigned char)i;
    assert(write(fds[1], bytes, sizeof(bytes)) == (ssize_t)sizeof(bytes));
    close(fds[1]);
    int status;
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("PASS FP, pipe and pending signal integrity");
    return 0;
}
