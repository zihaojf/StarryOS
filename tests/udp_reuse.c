// A live UDP suffix is reusable only while every page and permission agrees.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

enum { PAGE = 4096, SPAN = PAGE * 17, MAX = 15 * PAGE + 591 };
static unsigned char saved[3][MAX];
static int tx, rx;

static unsigned char *region(unsigned char *at)
{
    int flags = MAP_PRIVATE | MAP_ANONYMOUS | (at ? MAP_FIXED : 0);
    unsigned char *p = mmap(at, SPAN, PROT_READ | PROT_WRITE, flags, -1, 0);
    assert(p != MAP_FAILED && (!at || p == at));
    return p;
}

static void put(unsigned char *p, size_t len, unsigned seq)
{
    p[0] = (unsigned char)seq;
    memcpy(saved[seq % 3], p, len);
    assert(send(tx, p, len, MSG_DONTWAIT) == (ssize_t)len);
}

static void get(unsigned char *q, size_t len, unsigned seq)
{
    assert(recv(rx, q, len, MSG_DONTWAIT) == (ssize_t)len);
    assert(!memcmp(q, saved[seq % 3], len));
    assert(q[len] == 0xa5);
}

static void exercise(size_t skip, size_t len)
{
    unsigned char *src = region(NULL), *dst = region(NULL);
    unsigned char *p = src + skip, *q = dst + skip;
    memset(dst, 0xa5, SPAN);
    for (size_t i = 0; i < len; ++i)
        p[i] = (unsigned char)(11 * i + i / 157);
    put(p, len, 0);
    put(p, len, 1);
    p[len - 1] ^= 0x5c; // a partial final frame must be revalidated too
    put(p, len, 2);
    get(q, len, 0);
    get(q, len, 1);
    q[3 * PAGE] ^= 0x71;
    get(q, len, 2);
    put(p, len, 3);
    p[8 * PAGE] ^= 0xee;
    put(p, len, 4);
    p = region(src) + skip;
    memset(p, 0x77, len);
    put(p, len, 5);
    get(q, len, 3);
    assert(recv(rx, q, PAGE + 7, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) == (ssize_t)len);
    assert(!memcmp(q, saved[1], PAGE + 7));
    get(q, len, 4);
    get(q, len, 5);

    put(p, len, 6);
    put(p, len, 7);
    assert(!mprotect(src + 7 * PAGE, PAGE, PROT_NONE));
    assert(send(tx, p, len, MSG_DONTWAIT) == -1 && errno == EFAULT);
    assert(!munmap(src, SPAN));
    get(q, len, 6);
    get(q, len, 7);
    assert(recv(rx, q, len, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    assert(!munmap(dst, SPAN));
}

int main(void)
{
    struct sockaddr_in addr = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t size = sizeof addr;
    tx = socket(AF_INET, SOCK_DGRAM, 0);
    rx = socket(AF_INET, SOCK_DGRAM, 0);
    assert(tx >= 0 && rx >= 0 && !bind(rx, (void *)&addr, size));
    assert(!getsockname(rx, (void *)&addr, &size) && !connect(tx, (void *)&addr, size));
    exercise(0, MAX);
    exercise(37, MAX);
    exercise(0, 15 * PAGE);
    assert(!close(tx) && !close(rx));
    return 0;
}
