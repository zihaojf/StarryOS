#define _GNU_SOURCE
#include <assert.h>
#include <dirent.h>
#include <sys/resource.h>
#include <errno.h>
#include <fcntl.h>
#include <sys/wait.h>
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

// The creator first touches its lazy cache after another fd changed EOF.
// Exercise both an active writer and a closed, retained cache.
static void verify_lazy_first_io(void) {
    const char *path = "./growth-lazy";
    for (int resize = 0; resize < 2; ++resize) {
        struct stat st;
        int fd = open(path, O_CREAT | O_EXCL | O_RDWR | O_APPEND, 0600);
        int other = open(path, O_RDWR);
        assert(fd >= 0 && other >= 0);
        off_t end = resize ? block + 3 : 3;
        if (resize) {
            assert(ftruncate(other, end) == 0);
        } else {
            assert(write(other, "abc", 3) == 3);
            assert(close(other) == 0);
        }
        assert(stat(path, &st) == 0 && st.st_size == end);
        assert(write(fd, "!", 1) == 1);
        assert(fstat(fd, &st) == 0 && st.st_size == end + 1);
        if (resize) {
            assert(fstat(other, &st) == 0 && st.st_size == end + 1);
            assert(close(other) == 0);
        }
        assert(fsync(fd) == 0 && close(fd) == 0);
        fd = open(path, O_RDWR);
        assert(fd >= 0 && pread(fd, data, 4, end - 3) == 4);
        assert(memcmp(data, resize ? "\0\0\0!" : "abc!", 4) == 0);
        assert(ftruncate(fd, 1) == 0);
        assert(stat(path, &st) == 0 && st.st_size == 1);
        assert(pwrite(fd, "Z", 1, block * 2) == 1);
        assert(stat(path, &st) == 0 && st.st_size == block * 2 + 1);
        assert(close(fd) == 0 && unlink(path) == 0);
    }
}

static void verify_staged_identity(void) {
    const char *path = "./growth-staged";
    const char *alias = "./growth-staged-link";
    struct stat before, after;
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && fstat(fd, &before) == 0);
    assert(open(path, O_CREAT | O_EXCL | O_WRONLY, 0600) == -1 && errno == EEXIST);
    memset(data, 0x73, sizeof(data));
    assert(write(fd, data, sizeof(data)) == sizeof(data));
    // Keep an active writer across the staged -> physical inode transition.
    assert(link(path, alias) == 0);
    assert(stat(alias, &after) == 0 && after.st_ino == before.st_ino);
    assert(after.st_size == (off_t)sizeof(data) && after.st_nlink == 2);
    int other = open(alias, O_WRONLY | O_TRUNC | O_APPEND);
    assert(other >= 0 && fstat(fd, &after) == 0 && after.st_size == 0);
    assert(pread(fd, data, 1, 0) == 0);
    assert(write(other, "new", 3) == 3 && close(other) == 0);
    assert(unlink(alias) == 0 && unlink(path) == 0);
    assert(fstat(fd, &after) == 0 && after.st_nlink == 0);
    assert(pread(fd, data, sizeof(data), 0) == 3 && memcmp(data, "new", 3) == 0);
    assert(close(fd) == 0);
    assert(symlink("growth-no-such-target", path) == 0);
    assert(open(path, O_CREAT | O_EXCL | O_WRONLY, 0600) == -1 && errno == EEXIST);
    assert(unlink(path) == 0);
}

static void verify_concurrent_append(void) {
    const char *path = "./growth-append";
    enum { records = 128, width = 16 };
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR | O_APPEND, 0600);
    assert(fd >= 0);
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        // Separate open description, not a duplicate of the parent's cursor.
        close(fd);
        fd = open(path, O_WRONLY | O_APPEND);
        assert(fd >= 0);
    }
    unsigned char record[width];
    memset(record, child ? 'a' : 'b', width);
    for (int i = 0; i < records; i++) assert(write(fd, record, width) == width);
    if (!child) {
        assert(close(fd) == 0);
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    assert(pread(fd, data, sizeof(data), 0) == 2 * records * width);
    int a = 0;
    for (int i = 0; i < 2 * records * width; i += width) {
        assert(data[i] == 'a' || data[i] == 'b');
        a += data[i] == 'a';
        for (int j = 1; j < width; j++) assert(data[i + j] == data[i]);
    }
    assert(a == records && close(fd) == 0 && unlink(path) == 0);
}

