#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { perror(#x); exit(1); } } while (0)
#define DEVICE "/dev/cpu_dma_latency"
#define DEFAULT_US 2000000000

static int open_request(int flags)
{
    int fd = open(DEVICE, flags);
    CHECK(fd >= 0);
    return fd;
}

static int32_t value(int fd)
{
    int32_t us;
    CHECK(pread(fd, &us, sizeof(us), 0) == sizeof(us));
    return us;
}

static void set(int fd, int32_t us)
{
    CHECK(write(fd, &us, sizeof(us)) == sizeof(us));
}

static void test_sleep(void)
{
    static const long periods_us[] = {
        1, 80, 150, 199, 200, 201, 210, 250, 800, 1000, 1999, 2000, 2001, 2500
    };
    struct sched_param param = {.sched_priority = 1};
    CHECK(syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &param) == 0);
    const size_t count = sizeof(periods_us) / sizeof(periods_us[0]);
    for (size_t i = 0; i < 64 * count; ++i) {
        struct timespec end, now;
        CHECK(clock_gettime(CLOCK_MONOTONIC, &end) == 0);
        end.tv_nsec += periods_us[i % count] * 1000;
        if (end.tv_nsec >= 1000000000) {
            end.tv_nsec -= 1000000000;
            end.tv_sec++;
        }
        CHECK(clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &end, NULL) == 0);
        CHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0);
        CHECK(now.tv_sec > end.tv_sec ||
              (now.tv_sec == end.tv_sec && now.tv_nsec >= end.tv_nsec));
    }
    param.sched_priority = 0;
    CHECK(syscall(SYS_sched_setscheduler, 0, SCHED_OTHER, &param) == 0);
}

int main(void)
{
    int reader = open_request(O_RDONLY);
    int a = open_request(O_RDWR);
    int b = open_request(O_WRONLY);
    struct stat x, y;
    CHECK(fstat(a, &x) == 0 && stat(DEVICE, &y) == 0);
    CHECK(S_ISCHR(x.st_mode) && x.st_ino == y.st_ino && x.st_rdev == y.st_rdev);
    CHECK(value(reader) == DEFAULT_US);
    CHECK(write(reader, "0", 1) == -1 && errno == EBADF);
    int32_t us = -1;
    CHECK(read(b, &us, sizeof(us)) == -1 && errno == EBADF);
    CHECK(write(a, "100", 3) == 3 && value(reader) == 256);
    CHECK(write(a, "bogus", 5) == -1 && errno == EINVAL && value(reader) == 256);
    set(b, 64);
    CHECK(read(a, &us, 1) == 1);
    CHECK(read(a, (char *)&us + 1, 3) == 3 && us == 64);
    CHECK(read(a, &us, sizeof(us)) == 0);
    CHECK(lseek(a, 0, SEEK_SET) == 4);
    CHECK(pread(a, &us, sizeof(us), 4) == 0);
    CHECK(write(a, "0x20\n", 5) == 5 && value(reader) == 32);
    set(a, 64);
    CHECK(close(b) == 0 && value(reader) == 64);
    int share = dup(a);
    CHECK(share >= 0);
    set(a, 0);
    CHECK(close(a) == 0 && value(reader) == 0);
    test_sleep();

    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        set(share, 17);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    CHECK(value(reader) == 17);
    set(share, -1);
    CHECK(value(reader) == DEFAULT_US);
    set(share, 10);
    CHECK(close(share) == 0 && value(reader) == DEFAULT_US);
    CHECK(close(reader) == 0);
    puts("cpu latency passed");
    return 0;
}
