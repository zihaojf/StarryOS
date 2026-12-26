// Run as a standalone guest process, separately from the benchmarks.
// Pinned loop encodings exercise the same semantics on every compiler.
#include <stdint.h>
#include <fcntl.h>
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

static __attribute__((noinline,aligned(256))) uint64_t
reduce(uint64_t *p, uint64_t *end) {
    uint64_t s=0,x,y;
    p+=4;
#ifdef __loongarch__
    asm volatile(
        "1: ld.d %1, %0, -32\n ld.d %2, %0, -24\n add.d %1, %1, %2\n"
        "ld.d %2, %0, -16\n add.d %1, %1, %2\n"
        "ld.d %2, %0, -8\n add.d %1, %1, %2\n add.d %3, %3, %1\n"
        "addi.d %0, %0, 32\n bgeu %4, %0, 1b\n"
        : "+&r"(p),"=&r"(x),"=&r"(y),"+&r"(s) : "r"(end) : "memory");
#else
    asm volatile(
        ".option push\n .option norvc\n"
        "1: ld %1, -32(%0)\n ld %2, -24(%0)\n add %1, %1, %2\n"
        "ld %2, -16(%0)\n add %1, %1, %2\n"
        "ld %2, -8(%0)\n add %1, %1, %2\n add %3, %3, %1\n"
        "addi %0, %0, 32\n bgeu %4, %0, 1b\n .option pop\n"
        : "+&r"(p),"=&r"(x),"=&r"(y),"+&r"(s) : "r"(end) : "memory");
#endif
    return s;
}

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
    // The negative scan proof can end inside a private page. Exercise
    // both an earlier match in that page and removal of a former match.
    memset(b, 'a', n);
    b[n - 1025] = 0;
    for (size_t i = 0; i < 33; i++) {
        CHECK(strlen(b) == n - 1025);
        CHECK(strchr(b, 'q') == NULL);
    }
    b[n - 2017] = 'q';
    for (size_t i = 0; i < 19; i++) CHECK(strchr(b, 'q') == b + n - 2017);
    b[n - 2017] = 'a';
    b[n - 1025] = 'a';
    b[n - 1] = 0;
    CHECK(strlen(b) == n - 1);
    CHECK(strchr(b, 'q') == NULL);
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

// Recheck the entire result, including the first read after a mutation.
// A second descriptor can change the backing file even if the first one
// cannot be made writable. A writable mapping may change the same frame
// without a write syscall at all.
static void check_file(uint64_t *ro, size_t n, uint64_t expected) {
    for (int k = 0; k < 16; ++k) {
        CHECK(reduce(ro,ro+n)==expected);
        CHECK(reduce(ro+3,ro+n-1)==expected-ro[0]-ro[1]-ro[2]-ro[n-1]);
    }
}
static void test_shared(void) {
    const char *name="/var/tmp/dbo-data";
    int fd=open(name, O_CREAT|O_TRUNC|O_RDWR, 0600);
    CHECK(fd>=0);
    const size_t sz=128*4096, count=sz/8, at=61*512+7;
    uint64_t *data=malloc(sz);
    CHECK(data);
    uint64_t total=0;
    for (size_t i=0;i<count;i++) {
        data[i]=UINT64_C(0x1249fecd19) * (i+3) ^ (i>>1);
        total+=data[i];
    }
    CHECK(write(fd,data,sz)==(ssize_t)sz);
    int rd=open(name,O_RDONLY);
    CHECK(rd>=0);
    uint64_t *ro=mmap(NULL,sz,PROT_READ,MAP_SHARED,rd,0);
    CHECK(ro!=MAP_FAILED);
    check_file(ro,count,total);
    uint64_t value=UINT64_C(0xfedcba9876543210);
    CHECK(pwrite(fd,&value,8,(off_t)at*8)==8);
    total+=value-data[at];
    CHECK(ro[at]==value);
    check_file(ro,count,total);
    CHECK(munmap(ro,sz)==0);
    ro=mmap(NULL,sz,PROT_READ,MAP_SHARED,rd,0);
    CHECK(ro!=MAP_FAILED);
    check_file(ro,count,total);
    uint64_t *rw=mmap(NULL,sz,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0);
    CHECK(rw!=MAP_FAILED);
    rw[at]=value+77;
    CHECK(ro[at]==value+77);
    check_file(ro,count,total+77);
    rw[at+7] ^= UINT64_C(0x520012);
    total+=rw[at+7]-data[at+7];
    check_file(ro,count,total+77);
    CHECK(munmap(rw,sz)==0);
    CHECK(munmap(ro,sz)==0);
    CHECK(close(rd)==0 && close(fd)==0);
    CHECK(unlink(name)==0);
    free(data);
}
static void test_repeat_fill(void) {
    size_t len=128*4096,n=len/sizeof(uint64_t);
    uint64_t *p=mmap(NULL,len,PROT_READ|PROT_WRITE,MAP_ANONYMOUS|MAP_PRIVATE,-1,0);
    CHECK(p!=MAP_FAILED);
    for (unsigned b=1;b<=20;++b) {
        uint64_t w=UINT64_C(0x0101010101010101)*b;
        fill(p,p+n,w);
        for (size_t i=0;i<n;i++) CHECK(p[i]==w);
    }
    // A child has additional owners. A full overwrite there must not
    // change the parent, even if every child mapping is the same page.
    int status=0;
    pid_t child=fork();
    CHECK(child>=0);
    if (!child) {
        for (size_t j=1;j<8;j++) {
            uint64_t w=UINT64_C(0x0101010101010101)*(27+j);
            fill(p,p+n,w);
            for (size_t k=0;k<n;k++) CHECK(p[k]==w);
        }
        _exit(0);
    }
    CHECK(waitpid(child,&status,0)==child && status==0);
    for (size_t i=0;i<n;i++) CHECK(p[i]==UINT64_C(0x1414141414141414));
    // Narrow the range. At least one old owner remains outside it.
    fill(p+512,p+n-512,UINT64_C(0x3535353535353535));
    for (size_t i=0;i<n;i++)
        CHECK(p[i]==((i<512 || i>=n-512) ? UINT64_C(0x1414141414141414) : UINT64_C(0x3535353535353535)));
    const size_t at=53*512+27;
    uint64_t old=p[at];
    p[at]^=91;
    CHECK(p[at]==(old^91) && p[at+512]==old && p[at-512]==old);
    CHECK(mprotect(p,len,PROT_READ)==0);
    CHECK(mprotect(p,len,PROT_READ|PROT_WRITE)==0);
    p[at+512]^=151;
    CHECK(p[at+512]==(old^151) && p[at+1024]==old && p[at]==(old^91));
    CHECK(munmap(p,len)==0);
}


