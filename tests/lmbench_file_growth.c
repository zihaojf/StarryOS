#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { block = 4096 };
static unsigned char data[block * 3];

static void verify_growth(const char *path, size_t keep, size_t grown) {
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0);
    memset(data, 0xa5, sizeof(data));
    assert(write(fd, data, sizeof(data)) == sizeof(data));
    assert(fsync(fd) == 0 && close(fd) == 0);
    fd = open(path, O_RDWR);
    assert(fd >= 0 && ftruncate(fd, keep) == 0);
    assert(ftruncate(fd, grown) == 0);
    assert(fsync(fd) == 0 && close(fd) == 0);
    fd = open(path, O_RDONLY);
    assert(fd >= 0 && read(fd, data, sizeof(data)) == (ssize_t)grown);
    for (size_t i = 0; i < grown; ++i) {
        assert(data[i] == (i < keep ? 0xa5 : 0));
    }
    assert(close(fd) == 0);
}

static void verify_partial_writes(const char *path) {
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0);
    // Start within a fresh page, grow within it, then skip into a new page.
    assert(pwrite(fd, "a", 1, 19) == 1);
    assert(pwrite(fd, "b", 1, 511) == 1);
    assert(pwrite(fd, "c", 1, 2 * block + 1023) == 1);
    assert(fsync(fd) == 0 && close(fd) == 0);
    fd = open(path, O_RDWR);
    assert(fd >= 0);
    // The old prefix of a partial on-disk page must survive a cache miss.
    assert(pwrite(fd, "d", 1, 2 * block + 2047) == 1);
    assert(fsync(fd) == 0 && close(fd) == 0);
    fd = open(path, O_RDONLY);
    assert(fd >= 0 && read(fd, data, sizeof(data)) == 2 * block + 2048);
    for (size_t i = 0; i < 2 * block + 2048; ++i) {
        int expected = 0;
        if (i == 19) expected = 'a';
        if (i == 511) expected = 'b';
        if (i == 2 * block + 1023) expected = 'c';
        if (i == 2 * block + 2047) expected = 'd';
        assert(data[i] == expected);
    }
    assert(close(fd) == 0);
}

static void verify_writeback(const char *path) {
    // A run longer than the page cache, an untouched gap, and a partial tail.
    enum { pages = 270, tail = 37 };
    unsigned char page[block];
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0 && ftruncate(fd, pages * block + tail) == 0);
    for (int i = 0; i <= pages; ++i) {
        if (i == 18) continue;
        memset(page, i % 251 + 1, sizeof(page));
        ssize_t n = i == pages ? tail : block;
        assert(pwrite(fd, page, n, i * block) == n);
    }
    assert(fdatasync(fd) == 0);
    unsigned char *map = mmap(NULL, block, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    assert(map != MAP_FAILED);
    map[10] = 42;
    assert(fsync(fd) == 0);
    map[10] = 43;
    assert(fsync(fd) == 0 && munmap(map, block) == 0 && close(fd) == 0);
    fd = open(path, O_RDONLY);
    assert(fd >= 0);
    for (int i = 0; i <= pages; ++i) {
        size_t n = i == pages ? tail : block;
        assert(read(fd, page, sizeof(page)) == (ssize_t)n);
        for (size_t j = 0; j < n; ++j) {
            int expected = i == 18 ? 0 : i % 251 + 1;
            if (i == 0 && j == 10) expected = 43;
            assert(page[j] == expected);
        }
    }
    assert(read(fd, page, 1) == 0 && close(fd) == 0);
}

static void verify_dirty_close(const char *path) {
    enum { pages = 263 };
    unsigned char page[block];
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0);
    for (int i = 0; i < pages; ++i) {
        memset(page, i % 251, sizeof(page));
        assert(write(fd, page, sizeof(page)) == (ssize_t)sizeof(page));
    }
    assert(close(fd) == 0);
    fd = open(path, O_RDWR);
    assert(fd >= 0);
    for (int i = pages - 1; i >= 0; --i) {
        assert(pread(fd, page, sizeof(page), (off_t)i * block) == (ssize_t)sizeof(page));
        for (size_t j = 0; j < sizeof(page); ++j) assert(page[j] == i % 251);
    }
    assert(ftruncate(fd, block + 17) == 0 && fsync(fd) == 0);
    assert(close(fd) == 0);
}

static unsigned char *map_readonly(const char *path) {
    int fd = open(path, O_RDONLY);
    assert(fd >= 0);
    unsigned char *page = mmap(NULL, block, PROT_READ, MAP_SHARED, fd, 0);
    assert(page != MAP_FAILED && close(fd) == 0);
    return page;
}

static void verify_reopened_mapping(const char *path) {
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0);
    memset(data, 0x85, block);
    assert(write(fd, data, block) == block && close(fd) == 0);

    for (int pass = 0; pass < 2; ++pass) {
        unsigned char *page = map_readonly(path);
        assert(page[0] == 0x85 && page[block - 1] == 0x85);
        assert(munmap(page, block) == 0);
    }

    // Reopening after truncate and regrowth must not restore the old tail.
    fd = open(path, O_RDWR);
    assert(fd >= 0 && ftruncate(fd, 1) == 0 && ftruncate(fd, block) == 0);
    assert(close(fd) == 0);
    unsigned char *page = map_readonly(path);
    assert(page[0] == 0x85 && page[1] == 0 && page[block - 1] == 0);
    assert(munmap(page, block) == 0);
}

