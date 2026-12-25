#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

enum { P = 4096, H = 512 * P, RW = PROT_READ | PROT_WRITE };

static void discard_stack_prefix(void)
{
    enum { PAGES = 111, DROP = 93 };
    unsigned char *p = mmap(NULL, PAGES * P, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    assert(!mprotect(p + P, (PAGES - 1) * P, RW));
    p[(PAGES - 1) * P] = 91;
    // Empty prefix across a guard boundary, with live data above it.
    assert(!madvise(p, DROP * P, MADV_DONTNEED));
    assert(p[(PAGES - 1) * P] == 91);
    // Resident data on both sides, including a now-inaccessible page.
    assert(!mprotect(p, P, RW));
    p[0] = 17;
    p[(DROP - 1) * P] = 42;
    assert(!mprotect(p, P, PROT_NONE));
    assert(!madvise(p, DROP * P, MADV_DONTNEED));
    assert(!mprotect(p, P, RW));
    assert(!p[0] && !p[(DROP - 1) * P] && p[(PAGES - 1) * P] == 91);
    // A missing page cannot be treated as an unpopulated reservation.
    assert(!munmap(p + 3 * P, P));
    assert(madvise(p, DROP * P, MADV_DONTNEED) == -1 && errno == ENOMEM);
    assert(!munmap(p, PAGES * P));
}

int main(void) {
    discard_stack_prefix();
    unsigned char *p = mmap(NULL, 2*H, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char vec[3];
    assert(p != MAP_FAILED);
    p[0] = 23;
    p[H-P] = 45;
    p[H] = 7;
    assert(madvise(p+1, P, MADV_DONTNEED) == -1 && errno == EINVAL);
    assert(!madvise(p, 0, MADV_DONTNEED));
    assert(madvise(p, SIZE_MAX, MADV_DONTNEED) == -1 && errno == EINVAL);
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        assert(!madvise(p, H, MADV_DONTNEED));
        assert(p[0] == 0 && p[H-P] == 0 && p[H] == 7);
        p[0] = 89;
        _exit(0);
    }
    int status;
    assert(waitpid(child,&status,0) == child && status == 0);
    assert(p[0] == 23 && p[H-P] == 45 && p[H] == 7);
    assert(!madvise(p+H-P, P+1, MADV_DONTNEED));
    assert(!mincore(p+H-2*P,3*P,vec) && (vec[0]&1) && !(vec[1]&1) && !(vec[2]&1));
    assert(p[H-P] == 0 && p[H] == 0 && p[0] == 23);
    assert(!munmap(p+P,P));
    p[2*P] = 12;
    assert(madvise(p,3*P,MADV_DONTNEED) == -1 && errno == ENOMEM);
    assert(p[0] == 0 && p[2*P] == 0);
    assert(!munmap(p,2*H));
    p = mmap(NULL, 1025*P, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    for (int round = 0; round < 12; ++round) {
        for (int i = 0; i < 1025; ++i) {
            assert(p[i*P] == 0);
            p[i*P] = (unsigned char)(i+round);
        }
        assert(!madvise(p,1025*P,MADV_DONTNEED));
    }
    assert(!munmap(p,1025*P));
    p = mmap(NULL, 2*P, RW, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    p[8] = 71;
    assert(!madvise(p,P,MADV_DONTNEED) && p[8] == 71);
    assert(!munmap(p,2*P));

    mkdir("/tmp",0777);
    int fd = open("/tmp/discard-test", O_RDWR | O_CREAT | O_TRUNC,0600);
    assert(fd >= 0 && !unlink("/tmp/discard-test"));
    assert(!ftruncate(fd, P) && pwrite(fd,"a",1,0) == 1);
    p = mmap(NULL, P, RW, MAP_PRIVATE, fd, 0);
    assert(p != MAP_FAILED && p[0] == 'a');
    p[0] = 'b';
    assert(!madvise(p,P,MADV_DONTNEED) && p[0] == 'a');
    assert(!munmap(p,P));
    p = mmap(NULL, P, RW, MAP_SHARED, fd, 0);
    assert(p != MAP_FAILED);
    p[0] = 'c';
    assert(!madvise(p,P,MADV_DONTNEED) && p[0] == 'c');
    assert(!munmap(p,P) && !close(fd));
    puts("PASS discard and refault");
}
