/* Preloaded only into the disposable GitHub worktree fixture's release CLI. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <limits.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const char quarantine_prefix[] = "/.fsgc-quarantine-";
static bool intent_directory_synced;
static bool authorization_synced;

static const char *relative_fd_path(int fd, char path[PATH_MAX])
{
    const char *scope = getenv("FSGC_TEST_SCOPE");
    if (!scope)
        return NULL;
    char fd_path[64];
    snprintf(fd_path, sizeof(fd_path), "/proc/self/fd/%d", fd);
    ssize_t length = readlink(fd_path, path, PATH_MAX - 1);
    if (length < 0)
        return NULL;
    path[length] = '\0';
    size_t prefix = strlen(scope);
    if (strncmp(path, scope, prefix) || (path[prefix] && path[prefix] != '/'))
        return NULL;
    return path + prefix;
}

static void crash(void)
{
    kill(getpid(), SIGKILL);
    _exit(125);
}

ssize_t write(int fd, const void *buf, size_t count)
{
    ssize_t (*real_write)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    const char *phase = getenv("FSGC_TEST_CRASH");
    if (phase && (!strcmp(phase, "empty-intent") || !strcmp(phase, "short-intent"))) {
        char path[PATH_MAX];
        const char *relative = relative_fd_path(fd, path);
        if (relative && !strncmp(relative, quarantine_prefix, sizeof(quarantine_prefix) - 1)) {
            const char *name = strchr(relative + 1, '/');
            if (name && !strcmp(name, "/intent")) {
                if (!strcmp(phase, "short-intent")) {
                    if (count <= 5 || real_write(fd, buf, 5) != 5)
                        _exit(125);
                }
                crash();
            }
        }
    }
    return real_write(fd, buf, count);
}

int fsync(int fd)
{
    int (*real_fsync)(int) = dlsym(RTLD_NEXT, "fsync");
    int result = real_fsync(fd);
    if (result != 0)
        return result;
    const char *phase = getenv("FSGC_TEST_CRASH");
    char path[PATH_MAX];
    const char *relative = relative_fd_path(fd, path);
    if (!phase || !relative)
        return result;

    if (!strncmp(relative, quarantine_prefix, sizeof(quarantine_prefix) - 1) && !strchr(relative + 1, '/')) {
        if (faccessat(fd, "intent", F_OK, 0) == 0)
            intent_directory_synced = true;
        if (faccessat(fd, "authorized", F_OK, 0) == 0) {
            authorization_synced = true;
            if (!strcmp(phase, "authorized"))
                crash();
        }
    }
    if (!*relative && intent_directory_synced && !strcmp(phase, "durable-intent"))
        crash();
    if (authorization_synced && !strcmp(relative, "/main/.git")
        && !strcmp(phase, "removed"))
        crash();
    return result;
}
