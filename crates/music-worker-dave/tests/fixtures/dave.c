/* Fake libdave C ABI for exercising the Rust wrapper without native cryptography. */
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef void (*failure)(const char *, const char *, void *);
typedef struct { failure report; void *context; } Session;

void daveSetLogSinkCallback(void (*sink)(unsigned, const char *, int, const char *)) {
    sink(1, "fixture", 0, "discarded");
}
void *daveSessionCreate(void *context, const char *key, failure report, void *data) {
    assert(!context && !key);
    Session *session = malloc(sizeof(*session));
    *session = (Session){report, data};
    return session;
}
void daveSessionInit(void *session, uint16_t version, uint64_t channel, const char *user) {
    assert(session && version == 1 && channel == 7 && !strcmp(user, "5"));
}
void daveSessionSetExternalSender(void *handle, const uint8_t *input, size_t size) {
    Session *session = handle;
    if (size != 1 || input[0] != 4) session->report("fixture", "discarded", session->context);
}
void daveSessionGetMarshalledKeyPackage(void *session, uint8_t **out, size_t *len) {
    assert(session);
    *out = malloc(1);
    **out = 5;
    *len = 1;
}
void *daveSessionProcessCommit(void *session, const uint8_t *input, size_t size) {
    assert(session && size == 1);
    uint8_t *result = malloc(1);
    *result = input[0];
    return result;
}
bool daveCommitResultIsFailed(void *result) { return *(uint8_t *)result == 2; }
bool daveCommitResultIsIgnored(void *result) { return *(uint8_t *)result == 3; }
void *daveSessionProcessWelcome(void *session, const uint8_t *input, size_t size) {
    return daveSessionProcessCommit(session, input, size);
}
void *daveSessionGetKeyRatchet(void *session, const char *user) {
    assert(session && !strcmp(user, "5"));
    return malloc(1);
}
void *daveEncryptorCreate(void) { return calloc(1, 1); }
void daveEncryptorAssignSsrcToCodec(void *encryptor, uint32_t ssrc, unsigned codec) {
    assert(encryptor && ssrc == 9 && codec == 1);
}
void daveEncryptorSetPassthroughMode(void *encryptor, bool pass) { assert(encryptor && !pass); }
void daveEncryptorSetKeyRatchet(void *encryptor, void *ratchet) {
    assert(ratchet);
    *(uint8_t *)encryptor = 1;
}
size_t daveEncryptorGetMaxCiphertextByteSize(void *encryptor, unsigned media, size_t size) {
    assert(*(uint8_t *)encryptor == 1 && media == 0);
    return size + 1;
}
unsigned daveEncryptorEncrypt(void *encryptor, unsigned media, uint32_t ssrc, const uint8_t *in,
                              size_t size, uint8_t *out, size_t capacity, size_t *written) {
    assert(*(uint8_t *)encryptor == 1 && media == 0 && ssrc == 9 && capacity == size + 1);
    if (!in[0]) return 1;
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
