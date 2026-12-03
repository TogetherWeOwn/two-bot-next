/* The libdave test fixture hook, as a legacy-mangled Rust symbol; -DNESTED names a
   same-named module inside another crate instead. */
#ifdef NESTED
int hook(void) __asm__("_ZN11other_crate17music_worker_dave7fixture9test_data17h0123456789abcdefE");
#else
int hook(void) __asm__("_ZN17music_worker_dave7fixture11use_fixture17h0123456789abcdefE");
#endif
int hook(void) { return 0; }
int main(void) { return hook(); }
