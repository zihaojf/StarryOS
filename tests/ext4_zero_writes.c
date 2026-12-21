/* Regular files must preserve the bytes supplied at write time, including
 * all-zero extents and writes spanning an unmapped page. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PAGE = 4096, CAP = 4 * PAGE };
static unsigned char expected[CAP], observed[CAP];

static int create(void)
{
    int fd = open("data", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    return fd;
}

static void check(int fd, size_t size)
{
    struct stat st;
    assert(fstat(fd, &st) == 0 && st.st_size == (off_t)size);
    memset(observed, 0xcd, CAP);
    assert(pread(fd, observed, CAP, 0) == (ssize_t)size);
    assert(memcmp(observed, expected, size) == 0);
}

static void snapshot(unsigned char *src, size_t len, size_t bit)
{
    int fd = create();
    memset(src, 0, len);
    if (bit < len) src[bit] = 0xe5;
    memcpy(expected, src, len);
    assert(write(fd, src, len) == (ssize_t)len);
    memset(src, 0x7a, len);
    assert(close(fd) == 0);
    fd = open("data", O_RDONLY);
    assert(fd >= 0);
    check(fd, len);
    assert(unlink("data") == 0);
    check(fd, len);
    assert(close(fd) == 0);
}

static void update(unsigned char *src)
{
    int fd = create();
    memset(expected, 0, sizeof(expected));
    memset(src, 0, CAP);
    assert(write(fd, src, PAGE) == PAGE);
    assert(write(fd, src, PAGE) == PAGE);
    assert(write(fd, "abc", 3) == 3);
    memcpy(expected + 2 * PAGE, "abc", 3);
    assert(write(fd, src, PAGE) == PAGE);
    const size_t size = 3 * PAGE + 3;
    check(fd, size);
    assert(pwrite(fd, "xy", 2, PAGE - 1) == 2);
    memcpy(expected + PAGE - 1, "xy", 2);
    assert(ftruncate(fd, PAGE + 21) == 0 && ftruncate(fd, size) == 0);
    memset(expected + PAGE + 21, 0, size - PAGE - 21);
    check(fd, size);
    assert(fsync(fd) == 0 && close(fd) == 0);
    fd = open("data", O_RDONLY);
    assert(fd >= 0);
    check(fd, size);
    assert(close(fd) == 0 && unlink("data") == 0);
}

static void fault(unsigned char *src)
{
    int fd = create();
    assert(mprotect(src + PAGE, PAGE, PROT_NONE) == 0);
    assert(write(fd, src + PAGE, PAGE) == -1 && errno == EFAULT);
    memset(src, 0, PAGE);
    memset(expected, 0, PAGE);
    for (size_t n = 8; n < 64; n += 8) {
        ssize_t ret = write(fd, src + PAGE - n, 1024);
        assert((ret == -1 && errno == EFAULT) || (ret > 0 && ret <= (ssize_t)n));
        check(fd, ret < 0 ? 0 : (size_t)ret);
        assert(close(fd) == 0 && unlink("data") == 0);
        fd = create();
    }
    assert(write(fd, src, 2 * PAGE) == PAGE);
    assert(mprotect(src + PAGE, PAGE, PROT_READ | PROT_WRITE) == 0);
    check(fd, PAGE);
    assert(fsync(fd) == 0 && close(fd) == 0 && unlink("data") == 0);
}

int main(void)
{
    char dir[] = "/var/tmp/zeros-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir));
    unsigned char *src = mmap(NULL, CAP + PAGE, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(src != MAP_FAILED);
    snapshot(src, CAP, CAP);
    const size_t sizes[] = {1, 63, 64, 255, 256, 511, 512, 1024, 2049, PAGE, PAGE + 64, CAP};
    for (unsigned i = 0; i < sizeof(sizes) / sizeof(*sizes); ++i) {
        size_t n = sizes[i];
        snapshot(src, n, n);
        snapshot(src + 1, n, n);
        snapshot(src, n, 0);
        snapshot(src, n, n - 1);
        snapshot(src, n, n / 2);
    }
    for (size_t i = 0; i < 64; i++)
        snapshot(src, 2 * PAGE, PAGE + i);
    /* Exercise all word-aligned, vector-unaligned starts. For a page
     * write the last partial vector is on the next page. Check both
     * scalar edges and the last vector before the tail. */
    for (size_t off = 8; off < 32; off += 8) {
        snapshot(src + off, PAGE, PAGE);
        snapshot(src + off, PAGE, 0);
        snapshot(src + off, PAGE, 32 - off - 1);
        snapshot(src + off, PAGE, PAGE - off - 1);
        snapshot(src + off, PAGE, PAGE - off);
        snapshot(src + off, PAGE, PAGE - 1);
        snapshot(src + off, 576, 576 - off - 1);
    }
    update(src);
    fault(src);
    assert(!munmap(src, CAP + PAGE));
    assert(!chdir("/") && !rmdir(dir));
    puts("zero runs passed");
    return 0;
}
