// A local accept followed by an empty queue must still honor the usual
// blocking mode, signal cancellation, and FIFO order for queued clients.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t fired;
static struct sockaddr_in address;

static void handler(int sig) { fired = sig; }

static int dial(unsigned char marker)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    assert(fd >= 0 && !connect(fd, (void *)&address, sizeof address));
    assert(write(fd, &marker, 1) == 1);
    return fd;
}

static void consume(int listener, int expected)
{
    int fd = accept(listener, NULL, NULL);
    unsigned char marker = 0;
    assert(fd >= 0 && read(fd, &marker, 1) == 1 && marker == expected);
    assert(!close(fd));
}

int main(void)
{
    int ls = socket(AF_INET, SOCK_STREAM, 0);
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_ANY);
    socklen_t len = sizeof address;
    assert(ls >= 0 && !bind(ls, (void *)&address, len));
    assert(!getsockname(ls, (void *)&address, &len) && !listen(ls, 8));
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int a = dial(1), b = dial(2);
    consume(ls, 1);
    consume(ls, 2);
    assert(!close(a) && !close(b));
    int old = fcntl(ls, F_GETFL);
    assert(old >= 0 && !fcntl(ls, F_SETFL, old | O_NONBLOCK));
    assert(accept(ls, NULL, NULL) < 0 && errno == EAGAIN);
    assert(!fcntl(ls, F_SETFL, old));

    struct sigaction action = { .sa_handler = handler };
    sigemptyset(&action.sa_mask);
    assert(!sigaction(SIGALRM, &action, NULL));
    struct itimerval timer = { .it_value.tv_usec = 25000 };
    assert(!setitimer(ITIMER_REAL, &timer, NULL));
    assert(accept(ls, NULL, NULL) < 0 && errno == EINTR);
    assert(fired == SIGALRM);

    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        close(ls);
        for (int i = 3; i < 35; ++i) {
            int fd = dial(i);
            unsigned char c;
            assert(read(fd, &c, 1) == 0);
            assert(!close(fd));
        }
        _exit(0);
    }
    for (int i = 3; i < 35; ++i) consume(ls, i);
    int status = -1;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    assert(!close(ls));
    return 0;
}
