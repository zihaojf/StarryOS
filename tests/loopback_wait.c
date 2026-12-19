// Short receive cancellation, descriptor reuse, cold user pages and PEEK.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static unsigned char stack[65536] __attribute__((aligned(16)));
static volatile sig_atomic_t fired;
static int sender, receiver, replacement;

static void handler(int sig) { fired += sig == SIGALRM; }

static int reuse(void *unused) {
    usleep(25000);
    assert(dup2(replacement, receiver) == receiver);
    assert(send(sender, "peer", 4, 0) == 4);
    return 0;
}

static void exercise(int udp) {
    int type = udp ? SOCK_DGRAM : SOCK_STREAM;
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(19121 + udp),
                             .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int ls = socket(AF_INET, type, 0);
    assert(ls >= 0 && !bind(ls, (void *)&a, sizeof a));
    if (!udp) assert(!listen(ls, 4));
    sender = socket(AF_INET, type, 0);
    assert(sender >= 0 && !connect(sender, (void *)&a, sizeof a));
    receiver = udp ? ls : accept(ls, NULL, NULL);
    assert(receiver >= 0);
    if (!udp) close(ls);

    char buf[64];
    assert(recv(receiver, buf, sizeof buf, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    fired = 0;
    struct itimerval timer = {.it_value.tv_usec = 25000};
    assert(!setitimer(ITIMER_REAL, &timer, NULL));
    assert(recv(receiver, buf, sizeof buf, 0) == -1 && errno == EINTR);
    assert(fired == 1);

    // The interrupted reader has left its wait slot. Repeated sends to
    // the same address must not deliver a second copy on a page fault.
    for (int i = 0; i < 12; ++i) {
        unsigned char *p = mmap(NULL, 12288, PROT_READ | PROT_WRITE,
                                MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
        assert(p != MAP_FAILED);
        memset(buf, 0x3c + i, sizeof buf);
        p[4095] = 19;
        assert(send(sender, buf, 64, 0) == 64);
        socklen_t *len = (void *)(p + 8192);
        *len = sizeof a;
        assert(recvfrom(receiver, p + 4089, 64, MSG_PEEK, (void *)(p + 8300), len) == 64);
        assert(*len == sizeof a && !memcmp(p + 4089, buf, 64));
        assert(recv(receiver, p + 512, 64, MSG_DONTWAIT) == 64);
        assert(!memcmp(p + 512, buf, 64));
        assert(recv(receiver, buf, 64, MSG_DONTWAIT) < 0 && errno == EAGAIN);
        assert(!munmap(p, 12288));
    }

    replacement = open("/dev/zero", O_RDONLY);
    assert(replacement >= 0);
    int pid = clone(reuse, stack + sizeof(stack), CLONE_FILES | SIGCHLD, NULL);
    assert(pid > 0);
    assert(read(receiver, buf, 4) == 4 && !memcmp(buf, "peer", 4));
    int status;
    assert(waitpid(pid, &status, 0) == pid && !status);
    assert(read(receiver, buf, 4) == 4 && !memcmp(buf, "\0\0\0\0", 4));
    close(sender);
    close(receiver);
    close(replacement);
}

int main(void) {
    struct sigaction sa = {.sa_handler = handler};
    sigemptyset(&sa.sa_mask);
    assert(!sigaction(SIGALRM, &sa, NULL));
    exercise(0);
    exercise(1);
    return 0;
}
