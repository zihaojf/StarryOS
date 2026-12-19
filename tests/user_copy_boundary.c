/* Check user copies through the file cache, including the last partial page. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static void expect_fault(ssize_t result, size_t valid)
{
    if (result == -1)
        assert(errno == EFAULT);
    else
        assert(result > 0 && (size_t)result <= valid);
}

int main(void)
{
    char name[] = "/var/tmp/copy-XXXXXX";
    int fd = mkstemp(name);
    assert(fd >= 0);
    size_t page = sysconf(_SC_PAGESIZE);
    unsigned char *mem = mmap(NULL, 6 * page, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(mem != MAP_FAILED);
    unsigned char *src = mem + 2 * page, *dst = mem + 5 * page;
    assert(mprotect(src, page, PROT_NONE) == 0);
    assert(mprotect(dst, page, PROT_NONE) == 0);
    for (size_t i = 0; i < 2 * page; ++i)
        mem[i] = i * 29 + i / 251;
    assert(write(fd, mem, page) == (ssize_t)page);

    /* Every remainder after an unrolled copy. Shift both user and file
       offsets so the source and destination need not have equal alignment. */
    for (size_t n = 1; n <= 513; ++n) {
        for (size_t offset = 0; offset < 8; ++offset) {
            unsigned char *in = src - n;
            unsigned char *out = dst - n;
            memset(out - 1, 0xd4, n + 1);
            assert(pwrite(fd, in, n, offset) == (ssize_t)n);
            assert(pread(fd, out, n, offset) == (ssize_t)n);
            assert(out[-1] == 0xd4 && memcmp(out, in, n) == 0);
        }
    }
    for (size_t n = page - 8; n <= page + 8; ++n) {
        assert(pwrite(fd, src - n, n, 0) == (ssize_t)n);
        assert(pread(fd, dst - n, n, 0) == (ssize_t)n);
        assert(memcmp(dst - n, src - n, n) == 0);
    }

    for (size_t valid = 0; valid <= 512; valid += 8) {
        unsigned char *out = dst - valid;
        out[-1] = 0x5e;
        expect_fault(pread(fd, out, 519, 0), valid);
        assert(out[-1] == 0x5e);
        expect_fault(pwrite(fd, src - valid, 519, 0), valid);
    }
    assert(munmap(mem, 6 * page) == 0);
    assert(close(fd) == 0 && unlink(name) == 0);
    puts("user copy boundaries passed");
    return 0;
}
