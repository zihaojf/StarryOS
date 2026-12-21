// Mixed poll results, epoll rearming and loopback datagram backpressure.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_poll(void) {
    int pipefd[2];
    assert(!pipe(pipefd));
    assert(write(pipefd[1], "a", 1) == 1);
    struct pollfd fds[] = {
        { pipefd[0], POLLIN, 0 },
        { -42, POLLIN, -1 },
        { 1000000, POLLIN, 0 },
        { pipefd[1], POLLWRNORM, 0 },
    };
    assert(poll(fds, 4, 0) == 3);
    assert(fds[0].revents == POLLIN && !fds[1].revents);
    assert(fds[2].revents == POLLNVAL && fds[3].revents == POLLWRNORM);

    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = EPOLLIN, .data.u64 = 1 };
    struct epoll_event out[4];
    assert(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, pipefd[0], &ev));
    assert(epoll_wait(ep, out, 4, 0) == 1 && out[0].data.u64 == 1);
    assert(epoll_wait(ep, out, 4, 0) == 1);
    // The descriptor is still in the LT queue when the mode is replaced.
    ev.events |= EPOLLET;
    ev.data.u64 = 2;
    assert(!epoll_ctl(ep, EPOLL_CTL_MOD, pipefd[0], &ev));
    assert(epoll_wait(ep, out, 4, 0) == 1 && out[0].data.u64 == 2);
    assert(!epoll_wait(ep, out, 4, 0));
    char b;
    assert(read(pipefd[0], &b, 1) == 1 && b == 'a');
    assert(write(pipefd[1], "b", 1) == 1);
    assert(epoll_wait(ep, out, 4, 100) == 1);
    ev.events = EPOLLIN | EPOLLONESHOT;
    for (int i = 0; i < 2; ++i) {
        assert(!epoll_ctl(ep, EPOLL_CTL_MOD, pipefd[0], &ev));
        assert(epoll_wait(ep, out, 4, 0) == 1);
        assert(!epoll_wait(ep, out, 4, 0));
    }
    close(ep);
    close(pipefd[0]);
    close(pipefd[1]);
}

static void check_udp(void) {
    struct sockaddr_in addr = {
        .sin_family = AF_INET, .sin_port = htons(19142),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    int rx = socket(AF_INET, SOCK_DGRAM, 0), tx = socket(AF_INET, SOCK_DGRAM, 0);
    assert(rx >= 0 && tx >= 0);
    assert(!bind(rx, (void *)&addr, sizeof(addr)));
    assert(!connect(tx, (void *)&addr, sizeof(addr)));

    int sent = 0;
    while (send(tx, &sent, sizeof(sent), MSG_DONTWAIT) == sizeof(sent)) {
        assert(++sent < 4096);
    }
    assert(sent > 0 && errno == EAGAIN);
    struct pollfd p = { tx, POLLOUT, 0 };
    assert(!poll(&p, 1, 0));
    int seq;
    assert(recv(rx, &seq, sizeof(seq), MSG_PEEK) == sizeof(seq) && !seq);
    assert(!poll(&p, 1, 0));
    assert(read(rx, &seq, sizeof(seq)) == sizeof(seq) && !seq);
    assert(poll(&p, 1, 100) == 1 && (p.revents & POLLOUT));
    assert(write(tx, &sent, sizeof(sent)) == sizeof(sent));

    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        usleep(20000);
        for (int i = 1; i <= sent + 1; ++i) {
            assert(read(rx, &seq, sizeof(seq)) == sizeof(seq) && seq == i);
        }
        _exit(0);
    }
    ++sent;
    assert(write(tx, &sent, sizeof(sent)) == sizeof(sent));
    int status;
    assert(waitpid(pid, &status, 0) == pid && !status);
    close(rx);
    close(tx);
}

int main(void) {
    alarm(10);
    check_poll();
    check_udp();
    puts("net_poll passed");
    return 0;
}
