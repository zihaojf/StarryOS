// Datagram scalar read/write with a changing header and large COW suffix.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

enum { PAGE = 4096, LIMIT = 16 * PAGE, SPAN = LIMIT + 3 * PAGE, RW = PROT_READ | PROT_WRITE };
static unsigned char packets[12][LIMIT];

static void check(int tx, int rx, int skip, int len)
{
    unsigned char *map = mmap(NULL, 2 * SPAN, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(map != MAP_FAILED);
    memset(map, 0x59, 2 * SPAN);
    unsigned char *p = map + PAGE + skip, *q = p + SPAN;
    for (int i = 0; i < len; ++i) p[i] = (unsigned char)(i * 7 + i / 239);
    for (int i = 0; i < 12; ++i) {
        p[0] = (unsigned char)i;
        if (i == 7) p[len - 1] ^= 0x42;
        if (i == 9) p[len / 2] ^= 0x17;
        memcpy(packets[i], p, len);
        assert(write(tx, p, len) == len);
    }
    memset(p, 0xdf, len);
    for (int i = 0; i < 12; ++i) {
        if (i == 4) {
            q[len - 1] ^= 0x74;
            q[len] = 0xfa;
        }
        if (i == 6) q[3 * PAGE + 1] ^= 0x61;
        int cap = i == 10 ? len - 257 : len;
        assert(read(rx, q, cap) == cap && !memcmp(q, packets[i], cap));
        assert(q[-1] == 0x59 && q[len] == (i < 4 ? 0x59 : 0xfa));
    }
    assert(recv(rx, q, len, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    assert(!munmap(map, 2 * SPAN));
}

int main(void)
{
    int tx = socket(AF_INET, SOCK_DGRAM, 0), rx = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t size = sizeof a;
    assert(tx >= 0 && rx >= 0 && !bind(rx, (void *)&a, size));
    assert(!getsockname(rx, (void *)&a, &size) && !connect(tx, (void *)&a, size));
    check(tx, rx, 0, LIMIT - 69);
    check(tx, rx, 39, LIMIT - 86);
    check(tx, rx, 0, PAGE * 8);
    check(tx, rx, 9, PAGE * 5);
    assert(!close(tx) && !close(rx));
    return 0;
}
