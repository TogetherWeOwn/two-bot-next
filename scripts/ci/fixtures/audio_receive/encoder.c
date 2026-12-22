/* A linker can retain these source names without retaining decoder code. */
__asm__(".file \"opus_decoder.c\"\n.file \"celt_decoder.c\"");

#ifdef NAME
const char *volatile name = NAME;
#endif

int opus_encode(void) { return 0; }
int main(void) { return opus_encode(); }
