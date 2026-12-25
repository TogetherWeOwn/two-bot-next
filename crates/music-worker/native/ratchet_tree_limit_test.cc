// Build-time proof that the patched MLS++ bounds a Welcome's ratchet tree and a
// Commit's proposal list before it allocates them, and that a normal join through a
// Welcome and a normal commit still work.
// Run by the worker Dockerfile against the installed libmlspp; exits non-zero on failure.
#include <hpke/random.h>
#include <mls/messages.h>
#include <mls/state.h>
#include <mls/treekem.h>

#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <new>
#include <utility>
#include <vector>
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

// A ratchet tree of `count` blank nodes: a length prefix, then one byte each.
bytes blank_tree(size_t count)
{
  std::vector<uint8_t> data;
  put_varint(data, count);
  data.resize(data.size() + count, 0);
  return bytes(data);
}

// Run a decode; return the error text and the bytes it allocated.
template<typename Decode>
std::string refusal(Decode decode, size_t& used)
{
  const auto before = allocated;
  std::string message;
  try {
    decode();
  } catch (const std::exception& error) {
    message = error.what();
  }
  used = allocated - before;
  return message;
}

std::string tree_refusal(size_t count, size_t& used)
{
  const auto data = blank_tree(count);
  return refusal([&] { tls::get<TreeKEMPublicKey>(data, suite); }, used);
}

void bounds_the_tree()
{
  size_t used = 0;
  // At the limit the count is accepted: only the later, ordinary check fails
  // (every node is blank), so the decoder got past the bound.
  auto message = tree_refusal(MAX_RATCHET_TREE_NODES, used);
  expect(message.find("minimal encoding") != std::string::npos, "at-limit tree passes the bound", message);
  // One over is refused by the bound itself.
  message = tree_refusal(MAX_RATCHET_TREE_NODES + 1, used);
  expect(message.find("too many elements") != std::string::npos, "over-limit tree is refused", message);
  // A hostile megabyte of blank nodes is refused having allocated a small
  // fraction of the node objects it declares.
  constexpr size_t hostile = size_t(1) << 20;
  message = tree_refusal(hostile, used);
  expect(message.find("too many elements") != std::string::npos, "hostile tree is refused", message);
  std::printf("hostile tree: %zu nodes of %zu bytes, decode allocated %zu bytes\n",
              hostile, sizeof(OptionalNode), used);
  expect(used < hostile * sizeof(OptionalNode) / 8, "hostile tree allocates before the refusal");
}

// Four leaves, all blank but the last, under a root and a left parent that hold these lists.
bytes listed_tree(const std::vector<LeafIndex>& root, const std::vector<LeafIndex>& left, const bytes& leaf_hash = {})
{
  const auto leaf = [](const bytes& parent_hash) {
    auto node = LeafNode{};
    node.credential = Credential::basic({});
    node.content = ParentHash{ parent_hash };
    return OptionalNode{ Node{ node } };
  };
  auto nodes = std::vector<OptionalNode>(7);
  nodes[1].node = Node{ ParentNode{ {}, {}, left } };
  nodes[3].node = Node{ ParentNode{ {}, {}, root } };
  nodes[6] = leaf({});
  if (!leaf_hash.empty()) {
    nodes[0] = leaf(leaf_hash);
  }
  return tls::marshal(nodes);
}

void bounds_the_unmerged_leaves()
{
  using Leaves = std::vector<LeafIndex>;
  size_t used = 0;
  // Parent-hash validation compares the two lists entry by entry. Each repeats leaf 0
  // for half of a 256 KiB message. The left parent is valid, so that validation goes on
  // to the root: leaf 0 holds the hash of that parent and its blank sibling, leaf 1.
  auto blank = tls::ostream();
  blank << uint8_t(1) << uint32_t(1) << uint8_t(0);
  auto input = tls::ostream();
  input << bytes{} << bytes{} << suite.digest().hash(bytes(blank.bytes()));
  const auto repeated = Leaves(32000, LeafIndex{ 0 });
  const auto hostile = listed_tree(repeated, repeated, suite.digest().hash(bytes(input.bytes())));
  const auto start = std::clock();
  auto message = refusal([&] {
    auto tree = tls::get<TreeKEMPublicKey>(hostile, suite);
    tree.set_hash_all();
    (void)tree.parent_hash_valid();
  }, used);
  std::printf("repeated unmerged leaves: %zu bytes, %.0f ms CPU\n", hostile.size(),
              1000.0 * double(std::clock() - start) / CLOCKS_PER_SEC);
  expect(message.find("Malformed unmerged leaves") != std::string::npos, "repeated leaves are refused", message);
  // The first list is well-formed. Then: unsorted, not below the left parent, past the
  // tree, and past it by so much that the node index wraps around to leaf 0.
  tls::get<TreeKEMPublicKey>(listed_tree({ LeafIndex{ 0 }, LeafIndex{ 1 }, LeafIndex{ 3 } }, { LeafIndex{ 1 } }), suite);
  const auto malformed = std::vector<Leaves>{
    { LeafIndex{ 1 }, LeafIndex{ 0 } }, { LeafIndex{ 2 } }, { LeafIndex{ 4 } }, { LeafIndex{ 0x80000000 } },
  };
  for (const auto& left : malformed) {
    const auto data = listed_tree({}, left);
    message = refusal([&] { tls::get<TreeKEMPublicKey>(data, suite); }, used);
    expect(message.find("Malformed unmerged leaves") != std::string::npos, "malformed leaves are refused", message);
  }
}

