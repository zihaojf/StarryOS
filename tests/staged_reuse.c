// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { N = 1536, P = 4096 };
static char paths[N][48];
static unsigned char data[2 * P], result[2 * P];

static long long now_ns(void)
{
    struct timespec t;
    assert(!clock_gettime(CLOCK_MONOTONIC, &t));
    return 1000000000LL * t.tv_sec + t.tv_nsec;
}

static void batch(int size, unsigned char value)
{
    memset(data, value, sizeof(data));
    long long start = now_ns();
    for (int i = 0; i < N; ++i) {
        int fd = open(paths[i], O_CREAT | O_EXCL | O_WRONLY, 0600);
        assert(fd >= 0 && write(fd, data, size) == size && !close(fd));
    }
    long long created = now_ns();
    for (int i = 0; i < N; i += 191) {
        int fd = open(paths[i], O_RDWR);
        struct stat st;
        assert(fd >= 0 && !fstat(fd, &st) && st.st_size == size);
        assert(pread(fd, result, size, 0) == size && !memcmp(result, data, size));
        assert(!ftruncate(fd, size - 17) && !ftruncate(fd, 2 * P));
        unsigned char *bytes = mmap(NULL, 2 * P, PROT_READ, MAP_PRIVATE, fd, 0);
        assert(bytes != MAP_FAILED);
        assert(!memcmp(bytes, data, size - 17));
        for (int j = size - 17; j < 2 * P; ++j) assert(bytes[j] == 0);
        assert(!munmap(bytes, 2 * P) && !close(fd));
    }
    long long remove_start = now_ns();
    for (int i = N - 1; i >= 0; --i) assert(!unlink(paths[i]));
    printf("METRIC %d_%u create %lld unlink %lld ns\n", size, value,
           (created - start) / N, (now_ns() - remove_start) / N);
}

int main(void)
{
    for (int i = 0; i < N; ++i)
        snprintf(paths[i], sizeof(paths[i]), "/var/tmp/slot-%d", i);
    for (int i = 1; i <= 3; ++i) {
        batch(1024, i);
        batch(2048, i + 33);
        batch(4096, i + 64);
        batch(3097, i + 96);
        batch(511, i + 128);
    }
    sync();
    puts("PASS staged buffer reuse");
}