static void verify_discard_batches(void) {
    const char *path = "./growth-discard";
    for (int round = 0; round < 3; round++) {
        int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(fd >= 0);
        memset(data, 0x51 + round, block);
        // Cross a batch boundary, leave holes and populate the overflow tree.
        for (int i = 0; i < 17; i++)
            assert(pwrite(fd, data, block, (off_t)i * 2 * block) == block);
        assert(pwrite(fd, data, block, (off_t)520 * block) == block);
        assert(close(fd) == 0 && unlink(path) == 0);
    }
}

// Keep sparse survivors while repeatedly refilling holes in the inode table.
// One open, unlinked file and a hard link must outlive slot reuse.
static void verify_inode_reuse(void) {
    enum { count = 263 };
    ino_t ids[count];
    char path[64];
    int pinned = -1;
    const char *alias = "./growth-alias-keep";
    for (int round = 0; round < 3; ++round) {
        for (int i = 0; i < count; ++i) {
            snprintf(path, sizeof(path), "./growth-slot-%d", i);
            if (round && i % 37 == 0) continue;
            int fd = open(path, O_RDWR | O_CREAT | O_EXCL, 0600);
            struct stat st;
            assert(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 0);
            ids[i] = st.st_ino;
            int marker = round * count + i;
            assert(write(fd, &marker, sizeof(marker)) == sizeof(marker));
            if (round == 0 && i == 19) pinned = fd;
            else assert(close(fd) == 0);
            if (round == 0 && i == 61) assert(link(path, alias) == 0);
        }
        // Visit every slot in a different order from insertion.
        for (int n = 0; n < count; ++n) {
            int i = (n * 47) % count;
            snprintf(path, sizeof(path), "./growth-slot-%d", i);
            struct stat st;
            assert(stat(path, &st) == 0 && st.st_ino == ids[i]);
            int fd = open(path, O_RDONLY);
            int marker = -1;
            assert(fd >= 0 && read(fd, &marker, sizeof(marker)) == sizeof(marker));
            assert(marker == (i % 37 == 0 ? i : round * count + i));
            assert(close(fd) == 0);
            if (round == 2 || i % 37 != 0) assert(unlink(path) == 0);
        }
        int marker;
        assert(pread(pinned, &marker, sizeof(marker), 0) == sizeof(marker) && marker == 19);
        int fd = open(alias, O_RDONLY);
        assert(fd >= 0 && read(fd, &marker, sizeof(marker)) == sizeof(marker) && marker == 61);
        assert(close(fd) == 0);
    }
    assert(close(pinned) == 0 && unlink(alias) == 0);
}

// Mix empty and dirty files. Reopen the oldest, middle and newest, change
// charges, unlink out of order, then force retained writeback through rename.
static void verify_retained_reopen(void) {
    enum { count = 97 };
    char path[64];
    for (int i = 0; i < count; i++) {
        snprintf(path, sizeof(path), "./growth-lru-%d", i);
        int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(fd >= 0);
        if (i % 5) assert(write(fd, &i, sizeof(i)) == sizeof(i));
        assert(close(fd) == 0);
    }
    for (int n = 0; n < count; n++) {
        int i = (n * 41) % count;
        snprintf(path, sizeof(path), "./growth-lru-%d", i);
        int fd = open(path, O_RDWR);
        int marker = -1;
        assert(fd >= 0);
        if (i % 5) {
            assert(read(fd, &marker, sizeof(marker)) == sizeof(marker) && marker == i);
        } else {
            assert(read(fd, &marker, sizeof(marker)) == 0);
        }
        if (i % 3 == 0) {
            assert(close(fd) == 0 && unlink(path) == 0);
        } else {
            assert(pwrite(fd, &i, sizeof(i), 2 * block) == sizeof(i));
            assert(close(fd) == 0);
        }
    }
    assert(rename("./growth-lru-1", "./growth-lru-0") == 0);
    sync();
    for (int i = 1; i < count; i++) {
        if (i % 3 == 0) continue;
        snprintf(path, sizeof(path), "./growth-lru-%d", i == 1 ? 0 : i);
        int fd = open(path, O_RDONLY);
        struct stat st;
        int marker = -1;
        assert(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 2 * block + (off_t)sizeof(i));
        assert(pread(fd, &marker, sizeof(marker), 2 * block) == sizeof(marker) && marker == i);
        assert(pread(fd, &marker, sizeof(marker), block) == sizeof(marker) && marker == 0);
        assert(pread(fd, &marker, sizeof(marker), 0) == sizeof(marker) && marker == (i % 5 ? i : 0));
        assert(close(fd) == 0 && unlink(path) == 0);
    }
}