static void verify_unlinked_file(const char *path) {
    const char *alias = "./growth-hardlink";
    unsigned char buf[32];
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0 && pwrite(fd, "old", 3, 16) == 3 && close(fd) == 0);
    assert(link(path, alias) == 0);
    fd = open(alias, O_RDWR);
    assert(fd >= 0 && unlink(alias) == 0 && unlink(path) == 0);
    int next = open(path, O_CREAT | O_TRUNC | O_RDWR | O_SYNC, 0600);
    assert(next >= 0 && write(next, "new", 3) == 3);
    assert(pread(fd, buf, sizeof(buf), 0) == 19);
    for (size_t i = 0; i < 16; ++i) assert(buf[i] == 0);
    assert(memcmp(buf + 16, "old", 3) == 0);
    assert(pwrite(fd, "X", 1, 0) == 1 && fdatasync(fd) == 0 && close(fd) == 0);
    assert(pread(next, buf, sizeof(buf), 0) == 3 && memcmp(buf, "new", 3) == 0);
    assert(close(next) == 0);
}

static void verify_cached_names(void) {
    // The last two names share the entire inline prefix. Keep both live
    // during growth and remove them in reverse order to exercise both keys.
    const char *paths[] = {
        "./growth-01234567",
        "./growth-012345678",
        "./growth-0123456789",
        "./growth-012345678-long",
    };
    enum { count = sizeof(paths) / sizeof(paths[0]) };
    for (int i = 0; i < count; ++i) {
        int fd = open(paths[i], O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(fd >= 0);
        struct stat status;
        assert(fstat(fd, &status) == 0 && status.st_size == 0);
        unsigned char marker = i + 1;
        assert(pwrite(fd, &marker, 1, block + i) == 1);
        assert(lseek(fd, 0, SEEK_END) == block + i + 1);
        assert(close(fd) == 0);
    }
    for (int i = count - 1; i >= 0; --i) {
        int fd = open(paths[i], O_RDWR);
        assert(fd >= 0);
        struct stat status;
        assert(stat(paths[i], &status) == 0 && status.st_size == block + i + 1);
        assert(pread(fd, data, sizeof(data), 0) == block + i + 1);
        for (int j = 0; j < block + i; ++j) assert(data[j] == 0);
        assert(data[block + i] == i + 1);
        assert(close(fd) == 0 && unlink(paths[i]) == 0);
    }
}

static void verify_delayed_closes(void) {
    // Leave many distinct dirty files closed, then interleave unlinks with
    // reopens. The rest must survive registry removals and inode flush.
    enum { count = 96 };
    char path[64];
    struct stat st;
    struct timespec old[2] = {{1000000000, 0}, {1000000000, 0}};
    for (int i = 0; i < count; ++i) {
        snprintf(path, sizeof(path), "./growth-close-%d", i);
        int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(fd >= 0 && futimens(fd, old) == 0);
        assert(fstat(fd, &st) == 0 && st.st_mtime == old[1].tv_sec);
        memset(data, i, sizeof(data));
        assert(write(fd, data, block + i) == block + i);
        assert(close(fd) == 0);
        assert(stat(path, &st) == 0 && st.st_size == block + i && st.st_mtime != old[1].tv_sec);
    }
    for (int i = 0; i < count; i += 2) {
        snprintf(path, sizeof(path), "./growth-close-%d", i);
        assert(unlink(path) == 0);
    }
    for (int i = 1; i < count; i += 2) {
        snprintf(path, sizeof(path), "./growth-close-%d", i);
        int fd = open(path, O_RDWR);
        assert(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == block + i);
        assert(st.st_mtime != old[1].tv_sec);
        assert(pread(fd, data, sizeof(data), 0) == block + i);
        assert(data[0] == i && data[block + i - 1] == i);
        assert(ftruncate(fd, 1) == 0);
        assert(pwrite(fd, "x", 1, 11) == 1 && fstat(fd, &st) == 0 && st.st_size == 12);
        if (i == 1) assert(fsync(fd) == 0);
        assert(close(fd) == 0 && unlink(path) == 0);
    }
}

int main(void) {
    verify_cached_names();
    verify_delayed_closes();
    const char *path = "./file-growth-check";
    verify_growth(path, 0, block);
    verify_growth(path, block, block * 2 + 19);
    verify_growth(path, block + 13, block + 27);
    verify_growth(path, block - 7, block * 2 + 15);
    verify_partial_writes(path);
    verify_writeback(path);
    verify_dirty_close(path);
    verify_reopened_mapping(path);
    verify_unlinked_file(path);
    assert(unlink(path) == 0);
    puts("PASS file growth preserves prefix and clears new bytes");
    return 0;
}
