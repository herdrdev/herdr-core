// Preloaded into a test's core: while $HC_TEST_SLOW_CWD/stall exists, reading the folder of a
// program in $HC_TEST_SLOW_CWD/slow takes 10 s, as on a network mount that stopped answering.
#include <fcntl.h>
#include <libproc.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// For the core alone: with SIP off, as on CI, Apple's own programs would try to load this too and
// fail, being built for another architecture (arm64e).
__attribute__((constructor)) static void only_here(void) { unsetenv("DYLD_INSERT_LIBRARIES"); }

static int slow_pidinfo(int pid, int flavor, uint64_t arg, void *buffer, int size) {
    int got = proc_pidinfo(pid, flavor, arg, buffer, size);
    const char *root = getenv("HC_TEST_SLOW_CWD");
    if (flavor != PROC_PIDVNODEPATHINFO || got != size || !root) return got;
    char path[1024];
    snprintf(path, sizeof(path), "%s/slow", root);
    if (strcmp(((struct proc_vnodepathinfo *)buffer)->pvi_cdir.vip_path, path) != 0) return got;
    for (int i = 0; i < 1000; i++) {
        snprintf(path, sizeof(path), "%s/stall", root);
        if (access(path, F_OK) != 0) break;
        snprintf(path, sizeof(path), "%s/stalled", root);
        close(open(path, O_CREAT | O_WRONLY, 0644));
        usleep(10000);
    }
    return got;
}

__attribute__((used, section("__DATA,__interpose"))) static struct {
    const void *replacement, *original;
} interpose = {slow_pidinfo, proc_pidinfo};
