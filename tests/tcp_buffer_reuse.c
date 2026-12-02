#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static void check(int condition, const char *name)
{
    if (!condition) {
        perror(name);
        exit(2);
    }
}

static uint64_t now_ns(void)
{
    struct timespec t;
    check(clock_gettime(CLOCK_MONOTONIC, &t) == 0, "clock");
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static int open_tcp(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    check(fd >= 0, "socket");
    return fd;
}

int main(void)
{
    for (int trial = 0; trial < 5; trial++) {
        uint64_t start = now_ns();
        for (int i = 0; i < 400; i++)
            check(close(open_tcp()) == 0, "close idle");
        printf("idle socket+close %.2f us\n", (now_ns() - start) / 400000.);
    }
    struct sockaddr_in addr = {
        .sin_family = AF_INET, .sin_port = htons(16094),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    int listener = open_tcp();
    check(bind(listener, (struct sockaddr *)&addr, sizeof(addr)) == 0, "bind");
    check(listen(listener, 4) == 0, "listen");
    int default_nodelay = -1;
    socklen_t len = sizeof(default_nodelay);
    check(getsockopt(listener, IPPROTO_TCP, TCP_NODELAY, &default_nodelay, &len) == 0, "initial option");
    unsigned char data[1024], reply[sizeof(data)];
    for (int i = 0; i < 160; i++) {
        int client = open_tcp();
        check(connect(client, (struct sockaddr *)&addr, sizeof(addr)) == 0, "connect");
        int peer = accept(listener, NULL, NULL);
        check(peer >= 0, "accept");
        int nodelay = -1;
        len = sizeof(nodelay);
        check(getsockopt(peer, IPPROTO_TCP, TCP_NODELAY, &nodelay, &len) == 0 &&
              nodelay == default_nodelay, "fresh TCP_NODELAY");
        nodelay = !default_nodelay;
        check(setsockopt(peer, IPPROTO_TCP, TCP_NODELAY, &nodelay, len) == 0, "set TCP_NODELAY");
        int fl = fcntl(peer, F_GETFL);
        check(fl >= 0 && fcntl(peer, F_SETFL, fl | O_NONBLOCK) == 0, "nonblocking peer");
        ssize_t got = read(peer, reply, sizeof(reply));
        check(got == -1 && (errno == EAGAIN || errno == EWOULDBLOCK), "new peer empty");
        check(fcntl(peer, F_SETFL, fl) == 0, "blocking peer");
        for (size_t j = 0; j < sizeof(data); j++)
            data[j] = (unsigned char)(37 * i + j);
        check(write(client, data, sizeof(data)) == sizeof(data), "write packet");
        check(read(peer, reply, 7) == 7 && memcmp(data, reply, 7) == 0, "current packet only");
        // Alternate an orderly half-close and a connection with unread bytes.
        if (i % 2 == 0) {
            size_t received = 7;
            check(shutdown(client, SHUT_WR) == 0, "client half-close");
            while (received < sizeof(data)) {
                got = read(peer, reply + received, sizeof(reply) - received);
                check(got > 0, "read final data before EOF");
                received += (size_t)got;
            }
            check(memcmp(data, reply, sizeof(data)) == 0, "complete stream before EOF");
            check(read(peer, reply, 1) == 0, "orderly EOF");
        }
        check(close(peer) == 0 && close(client) == 0, "close connected");
    }
    check(close(listener) == 0, "close listener");
    puts("PASS fresh TCP state and unread stream isolation");
    return 0;
}
