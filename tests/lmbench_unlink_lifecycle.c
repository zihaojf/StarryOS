/* Static musl guest test. Run with assertions enabled on an ext4 /var/tmp. */
#define _GNU_SOURCE
#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

enum { page = 4096, count = 521 };
static char root[64];
static unsigned char data[page];

static int create(const char *path, size_t len, unsigned char tag) {
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && len <= sizeof(data));
    memset(data, tag, len);
    assert(write(fd, data, len) == (ssize_t)len);
    return fd;
}

static void put(const char *path, size_t len, unsigned char tag) {
    int fd = create(path, len, tag);
    assert(close(fd) == 0);
}

static void check_fd(int fd, size_t len, unsigned char tag) {
    assert(pread(fd, data, sizeof(data), 0) == (ssize_t)len);
    for (size_t i = 0; i < len; ++i) assert(data[i] == tag);
    assert(pread(fd, data, 1, len) == 0);
}

static void check(const char *path, size_t len, unsigned char tag) {
    int fd = open(path, O_RDONLY);
    assert(fd >= 0);
    check_fd(fd, len, tag);
    assert(close(fd) == 0);
}

static void scan(int limit, int step) {
    DIR *dir = opendir("batch");
    assert(dir);
    unsigned char seen[count] = {0};
    struct dirent *ent;
    while ((errno = 0, ent = readdir(dir))) {
        if (!strcmp(ent->d_name, ".") || !strcmp(ent->d_name, "..")) continue;
        unsigned i;
        char extra;
        assert(sscanf(ent->d_name, "slot-%u%c", &i, &extra) == 1);
        assert(i < count && !seen[i]);
        seen[i] = 1;
    }
    assert(errno == 0 && closedir(dir) == 0);
    for (int i = 0; i < count; ++i) assert(seen[i] == (i < limit && i % step == 0));
}

/* Keep old ids live while holes are refilled and the recent-id index wraps.
   Do not open, stat or enumerate the first batch before its fast unlinks. */
static void reuse(void) {
    assert(mkdir("batch", 0700) == 0);
    char name[104];
    for (int round = 0; round < 4; ++round) {
        for (int i = 0; i < count; ++i) {
            if (round && i % 41 == 0) continue;
            snprintf(name, sizeof(name), "%s/batch/slot-%u", root, (unsigned)i);
            put(name, (i + round) & 1 ? 1024 : page, i + 13 * round);
        }
        if (round == 2) scan(count, 1);
        for (int j = 0; j < count; ++j) {
            int i = (j * 47) % count;
            if (i % 41 == 0 && round < 3) continue;
            snprintf(name, sizeof(name), "%s/batch/slot-%u", root, (unsigned)i);
            if (round == 3) {
                int generation = i % 41 == 0 ? 0 : round;
                check(name, (i + generation) & 1 ? 1024 : page, i + 13 * generation);
            }
            assert(unlink(name) == 0);
        }
        if (round == 2) scan(count, 41);
    }
    scan(0, 1);
    /* Cross multiple retirement batches without promoting the files.
       Reuse the empty directory and check that truncation hides old bytes. */
    for (int len = 1024; len <= page; len *= 4) {
        for (int i = 0; i < 257; ++i) {
            snprintf(name, sizeof(name), "batch/slot-%d", i);
            put(name, len, 0xa5);
        }
        for (int i = 0; i < 257; ++i) {
            snprintf(name, sizeof(name), "batch/slot-%d", i);
            assert(unlink(name) == 0);
        }
        scan(0, 1);
        int fd = create("batch/slot-0", len - 17, 0x3c);
        assert(write(fd, data, 17) == 17);
        check_fd(fd, len, 0x3c);
        assert(ftruncate(fd, len - 1) == 0);
        check_fd(fd, len - 1, 0x3c);
        assert(ftruncate(fd, len) == 0);
        assert(pread(fd, data, 1, len - 1) == 1 && data[0] == 0);
        assert(close(fd) == 0);
        scan(1, 1);
        assert(unlink("batch/slot-0") == 0);
    }
    assert(rmdir("batch") == 0);
}

