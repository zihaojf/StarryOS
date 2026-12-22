// Subpage socket operations spanning two pages. Verify commit on success,
// the second-page fault path, and interrupt delivery during repeated I/O.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/select.h>
#include <sys/time.h>
#include <unistd.h>

enum { PAGE = 4096, LEN = 1387 };
static volatile sig_atomic_t fired;

static void alarmed(int signo) { fired = signo; }

static void ready(int listener, int tx, int rx, int available)
{
    fd_set r, w;
    FD_ZERO(&r);
    FD_ZERO(&w);
    FD_SET(rx, &r);
    if (listener != -1)
        FD_SET(listener, &r);
    FD_SET(tx, &w);
    FD_SET(rx, &w);
    int maxfd = tx > rx ? tx : rx;
    if (listener > maxfd) maxfd = listener;
    struct timespec z = {0};
    int n = pselect(maxfd + 1, &r, &w, NULL, &z, NULL);
    assert(n == 2 + available && !!FD_ISSET(rx, &r) == available);
    assert(listener == -1 || !FD_ISSET(listener, &r));
    assert(FD_ISSET(tx, &w) && FD_ISSET(rx, &w));
}

static void exercise(int type)
{
    int srv = socket(AF_INET, type, 0);
    int tx = socket(AF_INET, type, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t len = sizeof a;
    assert(srv >= 0 && tx >= 0 && !bind(srv, (void *)&a, sizeof a));
    assert(!getsockname(srv, (void *)&a, &len));
    int tcp = type == SOCK_STREAM;
    if (tcp) assert(!listen(srv, 1));
    assert(!connect(tx, (void *)&a, sizeof a));
    int rx = tcp ? accept(srv, NULL, NULL) : srv;
    assert(rx >= 0);
    unsigned char *p = mmap(0, PAGE * 6, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    unsigned char *src = p + PAGE - 503, *dst = p + 3 * PAGE - 201;
    unsigned char *bad = p + 5 * PAGE - 83;
    memset(p, 0xcb, PAGE * 6);
    assert(mprotect(p + 5 * PAGE, PAGE, PROT_NONE) == 0);
    for (int i = 0; i < LEN; ++i) src[i] = (unsigned char)(i * 97 + 3);
    int flags = MSG_DONTWAIT;
    assert(send(tx, src, LEN, flags) == LEN);
    assert(recv(rx, dst, LEN, flags) == LEN && !memcmp(dst, src, LEN));
    ready(tcp ? srv : -1, tx, rx, 0);
    assert(send(tx, bad, LEN, flags) == -1 && errno == EFAULT);
    assert(recv(rx, dst, LEN, flags) == -1 && errno == EAGAIN);
    assert(send(tx, src, LEN, flags) == LEN);
    ready(tcp ? srv : -1, tx, rx, 1);
    assert(recv(rx, bad, LEN, flags | MSG_PEEK) == -1 && errno == EFAULT);
    memset(dst, 0, LEN);
    assert(recv(rx, dst, LEN, flags) == LEN && !memcmp(dst, src, LEN));
    assert(recv(rx, dst, LEN, flags) == -1 && errno == EAGAIN);
    assert(dst[-1] == 0xcb && dst[LEN] == 0xcb);

    struct itimerval t = { .it_value.tv_usec = 12000 };
    fired = 0;
    assert(!setitimer(ITIMER_REAL, &t, NULL));
    for (int i = 0; !fired && i < 200000; ++i) {
        src[0] = (unsigned char)i;
        assert(send(tx, src, LEN, flags) == LEN);
        assert(recv(rx, dst, LEN, flags) == LEN && !memcmp(dst, src, LEN));
    }
    assert(fired == SIGALRM);
    assert(!munmap(p, PAGE * 6));
    assert(!close(tx) && !close(rx));
    if (tcp) assert(!close(srv));
}
int main(void)
{
    struct sigaction sa = { .sa_handler = alarmed };
    sigemptyset(&sa.sa_mask);
    assert(!sigaction(SIGALRM, &sa, NULL));
    exercise(SOCK_DGRAM);
    exercise(SOCK_STREAM);
    return 0;
}
