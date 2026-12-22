// In-process UDP checks for staged suffixes, byte accounting and FIFO order.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "udp_edges line %d: %s (errno %d)\n", __LINE__, #x, errno); \
    exit(2); \
} } while (0)

enum {
    PAGE = 4096, SPAN = PAGE * 18, LARGE = PAGE * 16 - 73,
    RX_BYTES = 1024 * 1024, SLOTS = 256, HISTORY = 20, RW = PROT_READ | PROT_WRITE
};
static struct {
    size_t len;
    unsigned sender;
    unsigned char data[LARGE];
} saved[HISTORY];
static unsigned char scratch[LARGE + 2];
static struct sockaddr_in source[2];
static int tx[2], rx;

static unsigned char *mapping(unsigned char *at, int type)
{
    int flags = type | MAP_ANONYMOUS | (at ? MAP_FIXED : 0);
    unsigned char *p = mmap(at, SPAN, RW, flags, -1, 0);
    CHECK(p != MAP_FAILED && (!at || p == at));
    return p;
}

static int endpoint(struct sockaddr_in *addr)
{
    *addr = (struct sockaddr_in){.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0 && !bind(fd, (void *)addr, sizeof *addr));
    socklen_t n = sizeof *addr;
    CHECK(!getsockname(fd, (void *)addr, &n) && n == sizeof *addr && addr->sin_port);
    return fd;
}

static void open_group(void)
{
    struct sockaddr_in dst;
    rx = endpoint(&dst);
    for (int i = 0; i < 2; ++i) {
        tx[i] = endpoint(&source[i]);
        CHECK(!connect(tx[i], (void *)&dst, sizeof dst));
    }
}

static void close_group(void)
{
    CHECK(!close(rx) && !close(tx[0]) && !close(tx[1]));
}

