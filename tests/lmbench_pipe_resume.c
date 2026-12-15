#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t alarm_seen;

static void on_alarm(int sig) {
    alarm_seen = sig;
}

// A periodic alarm also covers delivery just before entering read().
// No elapsed time or expected scheduling order is used as a verdict.
static void cancel_read(int fd) {
    struct sigaction sa = { .sa_handler = on_alarm };
    sigset_t set;
    sigemptyset(&sa.sa_mask);
    sigemptyset(&set);
    sigaddset(&set, SIGALRM);
    assert(sigaction(SIGALRM, &sa, NULL) == 0);
    assert(sigprocmask(SIG_UNBLOCK, &set, NULL) == 0);
    struct itimerval timer = {
        .it_value = { .tv_usec = 20000 }, .it_interval = { .tv_usec = 20000 }
    };
    uint64_t word = UINT64_MAX;
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    ssize_t n = read(fd, &word, sizeof(word));
    int error = errno;
    assert(sigprocmask(SIG_BLOCK, &set, NULL) == 0);
    timer = (struct itimerval){0};
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    assert(n == -1 && error == EINTR && alarm_seen == SIGALRM);
    assert(word == UINT64_MAX);
}

static void expect_eof(int fd) {
    uint64_t word = UINT64_MAX;
    assert(read(fd, &word, sizeof(word)) == 0 && word == UINT64_MAX);
}

// Keep the interrupted task alive while a different task reads its old
// pipe. A stale reservation could otherwise steal the next write or
// deliver it to the child's unrelated read on the second pipe.
static void check_resume(int reuse) {
    int first[2], second[2], ready[2];
    assert(pipe(first) == 0 && pipe(second) == 0 && pipe(ready) == 0);
    pid_t pid = fork();
    assert(pid >= 0);
    int child = pid == 0;
    int data = reuse ? first[child ? 0 : 1] : second[child ? 0 : 1];
    if (child) {
        close(first[1]);
        close(second[1]);
        close(ready[0]);
        cancel_read(first[0]);
    } else {
        close(second[0]);
        close(ready[1]);
    }

    // One outstanding write per handshake. Exercise exact delivery,
    // a short return into a larger buffer, and a buffered remainder.
    enum { rounds = 48 };
    for (unsigned char i = 0; i <= rounds; ++i) {
        unsigned char token[8];
        for (unsigned j = 0; j < sizeof(token); ++j)
            token[j] = (unsigned char)(i * 11 + j + 1);
        size_t len = 1 + i % 8;
        if (child) {
            assert(write(ready[1], &i, 1) == 1);
            if (i == rounds) {
                expect_eof(data);
                if (!reuse) expect_eof(first[0]);
                _exit(0);
            }
            unsigned char buf[8];
            memset(buf, 0xee, sizeof(buf));
            size_t cap = i % 3 == 0 ? 8 : i % 3 == 1 ? len : 1;
            size_t prefix = cap < len ? cap : len;
            assert(read(data, buf, cap) == (ssize_t)prefix);
            for (size_t j = prefix; j < sizeof(buf); ++j) assert(buf[j] == 0xee);
            if (prefix < len)
                assert(read(data, buf + prefix, len - prefix) == (ssize_t)(len - prefix));
            assert(memcmp(buf, token, len) == 0);
        } else {
            unsigned char ack;
            assert(read(ready[0], &ack, 1) == 1 && ack == i);
            if (i == 0 && !reuse) {
                uint32_t sent = 0xdeadbeef, got = 0;
                assert(write(first[1], &sent, sizeof(sent)) == sizeof(sent));
                // If the cancelled reader stole this token, get EOF instead
                // of waiting forever for a second write.
                assert(close(first[1]) == 0);
                assert(read(first[0], &got, sizeof(got)) == sizeof(got) && got == sent);
                expect_eof(first[0]);
            }
            if (i == rounds) break;
            assert(write(data, token, len) == (ssize_t)len);
        }
    }
    assert(close(data) == 0);
    close(ready[0]);
    close(first[0]);
    if (reuse) close(second[1]);
    int status;
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

// A delivered token may still need a fault on the receiver's address
// space. Both pages start out shared and must stay unchanged in the parent.
static void check_cow_destination(void) {
    long page = sysconf(_SC_PAGESIZE);
    assert(page >= 8);
    unsigned char *p = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    unsigned char *dst = p + page - 3;
    memset(dst - 1, 0xaa, 10);
    const unsigned char value[8] = {1, 2, 3, 4, 5, 6, 7, 8};
    int data[2], ready[2];
    assert(pipe(data) == 0 && pipe(ready) == 0);
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        close(data[1]);
        close(ready[0]);
        assert(write(ready[1], value, 1) == 1);
        assert(read(data[0], dst, 8) == 8);
        assert(memcmp(dst, value, 8) == 0 && dst[-1] == 0xaa && dst[8] == 0xaa);
        _exit(0);
    }
    close(data[0]);
    close(ready[1]);
    unsigned char ack;
    assert(read(ready[0], &ack, 1) == 1 && ack == value[0]);
    assert(write(data[1], value, 8) == 8);
    close(data[1]);
    close(ready[0]);
    int status;
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int i = -1; i <= 8; ++i) assert(dst[i] == 0xaa);
    assert(munmap(p, 2 * page) == 0);
}

int main(void) {
    check_resume(0);
    check_resume(1);
    check_cow_destination();
    puts("PASS short pipe resume and cancellation");
    return 0;
}
