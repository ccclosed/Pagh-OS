/* Real ring-3 filesystem and UDP ABI checks, installed by the signed mini-repo. */
typedef long i64;
typedef unsigned long u64;
#define PTR(p) ((i64)(p))
#define DIR_FLAGS (0200000 | 0400000 | 02000000)
#define CREATE_FLAGS (01 | 0100 | 0200 | 0400000)

static inline i64 sc(i64 nr, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f) {
    i64 result;
    register i64 r10 __asm__("r10") = d;
    register i64 r8 __asm__("r8") = e;
    register i64 r9 __asm__("r9") = f;
    __asm__ __volatile__("syscall" : "=a"(result)
        : "a"(nr), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
        : "rcx", "r11", "memory");
    return result;
}
static void text(const char *s) {
    i64 n = 0;
    while (s[n]) n++;
    sc(1, 1, PTR(s), n, 0, 0, 0);
}
static void number(i64 n) {
    char digits[24];
    int count = 0;
    if (n < 0) { text("-"); n = -n; }
    do { digits[count++] = '0' + n % 10; n /= 10; } while (n);
    while (count) sc(1, 1, PTR(&digits[--count]), 1, 0, 0, 0);
}
#define REQUIRE(expr) do { if (!(expr)) { text("PPROBE FAIL: " #expr "\n"); return 1; } } while (0)
#define SUCCESS(expr) do { i64 r = (expr); if (r < 0) { text("PPROBE FAIL: " #expr " errno="); number(-r); text("\n"); return 1; } } while (0)

struct stat64 {
    u64 dev, ino, nlink;
    unsigned int mode, uid, gid, pad;
    u64 rdev;
    i64 size, blksize, blocks, times[6], reserved[3];
};
static struct stat64 first, second;
static char target[32];

