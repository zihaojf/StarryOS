// Run alone on a fresh 1 GiB QEMU guest with the profile feature and an
// ext4 working directory with at least 40,000 free inodes.
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static char report[65536];
static unsigned char payload[10 * 1024];

static unsigned long counter(const char *key) {
    const char *value = strstr(report, key);
    assert(value);
    value = strchr(value, ':');
    assert(value);
    char *end;
    unsigned long n = strtoul(value + 1, &end, 10);
    assert(end != value + 1);
    return n;
}

static void batch(int count, size_t size, int fits_pool) {
    int fd = open("/proc/profile", O_WRONLY);
    assert(fd >= 0 && write(fd, "reset\n", 6) == 6 && !close(fd));
    char name[32];
    for (int i = 0; i < count; ++i) {
        snprintf(name, sizeof(name), "item%d", i);
        fd = open(name, O_CREAT | O_EXCL | O_WRONLY, 0600);
        assert(fd >= 0);
        if (size) assert(write(fd, payload, size) == (ssize_t)size);
        assert(!close(fd));
    }
    for (int i = 0; i < count; ++i) {
        snprintf(name, sizeof(name), "item%d", i);
        assert(!unlink(name));
    }

    fd = open("/proc/profile", O_RDONLY);
    assert(fd >= 0);
    size_t used = 0;
    for (;;) {
        assert(used < sizeof(report) - 1);
        ssize_t n = read(fd, report + used, sizeof(report) - 1 - used);
        assert(n >= 0);
        if (!n) break;
        used += n;
    }
    report[used] = 0;
    assert(!close(fd));
    assert(counter("ext4_last_mount_page_limit") >= 32768);
    assert(counter("ext4_materialized_byte_limit") == 0);
    assert(counter("ext4_materialized_file_limit") == 0);
    assert(counter("blk_write_ops") == 0);
    if (fits_pool) assert(counter("pool_overflow_drains") == 0);
}

int main(void) {
    assert(!mkdir("page-budget", 0700) && !chdir("page-budget"));
    memset(payload, 0xa5, sizeof(payload));
    batch(1900, sizeof(payload), 1);  // 5,700 frames fit across both stacks.
    batch(24576, sizeof(payload), 0); // 288 MiB including partial last pages.
    batch(40000, 0, 0);             // Exercise the independent inode limit.
    assert(!chdir("..") && !rmdir("page-budget"));
    puts("PASS ext4 page budget");
    return 0;
}
