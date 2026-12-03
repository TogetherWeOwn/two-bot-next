#include <dlfcn.h>

#ifndef EXTRA
#define EXTRA ""
#endif

int main(void) { return dlopen("/opt/dave/lib/libdave.so", RTLD_NOW) == 0 && dlopen(EXTRA, RTLD_NOW) == 0; }
