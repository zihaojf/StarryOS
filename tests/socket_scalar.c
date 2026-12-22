// Exercise scalar socket options on resident and inaccessible user memory.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

static void check(int type)
{
    int s = socket(AF_INET, type, 0);
    assert(s >= 0);
    int value = 1;
    assert(setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &value, sizeof value) == 0);
    value = -1;
    socklen_t n = sizeof value;
    assert(getsockopt(s, SOL_SOCKET, SO_REUSEADDR, &value, &n) == 0);
    assert(value == 1 && n == sizeof value);
    int *p = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    assert(getsockopt(s, SOL_SOCKET, SO_RCVBUF, p, &n) == 0);
    assert(n == sizeof value && *p > 0);
    assert(getsockopt(s, SOL_SOCKET, SO_SNDBUF, p, &n) == 0);
    assert(n == sizeof value && *p > 0);
    assert(!mprotect(p, 4096, PROT_NONE));
    assert(getsockopt(s, SOL_SOCKET, SO_RCVBUF, p, &n) == -1 && errno == EFAULT);
    assert(setsockopt(s, SOL_SOCKET, SO_REUSEADDR, p, n) == -1 && errno == EFAULT);
    assert(getsockopt(s, SOL_SOCKET, SO_REUSEADDR, &value, (socklen_t *)p) == -1 && errno == EFAULT);
    value = 0;
    assert(getsockopt(s, SOL_SOCKET, SO_REUSEADDR, &value, &n) == 0 && value == 1);
    assert(!munmap(p, 4096));
    assert(!close(s));
}

int main(void)
{
    check(SOCK_STREAM);
    check(SOCK_DGRAM);
    return 0;
}