static void empty(void)
{
    CHECK(recv(rx, scratch, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
}

static void send_packet(unsigned seq, unsigned sender, unsigned char *p, size_t n)
{
    CHECK(n <= LARGE && sender < 2);
    if (n) p[0] = (unsigned char)seq;
    unsigned k = seq % HISTORY;
    saved[k].len = n;
    saved[k].sender = sender;
    memcpy(saved[k].data, p, n);
    CHECK(send(tx[sender], p, n, MSG_DONTWAIT) == (ssize_t)n);
}

static void verify(unsigned seq, unsigned char *dst, size_t cap, int flags)
{
    unsigned k = seq % HISTORY;
    size_t len = saved[k].len, copied = len < cap ? len : cap;
    struct sockaddr_in peer = {0};
    socklen_t size = sizeof peer;
    ssize_t n = recvfrom(rx, dst, cap, flags | MSG_DONTWAIT, (void *)&peer, &size);
    CHECK(n == (ssize_t)((flags & MSG_TRUNC) ? len : copied));
    CHECK(size == sizeof peer && peer.sin_family == AF_INET);
    CHECK(peer.sin_port == source[saved[k].sender].sin_port);
    CHECK(peer.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
    CHECK(!memcmp(dst, saved[k].data, copied));
}

static void inspect(unsigned seq, size_t cap, int flags)
{
    size_t len = saved[seq % HISTORY].len;
    size_t copied = cap < len ? cap : len;
    CHECK(cap <= LARGE);
    scratch[0] = scratch[copied + 1] = 0x9d;
    verify(seq, scratch + 1, cap, flags);
    CHECK(scratch[0] == 0x9d && scratch[copied + 1] == 0x9d);
}

// No writes to the receive buffer between the initial deliveries. After
// establishing a shared suffix, exercise changes inside and outside it.
static void repeated(size_t skip)
{
    unsigned char *src = mapping(NULL, MAP_PRIVATE), *dst = mapping(NULL, MAP_PRIVATE);
    unsigned char *p = src + PAGE + skip, *q = dst + PAGE + skip;
    memset(dst, 0xa5, SPAN);
    for (size_t i = 0; i < LARGE; ++i)
        p[i] = (unsigned char)(i * 53 + i / 179 + i / PAGE);
    p[LARGE] = 0x38;
    for (unsigned i = 0; i < 10; ++i)
        send_packet(i, i & 1, p, LARGE);
    p[LARGE - 1] ^= 0x33;
    send_packet(10, 0, p, LARGE);
    p = mapping(src, MAP_PRIVATE) + PAGE + skip;
    memset(p, 0x27, LARGE);
    send_packet(11, 1, p, LARGE);
    CHECK(!munmap(src, SPAN));

    for (unsigned i = 0; i < 12; ++i) {
        if (i == 3) q[LARGE - 1] ^= 0x7b;
        if (i == 4) q[3 * PAGE + 5] ^= 0xf1;
        if (i == 5) q[LARGE] = 0x64;
        if (i == 6) {
            inspect(i, 17, MSG_PEEK | MSG_TRUNC);
            inspect(i, LARGE, MSG_PEEK);
        }
        if (i == 7) {
            q = mapping(dst, MAP_PRIVATE) + PAGE + skip;
            memset(dst, 0xa5, SPAN);
        }
        verify(i, q, LARGE, 0);
        CHECK(q[-1] == 0xa5 && q[LARGE] == (i == 5 || i == 6 ? 0x64 : 0xa5));
    }
    empty();
    CHECK(!munmap(dst, SPAN));
}

// A matching physical page is insufficient if its VMA no longer permits
// receive. Close with an unread suffix still pinned after the failed call.
static void protect_tail(void)
{
    unsigned char *p = mapping(NULL, MAP_PRIVATE), *q = mapping(NULL, MAP_PRIVATE);
    memset(p, 0x19, LARGE);
    memset(q, 0x57, SPAN);
    for (unsigned i = 0; i < 7; ++i)
        send_packet(i, 0, p, LARGE);
    for (unsigned i = 0; i < 3; ++i)
        verify(i, q, LARGE, 0);
    CHECK(!mprotect(q + 15 * PAGE, PAGE, PROT_READ));
    CHECK(recv(rx, q, LARGE, MSG_DONTWAIT) == -1 && errno == EFAULT);
    CHECK(q[LARGE] == 0x57);
    CHECK(!munmap(p, SPAN) && !munmap(q, SPAN));
}

// Run on a fresh socket to avoid wrap padding at the starting position.
// Payload charges include deferred bytes even when only the head is inline.
static void full_queue(void)
{
    unsigned char *p = mapping(NULL, MAP_PRIVATE);
    memset(p, 0x5a, LARGE);
    enum { COUNT = RX_BYTES / LARGE, REST = RX_BYTES % LARGE };
    _Static_assert(COUNT + 2 <= HISTORY && REST > 0, "history covers backlog");
    for (unsigned i = 0; i < COUNT; ++i)
        send_packet(i, 0, p, LARGE);
    CHECK(send(tx[0], p, LARGE, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    send_packet(COUNT, 1, p, REST);
    CHECK(send(tx[1], p, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    inspect(0, 19, MSG_PEEK | MSG_TRUNC);
    CHECK(send(tx[0], p, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    inspect(0, 13, MSG_TRUNC);
    send_packet(COUNT + 1, 1, p, LARGE);
    CHECK(send(tx[0], p, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    for (unsigned i = 1; i <= COUNT + 1; ++i)
        inspect(i, LARGE, 0);
    empty();
    CHECK(!munmap(p, SPAN));

    for (unsigned i = 0; i < SLOTS; ++i) {
        unsigned char tag = (unsigned char)i;
        CHECK(send(tx[0], &tag, 1, MSG_DONTWAIT) == 1);
    }
    CHECK(send(tx[0], scratch, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    for (unsigned i = 0; i < SLOTS; ++i) {
        unsigned char tag = 0;
        CHECK(recv(rx, &tag, 1, MSG_DONTWAIT) == 1 && tag == (unsigned char)i);
    }
    empty();
}

// Ordinary and pinned datagrams share one FIFO. Keep several queued across
// ring wrap, with zero-length packets that can share the next slot address.
static void mixed(void)
{
    static const size_t sizes[] = {0, LARGE, 39, 31859, 1, 12911, 0, 57727, 721, 8193, 317, 23077};
    enum { KEEP = 5, END = 216 };
    unsigned char *priv = mapping(NULL, MAP_PRIVATE);
    unsigned char *shared = mapping(NULL, MAP_SHARED);
    for (unsigned i = 0; i < END + KEEP; ++i) {
        if (i < END) {
            size_t n = sizes[i % (sizeof sizes / sizeof sizes[0])];
            unsigned char *p = (i % 12 == 3 ? shared : priv) + (i * 31 % 113);
            memset(p, (unsigned char)(i * 29), n);
            for (size_t j = 0; j < n; j += 251)
                p[j] = (unsigned char)(j / 251 + i);
            send_packet(i, i & 1, p, n);
            if (n) p[n - 1] ^= 0x80;
        }
        if (i < KEEP) continue;
        unsigned seq = i - KEEP;
        size_t len = saved[seq % HISTORY].len;
        if (seq % 5 == 0) {
            inspect(seq, 19, MSG_PEEK | MSG_TRUNC);
            inspect(seq, LARGE, MSG_PEEK);
        }
        if (seq % 7 == 0 && len > 512)
            inspect(seq, 507, seq % 2 ? MSG_TRUNC : 0);
        else
            inspect(seq, LARGE, 0);
    }
    empty();
    CHECK(!munmap(priv, SPAN) && !munmap(shared, SPAN));
}

int main(void)
{
    open_group();
    empty();
    full_queue();
    close_group();
    open_group();
    repeated(0);
    repeated(37);
    mixed();
    protect_tail();
    close_group();
    return 0;
}