static void create_eviction_files(int first, int end, int length) {
    char path[64];
    for (int i = first; i < end; ++i) {
        snprintf(path, sizeof(path), "./growth-evict-%d", i);
        int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
        assert(fd >= 0);
        for (int j = 0; j < 3; ++j)
            memset(data + j * block, (i + j) % 251 + 1, block);
        assert(write(fd, data, length) == length);
        assert(close(fd) == 0);
    }
}

// Exceed the retained page budget on both platforms. Check the oldest
// inodes while most of the files are still live, then release the tail.
static void verify_evicted_pages(void) {
    enum { count = 11120, length = 2 * block + block / 2 };
    unsigned char expected[length];
    char path[64];
    create_eviction_files(0, count, length);
    for (int i = 0; i < 6; ++i) {
        snprintf(path, sizeof(path), "./growth-evict-%d", i);
        for (int j = 0; j < length; ++j)
            expected[j] = i + j / block + 1;
        int fd = open(path, O_RDWR);
        struct stat st;
        assert(fd >= 0 && fstat(fd, &st) == 0 && st.st_size == length);
        if (i == 0) {
            // Force publication directly from detached pages.
            assert(fsync(fd) == 0);
        } else if (i == 1) {
            // A second writer changes bytes on both sides of a page boundary.
            int other = open(path, O_RDWR);
            assert(other >= 0 && pwrite(other, "abcd", 4, block - 2) == 4);
            memcpy(expected + block - 2, "abcd", 4);
            assert(close(other) == 0);
            assert(fdatasync(fd) == 0);
        } else if (i == 2 || i == 3) {
            // Shrinking then growing must not reveal an old partial page.
            int keep = i == 2 ? block + 11 : 0;
            assert(ftruncate(fd, keep) == 0);
            assert(ftruncate(fd, length) == 0);
            memset(expected + keep, 0, length - keep);
        } else if (i == 4) {
            assert(unlink(path) == 0);
        } else {
            assert(link(path, "./growth-evict-alias") == 0);
            assert(unlink(path) == 0);
            strcpy(path, "./growth-evict-alias");
        }
        memset(data, 0xa5, sizeof(data));
        assert(pread(fd, data, sizeof(data), 0) == length);
        assert(memcmp(data, expected, length) == 0);
        assert(close(fd) == 0);
        if (i == 4) continue;
        fd = open(path, O_RDONLY);
        assert(fd >= 0 && pread(fd, data, 16, block - 8) == 16);
        assert(memcmp(data, expected + block - 8, 16) == 0);
        assert(close(fd) == 0 && unlink(path) == 0);
    }
    // Keep the remaining files live, cross the delayed byte limit on LA
    // and leave a partial last block in every file. Some old records have
    // now moved to disk, while others still own detached or cached pages.
    enum { total = 13200 };
    create_eviction_files(count, total, length);
    for (int i = 6; i < total; i += 127) {
        snprintf(path, sizeof(path), "./growth-evict-%d", i);
        int fd = open(path, O_RDWR);
        assert(fd >= 0);
        if (i == 6) assert(fsync(fd) == 0);
        memset(data, 0, sizeof(data));
        assert(pread(fd, data, sizeof(data), 0) == length);
        for (int j = 0; j < length; ++j)
            assert(data[j] == (i + j / block) % 251 + 1);
        assert(close(fd) == 0);
    }
    for (int i = total - 1; i >= 6; --i) {
        snprintf(path, sizeof(path), "./growth-evict-%d", i);
        assert(unlink(path) == 0);
    }
}

