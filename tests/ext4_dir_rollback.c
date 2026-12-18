/* On a private ext4 volume, force allocation of a directory block to fail. */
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

static struct statfs space(void)
{
    struct statfs st;
    assert(statfs(".", &st) == 0);
    return st;
}

int main(void)
{
    char dir[] = "/var/tmp/full-dir-XXXXXX";
    char name[217];
    char page[4096] = {1};
    struct stat st;
    assert(mkdtemp(dir) && chdir(dir) == 0);
    int d = open(".", O_DIRECTORY | O_RDONLY);
    int f = open("fill", O_RDWR | O_CREAT | O_EXCL, 0600);
    assert(d >= 0 && f >= 0 && syncfs(d) == 0);
    struct statfs start = space();
    assert(start.f_bsize == sizeof(page) && start.f_bfree > 128 && start.f_bfree < 16384);
    assert(ftruncate(f, (start.f_bfree - 12) * sizeof(page)) == 0 && fsync(f) == 0);
    assert(lseek(f, 0, SEEK_END) > 0);
    while (space().f_bfree)
        assert(write(f, page, sizeof(page)) == sizeof(page) && fsync(f) == 0);
    for (int i = 0; i < 8; ++i) {
        unsigned long before = space().f_ffree;
        assert(mkdir("child", 0700) == -1 && errno == ENOSPC);
        assert(stat("child", &st) == -1 && errno == ENOENT);
        assert(space().f_ffree == before);
    }
    unsigned n = 0;
    for (; n < 64; ++n) {
        snprintf(name, sizeof(name), "%0215u", n);
        unsigned long before = space().f_ffree;
        int fd = open(name, O_WRONLY | O_CREAT | O_EXCL, 0600);
        if (fd < 0) {
            assert(errno == ENOSPC && space().f_ffree == before);
            assert(stat(name, &st) == -1 && errno == ENOENT);
            break;
        }
        assert(close(fd) == 0);
    }
    assert(n > 0 && n < 64 && syncfs(d) == 0);
    while (n) {
        snprintf(name, sizeof(name), "%0215u", --n);
        assert(unlink(name) == 0);
    }
    assert(ftruncate(f, 0) == 0 && syncfs(d) == 0);
    assert(space().f_ffree == start.f_ffree && space().f_bfree == start.f_bfree);
    assert(mkdir("child", 0700) == 0 && rmdir("child") == 0);
    assert(close(f) == 0 && unlink("fill") == 0 && close(d) == 0);
    assert(chdir("/") == 0 && rmdir(dir) == 0);
    puts("directory rollback passed");
    return 0;
}
