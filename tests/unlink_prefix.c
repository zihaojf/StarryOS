/* Exercise copy-time slash detection, prefix collisions and invalidation. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void make_file(const char *path)
{
    int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
    assert(fd >= 0 && close(fd) == 0);
}

int main(void)
{
    char path[] = "/var/tmp/prefix-XXXXXX";
    assert(mkdtemp(path) && chdir(path) == 0);
    _Alignas(8) char buf[256];
    for (int i = 0; i < 80; i++) {
        snprintf(buf, sizeof(buf), "p%02d-tail", i);
        assert(mkdir(buf, 0700) == 0);
        strcat(buf, "/.a");
        make_file(buf);
    }
    for (int i = 0; i < 80; i++) {
        memset(buf, '/', sizeof(buf)); /* garbage beyond NUL */
        char *name = buf + i % 8;
        snprintf(name, 200, "p%02d-tail/.a", i * 17 % 80);
        assert(unlink(name) == 0);
        assert(unlink(name) == -1 && errno == ENOENT);
    }
    for (int i = 0; i < 80; i++) {
        snprintf(buf, sizeof(buf), "p%02d-tail", i);
        assert(rmdir(buf) == 0);
    }
    for (unsigned n = 1; n <= 129; ++n) {
        memset(buf, 'a', n);
        buf[n] = 0;
        assert(mkdir(buf, 0700) == 0);
        strcpy(buf + n, "/.a");
        make_file(buf);
        assert(unlink(buf) == 0);
        buf[n] = 0;
        assert(rmdir(buf) == 0);
    }
    assert(mkdir("old", 0700) == 0);
    make_file("old/a");
    make_file("old/b");
    assert(unlink("old/a") == 0 && rename("old", "renamed") == 0);
    assert(mkdir("old", 0700) == 0);
    make_file("old/b");
    assert(unlink("old/b") == 0 && unlink("renamed/b") == 0);
    assert(rmdir("old") == 0 && rmdir("renamed") == 0);
    assert(chdir("/") == 0 && rmdir(path) == 0);
    puts("unlink prefix checks passed");
    return 0;
}
