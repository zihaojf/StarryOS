// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PAGE = 4096, SIZE = 10 * 1024 };
static unsigned char src[PAGE + SIZE] __attribute__((aligned(PAGE)));
static unsigned char expected[SIZE + 1], observed[SIZE + 1];

static void check_file(size_t offset, unsigned char tail, int close_first)
{
    struct stat st;
    const struct timespec fixed[2] = {{1100000000, 0}, {1100000001, 0}};
    memset(src, 0, sizeof(src));
    unsigned char *buf = src + offset;
    buf[SIZE - 1] = tail;
    memcpy(expected, buf, SIZE);
    int fd = open("data", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && write(fd, buf, SIZE) == SIZE);
    memset(buf, 0x77, SIZE);

    // Let some files remain unobserved until after the original close.
    if (close_first) {
        assert(!close(fd));
        fd = open("data", O_RDWR);
        assert(fd >= 0 && lseek(fd, 0, SEEK_END) == SIZE);
    }
    int other = dup(fd);
    assert(other >= 0 && !fstat(other, &st) && st.st_size == SIZE);
    assert(st.st_mtime > 0 && st.st_ctime > 0);
    assert(pread(other, observed, SIZE, 0) == SIZE && !memcmp(observed, expected, SIZE));
    assert(pwrite(other, "abc", 3, PAGE - 1) == 3);
    memcpy(expected + PAGE - 1, "abc", 3);
    assert(lseek(fd, 0, SEEK_CUR) == SIZE && write(fd, "!", 1) == 1);
    expected[SIZE] = '!';
    assert(lseek(other, 0, SEEK_CUR) == SIZE + 1);
    assert(!close(fd) && !fsync(other) && !close(other));
    assert(!utimensat(AT_FDCWD, "data", fixed, 0));

    fd = open("data", O_RDONLY);
    assert(fd >= 0 && !fstat(fd, &st) && st.st_size == SIZE + 1);
    assert(st.st_mtime == fixed[1].tv_sec);
    memset(observed, 0xcc, sizeof(observed));
    assert(read(fd, observed, sizeof(observed)) == sizeof(observed));
    assert(!memcmp(observed, expected, sizeof(expected)));
    assert(!close(fd) && !unlink("data"));
}

int main(void)
{
    char dir[] = "/var/tmp/delayed-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir));
    int fd = open("ro", O_CREAT | O_EXCL | O_RDONLY, 0600);
    assert(fd >= 0);
    assert(write(fd, src, PAGE) == -1 && errno == EBADF);
    assert(pwrite(fd, src, PAGE, 0) == -1 && errno == EBADF);
    assert(lseek(fd, 0, SEEK_END) == 0 && !close(fd) && !unlink("ro"));
    for (int close_first = 0; close_first < 2; ++close_first) {
        check_file(PAGE - 8, 0, close_first);
        check_file(PAGE - 8, 0xed, close_first);
        check_file(PAGE - 3, 0xed, close_first);
    }
    assert(!chdir("/") && !rmdir(dir));
    puts("PASS delayed inode promotion, offsets, data and timestamps");
    return 0;
}
