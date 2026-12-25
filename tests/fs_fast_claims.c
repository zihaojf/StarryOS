// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PAGE = 4096, SPAN = 4 * PAGE, SIZE = 10 * 1024, HEAD = 8 };
static unsigned char expected[SIZE], observed[SIZE];

static int create(const char *name, const unsigned char *src)
{
    int fd = open(name, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0 && write(fd, src, SIZE) == SIZE);
    return fd;
}

static void check(int fd, int linked)
{
    struct stat st;
    assert(fd >= 0 && !fstat(fd, &st) && st.st_size == SIZE);
    assert(st.st_nlink == (nlink_t)linked);
    memset(observed, 0xcc, SIZE);
    assert(pread(fd, observed, SIZE, 0) == SIZE && !memcmp(observed, expected, SIZE));
    assert(!close(fd));
}

static void roundtrip(const char *name, const unsigned char *src)
{
    assert(!close(create(name, src)));
    assert(open(name, O_CREAT | O_EXCL | O_TRUNC | O_WRONLY, 0600) == -1 && errno == EEXIST);
    check(open(name, O_RDONLY), 1);
    assert(!unlink(name));
    assert(unlink(name) == -1 && errno == ENOENT);
}

static void inaccessible(const unsigned char *src)
{
    int fd = open("d/x", O_CREAT | O_EXCL | O_WRONLY, 0600);
    assert(fd >= 0 && write(fd, src, SIZE) == -1 && errno == EFAULT);
    assert(lseek(fd, 0, SEEK_END) == 0 && !close(fd) && !unlink("d/x"));
}

// The same user pointer can name different bytes on consecutive writes.
// The first mutation is already writable. The second breaks zero-page COW.
static void repeated_source(void)
{
    unsigned char *src = mmap(NULL, SPAN, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(src != MAP_FAILED);
    volatile unsigned char *v = src;
    for (int i = 0; i < SPAN; i += PAGE) assert(v[i] == 0);
    v[9] = 0;
    _Alignas(8) char names[24][16];
    for (int i = 0; i < 24; ++i)
        snprintf(names[i], sizeof(names[i]), "d/z%02d", i);
    for (int i = 0; i < 24; ++i) {
        if (i == 5) v[9] = 0x59;
        if (i == 6) v[9] = 0;
        if (i == 17) v[SIZE - 1] = 0xab;
        assert(!close(create(names[i], src)));
    }
    for (int i = 0; i < 24; ++i) {
        expected[9] = i == 5 ? 0x59 : 0;
        expected[SIZE - 1] = i >= 17 ? 0xab : 0;
        check(open(names[i], O_RDONLY), 1);
        assert(!unlink(names[i]));
    }
    memset(expected, 0, SIZE);
    assert(!munmap(src, SPAN));
}

int main(void)
{
    char dir[] = "/var/tmp/claims-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir) && !mkdir("d", 0700));
    repeated_source();
    int anon = MAP_PRIVATE | MAP_ANONYMOUS;
    unsigned char *base = mmap(NULL, SPAN, PROT_READ, anon, -1, 0);
    assert(base != MAP_FAILED);
    // Fault in zero pages by reading only. Both ends are partial pages.
    for (int i = 0; i < SPAN; i += PAGE)
        assert(((volatile unsigned char *)base)[i] == 0);
    unsigned char *src = base + PAGE - HEAD;
    roundtrip("x", src + 5);
    assert(!close(create("d/xy", src)));
    int old = create("d/x", src);
    assert(!unlink("d/x"));
    roundtrip("d/x", src);

    assert(!mprotect(base + 2 * PAGE, PAGE, PROT_READ | PROT_WRITE));
    src[HEAD + PAGE + 19] = expected[HEAD + PAGE + 19] = 0xb5;
    assert(!mprotect(base + 2 * PAGE, PAGE, PROT_READ));
    roundtrip("d/x", src);

    assert(!mprotect(base, PAGE, PROT_NONE));
    inaccessible(src);
    assert(!munmap(base, SPAN));
    inaccessible(src);
    assert(mmap(base, SPAN, PROT_READ | PROT_WRITE, anon | MAP_FIXED, -1, 0) == base);
    memset(expected, 0, SIZE);
    src[HEAD + 7] = expected[HEAD + 7] = 0x37;
    assert(!mprotect(base, SPAN, PROT_READ));
    roundtrip("d/x", src);

    // Neither the unlinked descriptor nor the sibling may alias a reused name.
    memset(expected, 0, SIZE);
    check(old, 0);
    check(open("d/xy", O_RDONLY), 1);
    assert(!munmap(base, SPAN) && !unlink("d/xy"));
    assert(!rmdir("d") && !chdir("/") && !rmdir(dir));
    puts("PASS zero-page COW, address reuse, exclusive create and unlink");
    return 0;
}
