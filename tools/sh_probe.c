/* Guest acceptance for the real musl pagh-sh, not a replacement spawn path.
 * The freestanding supervisor uses clone(SIGCHLD, 0) to exec the shell under
 * test without depending on the separate fork(2) PR.
 * Its child does raw dup2/close/execve/_exit, with no allocator or libc locks.
 */
typedef long i64;

static i64 sc(i64 nr, i64 a, i64 b, i64 c, i64 d) {
    register i64 r10 __asm__("r10") = d;
    i64 result;
    __asm__ volatile("syscall" : "=a"(result)
                     : "a"(nr), "D"(a), "S"(b), "d"(c), "r"(r10)
                     : "rcx", "r11", "memory");
    return result;
}

static i64 length(const char *s) {
    i64 n = 0;
    while (s[n]) ++n;
    return n;
}

static int equal(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}

static void put(const char *s) {
    i64 left = length(s);
    while (left) {
        i64 n = sc(1, 1, (i64)s, left, 0);
        if (n == -4) continue;
        if (n <= 0) return;
        s += n;
        left -= n;
    }
}

static char *append(char *out, const char *s) {
    while (*s) *out++ = *s++;
    return out;
}

static char *number(char *out, unsigned n) {
    char buf[24];
    int i = 23;
    buf[i] = 0;
    do { buf[--i] = '0' + n % 10; n /= 10; } while (n);
    return append(out, buf + i);
}

static void leave(int status) {
    sc(60, status, 0, 0, 0);
    for (;;) {}
}

static int run_case(const char *name, char *command, const char *input,
                    char *path, int expected) {
    int fds[2];
    if (sc(22, (i64)fds, 0, 0, 0) < 0) return 0;
    i64 size = length(input);
    /* Every script is under 1 KiB: do not fill a pipe before its reader exists. */
    if (size && sc(1, fds[1], (i64)input, size, 0) != size) return 0;
    sc(3, fds[1], 0, 0, 0);
    char *argv[] = {"/mnt/pagh-sh", "-c", command, 0};
    if (!command) argv[1] = 0;
    char *env[] = {path, "HOME=/mnt", "PWD=/mnt", 0};
    i64 pid = sc(56, 17 /* SIGCHLD, fork-like clone */, 0, 0, 0);
    if (pid == 0) {
        if (sc(33, fds[0], 0, 0, 0) < 0) leave(120);
        sc(3, fds[0], 0, 0, 0);
        sc(59, (i64)argv[0], (i64)argv, (i64)env, 0);
        leave(121);
    }
    sc(3, fds[0], 0, 0, 0);
    int status = 0;
    i64 waited;
    do { waited = pid > 0 ? sc(61, pid, (i64)&status, 0, 0) : pid; }
    while (waited == -4);
    int actual = (status & 127) ? 128 + (status & 127) : (status >> 8) & 255;
    int ok = waited == pid && pid > 0 && actual == expected;
    /* All names are fixed literals below, statuses are 0..255. Emit the whole
     * marker in one write, not separate syscalls between which vfork/watchdog
     * diagnostics can run and split the evidence into unrelated fragments. */
    char line[160];
    char *end = append(line, "SPROBE case=");
    end = append(end, name);
    end = append(end, " status=");
    end = number(end, actual);
    end = append(end, " expected=");
    end = number(end, expected);
    end = append(end, ok ? " PASS\n" : " FAIL\n");
    *end = 0;
    put(line);
    return ok;
}

static int suite(void) {
    if (sc(80, (i64)"/mnt", 0, 0, 0) < 0) return 2;
    char *path = "PATH=/missing:/mnt";
    int ok = 1;
    ok &= run_case("absolute", "/mnt/sh_probe code 0", "", path, 0);
    ok &= run_case("path", "sh_probe code 7", "", path, 7);
    ok &= run_case("relative", "./sh_probe code 7", "", "PATH=/missing", 7);
    ok &= run_case("empty-component", "sh_probe code 0", "", "PATH=/missing:", 0);
    ok &= run_case("empty-path", "sh_probe code 0", "", "PATH=", 0);
    ok &= run_case("argv", "sh_probe argv '' 'two words' '$literal'", "", path, 0);
    ok &= run_case("real-127", "sh_probe code 127", "", path, 127);
    ok &= run_case("missing", "pagh-no-such-command", "", path, 127);
    ok &= run_case("noexec", "/mnt/sh_noexec", "", path, 126);
    ok &= run_case("bad-elf", "/mnt/sh_badelf", "", path, 126);
    ok &= run_case("stdin", 0,
                   "sh_probe read\npayload\nexit\n", path, 0);
    ok &= run_case("cwd", 0,
                   "cd /\ncd /mnt\npwd\nsh_probe cwd\nexit\n", path, 0);
    ok &= run_case("recovery", 0,
                   "pagh-no-such-command\nsh_probe code 0\n"
                   "/mnt/sh_badelf\nsh_probe code 0\n"
                   "/mnt/sh_noexec\nsh_probe code 0\n"
                   "pagh-no-such-command\nsh_probe code 0\nexit\n", path, 0);
    ok &= run_case("eof-status", 0, "sh_probe code 7\n", path, 7);
    ok &= run_case("syntax", "sh_probe forbidden | sh_probe forbidden", "", path, 2);
    ok &= run_case("reap", "/mnt/sh_reap", "", path, 0);
    put(ok ? "SPROBE suite PASS\n" : "SPROBE suite FAIL\n");
    return ok ? 0 : 1;
}

int entry(long argc, char **argv) {
    if (argc == 2 && equal(argv[1], "suite")) return suite();
    if (argc == 3 && equal(argv[1], "code")) {
        int code = 0;
        for (const char *p = argv[2]; *p; ++p) {
            if (*p < '0' || *p > '9') return 2;
            code = code * 10 + *p - '0';
            if (code > 255) return 2;
        }
        char line[48];
        char *end = number(append(line, "SPROBE child exit="), code);
        *end++ = '\n';
        *end = 0;
        put(line);
        return code;
    }
    if (argc == 5 && equal(argv[1], "argv")) {
        int ok = equal(argv[2], "") && equal(argv[3], "two words")
                 && equal(argv[4], "$literal");
        put(ok ? "SPROBE argv PASS\n" : "SPROBE argv FAIL\n");
        return !ok;
    }
    if (argc == 2 && equal(argv[1], "read")) {
        char buf[32];
        int n = 0;
        while (n < 31) {
            i64 rc = sc(0, 0, (i64)&buf[n], 1, 0);
            if (rc == -4) continue;
            if (rc != 1) break;
            if (buf[n++] == '\n') break;
        }
        buf[n] = 0;
        int ok = equal(buf, "payload\n");
        put(ok ? "SPROBE stdin PASS\n" : "SPROBE stdin FAIL\n");
        return !ok;
    }
    if (argc == 2 && equal(argv[1], "cwd")) {
        char buf[128];
        int ok = sc(79, (i64)buf, sizeof(buf), 0, 0) > 0 && equal(buf, "/mnt");
        put(ok ? "SPROBE cwd PASS\n" : "SPROBE cwd FAIL\n");
        return !ok;
    }
    put("SPROBE unexpected invocation FAIL\n");
    return 2;
}

__attribute__((naked, noreturn)) void _start(void) {
    __asm__ volatile("mov (%rsp), %rdi\n"
                     "lea 8(%rsp), %rsi\n"
                     "and $-16, %rsp\n"
                     "call entry\n"
                     "mov %eax, %edi\n"
                     "mov $60, %eax\n"
                     "syscall\n"
                     "hlt\n");
}
