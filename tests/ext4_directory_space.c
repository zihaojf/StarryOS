/* Use a private, small ext4 volume without competing writers. */
#define _GNU_SOURCE
#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <unistd.h>

enum { block = 4096, slots = 96, remaining = 53 };
static unsigned char buf[block];

static unsigned long available(void)
{
    struct statfs s;
    assert(statfs(".", &s) == 0 && s.f_bsize == block);
    return s.f_bfree;
}

static void check_dir(const char *dir, int parity)
{
    unsigned char seen[slots] = {0};
    DIR *d = opendir(dir);
    assert(d);
    struct dirent *e;
    while ((errno = 0, e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, ".."))
            continue;
        unsigned i;
        char extra;
        assert(sscanf(e->d_name, "item%u%c", &i, &extra) == 1);
        assert(i < slots && (i % 2) == parity && !seen[i]);
        seen[i] = 1;
    }
    assert(errno == 0 && closedir(d) == 0);
    for (int i = parity; i < slots; i += 2)
        assert(seen[i]);
}

int main(void)
{
    char path[] = "/var/tmp/dir-space-XXXXXX";
    char names[slots][32];
    assert(mkdtemp(path) && chdir(path) == 0);
    int dir = open(".", O_RDONLY | O_DIRECTORY);
    assert(dir >= 0 && mkdir("a", 0700) == 0 && mkdir("b", 0700) == 0);
    assert(syncfs(dir) == 0);
    unsigned long start = available();
    assert(start > remaining + 128 && start < 16384);
    int fill = open("fill", O_RDWR | O_CREAT | O_EXCL, 0600);
    assert(fill >= 0 && ftruncate(fill, (start - remaining) * block) == 0);
    assert(fsync(fill) == 0 && available() == remaining);
    for (int i = 0; i < slots; ++i) {
        snprintf(names[i], sizeof(names[i]), "%c/item%d", 'a' + i % 2, i);
        int fd = open(names[i], O_RDWR | O_EXCL | O_CREAT, 0600);
        assert(fd >= 0);
        memset(buf, i + 1, sizeof(buf));
        ssize_t n = write(fd, buf, sizeof(buf));
        if (i < remaining)
            assert(n == block);
        else
            assert(n == -1 && errno == ENOSPC);
        assert(close(fd) == 0);
    }
    assert(available() == 0);
    check_dir("a", 0);
    check_dir("b", 1);
    assert(link(names[1], "a/alias") == 0);
    assert(rename("a/alias", "b/moved") == 0);
    assert(unlink("b/moved") == 0 && syncfs(dir) == 0);
    assert(available() == 0);
    check_dir("a", 0);
    check_dir("b", 1);
    for (int i = slots - 1; i >= 0; --i) {
        int fd = open(names[i], O_RDONLY);
        assert(fd >= 0);
        memset(buf, 0, sizeof(buf));
        assert(read(fd, buf, sizeof(buf)) == (i < remaining ? block : 0));
        if (i < remaining)
            for (int j = 0; j < block; ++j)
                assert(buf[j] == i + 1);
        assert(close(fd) == 0 && unlink(names[i]) == 0);
    }
    assert(close(fill) == 0 && unlink("fill") == 0 && syncfs(dir) == 0);
    assert(available() == start);
    assert(rmdir("a") == 0 && rmdir("b") == 0);
    assert(close(dir) == 0 && chdir("/") == 0 && rmdir(path) == 0);
    puts("directory space passed");
    return 0;
}
