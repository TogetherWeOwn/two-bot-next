#include <dlfcn.h>

/* Names the pinned libdave but also loads a caller-selected path at a second call site. */
int main(int argc, char **argv) {
    return dlopen("/opt/dave/lib/libdave.so", RTLD_NOW) == 0 || (argc > 1 && dlopen(argv[1], RTLD_NOW) == 0);
}
