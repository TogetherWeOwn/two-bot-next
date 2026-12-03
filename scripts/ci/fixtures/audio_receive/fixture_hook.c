/* The libdave test fixture hook, as a legacy-mangled Rust symbol. */
int hook(void) __asm__("_ZN17music_worker_dave7fixture11use_fixture17h0123456789abcdefE");
int hook(void) { return 0; }
int main(void) { return hook(); }
