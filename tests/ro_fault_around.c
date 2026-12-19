#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

enum { P = 4096, N = 136 };
static unsigned char buf[P], state[N];

static void check_resident(unsigned char *start, size_t n)
{
    memset(state, 0, sizeof(state));
    assert(mincore(start, n * P, state) == 0);
    for (unsigned i = 0; i < n; ++i) assert(state[i] & 1);
}

int main(void)
{
    int fd = open("/var/tmp/ro-fault", O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0);
    assert(!unlink("/var/tmp/ro-fault"));
    for (unsigned i = 0; i < N; ++i) {
        memset(buf, i + 1, P);
        assert(write(fd, buf, P) == P);
    }
    assert(write(fd, "abc", 3) == 3);
    assert(fsync(fd) == 0);
    for (unsigned i = 0; i < N; ++i) {
        assert(pread(fd, buf, P, i * P) == P);
        assert(buf[0] == i + 1 && buf[P - 1] == i + 1);
    }
    unsigned char *space = mmap(NULL, (N + 2) * P, PROT_READ | PROT_WRITE,
                                MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    assert(space != MAP_FAILED);
    space[0] = space[(N + 1) * P] = 0xaa;
    unsigned char *a = mmap(space + P, N * P, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, P);
    assert(a == space + P);
    check_resident(a, 64);
    assert(a[64 * P] == 66);
    check_resident(a + 64 * P, 64);
    assert(mprotect(a + 91 * P, P, PROT_READ | PROT_WRITE) == 0);
    a[91 * P] = 201;
    assert(mprotect(a + 91 * P, P, PROT_READ) == 0);
    assert(pwrite(fd, "z", 1, 92 * P) == 1);
    unsigned char *b = mmap(NULL, N * P, PROT_READ, MAP_PRIVATE, fd, P);
    assert(b != MAP_FAILED);
    assert(b[91 * P] == 'z' && a[91 * P] == 201);
    assert(madvise(b + 64 * P, 64 * P, MADV_DONTNEED) == 0);
    assert(b[64 * P] == 66 && b[91 * P] == 'z');
    assert(madvise(a + 64 * P, 27 * P, MADV_DONTNEED) == 0);
    assert(a[64 * P] == 66 && a[91 * P] == 201);
    for (unsigned i = 0; i < N - 1; ++i)
        assert(a[i * P] == (i == 91 ? 201 : i + 2));
    assert(!memcmp(a + (N - 1) * P, "abc", 3));
    assert(a[(N - 1) * P + 3] == 0 && a[N * P - 1] == 0);
    assert(space[0] == 0xaa && space[(N + 1) * P] == 0xaa);
    assert(!munmap(b, N * P) && !munmap(space, (N + 2) * P));
    close(fd);
    puts("PASS 64-page resident windows, COW, generations, VMA and EOF boundaries");
    return 0;
}
