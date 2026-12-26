/* Aligned and odd-sized file transfers, including replay after a bad mapping. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
enum { P = 4096, N = 4*P };
static unsigned char model[N], data[P*4] __attribute__((aligned(P)));
static int fail(int op) { return op == -1 && errno==EFAULT; }
int main(void) {
    char path[]="/var/tmp/blk-XXXXXX";
    int fd=mkstemp(path);
    assert(fd>=0);
    for (int i=0;i<N;i++) model[i]=(i*79+i/13);
    memcpy(data,model,N);
    for(int i=0;i<N;i+=P) assert(write(fd,data+i,P)==P);
    for (int n=256;n<=P;n+=256) {
        int pos=P*2+P-n;
        for(int d=0;d<4;d++){
            unsigned char *u=data+P+d;
            for(int i=0;i<n;i++)u[i]=(i+d*33+n/3);
            assert(pwrite(fd,u,n,pos)==n);
            memcpy(model+pos,u,n);
            u[-1]=u[n]=73;
            memset(u,0,n);
            assert(pread(fd,u,n,pos)==n);
            assert(!memcmp(u,model+pos,n) && u[-1]==73 && u[n]==73);
            assert(lseek(fd,pos,SEEK_SET)==pos);
            assert(write(fd,u,n)==n);
            assert(lseek(fd,0,SEEK_CUR)==pos+n);
            assert(lseek(fd,pos,SEEK_SET)==pos);
            assert(read(fd,u,n)==n && !memcmp(u,model+pos,n));
        }
    }
    assert(lseek(fd,0,SEEK_CUR)==3*P);
    unsigned char *m=mmap(0,2*P,PROT_NONE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    assert(m!=MAP_FAILED);
    assert(lseek(fd,0,SEEK_SET)==0);
    assert(read(fd,data,P)==P);
    assert(fail(read(fd,m,P)));
    assert(lseek(fd,0,SEEK_CUR)==P);
    assert(pwrite(fd,data,P,0)==P);
    assert(fail(pwrite(fd,m,P,P)));
    assert(!mprotect(m,P,PROT_READ|PROT_WRITE));
    assert(pread(fd,data,P,0)==P);
    assert(pread(fd,m,P,P)==P && !memcmp(m,model+P,P));
    assert(!mprotect(m,P,PROT_READ));
    assert(pread(fd,data,P,0)==P);
    assert(fail(pread(fd,m,P,P)));
    assert(!munmap(m,2*P));
    assert(pread(fd,data,P,N-256)==256);
    assert(pread(fd,data,P,N)==0);
    assert(lseek(fd,0,SEEK_SET)==0);
    assert(read(fd,data,N)==N && !memcmp(data,model,N));
    assert(close(fd)==0);
    assert(unlink(path)==0);
    puts("PASS file block copy, cursors, odd alignment, COW and page faults");
    return 0;
}
