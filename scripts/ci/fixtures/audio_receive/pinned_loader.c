#include <dlfcn.h>

#ifndef EXTRA
#define EXTRA "/opt/dave/lib/libdave.so"
#endif

int main(int argc, char **argv) {
    const char *paths[] = {"/opt/dave/lib/libdave.so", EXTRA};
    return dlopen(paths[argc > 1], RTLD_NOW) == 0;
}
