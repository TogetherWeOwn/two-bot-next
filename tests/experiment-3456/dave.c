/* Stand-in for libdave: the same C calls, no cryptography. Audio passes through with one trailer byte. */
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef void (*failure)(const char *, const char *, void *);
typedef struct { bool established; } Session;

void daveSetLogSinkCallback(void (*sink)(unsigned, const char *, int, const char *)) { (void)sink; }
void *daveSessionCreate(void *context, const char *key, failure report, void *data) {
    (void)context, (void)key, (void)report, (void)data;
    return calloc(1, sizeof(Session));
}
void daveSessionInit(void *session, uint16_t version, uint64_t channel, const char *user) { (void)session, (void)version, (void)channel, (void)user; }
void daveSessionAddRecognizedUser(void *session, const char *user) { (void)session, (void)user; }
void daveSessionRemoveRecognizedUser(void *session, const char *user) { (void)session, (void)user; }
void daveSessionSetExternalSender(void *session, const uint8_t *in, size_t size) { (void)session, (void)in, (void)size; }
void daveSessionGetMarshalledKeyPackage(void *session, uint8_t **out, size_t *len) {
    (void)session;
    *len = 300; /* about the size of a real key package */
    *out = calloc(1, *len);
}
void daveSessionProcessProposals(void *session, const uint8_t *in, size_t size, uint8_t **out, size_t *len) {
    (void)session, (void)in, (void)size, (void)out, (void)len;
}
void *daveSessionProcessCommit(void *session, const uint8_t *in, size_t size) { (void)session, (void)in, (void)size; return calloc(1, 1); }
bool daveCommitResultIsFailed(void *result) { (void)result; return false; }
bool daveCommitResultIsIgnored(void *result) { (void)result; return false; }
void *daveSessionProcessWelcome(void *session, const uint8_t *in, size_t size) {
    (void)in, (void)size;
    ((Session *)session)->established = true;
    return calloc(1, 1);
}
void *daveSessionGetKeyRatchet(void *session, const char *user) { (void)session, (void)user; return calloc(1, 1); }
void *daveEncryptorCreate(void) { return calloc(1, 1); }
void daveEncryptorAssignSsrcToCodec(void *encryptor, uint32_t ssrc, unsigned codec) { (void)encryptor, (void)ssrc, (void)codec; }
void daveEncryptorSetPassthroughMode(void *encryptor, bool pass) { (void)encryptor, (void)pass; }
void daveEncryptorSetKeyRatchet(void *encryptor, void *ratchet) { (void)encryptor, (void)ratchet; }
size_t daveEncryptorGetMaxCiphertextByteSize(void *encryptor, unsigned media, size_t size) { (void)encryptor, (void)media; return size + 1; }
unsigned daveEncryptorEncrypt(void *encryptor, unsigned media, uint32_t ssrc, const uint8_t *in, size_t size, uint8_t *out, size_t capacity, size_t *written) {
    (void)encryptor, (void)media, (void)ssrc;
    if (capacity < size + 1) return 1;
    memcpy(out, in, size);
    out[size] = 9;
    *written = size + 1;
    return 0;
}
#define RELEASE(name) void name(void *ptr) { free(ptr); }
RELEASE(daveSessionDestroy)
RELEASE(daveWelcomeResultDestroy)
RELEASE(daveCommitResultDestroy)
RELEASE(daveKeyRatchetDestroy)
RELEASE(daveEncryptorDestroy)
RELEASE(daveFree)
