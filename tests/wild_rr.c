// Unconnected wildcard UDP requests, source reporting and wait cancellation.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t alarms;

static void on_alarm(int signo)
{
    if (signo == SIGALRM)
        ++alarms;
}

static void timer_us(int usec)
{
    struct itimerval t = { .it_value.tv_usec = usec };
    assert(setitimer(ITIMER_REAL, &t, NULL) == 0);
}

static uint64_t now_us(void)
{
    struct timespec t;
    assert(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return (uint64_t)t.tv_sec * 1000000 + t.tv_nsec / 1000;
}

static int wildcard(struct sockaddr_in *target)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_ANY) };
    socklen_t n = sizeof a;
    assert(fd >= 0 && bind(fd, (void *)&a, sizeof a) == 0);
    assert(getsockname(fd, (void *)&a, &n) == 0);
    assert(n == sizeof a && a.sin_family == AF_INET && a.sin_port != 0);
    assert(a.sin_addr.s_addr == htonl(INADDR_ANY));
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    *target = a;
    return fd;
}

static void transmit(int fd, const struct sockaddr_in *to, const unsigned char *buf, size_t size)
{
    assert(sendto(fd, buf, size, 0, (const void *)to, sizeof *to) == (ssize_t)size);
}

static void receive(int fd, const struct sockaddr_in *from, const unsigned char *data,
                    size_t size, int peek)
{
    unsigned char buf[66];
    struct sockaddr_in peer = {0};
    socklen_t n = sizeof peer;
    size_t cap = peek ? 3 : size;
    memset(buf, 0xa7, sizeof buf);
    ssize_t got = recvfrom(fd, buf, cap, peek ? MSG_PEEK | MSG_TRUNC : 0,
                           (void *)&peer, &n);
    assert(got == (ssize_t)size && n == sizeof peer);
    assert(peer.sin_family == AF_INET && peer.sin_port == from->sin_port);
    assert(peer.sin_addr.s_addr == from->sin_addr.s_addr);
    assert(!memcmp(buf, data, cap) && buf[cap] == 0xa7);
}

static void exchange(void)
{
    struct sockaddr_in a, b;
    int left = wildcard(&a), right = wildcard(&b);
    pid_t pid = fork();
    assert(pid >= 0);
    assert(close(pid ? right : left) == 0);
    unsigned char data[64];
    for (int i = 0; i < 512; ++i) {
        size_t size = i % 9 ? sizeof data : 17;
        for (size_t j = 0; j < size; ++j)
            data[j] = (unsigned char)(i * 37 + j * 11);
        if (pid) {
            transmit(left, &b, data, size);
            if (i % 13 == 0)
                receive(left, &b, data, size, 1);
            receive(left, &b, data, size, 0);
        } else {
            if (i % 17 == 0)
                receive(right, &a, data, size, 1);
            receive(right, &a, data, size, 0);
            // Occasionally the first scheduling turn cannot produce a reply.
            if (i % 53 == 0)
                usleep(2000);
            transmit(right, &a, data, size);
        }
    }
    if (!pid) {
        close(right);
        _exit(0);
    }
    int status;
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && !WEXITSTATUS(status));
    assert(recv(left, data, sizeof data, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    assert(close(left) == 0);
}

static void cancellation(void)
{
    struct sockaddr_in a, b, c;
    int fd = wildcard(&a), sink = wildcard(&b), other = wildcard(&c);
    unsigned char data[64], buf[65];
    memset(data, 0x59, sizeof data);
    transmit(fd, &b, data, sizeof data);
    assert(recv(fd, buf, 64, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    timer_us(25000);
    assert(recv(fd, buf, 64, 0) == -1 && errno == EINTR);
    assert(alarms == 1);
    receive(sink, &a, data, sizeof data, 0);

    struct timeval timeout = { .tv_usec = 25000 };
    assert(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) == 0);
    // Compare with the ordinary receive path just above the short-read limit.
    int previous = 0;
    for (int size = 65; size >= 64; --size) {
        transmit(fd, &b, data, sizeof data);
        timer_us(500000);
        uint64_t start = now_us();
        ssize_t n = recv(fd, buf, size, 0);
        int error = errno;
        uint64_t elapsed = now_us() - start;
        timer_us(0);
        assert(alarms == 1 && n == -1 && elapsed >= 15000);
        assert(error == EAGAIN || error == ETIMEDOUT);
        assert(!previous || error == previous);
        previous = error;
        receive(sink, &a, data, sizeof data, 0);
    }
    timeout.tv_usec = 0;
    assert(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) == 0);
    // A recent local destination must never become a filter on a wildcard fd.
    transmit(fd, &b, data, sizeof data);
    transmit(other, &a, data, sizeof data);
    receive(fd, &c, data, sizeof data, 0);
    receive(sink, &a, data, sizeof data, 0);
    assert(recv(fd, buf, 64, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    assert(!close(other) && !close(sink) && !close(fd));
}

int main(void)
{
    struct sigaction sa = { .sa_handler = on_alarm };
    sigemptyset(&sa.sa_mask);
    assert(!sigaction(SIGALRM, &sa, NULL));
    exchange();
    cancellation();
    puts("WILDCARD-UDP-PASS");
    return 0;
}
