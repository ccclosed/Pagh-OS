/* Minimal glibc startup files for rustc's GNU ld flavour. rust-lld itself
 * performs the link inside Pagh, including Cargo's host proc-macro DSOs. */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char *args[argc + 5];
    int n = 0, shared = 0;
    args[n++] = "/mnt/usr/bin/rust-lld";
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "-shared") == 0 || strcmp(argv[i], "--shared") == 0)
            shared = 1;
        args[n++] = argv[i];
    }
    args[n++] = "-L/mnt/usr/lib";
    if (!shared) {
        args[n++] = "/mnt/usr/lib/Scrt1.o";
        args[n++] = "--dynamic-linker=/lib64/ld-linux-x86-64.so.2";
    }
    args[n] = NULL;
    execv(args[0], args);
    perror("rust-lld");
    return 127;
}
