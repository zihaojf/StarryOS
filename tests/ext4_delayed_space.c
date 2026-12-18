/* Run on a private ext4 volume with 4 KiB blocks and no competing writers. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <unistd.h>

static unsigned long available(void)
{
    struct statfs fs;
    assert(statfs(".", &fs) == 0 && fs.f_bsize == 4096);
    return fs.f_bfree;
}

static void size_is(int fd, off_t length, blkcnt_t sectors)
{
    struct stat st;
    assert(fstat(fd, &st) == 0);
    assert(st.st_size == length && st.st_blocks == sectors);
}

static void partial_append(int d, unsigned long start)
{
    static unsigned char data[12 * 4096], check[sizeof(data)];
    int fill = open("reserve", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fill >= 0 && ftruncate(fill, (start - 7) * 4096) == 0);
    assert(fsync(fill) == 0);
    int fd = open("short", O_CREAT | O_EXCL | O_RDWR | O_APPEND, 0600);
    assert(fd >= 0);
    memset(data, 0x5f, sizeof(data));
    ssize_t n = write(fd, data, sizeof(data));
    assert(n > 0 && (size_t)n < sizeof(data) && n % 4096 == 0);
    assert(lseek(fd, 0, SEEK_CUR) == n);
    assert(write(fd, data, 1) == -1 && errno == ENOSPC);
    size_is(fd, n, n / 512);
    assert(ftruncate(fill, 0) == 0 && fsync(fill) == 0);
    assert(ftruncate(fd, sizeof(data)) == 0);
    assert(pread(fd, check, sizeof(check), 0) == sizeof(check));
    memset(data + n, 0, sizeof(data) - n);
    assert(memcmp(check, data, sizeof(data)) == 0);
    assert(fsync(fd) == 0 && close(fd) == 0 && close(fill) == 0);
    assert(unlink("reserve") == 0 && unlink("short") == 0 && syncfs(d) == 0);
}

/* Exhaust data blocks independently of the inode limit. */
static void fill_small_volume(int d, unsigned long start)
{
    struct statfs fs;
    char name[32], buf[4096];
    assert(statfs(".", &fs) == 0);
    if (fs.f_blocks > 16384 || fs.f_ffree <= start)
        return;

    partial_append(d, start);
    unsigned count = 0;
    for (; count < start; ++count) {
        snprintf(name, sizeof(name), "node-%u", count);
        int fd = open(name, O_CREAT | O_EXCL | O_RDWR | (count % 2 ? O_APPEND : 0), 0600);
        assert(fd >= 0);
        memset(buf, count % 251 + 1, sizeof(buf));
        ssize_t n = write(fd, buf, sizeof(buf));
        if (n == -1) {
            assert(errno == ENOSPC && lseek(fd, 0, SEEK_CUR) == 0);
            size_is(fd, 0, 0);
            assert(close(fd) == 0 && unlink(name) == 0);
            break;
        }
        assert(n == sizeof(buf) && close(fd) == 0);
    }
    assert(count > start / 2 && count < start);
    assert(syncfs(d) == 0);
    for (unsigned i = count; i-- > 0;) {
        snprintf(name, sizeof(name), "node-%u", i);
        if (i % 127 == 0 || i == count - 1) {
            int fd = open(name, O_RDONLY);
            assert(fd >= 0 && read(fd, buf, sizeof(buf)) == sizeof(buf));
            for (unsigned j = 0; j < sizeof(buf); j++)
                assert((unsigned char)buf[j] == i % 251 + 1);
            assert(close(fd) == 0);
        }
        assert(unlink(name) == 0);
    }
    assert(syncfs(d) == 0);
    int fd = open("again", O_CREAT | O_EXCL | O_WRONLY, 0600);
    assert(fd >= 0 && write(fd, buf, sizeof(buf)) == sizeof(buf));
    assert(fsync(fd) == 0 && close(fd) == 0 && unlink("again") == 0);
}

int main(void)
{
    char dir[] = "/var/tmp/blocks-XXXXXX";
    char buf[8192];
    assert(mkdtemp(dir) && chdir(dir) == 0);
    int d = open(".", O_DIRECTORY | O_RDONLY);
    assert(d >= 0 && syncfs(d) == 0);
    unsigned long start = available();
    assert(start > 128);

    memset(buf, 0x63, sizeof(buf));
    int fd = open("a", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    assert(write(fd, buf, 1) == 1);
    assert(available() == start - 1);
    assert(write(fd, buf, 1) == 1);
    assert(available() == start - 1);
    size_is(fd, 2, 8);
    assert(ftruncate(fd, 4097) == 0);
    size_is(fd, 4097, 16);
    assert(available() == start - 2);
    assert(pread(fd, buf, 4097, 0) == 4097);
    assert(buf[0] == 0x63 && buf[1] == 0x63);
    for (int i = 2; i < 4097; i++)
        assert(buf[i] == 0);
    assert(ftruncate(fd, 4096) == 0 && available() == start - 1);
    assert(ftruncate(fd, 0) == 0 && available() == start);
    assert(close(fd) == 0 && unlink("a") == 0);

    fd = open("b", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && write(fd, buf, sizeof(buf)) == sizeof(buf));
    assert(close(fd) == 0 && available() == start - 2);
    assert(unlink("b") == 0 && available() == start);

    fd = open("c", O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && write(fd, buf, 4096) == 4096);
    assert(write(fd, buf, 4096) == 4096 && available() == start - 2);
    assert(fsync(fd) == 0 && available() == start - 2);
    assert(syncfs(d) == 0 && available() == start - 2);
    assert(close(fd) == 0 && unlink("c") == 0);
    assert(syncfs(d) == 0 && available() == start);
    fill_small_volume(d, start);
    assert(close(d) == 0 && chdir("/") == 0 && rmdir(dir) == 0);
    puts("delayed block reservations passed");
    return 0;
}
