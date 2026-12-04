#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/select.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t delivered;

static void handle_signal(int signo)
{
    delivered = signo;
}

static void check(int ok, const char *operation)
{
    if (!ok) {
        perror(operation);
        exit(1);
    }
}

static void wait_for_signal(const sigset_t *temporary)
{
    struct timespec timeout = { .tv_sec = 2 };
    sigset_t current;
    delivered = 0;
    int rc = pselect(0, NULL, NULL, NULL, &timeout, temporary);
    check(rc == -1 && errno == EINTR && delivered == SIGUSR1, "pselect delivery");
    check(sigprocmask(SIG_SETMASK, NULL, &current) == 0, "query mask");
    check(sigismember(&current, SIGUSR1) == 1, "original mask after sigreturn");
}

int main(void)
{
    struct sigaction action = { .sa_handler = handle_signal };
    sigemptyset(&action.sa_mask);
    check(sigaction(SIGUSR1, &action, NULL) == 0, "sigaction");

    sigset_t blocked, original, temporary;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    check(sigprocmask(SIG_BLOCK, &blocked, &original) == 0, "block SIGUSR1");
    temporary = original;
    sigdelset(&temporary, SIGUSR1);

    // A signal already pending when the temporary mask takes effect.
    check(kill(getpid(), SIGUSR1) == 0, "queue SIGUSR1");
    wait_for_signal(&temporary);

    // A signal arriving after the calling task has started its wait.
    pid_t parent = getpid();
    pid_t child = fork();
    check(child >= 0, "fork");
    if (child == 0) {
        usleep(30000);
        _exit(kill(parent, SIGUSR1) == 0 ? 0 : 1);
    }
    wait_for_signal(&temporary);
    int status;
    check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "waitpid");

    check(sigprocmask(SIG_SETMASK, &original, NULL) == 0, "restore mask");
    puts("PASS pselect pending and asynchronous signal masks");
    return 0;
}
