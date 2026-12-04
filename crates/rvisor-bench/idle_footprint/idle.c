/* One guest executable for native, runsc, rvisor, and Firecracker. */
#include <time.h>
#include <unistd.h>

int main(void) {
    const char ready[] = "idle-probe-ready\n";
    if (write(STDOUT_FILENO, ready, sizeof(ready) - 1) != sizeof(ready) - 1)
        return 1;
    const struct timespec interval = {.tv_sec = 60};
    for (;;) nanosleep(&interval, 0);
}
