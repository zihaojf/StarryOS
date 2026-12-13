/* Build with <arch>-linux-musl-gcc -O2 -static and run by path in the guest. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

enum { pages = 128, pgsize = 4096 };
static volatile sig_atomic_t ticks;

/* Keep a caller-saved FPR live over both a possibly faulting store and
   a raw syscall. No C ABI function can spill or reload the register. */
__attribute__((noinline))
static long checked(long nr, long fd, void *buf, long len,
                    uint64_t cookie, unsigned char *touch) {
    uint64_t echo;
#if defined(__riscv)
    register long a7 __asm__("a7") = nr;
    register long a0 __asm__("a0") = fd;
    register long a1 __asm__("a1") = (long)buf;
    register long a2 __asm__("a2") = len;
    __asm__ volatile(
        "fmv.d.x ft0, %[tag]\n\t"
        "sb %[tag], 0(%[page])\n\t"
        "li t0, 256\n\t1: addi t0, t0, -1\n\tbnez t0, 1b\n\t"
        "ecall\n\t"
        "fmv.x.d %[value], ft0"
        : "+r"(a0), [value] "=r"(echo)
        : [tag] "r"(cookie), [page] "r"(touch), "r"(a1), "r"(a2), "r"(a7)
        : "ft0", "t0", "memory");
#elif defined(__loongarch__)
    register long a7 __asm__("$r11") = nr;
    register long a0 __asm__("$r4") = fd;
    register long a1 __asm__("$r5") = (long)buf;
    register long a2 __asm__("$r6") = len;
    __asm__ volatile(
        "movgr2fr.d $f0, %[tag]\n\t"
        "st.b %[tag], %[page], 0\n\t"
        "li.w $t0, 256\n\t1: addi.d $t0, $t0, -1\n\tbnez $t0, 1b\n\t"
        "syscall 0\n\t"
        "movfr2gr.d %[value], $f0"
        : "+r"(a0), [value] "=r"(echo)
        : [tag] "r"(cookie), [page] "r"(touch), "r"(a1), "r"(a2), "r"(a7)
        : "$f0", "$t0", "memory");
#else
#error unsupported architecture
#endif
    assert(echo == cookie);
    assert(*touch == (unsigned char)cookie);
    return a0;
}

static void reap(pid_t child) {
    int st;
    assert(waitpid(child, &st, 0) == child);
    assert(WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static void exchange(unsigned char *area) {
    int request[2], reply[2];
    assert(pipe(request) == 0 && pipe(reply) == 0);
    pid_t child = fork();
    assert(child >= 0);
    int rx = child ? reply[0] : request[0];
    int tx = child ? request[1] : reply[1];
    assert(close(child ? request[0] : reply[0]) == 0);
    assert(close(child ? reply[1] : request[1]) == 0);
    for (unsigned i = 0; i < pages; i++) {
        unsigned char *page = area + i * pgsize;
        assert(*page == i);
        uint64_t tag = (child ? 0x1111222233334400ULL : 0xaaaabbbbccccdd00ULL) + i;
        uint32_t token = child ? i : UINT32_MAX;
        if (child)
            assert(checked(SYS_write, tx, &token, 4, tag, page) == 4);
        assert(checked(SYS_read, rx, &token, 4, ~tag, page) == 4);
        assert(token == (child ? ~i : i));
        if (!child) {
            token = ~token;
            assert(checked(SYS_write, tx, &token, 4, tag, page) == 4);
        }
    }
    assert(close(rx) == 0 && close(tx) == 0);
    if (!child) _exit(0);
    reap(child);
    for (unsigned i = 0; i < pages; i++)
        assert(area[i * pgsize] == (unsigned char)~i);
}

static void tick(int sig) {
    if (sig == SIGALRM) ++ticks;
}

/* Wait until two deliveries after the FP write, without any syscalls.
   This also catches a return to userspace with interrupts still masked. */
static void interrupt_only(void) {
    uint64_t echo;
    uint64_t budget = 250000000;
    uint64_t tag = 0x1ac75a86651d7766ULL;
#if defined(__riscv)
    __asm__ volatile(
        "fmv.d.x ft0, %[tag]\n\t"
        "lw t1, 0(%[ticks])\n\taddi t1, t1, 2\n\t"
        "1: lw t0, 0(%[ticks])\n\tbge t0, t1, 2f\n\t"
        "addi %[budget], %[budget], -1\n\tbnez %[budget], 1b\n\t"
        "2: fmv.x.d %[value], ft0"
        : [budget] "+&r"(budget), [value] "=r"(echo)
        : [tag] "r"(tag), [ticks] "r"(&ticks)
        : "ft0", "t0", "t1", "memory");
#elif defined(__loongarch__)
    __asm__ volatile(
        "movgr2fr.d $f0, %[tag]\n\t"
        "ld.w $t1, %[ticks], 0\n\taddi.d $t1, $t1, 2\n\t"
        "1: ld.w $t0, %[ticks], 0\n\tbge $t0, $t1, 2f\n\t"
        "addi.d %[budget], %[budget], -1\n\tbnez %[budget], 1b\n\t"
        "2: movfr2gr.d %[value], $f0"
        : [budget] "+&r"(budget), [value] "=r"(echo)
        : [tag] "r"(tag), [ticks] "r"(&ticks)
        : "$f0", "$t0", "$t1", "memory");
#endif
    assert(budget != 0 && echo == tag);
}

static void alarm_phase(unsigned char *page, pid_t pid) {
    struct sigaction sa = { .sa_handler = tick };
    assert(sigemptyset(&sa.sa_mask) == 0);
    assert(sigaction(SIGALRM, &sa, NULL) == 0);
    sigset_t mask;
    assert(sigemptyset(&mask) == 0 && sigaddset(&mask, SIGALRM) == 0);
    assert(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0);
    struct itimerval timer = {
        .it_value = { .tv_usec = 10000 }, .it_interval = { .tv_usec = 10000 }
    };
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    interrupt_only();
    sig_atomic_t before = ticks;
    unsigned n = 0;
    for (; ticks < before + 4 && n < 500000; n++)
        assert(checked(SYS_getpid, 0, NULL, 0, 0x8765432100000000ULL + n, page) == pid);
    timer = (struct itimerval){0};
    assert(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    printf("timer signals in userspace %d, with getpid %d, calls %u\n",
           (int)before, (int)(ticks - before), n);
    assert(before >= 2 && ticks >= before + 4 && n > 0);
}

int main(int argc, char **argv) {
    unsigned char scratch = 0;
    long pid = checked(SYS_getpid, 0, NULL, 0, 0x23456789abcdef01ULL, &scratch);
    assert(pid == getpid());
    if (argc == 2 && strcmp(argv[1], "fresh") == 0) {
        puts("fresh exec succeeded");
        return 0;
    }
    setbuf(stdout, NULL);
    unsigned char *area = mmap(NULL, pages * pgsize, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(area != MAP_FAILED);
    assert(checked(SYS_read, -1, &scratch, 1, UINT64_MAX, area) == -EBADF);
    for (unsigned i = 0; i < pages; i++)
        assert(checked(SYS_getpid, 0, NULL, 0, 0x1234567800000000ULL + i,
                       area + i * pgsize) == pid);
    puts("raw syscall, errno and first touches succeeded");
    exchange(area);
    puts("blocking pipe exchange and private writes succeeded");
    alarm_phase(area, pid);
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        execl(argv[0], argv[0], "fresh", (char *)NULL);
        _exit(111);
    }
    reap(child);
    assert(munmap(area, pages * pgsize) == 0);
    puts("PASS trap-integrity");
    return 0;
}
