// Resident TCP copies, fault rollback, wraparound and nonblocking backpressure.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

enum { PAGE = 4096, CHUNK = 2029 };

static void expect_empty(int rx)
{
    unsigned char c;
    assert(recv(rx, &c, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
}

static void check_faults(int tx, int rx, unsigned char *mem)
{
    unsigned char *src = mem, *dst = mem + 2 * PAGE, *denied = mem + 4 * PAGE;
    assert(mprotect(denied, PAGE, PROT_NONE) == 0);
    for (size_t i = 0; i < 2 * PAGE; i++)
        src[i] = (unsigned char)(i * 43 + i / 251);

    // A failed send publishes no bytes. A failed recv leaves the entire
    // message available, including after repeated peeks into a cold page.
    assert(send(tx, denied, CHUNK, MSG_NOSIGNAL) == -1 && errno == EFAULT);
    expect_empty(rx);
    assert(send(tx, src + 3, CHUNK, MSG_NOSIGNAL) == CHUNK);
    assert(recv(rx, denied, CHUNK, MSG_DONTWAIT) == -1 && errno == EFAULT);
    for (int i = 0; i < 2; ++i) {
        assert(recv(rx, dst + 5, CHUNK, MSG_PEEK | MSG_DONTWAIT) == CHUNK);
        assert(!memcmp(dst + 5, src + 3, CHUNK));
    }
    assert(read(rx, dst, CHUNK) == CHUNK && !memcmp(dst, src + 3, CHUNK));
    expect_empty(rx);

    // Exercise both sides of a page boundary and a short read.
    const size_t sizes[] = {65, 293, PAGE - 1, PAGE, PAGE + 1};
    for (size_t i = 0; i < sizeof sizes / sizeof sizes[0]; ++i) {
        size_t n = sizes[i];
        assert(write(tx, src + PAGE - 13, n) == (ssize_t)n);
        assert(recv(rx, dst + PAGE - 19, n + 1, MSG_DONTWAIT) == (ssize_t)n);
        assert(!memcmp(src + PAGE - 13, dst + PAGE - 19, n));
        expect_empty(rx);
    }
}

static unsigned char value(size_t pos)
{
    return (unsigned char)(pos * 31 + pos / 271);
}

static void check_ring(int tx, int rx, unsigned char *mem)
{
    unsigned char *src = mem, *dst = mem + 2 * PAGE;
    size_t sent = 0, received = 0;
    int blocked = 0;
    // Fill until the writer stalls, then alternate unequal requests without
    // emptying the ring. Validate the sequence even on short completions.
    while (!blocked || received < 2 * 1024 * 1024) {
        for (size_t i = 0; i < CHUNK; ++i)
            src[i] = value(sent + i);
        ssize_t n = send(tx, src, CHUNK, MSG_DONTWAIT | MSG_NOSIGNAL);
        if (n < 0) {
            assert(errno == EAGAIN && sent > received);
            blocked = 1;
        } else {
            assert(n > 0 && n <= CHUNK);
            sent += n;
            assert(sent - received <= 8 * 1024 * 1024);
        }
        if (!blocked)
            continue;
        n = recv(rx, dst, CHUNK - 53, MSG_DONTWAIT);
        assert(n > 0 && (size_t)n <= sent - received);
        for (ssize_t i = 0; i < n; ++i)
            assert(dst[i] == value(received + i));
        received += n;
    }
    assert(shutdown(tx, SHUT_WR) == 0);
    while (received < sent) {
        ssize_t n = recv(rx, dst, CHUNK, MSG_DONTWAIT);
        assert(n > 0 && (size_t)n <= sent - received);
        for (ssize_t i = 0; i < n; ++i)
            assert(dst[i] == value(received + i));
        received += n;
    }
    assert(recv(rx, dst, CHUNK, MSG_DONTWAIT) == 0);
    assert(send(tx, src, CHUNK, MSG_NOSIGNAL) == -1 && errno == EPIPE);
}

int main(void)
{
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(21984),
                               .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int ls = socket(AF_INET, SOCK_STREAM, 0);
    int tx = socket(AF_INET, SOCK_STREAM, 0);
    assert(ls >= 0 && tx >= 0 && !bind(ls, (void *)&addr, sizeof addr));
    assert(!listen(ls, 1) && !connect(tx, (void *)&addr, sizeof addr));
    int rx = accept(ls, NULL, NULL);
    assert(rx >= 0 && !close(ls));
    unsigned char *mem = mmap(NULL, 5 * PAGE, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(mem != MAP_FAILED);
    check_faults(tx, rx, mem);
    check_ring(tx, rx, mem);
    assert(!munmap(mem, 5 * PAGE));
    assert(!close(tx) && !close(rx));
    return 0;
}
