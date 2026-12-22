// Queued datagrams must survive changes to the sender's address space.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

enum { PAGE = 4096, LARGE = 65488, SPAN = 17 * PAGE };
static unsigned char input[LARGE + 2];
static struct sockaddr_in src_addr;
static int tx, rx;

static int endpoint(struct sockaddr_in *addr) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    *addr = (struct sockaddr_in){ .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    assert(fd >= 0 && !bind(fd, (void *)addr, sizeof *addr));
    socklen_t len = sizeof *addr;
    assert(!getsockname(fd, (void *)addr, &len));
    assert(len == sizeof *addr && addr->sin_port);
    return fd;
}

static void open_pair(void) {
    struct sockaddr_in dst;
    rx = endpoint(&dst);
    tx = endpoint(&src_addr);
    assert(!connect(tx, (void *)&dst, sizeof dst));
}

static unsigned char *map_buffer(void) {
    unsigned char *p = mmap(NULL, SPAN, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    return p;
}

static unsigned char pattern(unsigned seq, unsigned i) {
    // Distinguish packet order, page order and offsets within each page.
    return (unsigned char)(seq * 37u + i * 13u + (i >> 8) * 17u + (i >> 12) * 41u);
}

static void put(unsigned char *p, unsigned seq, size_t len) {
    for (size_t i = 0; i < len; ++i) p[i] = pattern(seq, i);
    assert(write(tx, p, len) == (ssize_t)len);
}

static void check(unsigned seq, size_t len, size_t cap, int flags) {
    struct sockaddr_in peer = {0};
    socklen_t size = sizeof peer;
    size_t copied = len < cap ? len : cap;
    assert(cap <= LARGE);
    memset(input, 0xa5, copied + 2);
    ssize_t n = recvfrom(rx, input + 1, cap, flags | MSG_DONTWAIT, (void *)&peer, &size);
    assert(n == (ssize_t)((flags & MSG_TRUNC) ? len : copied));
    assert(size == sizeof peer && peer.sin_family == AF_INET);
    assert(peer.sin_port == src_addr.sin_port && peer.sin_addr.s_addr == src_addr.sin_addr.s_addr);
    assert(input[0] == 0xa5 && input[copied + 1] == 0xa5);
    for (size_t i = 0; i < copied; ++i) assert(input[i + 1] == pattern(seq, i));
}

static void empty(void) {
    assert(recv(rx, input, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
}

// Aligned resident pages exercise delivery without an intermediate PEEK.
static void aligned(void) {
    unsigned char *p = map_buffer(), *q = map_buffer();
    memset(q, 0xa5, SPAN);
    put(p, 3, LARGE);
    assert(read(rx, q, LARGE) == LARGE && q[LARGE] == 0xa5);
    assert(!memcmp(p, q, LARGE));
    p[3 * PAGE] ^= 0xff;
    q[5 * PAGE] ^= 0xff;
    assert(q[3 * PAGE] == pattern(3, 3 * PAGE));
    assert(p[5 * PAGE] == pattern(3, 5 * PAGE));
    assert(!munmap(p, SPAN));
    unsigned char *reuse = map_buffer();
    memset(reuse, 0x77, SPAN);
    for (size_t i = 0; i < LARGE; ++i)
        assert(q[i] == (pattern(3, i) ^ (i == 5 * PAGE ? 0xff : 0)));
    assert(!munmap(reuse, SPAN) && !munmap(q, SPAN));
    empty();
}

static void snapshot(void) {
    unsigned char *p = map_buffer();
    put(p, 1, LARGE);
    memset(p, 0xcc, LARGE);
    check(1, LARGE, 13, MSG_PEEK | MSG_TRUNC);
    check(1, LARGE, PAGE + 91, MSG_PEEK);
    check(1, LARGE, LARGE, MSG_PEEK);
    assert(!munmap(p, SPAN));
    check(1, LARGE, LARGE, 0);
    empty();

    p = map_buffer();
    put(p + PAGE - 3, 2, LARGE);
    assert(!munmap(p, SPAN));
    // Force new backing pages at the old address before receiving.
    unsigned char *q = mmap(p, SPAN, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    assert(q == p);
    memset(q, 0x52, SPAN);
    check(2, LARGE, LARGE, 0);
    assert(!munmap(q, SPAN));
    empty();
}

static size_t packet_size(unsigned seq) {
    static const size_t sizes[] = { LARGE, 31, 64993, 337 };
    return sizes[seq % 4];
}

static void mixed(void) {
    unsigned char *p = map_buffer();
    // Keep two packets queued between iterations. Draining to empty would
    // reset the ring cursor and never exercise padding at the wrap point.
    enum { FIRST = 8, END = FIRST + 80 };
    for (unsigned i = FIRST; i < END + 2; ++i) {
        if (i < END) {
            unsigned char *data = p + ((i & 2) ? 29 : 0);
            size_t n = packet_size(i);
            put(data, i, n);
            data[0] ^= 0xff;
            data[n / 2] ^= 0xff;
            data[n - 1] ^= 0xff;
        }
        if (i < FIRST + 2) continue;
        unsigned seq = i - 2;
        size_t n = packet_size(seq);
        if (seq % 12 == 0) {
            check(seq, n, 7, MSG_PEEK | MSG_TRUNC);
            check(seq, n, 32, MSG_TRUNC);
        } else if (seq % 12 == 2) {
            check(seq, n, PAGE + 11, 0);
        } else {
            check(seq, n, n, 0);
        }
    }
    assert(!munmap(p, SPAN));
    empty();
}

int main(void) {
    open_pair();
    aligned();
    struct itimerval timer = { .it_value.tv_sec = 24 };
    assert(!setitimer(ITIMER_REAL, &timer, NULL));
    snapshot();
    mixed();
    for (unsigned i = 0; i < 4; ++i) {
        unsigned char *p = map_buffer();
        put(p, 100 + i, LARGE);
        assert(!munmap(p, SPAN));
        if (i & 1) check(100 + i, LARGE, 23, MSG_PEEK);
        assert(!close(rx)); // Discard a still-unread packet.
        assert(!close(tx));
        open_pair();
        empty();
    }
    snapshot();
    assert(!close(tx) && !close(rx));
    puts("udp_pinned passed");
    return 0;
}
