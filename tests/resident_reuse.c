// Exercise file pins across descriptor reuse, aliasing, interrupts and short I/O.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <unistd.h>

enum { N = 1024 };
static unsigned char buf[N] __attribute__((aligned(4096)));
static unsigned char src[N] __attribute__((aligned(4096)));
static volatile sig_atomic_t seen;
static void tick(int sig) { (void)sig; seen = 1; }

static void verify(int fd, int c)
{
    assert(lseek(fd, 0, SEEK_SET) == 0);
    for (int i = 0; i < 4; i++) {
        assert(read(fd, buf, N) == N);
        for (int j = 0; j < N; j++) assert(buf[j] == (unsigned char)(c + i));
    }
    assert(read(fd, buf, N) == 0);
    assert(pread(fd, buf, N, N) == N && buf[N-1] == c + 1);
    assert(lseek(fd, 0, SEEK_CUR) == 4 * N);
}

static void fill(int fd, int c)
{
    for (int i = 0; i < 4; i++) {
        memset(src, c + i, N);
        assert(write(fd, src, N) == N);
    }
    verify(fd, c);
}

int main(void)
{
    char a[] = "/var/tmp/resident-first-XXXXXX", b[] = "/var/tmp/resident-other-XXXXXX";
    int fd = mkstemp(a), other = mkstemp(b);
    assert(fd >= 0 && other >= 0);
    fill(fd, 17);
    fill(other, 80);
    int alias = dup(fd);
    assert(alias >= 0);
    verify(fd, 17);
    assert(dup2(other, fd) == fd);
    verify(fd, 80);
    verify(alias, 17);
    assert(close(fd) == 0);
    fd = open(a, O_RDONLY);
    assert(fd >= 0);
    verify(fd, 17);
    assert(close(fd) == 0);
    fd = open(b, O_RDWR);
    assert(fd >= 0);
    verify(fd, 80);
    assert(lseek(fd, 0, SEEK_SET) == 0);
    struct iovec v[2] = {{buf, 19}, {buf + 19, N - 19}};
    assert(readv(fd, v, 2) == N && buf[18] == 80 && buf[N-1] == 80);
    assert(lseek(fd, 0, SEEK_SET) == 0 && writev(fd, v, 2) == N);
    verify(fd, 80);
    struct sigaction sa = {.sa_handler = tick, .sa_flags = SA_RESTART};
    sigemptyset(&sa.sa_mask);
    assert(sigaction(SIGALRM, &sa, NULL) == 0);
    struct itimerval it = {.it_value = {.tv_usec = 1000}};
    assert(setitimer(ITIMER_REAL, &it, NULL) == 0);
    for (int i = 0; i < 8192 && !seen; i++)
        assert(pread(fd, buf, N, 0) == N && buf[0] == 80);
    assert(seen);
    verify(alias, 17);
    assert(!close(fd) && !close(alias) && !close(other));
    assert(!unlink(a) && !unlink(b));
    puts("PASS resident IO after dup2, fd reuse, vector IO and signal delivery");
    return 0;
}
