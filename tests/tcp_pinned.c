#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "tcp_pinned line %d: %s (errno %d)\n", __LINE__, #x, errno); \
    exit(2); \
} } while (0)

enum { PAGE = 4096, N = 8 * PAGE, SIZE = N + PAGE, RW = PROT_READ | PROT_WRITE };
static unsigned char expected[SIZE];

static unsigned char *region(int mode)
{
    unsigned char *p = mmap(NULL, SIZE, RW, mode | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    memset(p, 0xa5, SIZE);  /* Resident before recv, including both edges. */
    return p;
}

static void nonblock(int fd)
{
    int flags = fcntl(fd, F_GETFL);
    CHECK(flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0);
}

static void send_all(int fd, const unsigned char *p)
{
    for (size_t off = 0; off < N;) {
        ssize_t n = send(fd, p + off, N - off, 0);
        CHECK(n > 0);
        off += (size_t)n;
    }
}

static void receive(int fd, unsigned char *p, size_t from)
{
    for (size_t off = 0; off < N;) {
        ssize_t n = recv(fd, p + off, N - off, 0);
        CHECK(n > 0);
        off += (size_t)n;
    }
    CHECK(memcmp(p, expected + from, N) == 0);
}

int main(void)
{
    struct sockaddr_in addr = { .sin_family = AF_INET, .sin_port = htons(21983),
                                .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(listener >= 0 && bind(listener, (void *)&addr, sizeof(addr)) == 0);
    CHECK(listen(listener, 1) == 0);
    int tx = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(tx >= 0 && connect(tx, (void *)&addr, sizeof(addr)) == 0);
    int rx = accept(listener, NULL, NULL);
    CHECK(rx >= 0 && close(listener) == 0);
    nonblock(tx);
    nonblock(rx);

    unsigned char *src = region(MAP_PRIVATE), *dst = region(MAP_PRIVATE);
    for (size_t i = 0; i < SIZE; i++)
        expected[i] = (unsigned char)(i * 37 + i / 251 + i / PAGE);
    memcpy(src, expected, SIZE);

    /* Three queue entries reference the same frames. PEEK must leave all
       bytes queued, even when we overwrite its output before consuming. */
    send_all(tx, src);
    send_all(tx, src);
    send_all(tx, src);
    ssize_t n = recv(rx, dst, N, MSG_PEEK);
    CHECK(n > 0 && memcmp(dst, expected, (size_t)n) == 0);
    dst[0] ^= 0xff;
    CHECK(src[0] == expected[0]);
    receive(rx, dst, 0);
    receive(rx, dst, 0);  /* Same pages already mapped at this address. */
    CHECK(mprotect(dst, SIZE, PROT_READ) == 0);
    CHECK(mprotect(dst, SIZE, RW) == 0);
    for (size_t i = 0; i < N; i += PAGE)
        dst[i + 5] ^= 0x55;
    CHECK(memcmp(src, expected, SIZE) == 0);
    src[PAGE + 13] ^= 0xff;
    CHECK(dst[PAGE + 13] == expected[PAGE + 13]);
    receive(rx, dst, 0);
    CHECK(src[PAGE + 13] != expected[PAGE + 13]);
    CHECK(recv(rx, dst, 1, 0) == -1 && (errno == EAGAIN || errno == EWOULDBLOCK));

    /* Matching offsets permit full middle pages. Different offsets and
       shared mappings require a copy. Guard bytes protect both boundaries. */
    memcpy(src, expected, SIZE);
    for (int i = 0; i < 2; i++) {
        size_t off = i ? 73 : 37;
        memset(dst, 0xa5, SIZE);
        send_all(tx, src + 37);
        receive(rx, dst + off, 37);
        CHECK(dst[off - 1] == 0xa5 && dst[off + N] == 0xa5);
        dst[PAGE + off] ^= 0x80;
        CHECK(memcmp(src, expected, SIZE) == 0);
    }
    unsigned char *shared = region(MAP_SHARED);
    send_all(tx, src);
    receive(rx, shared, 0);
    shared[7] ^= 1;
    CHECK(src[7] == expected[7]);
    CHECK(munmap(shared, SIZE) == 0);

    /* A file-backed MAP_PRIVATE target must never write back received
       data, even after both endpoints modify the corresponding pages. */
    char name[] = "/var/tmp/pinned-XXXXXX";
    int fd = mkstemp(name);
    CHECK(fd >= 0);
    memset(dst, 0xb3, SIZE);
    CHECK(write(fd, dst, SIZE) == SIZE);
    unsigned char *file = mmap(NULL, SIZE, RW, MAP_PRIVATE, fd, 0);
    CHECK(file != MAP_FAILED);
    memset(file, 0x55, SIZE);
    send_all(tx, src);
    receive(rx, file, 0);
    file[PAGE + 3] ^= 0xff;
    src[PAGE + 6] ^= 0x80;
    CHECK(src[PAGE + 3] == expected[PAGE + 3] && file[PAGE + 6] == expected[PAGE + 6]);
    src[PAGE + 6] = expected[PAGE + 6];
    CHECK(munmap(file, SIZE) == 0 && fsync(fd) == 0);
    CHECK(pread(fd, dst, SIZE, 0) == SIZE);
    for (size_t i = 0; i < SIZE; ++i) CHECK(dst[i] == 0xb3);
    CHECK(close(fd) == 0 && unlink(name) == 0);

    /* Unmap the sender while one item is queued and leave a second
       unread on close. Neither release may invalidate the received data. */
    send_all(tx, src);
    send_all(tx, src);
    CHECK(munmap(src, SIZE) == 0);
    unsigned char *reuse = region(MAP_PRIVATE);
    receive(rx, dst, 0);
    CHECK(close(rx) == 0 && close(tx) == 0);
    unsigned char *more = region(MAP_PRIVATE);
    CHECK(memcmp(dst, expected, N) == 0);
    dst[N - 1] ^= 0xff;
    CHECK(reuse[N - 1] == 0xa5 && more[N - 1] == 0xa5);
    CHECK(munmap(more, SIZE) == 0 && munmap(reuse, SIZE) == 0);
    CHECK(munmap(dst, SIZE) == 0);
    puts("PASS pinned TCP pages, PEEK, write isolation and close");
    return 0;
}
