#include <arpa/inet.h>
#include <assert.h>
#include <stdlib.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static unsigned char value(size_t at) { return (unsigned char)(at * 17 + at / 257); }

// Exercise the opposite direction with aligned reads and a non-MSS-sized
// write. Check bytes across window boundaries without assuming read lengths.
static void reverse_stream(int fd, int writer) {
    const size_t chunk = 128 * 1024, total = 6 * chunk + 37;
    unsigned char *buf = malloc(chunk);
    assert(buf);
    for (size_t pos = 0; pos < total;) {
        size_t len = total - pos < chunk ? total - pos : chunk;
        if (writer) {
            for (size_t i = 0; i < len; i++)
                buf[i] = value(pos + i);
        }
        ssize_t n = writer ? write(fd, buf, len) : read(fd, buf, len);
        assert(n > 0);
        if (!writer) {
            for (ssize_t i = 0; i < n; i++)
                assert(buf[i] == value(pos + i));
        }
        pos += n;
    }
    free(buf);
}

int main(void) {
    const size_t chunk=65536, total=16*chunk;
    struct sockaddr_in addr={.sin_family=AF_INET,.sin_port=htons(21337),
        .sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    int ls=socket(AF_INET,SOCK_STREAM,0);
    assert(ls>=0 && !bind(ls,(void *)&addr,sizeof(addr)) && !listen(ls,1));
    pid_t child=fork();assert(child>=0);
    if (!child) {
        int fd=socket(AF_INET,SOCK_STREAM,0);close(ls);
        assert(fd>=0 && !connect(fd,(void *)&addr,sizeof(addr)));
        reverse_stream(fd, 0);
        unsigned char *buf=malloc(chunk+8);assert(buf);
        for (size_t pos=0;pos<total;) {
            size_t len=chunk-pos%chunk, off=(pos/chunk)%8;
            for(size_t j=0;j<len;j++)buf[off+j]=value(pos+j);
            ssize_t sent=write(fd,buf+off,len);assert(sent>0);pos+=sent;
        }
        assert(!shutdown(fd,SHUT_WR));free(buf);close(fd);_exit(0);
    }
    int fd=accept(ls,NULL,NULL);assert(fd>=0);
    reverse_stream(fd, 1);
    unsigned char *buf=malloc(chunk+8);assert(buf);
    size_t calls=0;
    for(size_t pos=0;pos<total;calls++) {
        unsigned char *dst=buf+(calls%8);
        size_t cap=calls%4==0 ? 73 : chunk;
        ssize_t peek=recv(fd,dst,cap,MSG_PEEK);assert(peek>0);
        for(ssize_t j=0;j<peek;j++)assert(dst[j]==value(pos+j));
        struct iovec iov={dst,cap};
        ssize_t got=calls%3==0 ? readv(fd,&iov,1) : read(fd,dst,cap);
        assert(got>0);
        for(ssize_t j=0;j<got;j++)assert(dst[j]==value(pos+j));
        pos+=got;
    }
    assert(read(fd,buf,1)==0);
    int status;assert(waitpid(child,&status,0)==child && status==0);
    free(buf);close(fd);close(ls);
    return 0;
}