/* Keep more live files than the recent-id cache. Publish some out of order
   and keep their directory cookies while other files take their slots. */
static void pressure(void) {
    enum { slots = 8192, files = slots + 17 };
    assert(mkdir("many", 0700) == 0);
    char name[48];
    for (int i = 0; i < files; ++i) {
        snprintf(name, sizeof(name), "many/n%d", i);
        put(name, i % 3 ? 19 : 0, i + i / slots);
    }
    /* Keep three generations at offset 2 without reserving 16K inodes.
       Removing the original must not hide either overflow record. */
    for (int i = files; i < 2 * slots + 2; ++i) {
        put("many/gap", 1, i);
        assert(unlink("many/gap") == 0);
    }
    put("many/third", page, 0x73);
    assert(unlink("many/n2") == 0);
    snprintf(name, sizeof(name), "many/n%d", slots + 2);
    check(name, 19, 3);
    check("many/third", page, 0x73);
    assert(unlink("many/third") == 0);
    put("many/n2", 19, 2);
    for (int i = 0; i < files; i += 509) {
        snprintf(name, sizeof(name), "many/n%d", i);
        int fd = open(name, O_RDWR);
        assert(fd >= 0);
        check_fd(fd, i % 3 ? 19 : 0, i + i / slots);
        assert(ftruncate(fd, 0) == 0 && write(fd, "old", 3) == 3);
        assert(fsync(fd) == 0 && close(fd) == 0);
        snprintf(name, sizeof(name), "many/fill%d", i);
        put(name, 33, i + 1);
    }
    for (int j = 0; j < files; ++j) {
        int i = (j * 257) % files;
        snprintf(name, sizeof(name), "many/n%d", i);
        if (i % 509 == 0) {
            int fd = open(name, O_RDONLY);
            assert(fd >= 0 && read(fd, data, sizeof(data)) == 3);
            assert(memcmp(data, "old", 3) == 0 && close(fd) == 0);
        } else if (i < 18 || i % 137 == 0) {
            check(name, i % 3 ? 19 : 0, i + i / slots);
            int fd = open(name, O_TRUNC | O_WRONLY);
            assert(fd >= 0 && close(fd) == 0);
            check(name, 0, 0);
        }
        assert(unlink(name) == 0);
    }
    for (int i = 0; i < files; i += 509) {
        snprintf(name, sizeof(name), "many/fill%d", i);
        check(name, 33, i + 1);
        assert(unlink(name) == 0);
    }
    assert(rmdir("many") == 0);
}

/* Exercise identical names in different parents, cached misses, directory
   metadata repopulation and reuse of an emptied directory's name storage. */
static void namespaces(void) {
    const char *dirs[] = {"left", "right", "third"};
    char path[128];
    struct stat st;
    for (int i = 0; i < 3; ++i) assert(mkdir(dirs[i], 0700) == 0);
    for (int round = 0; round < 3; ++round) {
        for (int i = 0; i < 73; ++i) {
            for (int d = 0; d < 3; ++d) {
                snprintf(path, sizeof(path), "%s/long-shared-prefix-%d", dirs[d], i);
                assert(stat(path, &st) == -1 && errno == ENOENT);
                put(path, 27, 73 * d + i);
            }
        }
        for (int d = 0; d < 3; ++d) {
            assert(stat(dirs[d], &st) == 0 && S_ISDIR(st.st_mode));
            for (int j = 0; j < 73; ++j) {
                int i = (19 * j) % 73;
                snprintf(path, sizeof(path), "%s/long-shared-prefix-%d", dirs[d], i);
                if (j % 7 == 0) check(path, 27, 73 * d + i);
                assert(unlink(path) == 0);
                if (j % 19 == 0) assert(stat(dirs[d], &st) == 0 && S_ISDIR(st.st_mode));
            }
        }
        /* The cached ENOENT must be retired by a cross-directory rename
           or link, even if the destination is then opened exclusively. */
        put("left/source", 33, 9);
        assert(stat("right/target", &st) == -1 && errno == ENOENT);
        assert(rename("left/source", "right/target") == 0);
        assert(open("right/target", O_CREAT|O_EXCL|O_WRONLY, 0600) == -1 && errno == EEXIST);
        assert(stat("third/alias", &st) == -1 && errno == ENOENT);
        assert(link("right/target", "third/alias") == 0);
        assert(open("third/alias", O_CREAT|O_EXCL|O_WRONLY, 0600) == -1 && errno == EEXIST);
        assert(unlink("right/target") == 0);
        check("third/alias", 33, 9);
        assert(unlink("third/alias") == 0);
    }
    for (int i = 0; i < 3; ++i) assert(rmdir(dirs[i]) == 0);
}

