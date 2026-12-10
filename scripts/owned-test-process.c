// Linux checkout test supervisor. Its stdin is the launcher's private control pipe.
// Keep the session leader waitable until cleanup, including after natural exit:
// its PID, and therefore its private process group ID, cannot be recycled.
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>
#include <fcntl.h>

static int signal_owned(pid_t child, int sig) {
    siginfo_t info = {0};
    if (waitid(P_PID, child, &info, WEXITED | WNOHANG | WNOWAIT) < 0 ||
        getsid(child) != child || getpgid(child) != child) {
        fputs("Unconfirmed test session identity; cleanup refused\n", stderr);
        return -1;
    }
    return kill(-child, sig);
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    // Some calling shells ignore SIGCHLD. Retain the child's wait status.
    if (signal(SIGCHLD, SIG_DFL) == SIG_ERR) return 1;
    pid_t launcher = getppid();
    int ready[2];
    if (pipe2(ready, O_CLOEXEC) < 0) return 1;
    pid_t child = fork();
    if (child < 0) return 1;
    if (!child) {
        close(ready[0]);
        int input = open("/dev/null", O_RDONLY);
        if (input < 0 || dup2(input, STDIN_FILENO) < 0 || setsid() < 0) _exit(125);
        close(input);
        if (write(ready[1], "1", 1) != 1) _exit(125);
        close(ready[1]);
        execvp(argv[1], argv + 1);
        perror("launch test command");
        _exit(127);
    }
    // The launcher handles terminal signals. Keep supervising the child until
    // the control pipe closes or the original launcher disappears.
    signal(SIGINT, SIG_IGN);
    signal(SIGHUP, SIG_IGN);
    signal(SIGTERM, SIG_IGN);
    close(ready[1]);
    char byte;
    if (read(ready[0], &byte, 1) != 1) return 125;
    close(ready[0]);
    struct pollfd control = { .fd = STDIN_FILENO, .events = POLLIN };
    for (;;) {
        siginfo_t info = {0};
        if (waitid(P_PID, child, &info, WEXITED | WNOHANG | WNOWAIT) < 0) return 125;
        if (info.si_pid == child || getppid() != launcher) break;
        int available = poll(&control, 1, 100);
        if (available < 0 && errno == EINTR) continue;
        if (available < 0) return 125;
        if (available > 0) break;
    }
    if (signal_owned(child, SIGTERM) < 0) return 125;
    // Descendants may still be shutting down after the leader exited.
    sleep(2);
    if (signal_owned(child, SIGKILL) < 0) return 125;
    int status;
    if (waitpid(child, &status, 0) != child) return 125;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