#ifdef PPKG_UDP_PORT
static int udp_recvmsg_probe(void) {
    struct address { unsigned short family, port; unsigned char ip[4], pad[8]; } peer = {
        2, (unsigned short)((PPKG_UDP_PORT >> 8) | (PPKG_UDP_PORT << 8)), {10, 0, 2, 2}, {0}
    };
    struct iovec { void *base; u64 len; } iov[2];
    struct msghdr { void *name; unsigned int namelen, pad; struct iovec *iov;
        u64 iovlen; void *control; u64 controllen; unsigned int flags, tail; } msg;
    char a[2] = {0}, b[3] = {0};
    unsigned char name[4] = {0, 0, 0xa5, 0xa5};
    iov[0].base = a; iov[0].len = 2;
    iov[1].base = b; iov[1].len = 3;
    msg.name = name; msg.namelen = 2; msg.pad = 0; msg.iov = iov; msg.iovlen = 2;
    msg.control = (void *)0; msg.controllen = 0; msg.flags = 0; msg.tail = 0;
    i64 fd = sc(41, 2, 2 | 04000, 0, 0, 0, 0);
    REQUIRE(fd >= 0);
    /* x86-64 fstat and statx have distinct sizes and mode offsets. */
    _Static_assert(sizeof(struct stat64) == 144, "x86-64 stat layout");
    static struct { struct stat64 st; u64 guard[14]; } socket_stat;
    static struct { unsigned char prefix[28]; unsigned short mode; unsigned char tail[226]; } stx;
    socket_stat.guard[0] = 0xabcd;
    SUCCESS(sc(5, fd, PTR(&socket_stat.st), 0, 0, 0, 0));
    REQUIRE(socket_stat.guard[0] == 0xabcd && (socket_stat.st.mode & 0170000) == 0140000);
    SUCCESS(sc(332, fd, PTR(""), 0x1000, 0x7ff, PTR(&stx), 0));
    REQUIRE((stx.mode & 0170000) == 0140000);
    REQUIRE(sc(44, fd, PTR("abcdef"), 6, 0, PTR(&peer), sizeof(peer)) == 6);
    i64 result = -11;
    for (int i = 0; i < 1000 && result == -11; i++) {
        result = sc(47, fd, PTR(&msg), 0, 0, 0, 0);
        if (result == -11) {
            i64 pause[2] = {0, 1000000};
            sc(35, PTR(pause), 0, 0, 0, 0, 0);
        }
    }
    REQUIRE(result == 5 && a[0] == 'a' && a[1] == 'b' && b[0] == 'c' && b[2] == 'e');
    REQUIRE(msg.flags == 0x20 && msg.namelen == 16 && msg.controllen == 0);
    REQUIRE(name[0] == 2 && name[1] == 0 && name[2] == 0xa5 && name[3] == 0xa5);
    SUCCESS(sc(72, fd, 4, 0, 0, 0, 0)); /* clear O_NONBLOCK */
    REQUIRE(sc(47, fd, PTR(&msg), 0x40, 0, 0, 0) == -11); /* MSG_DONTWAIT */
    /* glibc sends two DNS requests on one connected UDP fd with MSG_NOSIGNAL. */
    SUCCESS(sc(42, fd, PTR(&peer), sizeof(peer), 0, 0, 0));
    struct mmsghdr { struct msghdr hdr; unsigned int len, guard; } batch[2] = {0};
    _Static_assert(sizeof(struct mmsghdr) == 64, "x86-64 mmsghdr layout");
    for (int i = 0; i < 2; ++i) {
        batch[i].hdr.iov = iov;
        batch[i].hdr.iovlen = i + 1;
        batch[i].guard = 0x1234;
    }
    REQUIRE(sc(307, fd, PTR(batch), 2, 0x4000, 0, 0) == 2);
    REQUIRE(batch[0].len == 2 && batch[1].len == 5);
    REQUIRE(batch[0].guard == 0x1234 && batch[1].guard == 0x1234);
    int seen = 0;
    for (int i = 0; i < 1000 && seen != 3; ++i) {
        char reply[8];
        i64 n = sc(45, fd, PTR(reply), sizeof(reply), 0x40, 0, 0);
        if (n == -11) {
            i64 pause[2] = {0, 1000000};
            sc(35, PTR(pause), 0, 0, 0, 0, 0);
            continue;
        }
        REQUIRE((n == 2 || n == 5) && reply[0] == 'a' && reply[1] == 'b');
        if (n == 5) REQUIRE(reply[2] == 'c' && reply[4] == 'e');
        seen |= n == 2 ? 1 : 2;
    }
    REQUIRE(seen == 3);
    batch[1].hdr.iovlen = 1025;
    batch[1].len = 99;
    REQUIRE(sc(307, fd, PTR(batch), 2, 0, 0, 0) == 1 && batch[1].len == 99);
    REQUIRE(sc(307, fd, PTR(&batch[1]), 1, 0, 0, 0) == -90); /* EMSGSIZE */
    REQUIRE(sc(307, fd, -1, 1, 0, 0, 0) == -14); /* EFAULT */
    text("PPROBE UDP sendmmsg paired and partial PASS\n");
    SUCCESS(sc(3, fd, 0, 0, 0, 0, 0));
    text("PPROBE UDP recvmsg scatter truncation sender-bound dontwait PASS\n");
    return 0;
}
#endif

