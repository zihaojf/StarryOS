#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

enum { PAGE = 4096, SIZE = 19 * PAGE + 37 };
static unsigned char data[SIZE], out[SIZE];

static void sparse_descriptors(int fd)
{
    assert(dup2(fd, 63) == 63 && dup2(fd, 64) == 64);
    assert(dup2(fd, 129) == 129 && dup2(fd, 1023) == 1023);
    assert(syscall(SYS_close_range, 64U, 129U, 4U /* CLOEXEC */) == 0);
    assert(fcntl(63, F_GETFD) == 0 && fcntl(1023, F_GETFD) == 0);
    assert(fcntl(64, F_GETFD) == FD_CLOEXEC && fcntl(129, F_GETFD) == FD_CLOEXEC);
    assert(syscall(SYS_close_range, 64U, ~0U, 0U) == 0);
    assert(fcntl(64, F_GETFD) == -1 && errno == EBADF);
    assert(fcntl(129, F_GETFD) == -1 && errno == EBADF);
    assert(fcntl(1023, F_GETFD) == -1 && errno == EBADF);
    assert(close(63) == 0);
}

static void positioned(int fd)
{
    assert(lseek(fd, 17, SEEK_SET) == 17);
    assert(pwrite(fd, data, PAGE, 0) == PAGE);
    struct iovec src[] = {{data + PAGE, 27}, {data + PAGE + 27, 8 * PAGE - 27}};
    assert(pwritev(fd, src, 2, PAGE) == 8 * PAGE);
    assert(pwrite(fd, data + 9 * PAGE, SIZE - 9 * PAGE, 9 * PAGE) == SIZE - 9 * PAGE);
    memset(out, 0, sizeof out);
    assert(pread(fd, out, 3 * PAGE, 13) == 3 * PAGE);
    assert(!memcmp(out, data + 13, 3 * PAGE));
    struct iovec dst[] = {{out, PAGE + 11}, {NULL, 0}, {out + PAGE + 11, 7 * PAGE - 11}};
    assert(preadv(fd, dst, 3, PAGE) == 8 * PAGE);
    assert(!memcmp(out, data + PAGE, 8 * PAGE));
    assert(lseek(fd, 0, SEEK_CUR) == 17);
}

int main(void)
{
    for (int i = 0; i < SIZE; i++)
        data[i] = (i * 13 + 7 * (i / PAGE)) & 255;
    char temp[] = "/tmp/position-XXXXXX";
    int fd = mkstemp(temp);
    assert(fd >= 0 && !unlink(temp));
    positioned(fd);
    assert(!close(fd));

    char root[] = "/var/tmp/page-read-XXXXXX";
    assert(mkdtemp(root));
    int dir = open(root, O_DIRECTORY | O_RDONLY);
    assert(dir >= 0 && !mkdirat(dir, "child", 0700));
    assert(mkdirat(dir, "child", 0700) == -1 && errno == EEXIST);
    assert(mkdirat(dir, ".", 0700) == -1 && errno == EEXIST);
    assert(mkdirat(dir, "/", 0700) == -1 && errno == EEXIST);
    fd = openat(dir, "child/data", O_RDWR | O_CREAT | O_EXCL, 0600);
    assert(fd >= 0);
    sparse_descriptors(fd);
    positioned(fd);

    // A shared mapping makes fsync drain the cache and revoke its PTEs.
    unsigned char *map = mmap(NULL, SIZE, PROT_READ, MAP_SHARED, fd, 0);
    assert(map != MAP_FAILED && map[0] == data[0]);
    assert(!fsync(fd));
    assert(lseek(fd, 23, SEEK_SET) == 23);
    memset(out, 0, sizeof out);
    for (int pos = 23; pos < SIZE; pos += 512) {
        int n = SIZE - pos < 512 ? SIZE - pos : 512;
        assert(read(fd, out + pos, n) == n);
    }
    assert(!memcmp(out + 23, data + 23, SIZE - 23));
    assert(!memcmp(map, data, SIZE) && !munmap(map, SIZE));
    assert(!renameat(dir, "child/data", dir, "child/moved"));
    int other = openat(dir, "child/moved", O_RDONLY);
    assert(other >= 0 && pwrite(fd, "cross", 5, 7 * PAGE - 2) == 5);
    memcpy(data + 7 * PAGE - 2, "cross", 5);
    struct iovec v[] = {{out, 3 * PAGE}, {out + 3 * PAGE, PAGE - 3},
                        {NULL, 0}, {out + 4 * PAGE - 3, SIZE - 4 * PAGE + 3}};
    memset(out, 0, sizeof out);
    assert(readv(other, v, 4) == SIZE && !memcmp(out, data, SIZE));

    int cut = 6 * PAGE + 11;
    assert(!ftruncate(fd, cut));
    assert(pread(other, out, PAGE, cut) == 0);
    assert(!ftruncate(fd, SIZE));
    memset(data + cut, 0, SIZE - cut);
    assert(!fsync(fd) && !close(fd));
    assert(!unlinkat(dir, "child/moved", 0));
    assert(preadv(other, v, 4, 0) == SIZE && !memcmp(out, data, SIZE));
    assert(!close(other) && !unlinkat(dir, "child", AT_REMOVEDIR));
    assert(!close(dir) && !rmdir(root));
    puts("PASS cached and positioned I/O");
    return 0;
}