/* A batch can hold real data before a run of ownerless zero files.
   Reuse the names immediately and keep one old zero inode open. */
static void mixed_zero_unlinks(void) {
    _Alignas(8) char paths[4][32] = {"mix/data", "mix/a", "mix/b", "mix/end"};
    assert(mkdir("mix", 0700) == 0);
    for (int round = 0; round < 8; ++round) {
        put(paths[0], page, 0x80 + round);
        put(paths[1], page, 0);
        put(paths[2], 1024, 0);
        put(paths[3], page, 0);
        for (int i = 0; i < 4; ++i) assert(unlink(paths[i]) == 0);
        assert(unlink(paths[1]) == -1 && errno == ENOENT);

        int old = create(paths[1], page, 0);
        put(paths[2], page, 0);
        assert(unlink(paths[1]) == 0);
        put(paths[1], 1024, 0x41 + round);
        check_fd(old, page, 0);
        assert(close(old) == 0);
        check(paths[1], 1024, 0x41 + round);
        assert(unlink(paths[1]) == 0 && unlink(paths[2]) == 0);
    }
    assert(rmdir("mix") == 0);
}

static void pins(void) {
    int fd = create("same", page, 0x61);
    int old = dup(fd);
    assert(old >= 0 && close(fd) == 0 && unlink("same") == 0);
    assert(unlink("same") == -1 && errno == ENOENT);
    put("same", 1024, 0x62);
    check_fd(old, page, 0x61);
    struct stat st;
    assert(fstat(old, &st) == 0 && st.st_nlink == 0);
    assert(close(old) == 0);
    check("same", 1024, 0x62);
    assert(link("same", "other") == 0 && unlink("same") == 0);
    assert(stat("other", &st) == 0 && st.st_nlink == 1);
    check("other", 1024, 0x62);
    assert(unlink("other") == 0);

    /* Only a mapping pins the replaced inode on the first read fault. */
    fd = create("same", page, 0x63);
    assert(fsync(fd) == 0);
    unsigned char *p = mmap(NULL, page, PROT_READ, MAP_SHARED, fd, 0);
    assert(p != MAP_FAILED && close(fd) == 0 && unlink("same") == 0);
    put("same", page, 0x64);
    assert(p[0] == 0x63 && p[page - 1] == 0x63);
    assert(munmap(p, page) == 0);
    check("same", page, 0x64);
    assert(unlink("same") == 0);
}

static void parents(void) {
    assert(mkdir("a", 0700) == 0 && mkdir("b", 0700) == 0);
    assert(mkdir("a/d", 0700) == 0 && mkdir("b/d", 0700) == 0);
    put("a/d/item", page, 1);
    put("b/d/item", page, 2);
    put("a/d/warm", page, 3);
    assert(unlink("a/d/warm") == 0);
    int original = open("a/d", O_DIRECTORY | O_RDONLY);
    assert(original >= 0);
    assert(rename("a/d", "a/old") == 0 && rename("b/d", "a/d") == 0);
    assert(unlink("a/d/item") == 0);
    check("a/old/item", page, 1);
    assert(unlinkat(original, "item", 0) == 0 && close(original) == 0);
    assert(rmdir("a/old") == 0 && mkdir("b/d", 0700) == 0);

    /* Same relative spelling, two distinct base directories. */
    assert(mkdir("a/d/deep", 0700) == 0 && mkdir("b/d/deep", 0700) == 0);
    put("a/d/deep/item", 1024, 4);
    put("b/d/deep/item", page, 5);
    assert(chdir("a") == 0);
    put("d/deep/warm", 7, 1);
    assert(unlink("d/deep/warm") == 0 && unlink("d/deep/item") == 0);
    put("d/deep/item", 19, 8);
    assert(chdir("../b") == 0);
    assert(unlink("d/deep/item") == 0 && chdir(root) == 0);
    check("a/d/deep/item", 19, 8);
    assert(unlink("a/d/deep/item") == 0);
    assert(rmdir("a/d/deep") == 0 && rmdir("b/d/deep") == 0);
    assert(symlink("d", "a/alias") == 0);
    put("a/d/item", 1024, 6);
    assert(unlink("a/alias/item") == 0);
    assert(unlink("a/d/item") == -1 && errno == ENOENT);
    assert(unlink("a/alias") == 0);
    assert(rmdir("a/d") == 0 && rmdir("b/d") == 0);
    assert(rmdir("a") == 0 && rmdir("b") == 0);
}

