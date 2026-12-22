// Exercise the same duplex exchange via stream and datagram sockets.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static uint64_t now(void) {
    struct timespec ts;
    assert(!clock_gettime(CLOCK_MONOTONIC, &ts));
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

// Verify ring wrap, rollback and the address returned by a truncated PEEK.
static void resident_datagrams(void) {
    enum { PAGE = 4096, LEN = 1537, COUNT = 720 };
    static _Alignas(PAGE) unsigned char out[PAGE * 2], in[PAGE];
    int tx = socket(AF_INET, SOCK_DGRAM, 0), rx = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in dst = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    struct sockaddr_in src = dst, peer = {0};
    socklen_t n = sizeof dst;
    assert(tx >= 0 && rx >= 0);
    assert(!bind(rx, (void *)&dst, n) && !getsockname(rx, (void *)&dst, &n));
    assert(!bind(tx, (void *)&src, n) && !getsockname(tx, (void *)&src, &n));
    memset(in, 0xa5, sizeof in);
    for (unsigned i = 0; i <= COUNT; ++i) {
        if (i < COUNT) {
            unsigned char *p = out + (i % 17 ? 3 : PAGE - 13);
            memset(p, (unsigned char)i, LEN);
            assert(sendto(tx, p, LEN, MSG_DONTWAIT, (void *)&dst, sizeof dst) == LEN);
        }
        if (!i) continue; // keep one packet queued across the wrap
        if (i % 13 == 0) {
            n = sizeof peer;
            int flags = MSG_TRUNC | MSG_PEEK | MSG_DONTWAIT;
            assert(recvfrom(rx, in, 127, flags, (void *)&peer, &n) == LEN);
            assert(n == sizeof peer && peer.sin_family == AF_INET && peer.sin_port == src.sin_port);
            assert(peer.sin_addr.s_addr == src.sin_addr.s_addr && in[126] == (unsigned char)(i - 1));
        }
        assert(recv(rx, in, LEN, MSG_DONTWAIT) == LEN);
        for (int j = 0; j < LEN; ++j) assert(in[j] == (unsigned char)(i - 1));
        assert(in[LEN] == 0xa5);
    }
    void *bad = mmap(NULL, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(bad != MAP_FAILED);
    assert(sendto(tx, bad, LEN, MSG_DONTWAIT, (void *)&dst, sizeof dst) < 0 && errno == EFAULT);
    assert(recv(rx, in, LEN, MSG_DONTWAIT) < 0 && errno == EAGAIN);
    assert(sendto(tx, out, LEN, MSG_DONTWAIT, (void *)&dst, sizeof dst) == LEN);
    assert(recv(rx, bad, LEN, MSG_PEEK | MSG_DONTWAIT) < 0 && errno == EFAULT);
    assert(recv(rx, in, 93, MSG_DONTWAIT) == 93 && !memcmp(in, out, 93));
    assert(recv(rx, in, LEN, MSG_DONTWAIT) < 0 && errno == EAGAIN);
    assert(!munmap(bad, PAGE) && !close(tx) && !close(rx));
}

static void exchange(int udp) {
    int type = udp ? SOCK_DGRAM : SOCK_STREAM;
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(18944 + udp),
                             .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int ls = socket(AF_INET, type, 0);
    assert(ls >= 0 && !bind(ls, (void *)&a, sizeof a));
    if (!udp) assert(!listen(ls, 2));
    pid_t child = fork();
    assert(child >= 0);
    enum { rounds = 2500 };
    unsigned char out[64], in[64];
    if (!child) {
        close(ls);
        int fd = socket(AF_INET, type, 0);
        assert(fd >= 0 && !connect(fd, (void *)&a, sizeof a));
        for (int i = 0; i < rounds; ++i) {
            memset(out, (unsigned char)(37 * i + 2), sizeof out);
            ssize_t n = i & 1 ? write(fd, out, sizeof out) : send(fd, out, sizeof out, MSG_NOSIGNAL);
            assert(n == sizeof out);
            n = i & 1 ? recv(fd, in, sizeof in, 0) : read(fd, in, sizeof in);
            assert(n == sizeof in && !memcmp(in, out, sizeof in));
        }
        close(fd);
        _exit(0);
    }
    int fd = udp ? ls : accept(ls, NULL, NULL);
    assert(fd >= 0);
    uint64_t start = now();
    for (int i = 0; i < rounds; ++i) {
        struct sockaddr_in peer = {0};
        socklen_t len = sizeof peer;
        if (udp && !(i % 31)) {
            ssize_t n = recvfrom(fd, in, 5, MSG_PEEK | MSG_TRUNC, (void *)&peer, &len);
            assert(n == sizeof in && in[4] == (unsigned char)(37 * i + 2));
        }
        ssize_t n = udp ? recvfrom(fd, in, sizeof in, 0, (void *)&peer, &len) : read(fd, in, sizeof in);
        assert(n == sizeof in && in[0] == (unsigned char)(37 * i + 2));
        if (udp) {
            assert(len == sizeof peer && peer.sin_port && peer.sin_addr.s_addr == a.sin_addr.s_addr);
            n = sendto(fd, in, sizeof in, 0, (void *)&peer, len);
        } else {
            n = write(fd, in, sizeof in);
        }
        assert(n == sizeof in);
    }
    printf("LOOPBACK %s ns/round %llu\n", udp ? "udp" : "tcp",
           (unsigned long long)((now() - start) / rounds));
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    if (!udp) close(fd);
    close(ls);
}

int main(void) {
    exchange(0);
    exchange(1);
    resident_datagrams();
    return 0;
}
