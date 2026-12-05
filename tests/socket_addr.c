#include <arpa/inet.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void check(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "socket_addr: %s (errno %d)\n", what, errno);
        exit(1);
    }
}

/* Starry decodes the bind address before looking up the descriptor.
 * EBADF therefore distinguishes a valid encoding from a parser error. */
static void expect_error(const void *addr, socklen_t len, int error) {
    errno = 0;
    if (bind(-1, addr, len) != -1 || errno != error) {
        fprintf(stderr, "socket_addr: len %u expected %d, got %d\n",
                (unsigned)len, error, errno);
        exit(1);
    }
}

int main(void) {
    struct sockaddr_in v4 = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    struct sockaddr_in6 v6 = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
    expect_error(&v6, sizeof(v6), EBADF);
    expect_error(&v6, sizeof(v4), EINVAL);
    expect_error(&v4, sizeof(v4) - 1, EINVAL);

    long page = sysconf(_SC_PAGESIZE);
    check(page > 0, "page size");
    char *buf = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(buf != MAP_FAILED, "map");
    char *edge = buf + page - 4;
    memcpy(edge, &v4, sizeof(v4));
    expect_error(edge, sizeof(v4), EBADF);
    check(!munmap(buf + page, page), "unmap second page");
    expect_error(edge, sizeof(v4), EFAULT);
    expect_error(edge, sizeof(v6), EINVAL);
    sa_family_t other = AF_UNSPEC;
    memcpy(edge, &other, sizeof(other));
    expect_error(edge, sizeof(v4), EAFNOSUPPORT);
    expect_error(buf + page, 1, EINVAL);
    memcpy(buf + 2, &v4, sizeof(v4));
    expect_error(buf + 2, sizeof(v4), EFAULT);
    check(!munmap(buf, page), "unmap first page");

    struct sockaddr_un local = {.sun_family = AF_UNIX, .sun_path = "\0sockaddr-check"};
    int unix_fd = socket(AF_UNIX, SOCK_DGRAM, 0);
    check(unix_fd >= 0 && !bind(unix_fd, (void *)&local, sizeof(v4)), "IP-sized Unix address");
    close(unix_fd);

    int rx = socket(AF_INET, SOCK_DGRAM, 0), tx = socket(AF_INET, SOCK_DGRAM, 0);
    socklen_t len = sizeof(v4);
    check(rx >= 0 && tx >= 0 && !bind(rx, (void *)&v4, len), "UDP bind");
    check(!getsockname(rx, (void *)&v4, &len), "UDP address");
    check(sendto(tx, "a", 1, 0, (void *)&v4, len) == 1, "UDP sendto");
    unsigned char peer[2] = {0, 0xa5};
    char byte = 0;
    len = 1;
    check(recvfrom(rx, &byte, 1, 0, (void *)peer, &len) == 1 && byte == 'a' &&
          peer[1] == 0xa5 && len == sizeof(v4), "truncated UDP source address");
    close(rx);
    close(tx);
    puts("SOCKET-ADDR-PASS");
    return 0;
}
