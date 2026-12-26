// Run as a standalone guest process, separately from the benchmarks.
// Pinned loop encodings exercise the same semantics on every compiler.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>
#include <string.h>

#define CHECK(x) do { if (!(x)) { printf("dbo test failed at %d\n", __LINE__); exit(1); } } while (0)
#define WORDS (1u<<19)
#define N (WORDS * sizeof(uint64_t))

static __attribute__((noinline,aligned(256))) void
fill(uint64_t *p, uint64_t *end, uint64_t word) {
#ifdef __loongarch__
    asm volatile (
        "1: st.d %2, %0, 0\n st.d %2, %0, 8\n st.d %2, %0, 16\n st.d %2, %0, 24\n"
        "addi.d %0, %0, 32\n bne %0, %1, 1b\n"
        : "+&r"(p) : "r"(end), "r"(word) : "memory");
#else
    asm volatile (
        "1: sd %2, 0(%0)\n sd %2, 8(%0)\n sd %2, 16(%0)\n sd %2, 24(%0)\n"
        "addi %0, %0, 32\n bne %0, %1, 1b\n"
        : "+&r"(p) : "r"(end), "r"(word) : "memory");
#endif
    CHECK(p==end);
}

#ifdef __loongarch__
static __attribute__((noinline,aligned(256))) uint64_t
reduce(uint64_t *p, uint64_t *end) {
    uint64_t s=0,x,y;
    p+=4;
    asm volatile(
        "1: ld.d %1, %0, -32\n ld.d %2, %0, -24\n add.d %1, %1, %2\n"
        "ld.d %2, %0, -16\n add.d %1, %1, %2\n"
        "ld.d %2, %0, -8\n add.d %1, %1, %2\n add.d %3, %3, %1\n"
        "addi.d %0, %0, 32\n bgeu %4, %0, 1b\n"
        : "+&r"(p),"=&r"(x),"=&r"(y),"+&r"(s) : "r"(end) : "memory");
    return s;
}
#endif

// Fixed loop encodings for differential testing independent of the libc
// version. Return the address of the first word containing a zero byte.
static __attribute__((noinline, aligned(256))) size_t
zero_word(const char *s) {
    uintptr_t p = (uintptr_t)s;
    uint64_t word, tmp;
    const uint64_t minus = -UINT64_C(0x0101010101010101);
    const uint64_t high = UINT64_C(0x8080808080808080);
#ifdef __loongarch__
    p -= 8;
    asm volatile(
        "1: ld.d %1,%0,8\n addi.d %0,%0,8\n add.d %2,%1,%3\n"
        "andn %1,%2,%1\n and %1,%1,%4\n beqz %1,1b\n"
        : "+&r"(p), "=&r"(word), "=&r"(tmp) : "r"(minus), "r"(high) : "memory");
#else
    asm volatile(
        ".option push\n .option norvc\n"
        "1: ld %1,0(%0)\n addi %0,%0,8\n add %2,%1,%3\n not %1,%1\n"
        "and %2,%2,%1\n and %2,%2,%4\n beqz %2,1b\n .option pop\n"
        : "+&r"(p), "=&r"(word), "=&r"(tmp) : "r"(minus), "r"(high) : "memory");
    p -= 8;
#endif
    return p - (uintptr_t)s;
}

static void repeat_check(const char *s, size_t offset) {
    for (unsigned i = 0; i < 96; ++i)
        CHECK(zero_word(s) == (offset & ~(size_t)7));
}