static void verify_prefix_reuse(void) {
    const char *dirs[] = {"growth-dir-a", "growth-dir-b"};
    const char *names[] = {"long-prefix-0000", "long-prefix-0001", "long-prefix-0001a",
                           "long-prefix-0001b"};
    int base[2];
    // Use the same relative path under distinct dirfds. Entries differ at
    // the end of a word or in the short tail following it.
    for (int i = 0; i < 2; ++i) {
        assert(mkdir(dirs[i], 0700) == 0);
        base[i] = open(dirs[i], O_DIRECTORY | O_RDONLY);
        assert(base[i] >= 0 && mkdirat(base[i], "nested0", 0700) == 0);
        for (int j = 0; j < 4; ++j) {
            char path[64];
            snprintf(path, sizeof(path), "nested0/%s", names[j]);
            assert(mkdirat(base[i], path, 0700) == 0);
        }
    }
    for (int pass = 0; pass < 2; ++pass) {
        for (int j = 0; j < 4; ++j) {
            for (int i = 0; i < 2; ++i) {
                char path[64], byte, expected = 'a' + 4 * i + j;
                snprintf(path, sizeof(path), "nested0/%s/file", names[j]);
                int fd = openat(base[i], path, pass ? O_RDONLY : O_CREAT | O_EXCL | O_RDWR, 0600);
                assert(fd >= 0);
                if (pass) {
                    assert(read(fd, &byte, 1) == 1 && byte == expected);
                    assert(unlinkat(base[i], path, 0) == 0);
                } else {
                    assert(write(fd, &expected, 1) == 1);
                }
                assert(close(fd) == 0);
            }
        }
    }
    // Rename a cached parent, then replace the old name with a symlink.
    const char *old = "nested0/long-prefix-0000";
    const char *moved = "nested0/moved";
    const char *leaf = "nested0/long-prefix-0000/probe";
    int fd = openat(base[0], leaf, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && close(fd) == 0);
    assert(renameat(base[0], old, base[0], moved) == 0);
    assert(openat(base[0], leaf, O_RDONLY) == -1 && errno == ENOENT);
    assert(symlinkat("long-prefix-0001", base[0], old) == 0);
    fd = openat(base[0], leaf, O_CREAT | O_EXCL | O_WRONLY, 0600);
    assert(fd >= 0 && close(fd) == 0);
    assert(unlinkat(base[0], "nested0/long-prefix-0001/probe", 0) == 0);
    assert(unlinkat(base[0], old, 0) == 0);
    assert(renameat(base[0], moved, base[0], old) == 0);
    assert(unlinkat(base[0], leaf, 0) == 0);
    for (int i = 0; i < 2; ++i) {
        for (int j = 0; j < 4; ++j) {
            char path[64];
            snprintf(path, sizeof(path), "nested0/%s", names[j]);
            assert(unlinkat(base[i], path, AT_REMOVEDIR) == 0);
        }
        assert(unlinkat(base[i], "nested0", AT_REMOVEDIR) == 0);
        assert(close(base[i]) == 0 && rmdir(dirs[i]) == 0);
    }
}

