// Loopback accept queues, backpressure, readiness and close ordering.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static struct sockaddr_in addr = {.sin_family = AF_INET};
static int dial(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    assert(fd >= 0 && !connect(fd, (void *)&addr, sizeof(addr)));
    return fd;
}

static void nonblock(int fd) {
    int f = fcntl(fd, F_GETFL);
    assert(f >= 0 && !fcntl(fd, F_SETFL, f | O_NONBLOCK));
}

static int ready(int fd, short events) {
    struct pollfd p = { .fd = fd, .events = events };
    assert(poll(&p, 1, 0) >= 0);
    return p.revents;
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    int ls = socket(AF_INET, SOCK_STREAM, 0);
    addr.sin_port = htons(18941);
    assert(ls >= 0 && !bind(ls, (void *)&addr, sizeof(addr)) && !listen(ls, 8));
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    nonblock(ls);
    assert(accept(ls, NULL, NULL) == -1 && errno == EAGAIN);

    int c[5], s[5];
    for (int i = 0; i < 5; ++i) {
        c[i] = dial();
        assert(write(c[i], &i, sizeof i) == sizeof i);
    }
    assert(ready(ls, POLLIN) & POLLIN);
    for (int i = 0; i < 5; ++i) {
        struct sockaddr_in a, b;
        socklen_t alen = sizeof(a), blen = sizeof(b);
        s[i] = accept4(ls, (void *)&a, &alen, SOCK_NONBLOCK);
        assert(s[i] >= 0 && alen == sizeof a);
        assert(!getsockname(c[i], (void *)&b, &blen) && a.sin_port == b.sin_port);
        assert(a.sin_addr.s_addr == addr.sin_addr.s_addr);
        assert(!getpeername(c[i], (void *)&b, &blen) && b.sin_port == addr.sin_port);
        int got = -1;
        assert(recv(s[i], &got, sizeof got, MSG_PEEK) == sizeof got && got == i);
        assert(read(s[i], &got, sizeof got) == sizeof got && got == i);
        assert(read(s[i], &got, 1) < 0 && errno == EAGAIN);
    }
    assert(!ready(ls, POLLIN));
    int ep = epoll_create1(0);
    struct epoll_event event = {.events = EPOLLIN | EPOLLRDHUP, .data.fd = s[0]};
    assert(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, s[0], &event));
    assert(!epoll_wait(ep, &event, 1, 0));

    static unsigned char data[16384], buf[16384];
    for (int i = 0; i < sizeof(data); ++i) data[i] = (unsigned char)(i * 17);
    nonblock(c[0]);
    size_t size = 0, pos = 0;
    for (;;) {
        ssize_t n = write(c[0], data, sizeof(data));
        if (n < 0) { assert(errno == EAGAIN); break; }
        assert(n > 0 && size < 4096 * 1024);
        size += n;
    }
    assert(size && !(ready(c[0], POLLOUT) & POLLOUT));
    assert(epoll_wait(ep, &event, 1, 100) == 1 && (event.events & EPOLLIN));
    assert(recv(s[0], buf, 61, MSG_PEEK) == 61 && !memcmp(buf, data, 61));
    assert(read(s[0], buf, 61) == 61 && !memcmp(buf, data, 61));
    pos += 61;
    assert(ready(c[0], POLLOUT) & POLLOUT);
    assert(write(c[0], "end", 3) == 3 && !shutdown(c[0], SHUT_WR));
    while (pos < size) {
        size_t cap = size - pos < sizeof buf ? size - pos : sizeof buf;
        ssize_t n = read(s[0], buf, cap);
        assert(n > 0);
        for (ssize_t j = 0; j < n; ++j) assert(buf[j] == data[(pos + j) % sizeof data]);
        pos += n;
    }
    assert(read(s[0], buf, 3) == 3 && !memcmp(buf, "end", 3));
    assert(read(s[0], buf, 1) == 0);
    assert(epoll_wait(ep, &event, 1, 100) == 1 && (event.events & EPOLLRDHUP));
    assert(write(s[0], "ok", 2) == 2 && read(c[0], buf, 2) == 2 && !memcmp(buf, "ok", 2));
    assert(send(c[0], data, 1, MSG_NOSIGNAL) == -1 && errno == EPIPE);
    close(ep);

    int pending = dial();
    close(ls);
    assert(read(pending, buf, 1) == 0);
    close(pending);
    for (int i = 0; i < 5; ++i) {
        close(c[i]);
        assert(read(s[i], buf, 1) == 0);
        close(s[i]);
    }
    return 0;
}
