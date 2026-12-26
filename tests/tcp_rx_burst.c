/* Local TCP read-ahead must never retire a failed or peeked span. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>
#include <stdio.h>
enum { P = 4096, B = 65536 };
static uint8_t src[B] __attribute__((aligned(P)));
static uint8_t dst[B] __attribute__((aligned(P)));
int main(void) {
    struct sockaddr_in addr={.sin_family=AF_INET,.sin_port=htons(21874),
                             .sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    int ls=socket(AF_INET, SOCK_STREAM, 0), tx=socket(AF_INET, SOCK_STREAM, 0);
    assert(ls>=0 && tx>=0 && !bind(ls,(void *)&addr,sizeof(addr)));
    assert(!listen(ls,1) && !connect(tx,(void *)&addr,sizeof(addr)));
    int rx=accept(ls,NULL,NULL);
    assert(rx>=0 && !close(ls));
    uint8_t *denied=mmap(NULL,2*P,PROT_READ,MAP_ANONYMOUS|MAP_PRIVATE,-1,0);
    assert(denied!=MAP_FAILED);
    for(int loop=0;loop<40;loop++) {
        int m = (int[]){512,1000,1024,1016,884,2048,2039,3972}[loop%8];
        for (int j=0;j<B;j++) src[j]=loop*7+j/251+j*53;
        int total=14*m, pos=0, n=0;
        while(n<total){
            int k=send(tx,src+n,m,MSG_NOSIGNAL);
            assert(k>0);n+=k;
        }
        assert(recv(rx,dst,m,0)==m);
        assert(recv(rx,dst+m,m,MSG_DONTWAIT)==m);
        assert(recv(rx,denied,m,0)==-1 && errno==EFAULT);
        for(int i=0;i<2;i++) {
            assert(recv(rx,dst+2*m,m,MSG_PEEK)==m);
            assert(!memcmp(dst+2*m,src+2*m,m));
        }
        assert(recv(rx,dst+2*m,m,0)==m);
        assert(recv(rx,dst+3*m,m,0)==m);
        assert(recv(rx,dst+4*m,m,MSG_PEEK|MSG_DONTWAIT)==m);
        assert(!memcmp(src,dst,5*m));
        pos=4*m;
        while(pos<n){
            int r=recv(rx,dst+pos,m,MSG_DONTWAIT);
            assert(r>0);pos+=r;
        }
        assert(pos==n && !memcmp(src,dst,n));
        assert(recv(rx,dst,1,MSG_DONTWAIT)==-1 && errno==EAGAIN);
    }
    assert(!shutdown(tx,SHUT_WR));
    assert(recv(rx,dst,1000,0)==0);
    assert(!munmap(denied,2*P) && !close(tx) && !close(rx));
    puts("PASS 40 TCP receive bursts including rollback, short spans and peek");
    return 0;
}
