// Grow an already materialized ext4 inode beyond the small-file buffer.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

enum { PAGE = 4096, STEP = 1024, END = 7 * PAGE + 273, GAP = 9 * PAGE + 37, SIZE = GAP + 19 };
static unsigned char data[SIZE] __attribute__((aligned(PAGE)));
static unsigned char out[SIZE + 1];

static void check_data(int fd, off_t len)
{
    struct stat st;
    assert(!fstat(fd, &st) && st.st_size == len);
    memset(out, 0xa5, sizeof out);
    assert(pread(fd, out, sizeof out, 0) == len);
    assert(!memcmp(out, data, len) && out[len] == 0xa5);
}

static void fault(int fd, void *bad, off_t pos)
{
    struct stat before, after;
    struct iovec v[] = {{NULL, 0}, {bad, STEP}};
    // Probe before fstat can warm the metadata cache and change the I/O path.
    assert(writev(fd, v, 2) == -1 && errno == EFAULT);
    assert(!fstat(fd, &before) && before.st_size == pos);
    assert(before.st_blocks == ((pos + PAGE - 1) / PAGE) * (PAGE / 512));
    assert(write(fd, bad, STEP) == -1 && errno == EFAULT);
    assert(!fstat(fd, &after) && after.st_size == pos && after.st_blocks == before.st_blocks);
    assert(lseek(fd, 0, SEEK_CUR) == pos && pread(fd, out, 1, pos) == 0);
}

static void exercise(void *bad, int sync_first)
{
    char path[] = "/var/tmp/materialized-XXXXXX";
    int fd = mkstemp(path);
    assert(fd >= 0 && !fsync(fd));
    for (int i = 0; i < SIZE; ++i)
        data[i] = 1 + (i * 37 + i / STEP) % 253;

    for (int pos = 0; pos < END; ) {
        if (pos == 5 * PAGE || pos == 6 * PAGE + STEP)
            fault(fd, bad, pos);
        int n = pos == 7 * PAGE - STEP ? STEP + 273 : STEP;
        unsigned char *p = data + pos;
        int mode = pos / STEP % 4;
        if (!mode) {
            assert(write(fd, p, n) == n);
        } else {
            int split = mode == 1 ? 0 : mode == 2 ? n : 17;
            struct iovec v[] = {{p, split}, {p + split, n - split}};
            assert(writev(fd, v, 2) == n);
        }
        pos += n;
    }
    assert(lseek(fd, 0, SEEK_CUR) == END);
    check_data(fd, END);

    // The second vector spans the page boundary and stops at a short EOF.
    unsigned char first[13];
    struct iovec dst[] = {{first, sizeof first}, {out, STEP}};
    const int start = 7 * PAGE - 91, rest = END - start - sizeof first;
    memset(out, 0xa5, STEP);
    assert(lseek(fd, start, SEEK_SET) == start && readv(fd, dst, 2) == END - start);
    assert(!memcmp(first, data + start, sizeof first));
    assert(!memcmp(out, data + start + sizeof first, rest) && out[rest] == 0xa5);
    assert(lseek(fd, 0, SEEK_CUR) == END && readv(fd, dst, 2) == 0);

    memset(data + END, 0, GAP - END);
    assert(pwrite(fd, data + GAP, SIZE - GAP, GAP) == SIZE - GAP);
    check_data(fd, SIZE);
    if (sync_first) {
        assert(!fsync(fd) && !close(fd));
        fd = open(path, O_RDWR);
        assert(fd >= 0);
        check_data(fd, SIZE);
    }
    // Exercise both truncation while still buffered and after writeback.
    const int cut = 4 * PAGE + 41;
    assert(!ftruncate(fd, cut));
    check_data(fd, cut);
    memset(data + cut, 0, SIZE - cut);
    assert(!ftruncate(fd, SIZE));
    check_data(fd, SIZE);
    assert(!fsync(fd) && !close(fd));
    fd = open(path, O_RDONLY);
    assert(fd >= 0);
    check_data(fd, SIZE);
    assert(!close(fd) && !unlink(path));
}

int main(void)
{
    void *bad = mmap(NULL, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(bad != MAP_FAILED);
    exercise(bad, 1);
    exercise(bad, 0);
    assert(!munmap(bad, PAGE));
    puts("PASS materialized growth, vectors, EFAULT, sparse writes and truncation");
    return 0;
}