// Use normal memory, the libc implementations, and multiple write paths.
// Avoid depending on the timer sampling a specific instruction.
static __attribute__((noinline)) void check_scan(char *s, size_t size) {
    for (unsigned i = 0; i < 128; ++i) {
        asm volatile("" ::: "memory");
        CHECK(strlen(s + (i & 7)) == size - (i & 7));
        CHECK(strchr(s, 'q') == NULL);
    }
}
static void test_reuse(void) {
    size_t n = 101 * 4096;
    char *b = mmap(NULL, n + 4096, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(b != MAP_FAILED && mprotect(b + n, 4096, PROT_NONE) == 0);
    memset(b, 'z', n);
    b[n - 1] = 0;
    check_scan(b, n - 1);
    repeat_check(b, n - 1);
    b[163841] = 0;
    repeat_check(b, 163841);
    b[163841] = 'z';
    repeat_check(b, n - 1);
    CHECK(strchr(b, 'z') == b);
    b[8192] = 'q';
    CHECK(strchr(b, 'q') == b + 8192);
    b[8192] = 'z';
    for (int i = 0; i < 128; ++i) {
        asm volatile("" ::: "memory");
        CHECK(strlen(b) == n - 1);
    }
    repeat_check(b, n - 1);
    int status;
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        b[40961] = 0;
        repeat_check(b, 40961);
        CHECK(strlen(b) == 40961);
        _exit(0);
    }
    CHECK(waitpid(child, &status, 0) == child && status == 0);
    CHECK(strlen(b) == n - 1);
    repeat_check(b, n - 1);
    int fd[2];
    CHECK(pipe(fd) == 0 && write(fd[1], "", 1) == 1);
    CHECK(read(fd[0], b + 40960, 1) == 1);
    close(fd[0]); close(fd[1]);
    repeat_check(b, 40960);
    CHECK(strlen(b) == 40960);
    b[40960] = 'z';
    repeat_check(b, n - 1);
    CHECK(mprotect(b + 40960, 4096, PROT_READ) == 0);
    CHECK(mprotect(b + 40960, 4096, PROT_READ | PROT_WRITE) == 0);
    b[40960] = 'q';
    CHECK(strchr(b, 'q') == b + 40960);
    b[40960] = 'z';
    check_scan(b, n - 1);
    repeat_check(b, n - 1);
    CHECK(munmap(b + 49152, 4096) == 0);
    CHECK(mmap(b + 49152, 4096, PROT_READ | PROT_WRITE,
               MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == b + 49152);
    repeat_check(b, 49152);
    CHECK(strlen(b) == 49152);
    CHECK(munmap(b, n + 4096) == 0);
}

// An untouched prefix and a resident tail exercise sparse discard.
static void test_discard(void) {
    const size_t bytes = 96 * 4096;
    const size_t off = 64 * 4096;
    char *base = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base != MAP_FAILED);
    char *data = base + off;
    memset(data, 'x', bytes - off);
    base[bytes - 1] = 0;
    repeat_check(data, bytes - off - 1);
    CHECK(madvise(base, bytes, MADV_DONTNEED) == 0);
    for (size_t i = off; i < bytes; i += 4096)
        CHECK(base[i] == 0);
    repeat_check(data, 0);
    CHECK(munmap(base, bytes) == 0);
}

int main(void) {
    test_reuse();
    test_discard();
    void *base=mmap(NULL,N+8192,PROT_NONE,MAP_ANONYMOUS|MAP_PRIVATE,-1,0);
    CHECK(base!=MAP_FAILED);
    uint64_t *p=(uint64_t*)((char*)base+4096);
    CHECK(mprotect(p,N,PROT_READ|PROT_WRITE)==0);
    memset(p,0x61,N);
    uint64_t word=UINT64_C(0x3939393939393939);
    for (int i=0;i<16;i++) fill(p+1,p+WORDS-3,word);
    for (size_t i=0;i<WORDS;i++)
        CHECK(p[i]==((i==0 || i>=WORDS-3)?UINT64_C(0x6161616161616161):word));
    pid_t child=fork();
    CHECK(child>=0);
    if (!child) {
        fill(p,p+WORDS,UINT64_C(0x5353535353535353));
        for (size_t i=0;i<WORDS;i++) CHECK(p[i]==UINT64_C(0x5353535353535353));
        _exit(0);
    }
    int status;
    CHECK(waitpid(child,&status,0)==child && status==0);
    for (size_t i=0;i<WORDS;i++)
        CHECK(p[i]==((i==0 || i>=WORDS-3)?UINT64_C(0x6161616161616161):word));
    char *b=(char*)p;
    for (int i=1;i<=16;i++) {
        b[N-i]=0;
        CHECK(strlen(b)==N-i && strchr(b,'x')==NULL);
        b[N-i-257]='x';
        CHECK(strchr(b,'x')==b+N-i-257);
        b[N-i-257]='a';
    }
#ifdef __loongarch__
    uint64_t expected=0;
    for (size_t i=0;i<WORDS;i++) {
        p[i]=i*UINT64_C(0x021523a56b17d9b5)+(i>>7);
        expected+=p[i];
    }
    for (int i=0;i<12;i++) CHECK(reduce(p,p+WORDS)==expected);
#endif
    CHECK(munmap(base,N+8192)==0);
    puts("DBO-GUEST-PASS");
    return 0;
}
