#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

enum { N = 35*4096 };
static unsigned char input[N], output[N];
int main(void) {
    const char *path = "/tmp/stream-file", *alias = "/tmp/stream-link";
    mkdir("/tmp", 0777);
    unlink(path);
    unlink(alias);
    int f = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    assert(f >= 0);
    for (int i=0; i<N; ++i) input[i] = (i*7 + i/4096) & 255;
    for (int i=0; i<N; i+=4096) {
        struct iovec v[] = {{input+i, 1023}, {input+i+1023, 3073}};
        assert(writev(f, v, 2) == 4096);
    }
    struct stat st;
    assert(fstat(f, &st) == 0 && st.st_size == N);
    assert(link(path, alias) == 0);
    assert(close(f) == 0);
    int g = open(alias, O_RDWR);
    int h = open(path, O_RDWR | O_APPEND);
    assert(g >= 0 && h >= 0);
    int copy = dup(g);
    assert(copy >= 0 && unlink(path) == 0 && unlink(alias) == 0);
    memset(output, 0xaa, sizeof output);
    assert(read(g, output, 256) == 256);
    for (int i=256; i<N; ) {
        int n = N-i < 8192 ? N-i : 8192;
        assert(read(copy, output+i, n) == n);
        i += n;
    }
    assert(!memcmp(input,output,N) && read(g,output,100)==0);
    assert(write(h,input,100)==100 && lseek(h,0,SEEK_CUR)==N+100);
    unsigned char *p = mmap(NULL, N, PROT_READ|PROT_WRITE, MAP_SHARED, g, 0);
    assert(p != MAP_FAILED && !memcmp(p,input,N));
    p[4098] = 42;
    assert(pread(g,output,10,4096)==10 && output[2]==42);
    assert(pwrite(g,"hello",5,65534)==5 && !memcmp(p+65534,"hello",5));
    assert(!munmap(p,N));
    assert(!ftruncate(g,11) && !ftruncate(g,N));
    assert(pread(g,output,4096,0)==4096 && !memcmp(input,output,11));
    for(int i=11;i<4096;++i) assert(!output[i]);
    assert(!fsync(g) && !close(g) && !close(copy) && !close(h));
    f = open(path,O_RDWR|O_CREAT|O_TRUNC,0600);
    assert(f>=0 && write(f,input,4096)==4096);
    unsigned char *bad = mmap(NULL,8192,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    assert(bad != MAP_FAILED && !mprotect(bad+4096,4096,PROT_NONE));
    memset(bad,1,4096);
    assert(write(f,bad+4080,32) == -1 && errno==EFAULT);
    assert(lseek(f,0,SEEK_CUR)==4096 && !fstat(f,&st) && st.st_size==4096);
    /* Nonadjacent spans, a chunk boundary inside a span, and a
       failed second span must all preserve the shared file cursor. */
    int other = dup(f);
    assert(other >= 0);
    for (int i = 0; i < 24; ++i) {
        size_t a = i % 2 ? 17 : 1024, b = 1025 - a;
        struct iovec parts[] = {{input + 4000, a}, {input + 91, b}};
        long off = 4096 + i * 1025;
        assert(writev(other, parts, 2) == 1025);
        assert(lseek(f, 0, SEEK_CUR) == off + 1025);
        assert(pread(f, output, 1025, off) == 1025);
        assert(!memcmp(output, input + 4000, a));
        assert(!memcmp(output + a, input + 91, b));
    }
    long before = lseek(f, 0, SEEK_CUR);
    struct iovec fail[] = {{input, 19}, {bad + 4096, 1}};
    ssize_t rc = writev(other, fail, 2);
    assert(rc == 19 || (rc == -1 && errno == EFAULT));
    long after = before + (rc > 0 ? rc : 0);
    assert(lseek(f, 0, SEEK_CUR) == after && fstat(f, &st) == 0 && st.st_size == after);
    assert(write(f, "ok", 2) == 2 && pread(other, output, 2, after) == 2);
    assert(!memcmp(output, "ok", 2) && close(other) == 0);
    assert(!munmap(bad,8192));
    assert(pwrite(f,"end",3,N)==3);
    assert(pread(f,output,4096,N-4096)==4096);
    for(int i=0;i<4096;++i) assert(output[i]==0);
    assert(!close(f) && !unlink(path));
    puts("PASS direct tmpfs");
}