// Alternate identical neighboring pages with pages that have equal
// 64-bit sums but different contents. Compare each byte after every read.
static void test_read_snapshots(void) {
    const char *path = "/var/tmp/dbo-snapshot";
    const size_t bytes = 16 * 4096, n = bytes / sizeof(uint64_t);
    const size_t at = 1511;
    int wr = open(path, O_CREAT|O_TRUNC|O_RDWR, 0600);
    CHECK(wr >= 0);
    uint64_t *src = malloc(bytes*2);
    uint64_t *dst = mmap(NULL, bytes, PROT_READ|PROT_WRITE, MAP_ANONYMOUS|MAP_PRIVATE, -1, 0);
    CHECK(src && dst != MAP_FAILED);
    for (size_t i=0; i<2*n; i++) {
        uint64_t v = (i/4096) * 7789 + 5;
        src[i] = i%2 ? -v : v;
    }
    CHECK(write(wr, src, bytes*2) == (ssize_t)bytes*2);
    int rd = open(path, O_RDONLY);
    CHECK(rd >= 0);
    memset(dst, 0x55, bytes);
    uint64_t *alias1 = MAP_FAILED, *alias2 = MAP_FAILED;
    for (unsigned round=0; round<42; round++) {
        if (round == 23) {
            alias1=mmap(NULL,bytes,PROT_READ|PROT_WRITE,MAP_SHARED,wr,0);
            alias2=mmap(NULL,bytes,PROT_READ|PROT_WRITE,MAP_SHARED,wr,0);
            CHECK(alias1 != MAP_FAILED && alias2 != MAP_FAILED);
            alias1[at] ^= 21;
            src[at] ^= 21;
            CHECK(alias2[at] == src[at]);
        }
        if (round == 24) CHECK(munmap(alias1,bytes)==0);
        if (round >= 24 && round <= 28) {
            alias2[at]++;
            src[at]++;
        }
        if (round == 29) CHECK(munmap(alias2,bytes)==0);
        if (round == 35) {
            // A second mapping lifetime must revoke a rebuilt snapshot.
            alias2=mmap(NULL,bytes,PROT_READ|PROT_WRITE,MAP_SHARED,wr,0);
            CHECK(alias2!=MAP_FAILED);
            alias2[at] ^= 137;
            src[at] ^= 137;
            CHECK(munmap(alias2,bytes)==0);
        }
        CHECK(lseek(rd, 0, SEEK_SET) == 0);
        for (size_t j=0; j<2; j++) {
            size_t done=0;
            while (done<bytes) {
                ssize_t got=read(rd, (char *)dst+done, bytes-done);
                CHECK(got>0 && (size_t)got<=bytes-done);
                done += (size_t)got;
            }
            uint64_t sum=0;
            for (size_t i=0; i<n; i++) sum+=src[j*n+i];
            CHECK(reduce(dst,dst+n)==sum);
            CHECK(memcmp(dst,src+j*n,bytes)==0);
            CHECK(lseek(rd,0,SEEK_CUR)==(off_t)(bytes*(j+1)));
        }
        dst[at]^=3;
        CHECK(dst[at+512]==src[n+at+512]);
        if (round==10) {
            CHECK(mprotect(dst,bytes,PROT_READ)==0);
            CHECK(mprotect(dst,bytes,PROT_READ|PROT_WRITE)==0);
            dst[at+512]+=115;
        }
        if (round==12) {
            int status;
            pid_t child=fork();
            CHECK(child>=0);
            if (child==0) {
                dst[at+1024]^=0x42;
                CHECK(dst[at+1024]==(src[n+at+1024]^0x42));
                _exit(0);
            }
            CHECK(waitpid(child,&status,0)==child && status==0);
            CHECK(dst[at+1024]==src[n+at+1024]);
        }
        if (round==18) {
            src[n+at]+=23;
            CHECK(pwrite(wr,&src[n+at],8,bytes+8*at)==8);
            CHECK(dst[at]==((src[n+at]-23)^3));
        }
        if (round==21) {
            uint64_t *alias=mmap(NULL,bytes,PROT_READ|PROT_WRITE,MAP_SHARED,wr,0);
            CHECK(alias!=MAP_FAILED);
            alias[at]+=97;
            src[at]+=97;
            CHECK(munmap(alias,bytes)==0);
        }
    }
    CHECK(read(rd,dst,bytes)==0);
    CHECK(pread(rd,dst,bytes,bytes-11)==(ssize_t)bytes);
    CHECK(memcmp(dst,(char *)src+bytes-11,bytes)==0);
    CHECK(close(rd)==0 && close(wr)==0);
    CHECK(unlink(path)==0 && munmap(dst,bytes)==0);
    free(src);
}