// A plaintext commit from member 0 of a group with an empty id, holding `count` empty
// proposal references of two bytes each, with no path and empty signature and tags.
bytes commit_message(size_t count)
{
  std::vector<uint8_t> data = {
    0x00, 0x01, 0x00, 0x01,             // MLS 1.0, public message
    0x00, 0, 0, 0, 0, 0, 0, 0, 0,       // group id, epoch
    0x01, 0, 0, 0, 0, 0x00, 0x03,       // member sender, authenticated data, commit
  };
  put_varint(data, 2 * count);
  for (size_t i = 0; i < count; i++) {
    data.push_back(0x02);
    data.push_back(0x00);
  }
  data.insert(data.end(), 4, 0);
  return bytes(data);
}

void bounds_the_commit_proposals()
{
  constexpr size_t limit = 4096;
  size_t used = 0;
  // The largest message the worker's voice socket accepts is refused having allocated
  // a small fraction of the proposal objects it declares.
  constexpr size_t hostile = (256 * 1024 - 64) / 2;
  auto data = commit_message(hostile);
  auto message = refusal([&] { tls::get<MLSMessage>(data); }, used);
  std::printf("hostile commit: %zu proposals of %zu bytes, decode allocated %zu bytes\n",
              hostile, sizeof(ProposalOrRef), used);
  expect(message.find("too many elements") != std::string::npos, "hostile commit is refused", message);
  expect(used < hostile * sizeof(ProposalOrRef) / 8, "hostile commit allocates before the refusal");
  // One over is refused, and a commit at the limit decodes to the same message.
  data = commit_message(limit + 1);
  message = refusal([&] { tls::get<MLSMessage>(data); }, used);
  expect(message.find("too many elements") != std::string::npos, "over-limit commit is refused", message);
  data = commit_message(limit);
  expect(tls::marshal(tls::get<MLSMessage>(data)) == data, "at-limit commit decodes");
}

// A credential nested `depth` MultiCredentials deep around a basic one. A credential
// is a type tag and its body. A MultiCredential body is one length-prefixed list of
// bindings, and a binding is a cipher suite, a credential and two empty fields.
std::vector<uint8_t> nested_credential(size_t depth)
{
  std::vector<uint8_t> inner = { 0x00, 0x01, 0x00 };
  for (size_t level = 0; level < depth; level++) {
    std::vector<uint8_t> binding = { 0x00, 0x02 };
    binding.insert(binding.end(), inner.begin(), inner.end());
    binding.push_back(0);
    binding.push_back(0);
    std::vector<uint8_t> wrapped = { 0xFF, 0x00 };
    put_varint(wrapped, binding.size());
    wrapped.insert(wrapped.end(), binding.begin(), binding.end());
    inner = std::move(wrapped);
  }
  return inner;
}

// A userinfo_vc credential holding `depth` nested JSON arrays: the library's JSON
// writer recurses once per level and overflows a 2 MiB stack at about 30000.
std::vector<uint8_t> json_credential(size_t depth)
{
  std::vector<uint8_t> out = { 0xFE, 0x00 };
  put_varint(out, 2 * depth);
  out.insert(out.end(), depth, '[');
  out.insert(out.end(), depth, ']');
  return out;
}

void refuses_all_but_basic_credentials()
{
  // A basic credential still decodes.
  tls::get<Credential>(bytes(std::vector<uint8_t>{ 0x00, 0x01, 0x00 }));
  // Every other type is refused before it allocates anything beyond the input copy:
  // a nest of MultiCredentials, a deep JSON userinfo_vc and an x509 chain.
  const std::vector<std::pair<const char*, std::vector<uint8_t>>> hostile = {
    { "nested multi credential", nested_credential(20000) },
    { "deep userinfo_vc credential", json_credential(100000) },
    { "x509 credential", { 0x00, 0x02, 0x01, 0x00 } },
  };
  for (const auto& [name, wire] : hostile) {
    size_t used = 0;
    const auto data = bytes(wire);
    const auto message = refusal([&] { tls::get<Credential>(data); }, used);
    std::printf("%s: %zu bytes, decode allocated %zu bytes\n", name, wire.size(), used);
    expect(message.find("Only basic credentials are accepted") != std::string::npos,
           "non-basic credential is refused", message);
    expect(used < 4 * wire.size() + 1024, "non-basic credential allocates before the refusal");
  }
}

void normal_join_and_commit_work()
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
  // The other member applies a commit that carries a proposal and a path.
  auto update = joiner.add_proposal(client().package);
  auto [path_commit, unused, joiner_next] = joiner.commit(
    random_bytes(suite.secret_size()), CommitOpts{ { update }, true, true, {} }, {});
  (void)unused;
  const auto received = tls::get<MLSMessage>(tls::marshal(path_commit));
  expect(creator_next.handle(received) == joiner_next, "a normal commit with a path applies");
}

} // namespace

int main()
{
  bounds_the_tree();
  bounds_the_unmerged_leaves();
  bounds_the_commit_proposals();
  refuses_all_but_basic_credentials();
  normal_join_and_commit_work();
  std::puts("ratchet tree limit test passed");
  return 0;
}
