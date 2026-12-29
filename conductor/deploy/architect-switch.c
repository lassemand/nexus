/*
 * conductor-architect-switch: runs one architect session as the architect uid.
 *
 * Like conductor-review-switch, for another uid: it carries cap_setuid and
 * cap_setgid (set in the image, infra/Dockerfile.conductor), is root:agent
 * 0750, checks its real uid, and can do exactly one thing: become uid/gid 1002
 * and exec /usr/local/bin/conductor-architect-session with a clean
 * environment.
 *
 *   conductor-architect-switch --probe
 *   conductor-architect-switch <job> <timeout-secs> <max-turns> <model>
 *
 * The job is a folder name under the compiled-in jobs folder. Every argument
 * is checked against a fixed character set; no shell is involved. No GitHub
 * credential and no other secret of conductor's is passed on: only what Claude
 * Code and the Linear MCP server need.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <grp.h>
#include <linux/capability.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef AGENT_UID
#define AGENT_UID 1000
#endif
#ifndef ARCHITECT_UID
#define ARCHITECT_UID 1002
#endif
#ifndef ARCHITECT_HOME
#define ARCHITECT_HOME "/data/architect/home"
#endif
#ifndef ARCHITECT_JOBS
#define ARCHITECT_JOBS "/data/architect/jobs"
#endif
#ifndef ARCHITECT_AGENT_DIR
#define ARCHITECT_AGENT_DIR "/etc/conductor/agents"
#endif
#ifndef SESSION_PROGRAM
#define SESSION_PROGRAM "/usr/local/bin/conductor-architect-session"
#endif

static const char *const PASS[] = {
    "LANG", "LC_ALL", "TZ", "ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN", "DISABLE_AUTOUPDATER", "LINEAR_API_KEY",
};

static void fail(const char *what) {
    fprintf(stderr, "conductor-architect-switch: %s: %s\n", what, strerror(errno));
    exit(111);
}

static void drop_all_capabilities(void) {
    struct __user_cap_header_struct header = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct data[2];
    memset(data, 0, sizeof data);
    if (syscall(SYS_capset, &header, data) != 0) fail("capset");
    prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
}

static int only(const char *s, size_t min, size_t max, const char *set) {
    size_t len = strlen(s);
    return len >= min && len <= max && strspn(s, set) == len;
}

#define LOWER "abcdefghijklmnopqrstuvwxyz"
#define DIGITS "0123456789"

static int valid_args(int argc, char **argv) {
    if (argc == 2) return strcmp(argv[1], "--probe") == 0;
    if (argc != 5) return 0;
    return only(argv[1], 1, 63, LOWER DIGITS "-") && argv[1][0] != '-' &&
           only(argv[2], 1, 6, DIGITS) && only(argv[3], 1, 4, DIGITS) &&
           only(argv[4], 0, 100, LOWER DIGITS ".-[]") && argv[4][0] != '-';
}

int main(int argc, char **argv) {
    if (getuid() != AGENT_UID || geteuid() != AGENT_UID) {
        fprintf(stderr, "conductor-architect-switch: only uid %d may run this\n", AGENT_UID);
        return 111;
    }
    if (!valid_args(argc, argv)) {
        fprintf(stderr, "conductor-architect-switch: invalid arguments\n");
        return 111;
    }

    char *env[32];
    size_t n = 0;
    static char home[] = "HOME=" ARCHITECT_HOME;
    static char jobs[] = "CONDUCTOR_ARCHITECT_JOBS=" ARCHITECT_JOBS;
    static char agents[] = "CONDUCTOR_AGENT_DIR=" ARCHITECT_AGENT_DIR;
    static char path[] = "PATH=/usr/local/bin:/usr/bin:/bin";
    static char user[] = "USER=architect";
    static char logname[] = "LOGNAME=architect";
    static char shell[] = "SHELL=/bin/bash";
    env[n++] = home;
    env[n++] = jobs;
    env[n++] = agents;
    env[n++] = path;
    env[n++] = user;
    env[n++] = logname;
    env[n++] = shell;
    for (size_t i = 0; i < sizeof PASS / sizeof PASS[0] && n < 31; i++) {
        const char *value = getenv(PASS[i]);
        if (value == NULL) continue;
        size_t len = strlen(PASS[i]) + strlen(value) + 2;
        char *entry = malloc(len);
        if (entry == NULL) fail("malloc");
        snprintf(entry, len, "%s=%s", PASS[i], value);
        env[n++] = entry;
    }
    env[n] = NULL;

    if (setgroups(0, NULL) != 0) fail("setgroups");
    if (setresgid(ARCHITECT_UID, ARCHITECT_UID, ARCHITECT_UID) != 0) fail("setresgid");
    if (setresuid(ARCHITECT_UID, ARCHITECT_UID, ARCHITECT_UID) != 0) fail("setresuid");
    drop_all_capabilities();
    if (getuid() != ARCHITECT_UID || geteuid() != ARCHITECT_UID || getgid() != ARCHITECT_UID) {
        fprintf(stderr, "conductor-architect-switch: the switch did not take effect\n");
        return 111;
    }
    if (setuid(0) == 0) {
        fprintf(stderr, "conductor-architect-switch: regained root after the switch\n");
        return 111;
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) fail("no_new_privs");
    umask(077);

    char *args[6];
    args[0] = (char *)SESSION_PROGRAM;
    for (int i = 1; i < argc; i++) args[i] = argv[i];
    args[argc] = NULL;
    execve(SESSION_PROGRAM, args, env);
    fail("exec " SESSION_PROGRAM);
    return 111;
}