// Exercise the snapshot ring with nonuniform page sums, replacements
// exactly 128 pages apart, partial first/last pages and writes after COW.
static void test_window_replacement(void) {
    const char *name="/var/tmp/dbo-window-check";
    enum { page=4096, words=page/8, pages=148, span=16*page };
    const unsigned starts[]={0,16,128,0,122,1,7,126,64,128,0};
    const unsigned sizes[]={16,16,16,16,12,15,4,16,8,16,16};
    int wr=open(name,O_CREAT|O_TRUNC|O_RDWR,0600);
    CHECK(wr>=0);
    uint64_t *src=malloc(pages*page);
    uint64_t *dst=mmap(NULL,span,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    CHECK(src && dst!=MAP_FAILED);
    for (unsigned i=0;i<pages*words;i++)
        src[i]=UINT64_C(0xc69d0f4e032aa289)*(i+3) + (i/words);
    CHECK(write(wr,src,pages*page)==pages*page);
    int rd=open(name,O_RDONLY);
    CHECK(rd>=0);
    memset(dst,0,span);
    for (int k=0;k<8;k++) {
        for (unsigned j=0;j<sizeof(starts)/sizeof(*starts);j++) {
            size_t first=starts[j]*words, n=sizes[j]*words;
            off_t off=starts[j]*page;
            CHECK(lseek(rd,off,SEEK_SET)==off);
            size_t done=0;
            while(done<n*8) {
                ssize_t got=read(rd,(char*)dst+done,n*8-done);
                CHECK(got>0 && (size_t)got<=n*8-done);
                done+=got;
            }
            uint64_t sum=0;
            for (size_t i=0;i<n;i++) sum+=src[first+i];
            CHECK(reduce(dst,dst+n)==sum);
            CHECK(!memcmp(dst,src+first,n*8));
            size_t edge=(k*107+j*1013)%n;
            uint64_t old=dst[edge];
            dst[edge]^=UINT64_C(0x93281efaa43a);
            CHECK(reduce(dst,dst+n)==sum-old+dst[edge]);
            if(j==2 || j==6){
                size_t pos=first+edge;
                src[pos]^=UINT64_C(0x41fb1582b1);
                CHECK(pwrite(wr,src+pos,8,pos*8)==8);
                CHECK(reduce(dst,dst+n)==sum-old+dst[edge]);
            }
        }
    }
    CHECK(munmap(dst,span)==0);
    free(src);
    CHECK(!close(rd) && !close(wr) && !unlink(name));
}

int main(void) {
    test_read_snapshots();
    test_window_replacement();
    test_shared();
    test_repeat_fill();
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
    uint64_t expected=0;
    for (size_t i=0;i<WORDS;i++) {
        p[i]=i*UINT64_C(0x021523a56b17d9b5)+(i>>7);
        expected+=p[i];
    }
    for (int i=0;i<12;i++) CHECK(reduce(p,p+WORDS)==expected);
    CHECK(munmap(base,N+8192)==0);
    puts("DBO-GUEST-PASS");
    return 0;
}
