// Verify file length, shared position and persistence across sub-page writes.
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

enum { PAGE = 4096, STEP = 1024, N = 96 * PAGE };
static unsigned char expected[N] __attribute__((aligned(PAGE)));
static unsigned char result[N] __attribute__((aligned(PAGE)));

int main(void)
{
    char path[] = "/var/tmp/subpage-XXXXXX";
    int fd = mkstemp(path);
    assert(fd >= 0);
    unsigned char *bad = mmap(NULL, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(bad != MAP_FAILED);
    for (size_t i = 0; i < N; ++i)
        expected[i] = (i * 53 + i / STEP + 17) & 255;
    for (off_t pos = 0; pos < N; pos += STEP) {
        if (pos < N / 2)
            assert(write(fd, expected + pos, STEP) == STEP);
        else
            assert(pwrite(fd, expected + pos, STEP, pos) == STEP);
        if (pos == 20 * PAGE || pos == 80 * PAGE) {
            struct stat st;
            assert(pwrite(fd, bad, STEP, pos + STEP) == -1 && errno == EFAULT);
            assert(!fstat(fd, &st) && st.st_size == pos + STEP);
            assert(pwrite(fd, bad, STEP, pos) == -1 && errno == EFAULT);
            assert(pread(fd, result, STEP, pos) == STEP);
            assert(!memcmp(result, expected + pos, STEP));
        }
    }
    assert(lseek(fd, 0, SEEK_CUR) == N / 2);
    int other = open(path, O_RDONLY);
    assert(other >= 0 && lseek(other, 0, SEEK_END) == N);
    for (off_t pos = 0; pos < N; pos += PAGE) {
        memset(expected + pos, 0x73, STEP);
        assert(pwrite(fd, expected + pos, STEP, pos) == STEP);
    }
    assert(lseek(fd, 0, SEEK_CUR) == N / 2);
    assert(pread(other, result, N, 0) == N && !memcmp(result, expected, N));
    assert(!fsync(fd) && !close(fd) && !close(other));
    fd = open(path, O_RDONLY);
    assert(fd >= 0);
    memset(result, 0, N);
    for (off_t pos = 0; pos < N; pos += STEP)
        assert(read(fd, result + pos, STEP) == STEP);
    assert(!memcmp(result, expected, N) && read(fd, result, STEP) == 0);
    assert(!close(fd) && !unlink(path) && !munmap(bad, PAGE));
    puts("PASS resident sub-page writes, EFAULT, offsets and sync");
    return 0;
}
