// Verify FIFO and COW isolation for repeated page-aligned TCP read/write.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

enum { PAGE = 4096, MAXLEN = 33 * PAGE, RW = PROT_READ | PROT_WRITE };
static unsigned char expected[7 * MAXLEN + 7];

static void nonblock(int fd)
{
    int flags = fcntl(fd, F_GETFL);
    assert(flags >= 0 && !fcntl(fd, F_SETFL, flags | O_NONBLOCK));
}

static void transfer(int fd, unsigned char *buf, size_t len, size_t pos, int sending)
{
    if (sending) memcpy(expected + pos, buf, len);
    for (size_t off = 0; off < len;) {
        ssize_t n = sending ? write(fd, buf + off, len - off) : read(fd, buf + off, len - off);
        assert(n > 0 && (size_t)n <= len - off);
        off += (size_t)n;
    }
    if (!sending) assert(!memcmp(buf, expected + pos, len));
}

static void batch(int tx, int rx, size_t n)
{
    size_t span = 2 * n + 3 * PAGE;
    unsigned char *mem = mmap(NULL, span, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(mem != MAP_FAILED);
    memset(mem, 0x95, span);
    unsigned char *src = mem + PAGE, *dst = src + n + PAGE;
    for (size_t i = 0; i < n; ++i) src[i] = (unsigned char)(i * 31 + i / 167);

    // Four identical snapshots. Retain the sender's mapping through two
    // deliveries, then dirty a destination page with two entries still queued.
    for (int i = 0; i < 4; ++i) transfer(tx, src, n, i * n, 1);
    transfer(rx, dst, n, 0, 0);
    transfer(rx, dst, n, n, 0);
    dst[PAGE + 9] ^= 0xff;
    assert(!memcmp(src, expected, n));

    // Break the sender's COW at both ends. Insert a short inline write
    // between complete entries, then change the source again after enqueue.
    src[0] ^= 0x35;
    src[n - 1] ^= 0x54;
    for (int i = 4; i < 6; ++i) transfer(tx, src, n, i * n, 1);
    transfer(tx, src + 41, 7, 6 * n, 1);
    src[PAGE + 9] ^= 0x8a;
    transfer(tx, src, n, 6 * n + 7, 1);
    memset(src, 0x6c, n);

    transfer(rx, dst, n, 2 * n, 0);
    // A read-only VMA must fail even if all physical frames already match.
    assert(!mprotect(dst, n, PROT_READ));
    assert(read(rx, dst, n) == -1 && errno == EFAULT);
    assert(!mprotect(dst, n, RW));
    size_t cut = PAGE + 17;
    transfer(rx, dst, cut, 3 * n, 0);
    transfer(rx, dst, n, 3 * n + cut, 0);
    transfer(rx, dst, n - cut, 4 * n + cut, 0);
    transfer(rx, dst, n, 5 * n, 0);
    transfer(rx, dst, 7, 6 * n, 0);
    transfer(rx, dst, n, 6 * n + 7, 0);
    assert(read(rx, dst, n) == -1 && errno == EAGAIN);
    assert(src[-1] == 0x95 && src[n] == 0x95 && dst[-1] == 0x95 && dst[n] == 0x95);
    assert(!munmap(mem, span));
}

int main(void)
{
    int ls = socket(AF_INET, SOCK_STREAM, 0), tx = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t len = sizeof a;
    assert(ls >= 0 && tx >= 0 && !bind(ls, (void *)&a, sizeof a));
    assert(!getsockname(ls, (void *)&a, &len) && !listen(ls, 1));
    assert(!connect(tx, (void *)&a, sizeof a));
    int rx = accept(ls, NULL, NULL);
    assert(rx >= 0 && !close(ls));
    nonblock(tx);
    nonblock(rx);
    batch(tx, rx, 4 * PAGE);
    batch(tx, rx, 32 * PAGE);
    batch(tx, rx, MAXLEN);
    assert(!close(tx) && !close(rx));
    return 0;
}