static void verify_descriptor_reuse(void) {
    const char *path = "./growth-fd";
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && fd < 120);
    int hole = dup(fd);
    assert(hole > fd && hole < 124);
    // Force the free-slot search across the bitmap word boundary.
    for (int i = 124; i <= 128; ++i)
        assert(dup3(fd, i, O_CLOEXEC) == i);
    assert(close(hole) == 0);
    assert(fcntl(fd, F_DUPFD_CLOEXEC, 124) == 129);
    assert(fcntl(129, F_GETFD) == FD_CLOEXEC);
    assert(open(path, O_RDONLY) == hole);
    assert(fcntl(hole, F_GETFD) == 0);
    assert(dup3(fd, hole, O_CLOEXEC) == hole);
    assert(fcntl(hole, F_GETFD) == FD_CLOEXEC);
    struct rlimit saved, small;
    assert(getrlimit(RLIMIT_NOFILE, &saved) == 0);
    small = saved;
    small.rlim_cur = hole + 1;
    assert(setrlimit(RLIMIT_NOFILE, &small) == 0);
    assert(open(path, O_RDONLY) == -1 && errno == EMFILE);
    assert(close(hole) == 0 && open(path, O_RDONLY) == hole);
    assert(setrlimit(RLIMIT_NOFILE, &saved) == 0);
    // Fill from the lower bound, crossing the already occupied 124..129.
    for (int i = hole + 1; i < 124; ++i) assert(dup(fd) == i);
    assert(dup(fd) == 130 && dup(fd) == 131);
    assert(close(127) == 0 && dup(fd) == 127 && dup(fd) == 132);
    for (int i = hole + 1; i <= 132; ++i) assert(close(i) == 0);
    assert(close(hole) == 0 && close(fd) == 0 && unlink(path) == 0);
}

static void verify_name_transactions(void) {
    const char *dirs[] = {"txn-left", "txn-right"};
    const char *names[] = {"0123456789abcde", "0123456789abcdef", "0123456789abcdef0",
                           "0123456789abcdef1", "0123456789abcdef-目录",
                           "0123456789abcdef-long-name-preserved-across-materialization"};
    enum { count = sizeof(names) / sizeof(names[0]) };
    int base[2];
    for (int i = 0; i < 2; ++i) {
        assert(mkdir(dirs[i], 0700) == 0);
        base[i] = open(dirs[i], O_DIRECTORY | O_RDONLY);
        assert(base[i] >= 0);
    }
    for (int j = 0; j < count; ++j) {
        for (int i = 0; i < 2; ++i) {
            int fd = openat(base[i], names[j], O_CREAT | O_EXCL | O_RDWR, 0600);
            char marker = 'a' + i * count + j;
            assert(fd >= 0 && write(fd, &marker, 1) == 1);
            if (j & 1) assert(fsync(fd) == 0);
            assert(close(fd) == 0);
            assert(openat(base[i], names[j], O_CREAT | O_EXCL | O_RDWR, 0600) == -1);
            assert(errno == EEXIST);
        }
    }
    // Enumerate both pending names and persistent names exactly once.
    for (int i = 0; i < 2; ++i) {
        DIR *dir = opendir(dirs[i]);
        assert(dir);
        int seen[count] = {0};
        struct dirent *e;
        while ((e = readdir(dir))) {
            if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
            int j = 0;
            while (j < count && strcmp(e->d_name, names[j])) ++j;
            assert(j < count && !seen[j]++);
        }
        assert(closedir(dir) == 0);
        for (int j = 0; j < count; ++j) {
            char byte;
            int fd = openat(base[i], names[j], O_RDONLY);
            assert(seen[j] && fd >= 0 && read(fd, &byte, 1) == 1 && close(fd) == 0);
            assert(byte == 'a' + i * count + j);
        }
    }
    const char *moved = "renamed-0123456789abcdef-long";
    assert(renameat(base[0], names[2], base[1], moved) == 0);
    // The destination dentry is cold. A failed exclusive create must leave
    // both the insertion slot and the original file intact.
    assert(openat(base[1], moved, O_CREAT | O_EXCL | O_WRONLY, 0600) == -1 && errno == EEXIST);
    char byte;
    int fd = openat(base[1], moved, O_RDONLY);
    assert(fd >= 0 && read(fd, &byte, 1) == 1 && byte == 'c' && close(fd) == 0);
    assert(unlinkat(base[1], moved, 0) == 0);
    fd = openat(base[0], names[2], O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && close(fd) == 0);
    for (int i = 0; i < 2; ++i) {
        for (int j = count - 1; j >= 0; --j) assert(unlinkat(base[i], names[j], 0) == 0);
        assert(close(base[i]) == 0 && rmdir(dirs[i]) == 0);
    }
}

