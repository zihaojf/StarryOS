// Exercise cached partial writes at page-aligned EOF on a 4 KiB ext4 volume.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PAGE = 4096, PAGES = 23, SIZE = PAGE * PAGES };
static unsigned char expected[SIZE] __attribute__((aligned(PAGE)));
static unsigned char actual[SIZE] __attribute__((aligned(PAGE)));

static void exercise(int positioned, const void *bad)
{
    char path[] = "/var/tmp/boundary-XXXXXX";
    int fd = mkstemp(path);
    assert(fd >= 0);
    int alias = dup(fd);
    assert(alias >= 0);
    for (int i = 0; i < SIZE; ++i)
        expected[i] = (unsigned char)(1 + (i * 37 + i / PAGE) % 253);
    if (positioned)
        assert(lseek(alias, 11, SEEK_SET) == 11);
    struct stat st;
    off_t end = 0;
    for (int pn = 0; pn < PAGES; ++pn) {
        off_t start = pn * PAGE;
        size_t n = 257 + (pn * 311u) % 2300;
        if (pn == 9 || pn == 17) {
            errno = 0;
            ssize_t ret = positioned ? pwrite(fd, bad, n, start) : write(alias, bad, n);
            assert(ret == -1 && errno == EFAULT);
            assert(lseek(fd, 0, SEEK_CUR) == (positioned ? 11 : start));
            assert(fstat(fd, &st) == 0 && st.st_size == start);
            assert(st.st_blocks == pn * (PAGE / 512));
            assert(pread(fd, actual, 1, start) == 0);
        }
        ssize_t ret = positioned ? pwrite(fd, expected + start, n, start)
                                 : write(alias, expected + start, n);
        assert(ret == (ssize_t)n);
        end = start + n;
        if (pn == PAGES - 1)
            break;
        size_t left = PAGE - n;
        ret = positioned ? pwrite(alias, expected + end, left, end)
                         : write(fd, expected + end, left);
        assert(ret == (ssize_t)left);
    }
    assert(lseek(alias, 0, SEEK_CUR) == (positioned ? 11 : end));
    assert(!fstat(fd, &st) && st.st_size == end && st.st_blocks == SIZE / 512);
    int reader = open(path, O_RDONLY);
    assert(reader >= 0);
    assert(pread(reader, actual, SIZE, 0) == end);
    assert(!memcmp(actual, expected, end));
    // Check the unfilled tail before an explicit resize could clear it.
    unsigned char *last = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, reader, SIZE - PAGE);
    assert(last != MAP_FAILED);
    memset(expected + end, 0, SIZE - end);
    assert(!memcmp(last, expected + SIZE - PAGE, PAGE));
    assert(!munmap(last, PAGE));
    assert(!ftruncate(fd, SIZE) && !fsync(fd));
    assert(!close(alias) && !close(fd) && !close(reader));
    reader = open(path, O_RDONLY);
    assert(reader >= 0 && read(reader, actual, SIZE) == SIZE);
    assert(!memcmp(expected, actual, SIZE) && !close(reader) && !unlink(path));
}

int main(void)
{
    void *bad = mmap(NULL, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(bad != MAP_FAILED);
    exercise(0, bad);
    exercise(1, bad);
    assert(!munmap(bad, PAGE));
    puts("PASS page-aligned EOF growth, short-page mapping, EFAULT, block accounting and dup");
    return 0;
}
