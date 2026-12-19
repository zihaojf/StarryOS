// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

int main(void)
{
    char path[] = "/tmp/resident-test";
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(fd >= 0 && !unlink(path));
    int shadow = dup(fd);
    assert(shadow >= 0);
    char *p = mmap(NULL, 12288, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < 8192; ++i) p[i] = (i * 17 + 9) & 255;
    assert(write(fd, p, 19) == 19);
    struct iovec v[2] = {{ p + 19, 3000 }, {p + 3019, 1090}};
    assert(writev(shadow, v, 2) == 4090);
    assert(lseek(fd, 0, SEEK_CUR) == 4109);
    assert(!mprotect(p + 8192, 4096, PROT_NONE));
    v[0] = (struct iovec){ p + 4109, 300 };
    v[1] = (struct iovec){ p + 8192, 12 };
    ssize_t n = writev(fd, v, 2);
    assert(n == 300 || (n == -1 && errno == EFAULT));
    long end = 4109 + (n > 0 ? n : 0);
    assert(lseek(shadow, 0, SEEK_END) == end);
    assert(write(fd, p + end, 8192 - end) == 8192 - end);
    assert(lseek(fd, -8192, SEEK_CUR) == 0);
    memset(p, 0, 8192);
    v[0] = (struct iovec){ p, 4101 };
    v[1] = (struct iovec){ p + 4101, 4091 };
    assert(readv(shadow, v, 2) == 8192);
    for (int i = 0; i < 8192; ++i) assert((unsigned char)p[i] == ((i * 17 + 9) & 255));
    struct stat a, b;
    assert(!fstat(fd, &a) && a.st_size == 8192);
    assert(!fstatat(shadow, "", &b, AT_EMPTY_PATH));
    assert(b.st_dev == a.st_dev && b.st_ino == a.st_ino && a.st_size == b.st_size);
    /* Use the raw kernel ABI. libc may convert statx to struct stat in
       user space, so an invalid output pointer cannot test kernel fixups there. */
#if defined(__loongarch__) && !defined(SYS_fstat)
#define SYS_fstat 80
#endif
    assert(syscall(SYS_fstat, fd, p + 8192) == -1 && errno == EFAULT);
    struct timespec t;
    assert(!clock_gettime(CLOCK_MONOTONIC, &t));
    assert(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, p + 8184) == -1 && errno == EFAULT);
    assert(syscall(SYS_clock_gettime, -99, &t) == -1 && errno == EINVAL);
    unsigned u = 3;
    assert(syscall(SYS_futex, &u, 128, 1, 0, 0, 0) == -1 && errno == EAGAIN);
    assert(syscall(SYS_futex, &u, 129, INT_MAX, 0, 0, 0) == 0);
    assert(syscall(SYS_futex, p + 8192, 128, 42, 0, 0, 0) == -1 && errno == EFAULT);
    close(shadow);
    close(fd);
    assert(!munmap(p, 12288));
    puts("PASS resident syscalls");
}
