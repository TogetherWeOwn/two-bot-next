/* Local symbols must be detected even when they are absent from .dynsym. */
#define KEEP_DECODER(name) static __attribute__((used)) int name(void) { return 1; }

KEEP_DECODER(opus_decode24)
KEEP_DECODER(opus_decoder_create)
KEEP_DECODER(opus_multistream_decode_float)
KEEP_DECODER(opus_dred_decoder_init)
KEEP_DECODER(opus_projection_decode)
KEEP_DECODER(opus_custom_decode)
KEEP_DECODER(celt_decode_with_ec)
KEEP_DECODER(celt_decoder_init)
KEEP_DECODER(silk_Decode)

int main(void) { return opus_decode24(); }