/* Run inside the test root, with paths/ already present. The parents differ
   in just one byte. Vary its lane in the last word on both sides of 64 B. */
static void prefix_edges(void) {
    _Alignas(8) char raw[160], keep[144];
    char a[96], b[96];
    const size_t bases[] = {24, 64};
    for (size_t i = 0; i < sizeof(bases) / sizeof(bases[0]); ++i) {
        const char *leaf = i ? "文件" : "item";
        strcpy(a, i ? "paths/目录" : "paths/");
        const size_t head = strlen(a);
        for (size_t lane = 0; lane < 8; ++lane) {
            size_t n = bases[i] + lane + 1;
            memset(a + head, 'a', n - head);
            a[n] = 0;
            memcpy(b, a, n + 1);
            b[n - 1] = 'b';
            assert(mkdir(a, 0700) == 0 && mkdir(b, 0700) == 0);
            snprintf(keep, sizeof(keep), "%s/%s", a, leaf);
            for (int off = 0; off <= 1; ++off) {
                char *target = raw + off;
                int len = snprintf(target, sizeof(raw) - off, "%s/%s", b, leaf);
                assert(len > 0 && (size_t)len + 9 <= sizeof(raw) - off);
                memcpy(target + len + 1, "/\xff/xxxxx", 8);
                put(target, 17, 1);
                put(keep, 19, 2);
                /* Prime the unlink cache as well as the create cache. */
                char warm[128];
                snprintf(warm, sizeof(warm), "%s/warm", a);
                put(warm, 1, 0);
                assert(unlink(warm) == 0);
                assert(unlink(target) == 0);
                check(keep, 19, 2);
                memcpy(target, keep, len + 1);
                assert(unlink(target) == 0);
            }
            assert(rmdir(a) == 0 && rmdir(b) == 0);
        }
    }

    /* A cached paths/tree/ must not consume sub/item as a single leaf. */
    _Alignas(8) char nested[] = "paths/tree/sub/item";
    assert(mkdir("paths/tree", 0700) == 0 && mkdir("paths/tree/sub", 0700) == 0);
    put(nested, 31, 3);
    put("paths/tree/item", 33, 4);
    put("paths/tree/warm", 1, 0);
    assert(unlink("paths/tree/warm") == 0);
    assert(unlink(nested) == 0);
    check("paths/tree/item", 33, 4);
    assert(unlink(nested) == -1 && errno == ENOENT);
    assert(unlink("paths/tree/item") == 0);
    assert(rmdir("paths/tree/sub") == 0 && rmdir("paths/tree") == 0);
}

/* The compact key and its longer neighbour must remain distinct for
   every byte position, including a multibyte component at the boundary. */
