// Exercise the same duplex exchange via stream and datagram sockets.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static uint64_t now(void) {
    struct timespec ts;
    assert(!clock_gettime(CLOCK_MONOTONIC, &ts));
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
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
    return 0;
}
