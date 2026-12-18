/* Run on an otherwise idle ext4 volume with the profile feature enabled. */
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static unsigned long published(void)
{
    static char report[65536];
    int fd = open("/proc/profile", O_RDONLY);
    assert(fd >= 0);
    size_t used = 0;
    for (;;) {
        assert(used < sizeof(report) - 1);
        ssize_t n = read(fd, report + used, sizeof(report) - 1 - used);
        assert(n >= 0);
        if (n == 0)
            break;
        used += n;
    }
    assert(close(fd) == 0);
    report[used] = '\0';
    char *key = strstr(report, "\"ext4_materialized_other\"");
    assert(key);
    char *colon = strchr(key, ':'), *end;
    assert(colon);
    unsigned long value = strtoul(colon + 1, &end, 10);
    assert(end != colon + 1);
    return value;
}

static int create(const char *name, unsigned tag)
{
    int fd = open(name, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && write(fd, &tag, sizeof(tag)) == sizeof(tag));
    return fd;
}

int main(void)
{
    char dir[] = "/var/tmp/scope-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);
    int d = open(".", O_RDONLY | O_DIRECTORY);
    assert(d >= 0 && syncfs(d) == 0);
    unsigned long start = published();
    assert(close(create("unrelated", 1)) == 0);
    int target = create("target", 2);
    int peer = open("target", O_RDONLY);
    assert(peer >= 0 && fdatasync(peer) == 0);
    assert(published() == start + 1);
    unsigned value;
    assert(read(peer, &value, sizeof(value)) == sizeof(value) && value == 2);
    assert(close(peer) == 0);
    assert(fsync(target) == 0 && close(target) == 0);
    assert(published() == start + 1);
    assert(syncfs(d) == 0 && published() == start + 2);
    assert(close(d) == 0 && unlink("target") == 0 && unlink("unrelated") == 0);
    assert(chdir("/") == 0 && rmdir(dir) == 0);
    puts("file and filesystem sync scope passed");
    return 0;
}
