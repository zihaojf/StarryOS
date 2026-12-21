#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

// StarryOS exposes the generic Linux syscall numbers on RV64 and LA64.
// LoongArch musl may omit the old interfaces and implement fstat via statx.
#ifndef SYS_fstat
#define SYS_fstat 80
#endif
#ifndef SYS_newfstatat
#define SYS_newfstatat 79
#endif
#ifndef SYS_statx
#define SYS_statx 291
#endif

enum { P = 4096, STAT_BYTES = 128, STATX_BYTES = 256, BASIC = 0x7ff };
static unsigned char *buf;

static long query(int nr, int fd, const char *path, void *dst)
{
    if (nr == SYS_fstat)
        return syscall(nr, fd, dst);
    if (nr == SYS_newfstatat)
        return syscall(nr, fd, path, dst, AT_EMPTY_PATH);
    return syscall(nr, fd, path, AT_EMPTY_PATH, BASIC, dst);
}

static void compare(int nr, int fd, const char *path)
{
    // The second output crosses a page boundary, forcing the ordinary path.
    unsigned char *one = buf + 64, *cross = buf + P - 8;
    size_t n = nr == SYS_statx ? STATX_BYTES : STAT_BYTES;
    memset(one - 1, 0xa5, n + 2);
    memset(cross - 1, 0x5a, n + 2);
    assert(query(nr, fd, path, one) == 0);
    assert(query(nr, fd, path, cross) == 0);
    assert(!memcmp(one, cross, n));
    assert(one[-1] == 0xa5 && one[n] == 0xa5);
    assert(cross[-1] == 0x5a && cross[n] == 0x5a);
}

static ino_t check(int fd, off_t size)
{
    compare(SYS_fstat, fd, NULL);
    compare(SYS_newfstatat, fd, "");
    compare(SYS_newfstatat, fd, NULL);
    compare(SYS_statx, fd, "");
    compare(SYS_statx, fd, NULL);
    struct stat st;
    assert(!fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_size == size);
    return st.st_ino;
}

static void errors(int fd)
{
    int calls[] = {SYS_fstat, SYS_newfstatat, SYS_statx};
    for (int i = 0; i < 3; i++) {
        int nr = calls[i];
        assert(query(nr, fd, "", buf + 1) == -1 && errno == EFAULT);
        assert(query(nr, fd, "", buf + 2 * P) == -1 && errno == EFAULT);
        assert(query(nr, fd, "", buf + 2 * P - 8) == -1 && errno == EFAULT);
        if (nr != SYS_fstat)
            assert(query(nr, fd, (char *)buf + 2 * P, buf) == -1 && errno == EFAULT);
    }
    assert(syscall(SYS_newfstatat, fd, "", buf, AT_EMPTY_PATH | 0x80000000u) == -1 && errno == EINVAL);
    assert(syscall(SYS_statx, fd, "", AT_EMPTY_PATH, 0x80000000u, buf) == -1 && errno == EINVAL);
    assert(syscall(SYS_statx, fd, "", AT_EMPTY_PATH | 0x6000, BASIC, buf) == -1 && errno == EINVAL);
}

int main(void)
{
    buf = mmap(NULL, 3 * P, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(buf != MAP_FAILED && !mprotect(buf + 2 * P, P, PROT_NONE));
    const char *path = "/var/tmp/stat-fd-test";
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    ino_t ino = check(fd, 0);
    int alias = dup(fd);
    assert(alias >= 0 && !ftruncate(fd, 1234));
    assert(check(alias, 1234) == ino);
    assert(!fchmod(alias, 0640));
    struct stat st;
    assert(check(fd, 1234) == ino && !fstat(fd, &st) && (st.st_mode & 0777) == 0640);
    errors(fd);
    assert(!unlink(path));
    assert(check(alias, 1234) == ino && !fstat(alias, &st) && st.st_nlink == 0);

    int other = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(other >= 0 && dup2(other, fd) == fd && !close(other));
    assert(check(fd, 0) != ino && check(alias, 1234) == ino);
    // AT_EMPTY_PATH must not redirect a non-empty absolute path to the fd.
    assert(!fstatat(alias, path, &st, AT_EMPTY_PATH) && st.st_ino != ino && !st.st_size);
    assert(!close(fd) && !close(alias));
    assert(query(SYS_fstat, fd, NULL, buf) == -1 && errno == EBADF);
    assert(!unlink(path) && !munmap(buf, 3 * P));
    puts("PASS descriptor stat snapshots and fault fallback");
    return 0;
}
