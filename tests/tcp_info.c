#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/tcp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static void check(int ok, const char *label) {
    if (!ok) {
        printf("PROBE FAIL %s errno=%d\n", label, errno);
        exit(1);
    }
}

static void check_non_tcp(int domain, int type, int set_errno) {
    int fd = socket(domain, type, 0);
    check(fd >= 0, "open non-TCP socket");
    int value = 0;
    socklen_t len = sizeof(value);
    check(syscall(SYS_getsockopt, fd, IPPROTO_TCP, TCP_INFO, &value, &len) < 0 &&
          errno == EOPNOTSUPP, "read TCP_INFO on non-TCP socket");
    check(syscall(SYS_setsockopt, fd, IPPROTO_TCP, TCP_INFO, &value, sizeof(value)) < 0 &&
          errno == set_errno, "set TCP_INFO on non-TCP socket");
    close(fd);
}

static struct tcp_info info(int fd, int expected_state) {
    unsigned char buf[257];
    socklen_t len = 255;
    memset(buf, 0xa5, sizeof(buf));
    check(getsockopt(fd, IPPROTO_TCP, TCP_INFO, buf+1, &len) == 0, "get TCP_INFO");
    printf("PROBE state=%u len=%u expected=%d\n", buf[1], len, expected_state);
    check(len >= 104 && len <= 255 && buf[0] == 0xa5 && buf[len+1] == 0xa5,
          "full and unaligned buffer bounds");
    struct tcp_info t = {0};
    memcpy(&t, buf+1, sizeof(t) < len ? sizeof(t) : len);
    check(t.tcpi_state == expected_state, "socket state");
    if (expected_state == TCP_ESTABLISHED)
        check(t.tcpi_rto > 0, "retransmission timeout");
    return t;
}

int main(int argc, char **argv) {
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    check(listener >= 0, "socket");
    info(listener, TCP_CLOSE);
    unsigned char shortbuf[] = {0xa5,0xa5,0xa5};
    socklen_t len = 1;
    check(!getsockopt(listener, IPPROTO_TCP, TCP_INFO, shortbuf+1, &len) &&
          len == 1 && shortbuf[0] == 0xa5 && shortbuf[1] == TCP_CLOSE &&
          shortbuf[2] == 0xa5, "truncated buffer");
    len = 0;
    check(!getsockopt(listener, IPPROTO_TCP, TCP_INFO, NULL, &len) && len == 0,
          "empty buffer");
    union { socklen_t len; unsigned char bytes[8]; } overlap = { .len = 1 };
    check(!syscall(SYS_getsockopt, listener, IPPROTO_TCP, TCP_INFO, overlap.bytes, &overlap.len) &&
          overlap.bytes[0] == TCP_CLOSE, "overlapping length and result");
    check(getsockopt(listener, IPPROTO_TCP, TCP_INFO, shortbuf, NULL) < 0 && errno == EFAULT,
          "bad length address");
    len = 1;
    check(getsockopt(listener, IPPROTO_TCP, TCP_INFO, NULL, &len) < 0 && errno == EFAULT,
          "bad output address");
    len = (socklen_t)-1;
    check(getsockopt(listener, IPPROTO_TCP, TCP_INFO, shortbuf, &len) < 0 && errno == EINVAL,
          "negative length");
    int value = 0;
    check(syscall(SYS_setsockopt, listener, IPPROTO_TCP, TCP_INFO, &value, sizeof(value)) < 0 &&
          errno == ENOPROTOOPT, "read-only TCP option");
    check_non_tcp(AF_INET, SOCK_DGRAM, ENOPROTOOPT);
    check_non_tcp(AF_UNIX, SOCK_STREAM, EOPNOTSUPP);
    check_non_tcp(AF_UNIX, SOCK_DGRAM, EOPNOTSUPP);
    puts("PASS TCP_INFO TCP/UDP/Unix option errors");
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(17113) };
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    check(!bind(listener, (void *)&a, sizeof(a)) && !listen(listener, 4), "local listener");
    info(listener, TCP_LISTEN);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    check(!connect(client, (void *)&a, sizeof(a)), "local connect");
    int peer = accept(listener, NULL, NULL);
    check(peer >= 0, "local accept");
    char byte;
    check(write(client, "x", 1) == 1 && read(peer, &byte, 1) == 1 && byte == 'x', "loopback");
    struct tcp_info t = info(client, TCP_ESTABLISHED);
    int mss = 0;
    len = sizeof(mss);
    check(!getsockopt(client, IPPROTO_TCP, TCP_MAXSEG, &mss, &len) &&
          mss > 0 && t.tcpi_snd_mss == (unsigned)mss && !t.tcpi_total_retrans, "MSS and clean stream");
    info(peer, TCP_ESTABLISHED);
    close(peer); close(client); close(listener);
    puts("PASS TCP_INFO ABI clean loopback");

    // Optional isolated QEMU fixture with delayed delivery and a one-byte echo.
    if (argc == 1)
        return 0;
    check(argc == 2 && !strcmp(argv[1], "--delayed-external"), "arguments");
    int out = socket(AF_INET, SOCK_STREAM, 0);
    inet_pton(AF_INET, "10.0.2.100", &a.sin_addr);
    a.sin_port = htons(16109);
    check(!connect(out, (void *)&a, sizeof(a)), "delayed external connect");
    unsigned before = info(out, TCP_ESTABLISHED).tcpi_total_retrans;
    check(write(out, "a", 1) == 1 && read(out, &byte, 1) == 1 && byte == 'a', "delayed external echo");
    unsigned after = info(out, TCP_ESTABLISHED).tcpi_total_retrans;
    printf("PROBE retrans before=%u after=%u\n", before, after);
    check(after >= before && after > 0, "retransmission counter");
    close(out);
    int fresh = socket(AF_INET, SOCK_STREAM, 0);
    check(info(fresh, TCP_CLOSE).tcpi_total_retrans == 0, "fresh connection counters");
    close(fresh);
    puts("PASS delayed TCP retransmission statistics");
    return 0;
}