__attribute__((used)) static i64 probe(void) {
#ifdef PPKG_UDP_PORT
    if (udp_recvmsg_probe()) return 1;
#endif
    i64 root = sc(257, -100, PTR("/mnt"), DIR_FLAGS, 0, 0, 0);
    REQUIRE(root >= 0);
    SUCCESS(sc(258, root, PTR("ppkg-probe-dir"), 0755, 0, 0, 0));
    SUCCESS(sc(258, root, PTR("ppkg-probe-outside"), 0755, 0, 0, 0));
    i64 dir = sc(257, root, PTR("ppkg-probe-dir"), DIR_FLAGS, 0, 0, 0);
    REQUIRE(dir >= 0);
    REQUIRE(sc(257, -100, PTR(""), DIR_FLAGS, 0, 0, 0) == -2);
    REQUIRE(sc(262, -100, PTR(""), PTR(&second), 0, 0, 0) == -2);
    SUCCESS(sc(262, dir, PTR(""), PTR(&second), 0x1000, 0, 0));
    REQUIRE((second.mode & 0170000) == 0040000);
    /* dirfd must override cwd for all the single-component *at calls. */
    SUCCESS(sc(80, PTR("/"), 0, 0, 0, 0, 0));
    i64 file = sc(257, dir, PTR("file"), CREATE_FLAGS, 0600, 0, 0);
    REQUIRE(file >= 0);
    REQUIRE(sc(1, file, PTR("abc"), 3, 0, 0, 0) == 3);
    SUCCESS(sc(91, file, 0751, 0, 0, 0, 0));
    SUCCESS(sc(74, file, 0, 0, 0, 0, 0));
    SUCCESS(sc(265, dir, PTR("file"), dir, PTR("hard"), 0, 0));
    SUCCESS(sc(262, dir, PTR("file"), PTR(&first), 0, 0, 0));
    SUCCESS(sc(262, dir, PTR("hard"), PTR(&second), 0, 0, 0));
    REQUIRE(first.ino == second.ino && first.nlink == 2 && second.nlink == 2);
    REQUIRE((first.mode & 07777) == 0751 && first.size == 3);
    SUCCESS(sc(266, PTR("file"), dir, PTR("alias"), 0, 0, 0));
    REQUIRE(sc(267, dir, PTR("alias"), PTR(target), sizeof(target), 0, 0) == 4);
    REQUIRE(target[0] == 'f' && target[1] == 'i' && target[2] == 'l' && target[3] == 'e');
    REQUIRE(sc(257, dir, PTR("alias"), 0400000, 0, 0, 0) == -40);
    REQUIRE(sc(2, PTR("/mnt/ppkg-probe-dir/alias"), 0400000, 0, 0, 0, 0) == -40);
    SUCCESS(sc(262, dir, PTR("alias"), PTR(&second), 0x100, 0, 0));
    REQUIRE((second.mode & 0170000) == 0120000);
    REQUIRE(sc(262, dir, PTR("file"), PTR(&second), 0x80000000, 0, 0) == -22);
    SUCCESS(sc(266, PTR("/mnt/ppkg-probe-outside"), dir, PTR("escape"), 0, 0, 0));
    REQUIRE(sc(257, dir, PTR("escape"), DIR_FLAGS, 0, 0, 0) == -40);
    SUCCESS(sc(263, dir, PTR("alias"), 0, 0, 0, 0));
    REQUIRE(sc(267, dir, PTR("alias"), PTR(target), sizeof(target), 0, 0) == -2);
    SUCCESS(sc(74, dir, 0, 0, 0, 0, 0));
    SUCCESS(sc(91, dir, 0777, 0, 0, 0, 0));
    /* A compound *at path must check search permission on its final directory. */
    SUCCESS(sc(258, dir, PTR("private"), 0700, 0, 0, 0));
    SUCCESS(sc(266, PTR("../file"), dir, PTR("private/link"), 0, 0, 0));
    SUCCESS(sc(106, 1000, 0, 0, 0, 0, 0));
    SUCCESS(sc(105, 1000, 0, 0, 0, 0, 0));
    REQUIRE(sc(262, dir, PTR("private/link"), PTR(&second), 0x100, 0, 0) == -13);
    REQUIRE(sc(267, dir, PTR("private/link"), PTR(target), sizeof(target), 0, 0) == -13);
    REQUIRE(sc(265, dir, PTR("file"), dir, PTR("forbidden"), 0, 0) == -1);
    i64 own = sc(257, dir, PTR("own"), CREATE_FLAGS, 0600, 0, 0);
    REQUIRE(own >= 0);
    SUCCESS(sc(265, dir, PTR("own"), dir, PTR("own-hard"), 0, 0));
    SUCCESS(sc(3, dir, 0, 0, 0, 0, 0));
    REQUIRE(sc(257, dir, PTR("closed"), CREATE_FLAGS, 0600, 0, 0) == -9);
    text("PPROBE PASS dirfd nofollow hardlink stat mode fsync ownership\n");
    return 0;
}

__attribute__((naked, noreturn)) void _start(void) {
    __asm__ __volatile__("andq $-16, %rsp\ncall probe\nmovq %rax, %rdi\nmovq $231, %rax\nsyscall\nud2");
}
