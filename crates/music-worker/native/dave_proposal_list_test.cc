// Build-time proof that the patched libdave bounds one proposals message (voice
// gateway op 27) while it decodes, and that adds, revokes and joins still work.
// Run by the worker Dockerfile against the installed libdave; exits non-zero on failure.
#include <dave/dave.h>
#include <mls/messages.h>

#include <malloc.h>

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <new>
#include <string>
#include <vector>

namespace {
size_t live = 0;
size_t peak = 0;
} // namespace

// libdave.so resolves these too, so the count covers its allocations.
void* operator new(size_t size)
{
  if (void* ptr = std::malloc(size)) {
    live += malloc_usable_size(ptr);
    peak = std::max(peak, live);
    return ptr;
  }
  throw std::bad_alloc();
}
void operator delete(void* ptr) noexcept
{
  live -= malloc_usable_size(ptr);
  std::free(ptr);
}
void operator delete(void* ptr, size_t) noexcept { operator delete(ptr); }

using namespace mlspp;

namespace {

using Wire = std::vector<uint8_t>;

const CipherSuite suite{ CipherSuite::ID::P256_AES128GCM_SHA256_P256 };
const bytes group_id = { 0, 0, 0, 0, 0, 0, 0, 7 };
constexpr size_t socket_limit = 256 * 1024;

std::string failure;

void expect(bool ok, const char* what)
{
  if (!ok) {
    std::fprintf(stderr, "dave proposal list test failed: %s (libdave said: %s)\n", what, failure.c_str());
    std::exit(1);
  }
}

struct Session
{
  DAVESessionHandle handle;

  Session(const char* user, const Wire& external_sender)
    : handle(daveSessionCreate(nullptr, "", [](const char*, const char* reason, void*) { failure = reason; }, nullptr))
  {
    daveSessionSetExternalSender(handle, external_sender.data(), external_sender.size());
    daveSessionInit(handle, 1, 7, user);
    daveSessionAddRecognizedUser(handle, "1");
    daveSessionAddRecognizedUser(handle, "2");
  }
  ~Session() { daveSessionDestroy(handle); }

  // Process one message; report its cost, and return the commit and welcome, if any.
  Wire proposals(const char* name, const Wire& message)
  {
    failure.clear();
    uint8_t* out = nullptr;
    size_t length = 0;
    const auto before = peak = live;
    const auto start = std::clock();
    daveSessionProcessProposals(handle, message.data(), message.size(), &out, &length);
    used = peak - before;
    std::printf("%s: %zu bytes, peak memory %zu bytes, %.0f ms CPU, %s\n", name, message.size(), used,
                1000.0 * double(std::clock() - start) / CLOCKS_PER_SEC,
                failure.empty() ? "accepted" : failure.c_str());
    auto result = Wire(out, out + length);
    daveFree(out);
    return result;
  }
  size_t used = 0;
};

// A proposals message: the revoke flag, then a length-prefixed list.
Wire message(bool revoke, const Wire& list)
{
  auto out = tls::ostream();
  out << revoke << bytes(list);
  return out.bytes();
}

Wire joined(const std::vector<MLSMessage>& messages)
{
  auto out = tls::ostream();
  for (const auto& item : messages) {
    out << item;
  }
  return out.bytes();
}

} // namespace

int main()
{
  const auto gateway = SignaturePrivateKey::generate(suite);
  const auto sender = tls::marshal(ExternalSender{ gateway.public_key, Credential::basic({ 9 }) });
  auto first = Session("1", sender);
  auto second = Session("2", sender);

  // As many commits of 4096 empty proposal references as one socket message holds.
  auto commit = Commit{};
  commit.proposals.resize(4096, ProposalOrRef{ ProposalRef{} });
  auto out = tls::ostream();
  out << ProtocolVersion::mls10 << WireFormat::mls_public_message
      << GroupContent{ group_id, 0, { ExternalSenderIndex{ 0 } }, {}, commit } << bytes{} << bytes{};
  const Wire one = out.bytes();
  auto commits = Wire{};
  while (commits.size() + one.size() + 8 < socket_limit) {
    commits.insert(commits.end(), one.begin(), one.end());
  }
  first.proposals("one commit", message(false, one));
  const auto one_commit = first.used;
  first.proposals("list of commits", message(false, commits));
  expect(!failure.empty(), "a list of commits is refused");
  expect(first.used < 2 * one_commit, "a list of commits stops at the first one");

  // Add the second member, revoke that, then add it again.
  uint8_t* package = nullptr;
  size_t length = 0;
  daveSessionGetMarshalledKeyPackage(second.handle, &package, &length);
  const auto add = external_proposal(suite, group_id, 0, { Add{ tls::get<KeyPackage>(Wire(package, package + length)) } },
                                     0, gateway);
  daveFree(package);
  const auto add_list = message(false, joined({ add }));
  expect(!first.proposals("add", add_list).empty(), "an add gives a commit");

  // More refs than are queued can never all match, so the list stops at that count.
  first.proposals("list of empty refs", message(true, Wire(socket_limit - 8, 0)));
  expect(!failure.empty(), "a list of unknown refs is refused");
  expect(first.used < 2 * 1024 * 1024, "a list of unknown refs stops at the queue size");
  const auto ref = suite.ref(var::get<PublicMessage>(add.message).authenticated_content());
  first.proposals("revoke", message(true, tls::marshal(ref)));
  expect(failure.empty(), "a queued proposal can be revoked");

  const auto answer = first.proposals("add again", add_list);
  auto stream = tls::istream(answer);
  auto own_commit = MLSMessage{};
  auto welcome = Welcome{};
  stream >> own_commit >> welcome;
  const auto commit_wire = tls::marshal(own_commit);
  const auto welcome_wire = tls::marshal(welcome);
  auto* committed = daveSessionProcessCommit(first.handle, commit_wire.data(), commit_wire.size());
  auto* joined_group = daveSessionProcessWelcome(second.handle, welcome_wire.data(), welcome_wire.size());
  const auto epoch = [](const Session& session) {
    uint8_t* data = nullptr;
    size_t size = 0;
    daveSessionGetLastEpochAuthenticator(session.handle, &data, &size);
    auto result = Wire(data, data + size);
    daveFree(data);
    return result;
  };
  expect(!epoch(first).empty() && epoch(first) == epoch(second), "both members reach the same epoch");
  daveCommitResultDestroy(committed);
  daveWelcomeResultDestroy(joined_group);

  // Each remove of the second member is valid alone, so only the count can stop this list early.
  auto removes = std::vector<MLSMessage>{};
  for (uint8_t i = 0; removes.size() < 4097; i++) {
    const auto content = GroupContent{ group_id, 1, { ExternalSenderIndex{ 0 } },
                                       bytes{ i, uint8_t(removes.size() >> 8) }, Proposal{ Remove{ LeafIndex{ 1 } } } };
    removes.emplace_back(PublicMessage::protect(
      AuthenticatedContent::sign(WireFormat::mls_public_message, content, suite, gateway, std::nullopt),
      suite, std::nullopt, std::nullopt));
  }
  first.proposals("4097 proposals", message(false, joined(removes)));
  expect(failure == "Too many queued proposals", "4097 proposals are refused by the count");
  removes.pop_back();
  first.proposals("4096 proposals", message(false, joined(removes)));
  expect(failure != "Too many queued proposals", "4096 proposals pass the count");

  std::puts("dave proposal list test passed");
  return 0;
}
