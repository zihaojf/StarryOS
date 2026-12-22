// Exercise word-aligned create/unlink and verify names through unaligned stat.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PAGE = 4096, CREATE = O_CREAT | O_EXCL | O_WRONLY };

static void create(const char *path)
{
    int fd = open(path, CREATE, 0600);
    assert(fd >= 0 && !close(fd));
}

static void check(const char *path, int present)
{
    _Alignas(8) char copy[96];
    struct stat st;
    int rc = stat(strcpy(copy + 1, path), &st);
    if (present) assert(!rc && S_ISREG(st.st_mode));
    else assert(rc == -1 && errno == ENOENT);
}

static void words(int n)
{
    _Alignas(8) char buf[9][88];
    memset(buf, 0xff, sizeof buf);
    memset(buf[0], 'p', n);
    buf[0][n] = 0;
    assert(!mkdir(buf[0], 0700));
    // All eight separator offsets, plus the 56-byte prefix cutoff.
    // Leaves share bytes and differ in length, including the 7/8 boundary.
    for (int i = 0; i < 9; ++i) {
        if (i) memcpy(buf[i], buf[0], n);
        buf[i][n] = '/';
        memset(buf[i] + n + 1, 'a', i + 1);
        buf[i][n + i + 2] = 0;
        buf[i][n + i + 3] = '/';
        create(buf[i]);
    }
    for (int i = 0; i < 9; ++i) {
        int k = i * 5 % 9;
        assert(!unlink(buf[k]));
        check(buf[k], 0);
    }
    buf[0][n] = 0;
    assert(!rmdir(buf[0]));
}

int main(void)
{
    char base[] = "/var/tmp/words-XXXXXX";
    assert(mkdtemp(base) && !chdir(base));
    for (int n = 47; n <= 56; ++n) words(n);

    _Alignas(8) char a[] = "12345678-abcdefg-X/file";
    _Alignas(8) char b[] = "12345678-abcdefg-Y/file";
    assert(!mkdir("12345678-abcdefg-X", 0700) && !mkdir("12345678-abcdefg-Y", 0700));
    create(a);
    create(b);
    assert(!unlink(a));
    check(b, 1);
    assert(!unlink(b) && !rmdir("12345678-abcdefg-X") && !rmdir("12345678-abcdefg-Y"));

    _Alignas(8) char path[64] = "split/q";
    assert(!mkdir("split", 0700) && !mkdir("split/d", 0700));
    create(path);
    create(strcpy(path, "split/\xc3\xa9"));
    assert(!unlink(path));
    create(strcpy(path, "split/d/q"));
    assert(!unlink(path));
    assert(!unlink(strcpy(path, "split/q")) && !rmdir("split/d"));

    char *mem = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(mem != MAP_FAILED);
    char *edge = mem + PAGE - 8;
    assert(!mprotect(mem + PAGE, PAGE, PROT_NONE));
    create(strcpy(edge, "split/h"));   // NUL is the final accessible byte.
    edge[7] = 'x';
    assert(open(edge, CREATE, 0600) == -1 && errno == EFAULT);
    assert(unlink(edge) == -1 && errno == EFAULT);
    check("split/h", 1);
    check("split/hx", 0);
    assert(!mprotect(mem + PAGE, PAGE, PROT_READ | PROT_WRITE));
    edge[8] = 0;
    create(edge);
    assert(!unlink(edge) && !unlink("split/h"));
    assert(!munmap(mem, 2 * PAGE) && !rmdir("split") && !chdir("/") && !rmdir(base));
    return 0;
}
