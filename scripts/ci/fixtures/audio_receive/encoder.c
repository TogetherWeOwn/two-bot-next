/* A linker can retain these source names without retaining decoder code. */
__asm__(".file \"opus_decoder.c\"\n.file \"celt_decoder.c\"");

#ifdef NAME
/* A string the binary keeps, for name checks that need no loader. */
const char *volatile name = NAME;
#endif

int opus_encode(void) { return 0; }
int main(void) { return opus_encode(); }