static void short_names(void) {
    const char *names[] = {
        "abcdefg", "abcdefgh", "abcdefghi", "abcdefgx", "xbcdefgh",
        "文件a", "文件ab", "文件ac", "文件abc"
    };
    enum { n = sizeof(names) / sizeof(names[0]) };
    _Alignas(8) char path[n][48];
    for (int i = 0; i < n; ++i) {
        memset(path[i], '/', sizeof(path[i]));
        snprintf(path[i], sizeof(path[i]), "paths/%s", names[i]);
        put(path[i], 1, i + 1);
    }
    for (int i = n - 1; i >= 0; --i) {
        assert(open(path[i], O_EXCL | O_CREAT | O_WRONLY, 0600) == -1 && errno == EEXIST);
        check(path[i], 1, i + 1);
        assert(unlink(path[i]) == 0);
        assert(unlink(path[i]) == -1 && errno == ENOENT);
    }
}

static void paths(void) {
    const char *name = "paths/abcdefg-文件";
    assert(mkdir("paths", 0700) == 0);
    prefix_edges();
    short_names();
    assert(unlink("paths") == -1 && errno == EISDIR);
    put(name, 1024, 7);
    assert(rmdir("paths") == -1 && errno == ENOTEMPTY);
    assert(unlinkat(AT_FDCWD, name, AT_REMOVEDIR) == -1 && errno == ENOTDIR);
    assert(unlink("paths/\xff") == -1 && errno == EILSEQ);
    assert(unlink("") == -1 && errno == ENOENT);

    char *buf = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(buf != MAP_FAILED);
    char *end = buf + page;
    size_t len = strlen(name);
    /* Split inside the UTF-8 leaf and verify all eight pointer alignments. */
    for (int i = 1; i <= 8; ++i) {
        char *p = end - len + i;
        memcpy(p, name, len + 1);
        assert(unlink(p) == 0);
        put(name, 1024, 7);
    }
    assert(mprotect(end, page, PROT_NONE) == 0);
    memcpy(end - len, name, len);
    assert(syscall(SYS_unlinkat, AT_FDCWD, end - len, 0) == -1 && errno == EFAULT);
    check(name, 1024, 7);
    memcpy(end - len - 1, name, len + 1);
    assert(unlink(end - len - 1) == 0);
    /* Force an aligned load at the page end. Ignore garbage after NUL. */
    char *last = end - 8;
    /* A fault in the continuation word must not supply a terminator.
       Check both a live victim and creation of an otherwise absent name. */
    put("paths/xy", 31, 7);
    memcpy(last, "paths/xy", 8);
    assert(syscall(SYS_unlinkat, AT_FDCWD, last, 0) == -1 && errno == EFAULT);
    check("paths/xy", 31, 7);
    assert(unlink("paths/xy") == 0);
    assert(open(last, O_CREAT | O_EXCL | O_WRONLY, 0600) == -1 && errno == EFAULT);
    assert(open("paths/xy", O_RDONLY) == -1 && errno == ENOENT);
    last[7] = 0;
    put(last, 1, 9);
    assert(unlink(last) == 0);
    memcpy(end - 16, "paths/name\0/\xff\xfe/X", 16);
    put("paths/name", 1, 9);
    assert(unlink(end - 16) == 0);
    assert(munmap(buf, 2 * page) == 0);

    char long_name[169] = "paths/";
    memset(long_name + 6, 'x', sizeof(long_name) - 7);
    const size_t lengths[] = {126, 127, 128, 129, 130, 168};
    for (size_t i = 0; i < sizeof(lengths) / sizeof(lengths[0]); ++i) {
        size_t n = lengths[i];
        long_name[n] = '\0';
        put(long_name, page, 8);
        assert(unlink(long_name) == 0);
        long_name[n] = 'x';
    }
    assert(rmdir("paths") == 0);
}

int main(void) {
    int start = open(".", O_DIRECTORY | O_RDONLY);
    assert(start >= 0);
    snprintf(root, sizeof(root), "/var/tmp/unlink-life-%ld", (long)getpid());
    assert(mkdir(root, 0700) == 0 && chdir(root) == 0);
    reuse();
    pressure();
    namespaces();
    mixed_zero_unlinks();
    pins();
    parents();
    paths();
    assert(fchdir(start) == 0 && close(start) == 0 && rmdir(root) == 0);
    puts("PASS unlink lifecycle, slot reuse, pins, parent changes and user paths");
    return 0;
}