static void verify_unlinkat_reuse(void) {
    const char *dir = "unlink-reuse", *name = "same-name";
    const off_t offset = block - 2;
    char buf[4];
    struct stat before, after;
    assert(stat(".", &before) == 0);
    assert(mkdir(dir, 0700) == 0);
    assert(stat(".", &after) == 0 && after.st_nlink == before.st_nlink + 1);
    assert(unlinkat(AT_FDCWD, dir, 0) == -1 && errno == EISDIR);
    int base = open(dir, O_DIRECTORY | O_RDONLY);
    assert(base >= 0);
    // A staged child may be the only entry, with no physical dirent yet.
    int pending = openat(base, name, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(pending >= 0 && close(pending) == 0);
    assert(unlinkat(AT_FDCWD, dir, AT_REMOVEDIR) == -1 && errno == ENOTEMPTY);
    pending = openat(base, name, O_RDWR);
    assert(pending >= 0 && fsync(pending) == 0 && close(pending) == 0);
    assert(unlinkat(AT_FDCWD, dir, AT_REMOVEDIR) == -1 && errno == ENOTEMPTY);
    assert(stat(".", &after) == 0 && after.st_nlink == before.st_nlink + 1);
    assert(unlinkat(base, name, 0) == 0);
    // Rebind the name while two opens still pin the old file, with and without a hard link.
    for (int linked = 0; linked < 2; ++linked) {
        int old = openat(base, name, O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(old >= 0 && pwrite(old, "ABCD", 4, offset) == 4);
        if (linked) assert(linkat(base, name, base, "alias", 0) == 0);
        assert(unlinkat(base, name, AT_REMOVEDIR) == -1 && errno == ENOTDIR);
        int peer = openat(base, linked ? "alias" : name, O_RDONLY);
        assert(peer >= 0 && unlinkat(base, name, 0) == 0);
        assert(unlinkat(base, name, 0) == -1 && errno == ENOENT);
        int next = openat(base, name, O_CREAT | O_EXCL | O_RDWR, 0600);
        assert(next >= 0 && pwrite(next, "WXYZ", 4, offset) == 4);
        assert(pread(peer, buf, 4, offset) == 4 && memcmp(buf, "ABCD", 4) == 0);
        if (linked) assert(unlinkat(base, "alias", 0) == 0);
        assert(pwrite(old, "abcd", 4, offset) == 4 && close(old) == 0);
        assert(pread(peer, buf, 4, offset) == 4 && memcmp(buf, "abcd", 4) == 0);
        assert(close(peer) == 0 && close(next) == 0);
        next = openat(base, name, O_RDONLY);
        assert(next >= 0 && pread(next, buf, 4, offset) == 4 && memcmp(buf, "WXYZ", 4) == 0);
        assert(close(next) == 0 && unlinkat(base, name, 0) == 0);
    }
    assert(close(base) == 0 && unlinkat(AT_FDCWD, dir, AT_REMOVEDIR) == 0);
    assert(stat(".", &after) == 0 && after.st_nlink == before.st_nlink);
}

static void verify_exclusive_race(void) {
    const char *path = "./txn-concurrent-exclusive-long-name";
    pid_t child = fork();
    assert(child >= 0);
    int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
    int won = fd >= 0;
    if (won) {
        assert(write(fd, child ? "p" : "c", 1) == 1 && close(fd) == 0);
    } else {
        assert(errno == EEXIST);
    }
    if (!child) _exit(won);
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status));
    assert(won + WEXITSTATUS(status) == 1);
    char marker;
    fd = open(path, O_RDONLY);
    assert(fd >= 0 && read(fd, &marker, 1) == 1 && marker == (won ? 'p' : 'c'));
    assert(close(fd) == 0 && unlink(path) == 0);
}

int main(void) {
    verify_name_transactions();
    verify_unlinkat_reuse();
    verify_exclusive_race();
    verify_prefix_reuse();
    verify_descriptor_reuse();
    verify_evicted_pages();
    verify_retained_reopen();
    verify_inode_reuse();
    verify_lazy_first_io();
    verify_staged_identity();
    verify_concurrent_append();
    verify_discard_batches();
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
