// Build-time proof that the patched MLS++ bounds a Welcome's ratchet tree before
// it allocates the nodes, and that a normal join through a Welcome still works.
// Run by the worker Dockerfile against the installed libmlspp; exits non-zero on failure.
#include <hpke/random.h>
#include <mls/state.h>
#include <mls/treekem.h>

#include <cstdio>
#include <cstdlib>
#include <new>
#include <string>

namespace {

size_t allocated = 0;

[[noreturn]] void fail(const char* what)
{
  std::fprintf(stderr, "ratchet tree limit test failed: %s\n", what);
  std::exit(1);
}

void expect(bool ok, const char* what, const std::string& detail = {})
{
  if (!ok) {
    std::fprintf(stderr, "detail: %s\n", detail.c_str());
    fail(what);
  }
}

} // namespace

// Count every byte the decoder asks for, so the test can compare it with what
// decoding the hostile tree would have taken.
void* operator new(size_t size)
{
  allocated += size;
  if (void* ptr = std::malloc(size)) {
    return ptr;
  }
  throw std::bad_alloc();
}
void operator delete(void* ptr) noexcept { std::free(ptr); }
void operator delete(void* ptr, size_t) noexcept { std::free(ptr); }

using namespace mlspp;

namespace {

const CipherSuite suite{ CipherSuite::ID::P256_AES128GCM_SHA256_P256 };

// A ratchet tree of `count` blank nodes: a minimal length prefix, then one byte each.
bytes blank_tree(size_t count)
{
  std::vector<uint8_t> data;
  if (count < (size_t(1) << 14)) {
    data = { uint8_t(0x40 | (count >> 8)), uint8_t(count) };
  } else {
    data = { uint8_t(0x80 | (count >> 24)), uint8_t(count >> 16), uint8_t(count >> 8),
             uint8_t(count) };
  }
  data.resize(data.size() + count, 0);
  return bytes(data);
}

// Decode a hostile tree; return the error text and the bytes the decode allocated.
std::string refusal(size_t count, size_t& used)
{
  const auto data = blank_tree(count);
  const auto before = allocated;
  std::string message;
  try {
    tls::get<TreeKEMPublicKey>(data, suite);
  } catch (const std::exception& error) {
    message = error.what();
  }
  used = allocated - before;
  return message;
}

void bounds_the_tree()
{
  size_t used = 0;
  // At the limit the count is accepted: only the later, ordinary check fails
  // (every node is blank), so the decoder got past the bound.
  auto message = refusal(MAX_RATCHET_TREE_NODES, used);
  expect(message.find("minimal encoding") != std::string::npos, "at-limit tree passes the bound", message);
  // One over is refused by the bound itself.
  message = refusal(MAX_RATCHET_TREE_NODES + 1, used);
  expect(message.find("too many elements") != std::string::npos, "over-limit tree is refused", message);
  // A hostile megabyte of blank nodes is refused having allocated a small
  // fraction of the node objects it declares.
  constexpr size_t hostile = size_t(1) << 20;
  message = refusal(hostile, used);
  expect(message.find("too many elements") != std::string::npos, "hostile tree is refused", message);
  std::printf("hostile tree: %zu nodes of %zu bytes, decode allocated %zu bytes\n",
              hostile, sizeof(OptionalNode), used);
  expect(used < hostile * sizeof(OptionalNode) / 8, "hostile tree allocates before the refusal");
}

// Length prefix as a minimal TLS varint.
void put_varint(std::vector<uint8_t>& out, size_t value)
{
  if (value < 64) {
    out.push_back(uint8_t(value));
  } else if (value < (size_t(1) << 14)) {
    out.push_back(uint8_t(0x40 | (value >> 8)));
    out.push_back(uint8_t(value));
  } else {
    out.push_back(uint8_t(0x80 | (value >> 24)));
    out.push_back(uint8_t(value >> 16));
    out.push_back(uint8_t(value >> 8));
    out.push_back(uint8_t(value));
  }
}

// A credential nested `depth` MultiCredentials deep around a basic one. Each level
// is a type tag, a length, a cipher suite, the inner credential and two empty fields.
std::vector<uint8_t> nested_credential(size_t depth)
{
  std::vector<uint8_t> inner = { 0x00, 0x01, 0x00 };
  for (size_t level = 0; level < depth; level++) {
    std::vector<uint8_t> binding = { 0x00, 0x02 };
    binding.insert(binding.end(), inner.begin(), inner.end());
    binding.push_back(0);
    binding.push_back(0);
    std::vector<uint8_t> wrapped = { 0xFF, 0x00 };
    put_varint(wrapped, binding.size() + 1);
    put_varint(wrapped, binding.size());
    wrapped.insert(wrapped.end(), binding.begin(), binding.end());
    inner = std::move(wrapped);
  }
  return inner;
}

void refuses_nested_credentials()
{
  // A basic credential still decodes.
  const auto basic = bytes(std::vector<uint8_t>{ 0x00, 0x01, 0x00 });
  tls::get<Credential>(basic);
  // A credential nested two thousand levels deep is refused at the first level,
  // after a small allocation, instead of recursing through every level.
  const auto hostile = bytes(nested_credential(2000));
  const auto before = allocated;
  std::string message;
  try {
    tls::get<Credential>(hostile);
  } catch (const std::exception& error) {
    message = error.what();
  }
  const auto used = allocated - before;
  expect(message.find("Multi credentials are not accepted") != std::string::npos,
         "nested credential is refused", message);
  std::printf("nested credential: %zu bytes, decode allocated %zu bytes\n", hostile.size(), used);
  expect(used < 4 * hostile.size(), "nested credential allocates before the refusal");
}

void normal_join_works()
{
  const bytes group_id = { 0, 1, 2, 3 };
  const bytes user_id = { 4, 5, 6, 7 };
  struct Client
  {
    HPKEPrivateKey init, leaf;
    SignaturePrivateKey identity;
    KeyPackage package;
  };
  const auto client = [&] {
    auto identity = SignaturePrivateKey::generate(suite);
    auto init = HPKEPrivateKey::generate(suite);
    auto leaf = HPKEPrivateKey::generate(suite);
    auto node = LeafNode{ suite, leaf.public_key, identity.public_key, Credential::basic(user_id),
                          Capabilities::create_default(), Lifetime::create_default(), {}, identity };
    auto package = KeyPackage{ suite, init.public_key, node, {}, identity };
    return Client{ init, leaf, identity, package };
  };
  const auto first = client();
  const auto second = client();
  auto creator = State{ group_id, suite, first.leaf, first.identity, first.package.leaf_node, {} };
  auto add = creator.add_proposal(second.package);
  auto [commit, welcome, creator_next] = creator.commit(
    random_bytes(suite.secret_size()), CommitOpts{ { add }, true, false, {} }, {});
  (void)commit;
  auto joiner = State{ second.init, second.leaf, second.identity, second.package, welcome,
                       std::nullopt, {} };
  expect(creator_next == joiner, "a normal welcome with an inline tree joins");
}

} // namespace

int main()
{
  bounds_the_tree();
  refuses_nested_credentials();
  normal_join_works();
  std::puts("ratchet tree limit test passed");
  return 0;
}
