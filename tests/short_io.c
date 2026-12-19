#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static void check_modes(const char *path)
{
    char byte = 42;
    int r = open(path, O_RDONLY), w = open(path, O_WRONLY);
    int p = open(path, O_PATH);
    assert(r >= 0 && w >= 0 && p >= 0);
    assert(write(r, &byte, 1) == -1 && errno == EBADF);
    assert(read(w, &byte, 1) == -1 && errno == EBADF);
    assert(read(p, &byte, 1) == -1 && errno == EBADF);
    assert(write(p, &byte, 1) == -1 && errno == EBADF);
    assert(byte == 42);
    close(r);
    close(w);
    close(p);
}

int main(void)
{
    check_modes("/dev/null");
    check_modes("/dev/zero");
    size_t page = sysconf(_SC_PAGESIZE);
    char *mem = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(mem != MAP_FAILED);
    int zero = open("/dev/zero", O_RDWR), sink = open("/dev/null", O_RDWR);
    int full = open("/dev/full", O_WRONLY), p[2];
    assert(zero >= 0 && sink >= 0 && full >= 0 && pipe(p) == 0);
    assert(read(zero, mem, 8) == 8);
    int fd = dup(zero);
    assert(fd >= 0);
    for (int i = 0; i < 2048; ++i) {
        int n = i % 9;
        char *buf = mem + page - n / 2;
        memset(buf - 1, 42, n + 2);
        assert(dup2(sink, fd) == fd);
        assert(read(fd, buf, n) == 0);
        assert(write(fd, buf, n) == n);
        assert(dup2(p[1], fd) == fd);
        assert(write(fd, buf, n) == n);
        assert(dup2(zero, fd) == fd);
        assert(read(fd, buf, n) == n);
        assert(write(fd, buf, n) == n);
        for (int j = 0; j < n; ++j)
            assert(buf[j] == 0);
        if (n) {
            assert(dup2(p[0], fd) == fd);
            assert(read(fd, buf, n) == n);
        }
        for (int j = -1; j <= n; ++j)
            assert(buf[j] == 42);
        assert(dup2(full, fd) == fd);
        assert(write(fd, buf, 1) == -1 && errno == ENOSPC);
    }
    assert(mprotect(mem + page, page, PROT_READ) == 0);
    assert(read(zero, mem + page, 1) == -1 && errno == EFAULT);
    assert(mprotect(mem + page, page, PROT_NONE) == 0);
    assert(read(sink, mem + page, 1) == 0);
    assert(write(sink, mem + page, 1) == 1);
    assert(write(zero, mem + page, 1) == 1);
    assert(write(sink, mem + page, page) == (ssize_t)page);
    assert(write(zero, mem + page, page) == (ssize_t)page);
    assert(write(p[1], mem + page, 1) == -1 && errno == EFAULT);
    assert(mprotect(mem + page, page, PROT_READ | PROT_WRITE) == 0);
    assert(write(p[1], "q", 1) == 1);
    assert(read(p[0], mem, 1) == 1 && mem[0] == 'q');
    close(fd);
    close(zero);
    close(sink);
    close(full);
    close(p[0]);
    close(p[1]);
    assert(munmap(mem, 2 * page) == 0);
    puts("short I/O passed");
    return 0;
}
