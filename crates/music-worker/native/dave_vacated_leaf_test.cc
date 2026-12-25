// Build-time proof that a member who joined in a leaf that someone else left can apply
// the next commit from the other side of the tree (cisco/mlspp#473).
// Run by the worker Dockerfile against the installed libdave; exits non-zero on failure.
#include <dave/dave.h>
#include <mls/messages.h>

#include <cstdio>
#include <cstdlib>
#include <map>
#include <string>
#include <vector>

using namespace mlspp;

namespace {

using Wire = std::vector<uint8_t>;

const CipherSuite suite{ CipherSuite::ID::P256_AES128GCM_SHA256_P256 };
const bytes group_id = { 0, 0, 0, 0, 0, 0, 0, 7 };

std::string failure;

void expect(bool ok, const std::string& what)
{
  if (!ok) {
    std::fprintf(stderr, "dave vacated leaf test failed: %s (libdave said: %s)\n", what.c_str(), failure.c_str());
    std::exit(1);
  }
}

Wire take(uint8_t* data, size_t length)
{
  auto result = Wire(data, data + length);
  daveFree(data);
  return result;
}

struct Session
{
  DAVESessionHandle handle;

  Session(int user, const Wire& external_sender)
    : handle(daveSessionCreate(nullptr, "", [](const char*, const char* reason, void*) { failure = reason; }, nullptr))
  {
    daveSessionSetExternalSender(handle, external_sender.data(), external_sender.size());
    daveSessionInit(handle, 1, 7, std::to_string(user).c_str());
    for (int other = 1; other <= 7; other++) {
      daveSessionAddRecognizedUser(handle, std::to_string(other).c_str());
    }
  }
  Session(const Session&) = delete;
  ~Session() { daveSessionDestroy(handle); }

  Proposal add() const
  {
    uint8_t* data = nullptr;
    size_t length = 0;
    daveSessionGetMarshalledKeyPackage(handle, &data, &length);
    return { Add{ tls::get<KeyPackage>(take(data, length)) } };
  }

  Wire propose(const Wire& message) const
  {
    uint8_t* data = nullptr;
    size_t length = 0;
    daveSessionProcessProposals(handle, message.data(), message.size(), &data, &length);
    return take(data, length);
  }

  bool commit(const Wire& message) const
  {
    auto* result = daveSessionProcessCommit(handle, message.data(), message.size());
    const auto ok = !daveCommitResultIsFailed(result) && !daveCommitResultIsIgnored(result);
    daveCommitResultDestroy(result);
    return ok;
  }

  bool welcome(const Wire& message) const
  {
    auto* result = daveSessionProcessWelcome(handle, message.data(), message.size());
    const auto ok = result != nullptr;
    daveWelcomeResultDestroy(result);
    return ok;
  }

  Wire epoch() const
  {
    uint8_t* data = nullptr;
    size_t length = 0;
    daveSessionGetLastEpochAuthenticator(handle, &data, &length);
    return take(data, length);
  }
};

struct Group
{
  SignaturePrivateKey gateway = SignaturePrivateKey::generate(suite);
  Wire sender = tls::marshal(ExternalSender{ gateway.public_key, Credential::basic({ 9 }) });
  std::map<int, Session> members;
  epoch_t epoch = 0;

  Group() { members.try_emplace(1, 1, sender); }

  // The gateway proposes some joins or the leave of one leaf, and picks this member's commit.
  void change(int committer, const std::vector<int>& joining, int leaving = 0, uint32_t leaf = 0)
  {
    auto joiners = std::map<int, Session>{};
    auto proposals = std::vector<Proposal>{};
    for (const auto user : joining) {
      proposals.push_back(joiners.try_emplace(user, user, sender).first->second.add());
    }
    if (leaving != 0) {
      members.erase(leaving);
      proposals.push_back({ Remove{ LeafIndex{ leaf } } });
    }
    auto list = tls::ostream();
    for (const auto& proposal : proposals) {
      list << external_proposal(suite, group_id, epoch, proposal, 0, gateway);
    }
    auto message = tls::ostream();
    message << false << bytes(list.bytes());

    auto answer = Wire{};
    for (const auto& [user, session] : members) {
      const auto own = session.propose(message.bytes());
      expect(!own.empty(), "member " + std::to_string(user) + " answers the proposals");
      if (user == committer) {
        answer = own;
      }
    }
    auto stream = tls::istream(answer);
    auto commit = MLSMessage{};
    stream >> commit;
    // The case needs a join whose commit has no path: the joiner then gets no key for
    // the parent node above its leaf.
    const auto content = var::get<PublicMessage>(commit.message).authenticated_content().content;
    expect(var::get<Commit>(content.content).path.has_value() == (leaving != 0), "only a leave has a path");
    for (const auto& [user, session] : members) {
      expect(session.commit(tls::marshal(commit)), "member " + std::to_string(user) + " applies the commit");
    }
    if (!joining.empty()) {
      auto welcome = Welcome{};
      stream >> welcome;
      for (const auto& [user, session] : joiners) {
        expect(session.welcome(tls::marshal(welcome)), "member " + std::to_string(user) + " joins");
      }
    }
    members.merge(joiners);
    epoch++;
    const auto expected = members.at(committer).epoch();
    for (const auto& [user, session] : members) {
      expect(!expected.empty() && session.epoch() == expected, "member " + std::to_string(user) + " is in the epoch");
    }
  }
};

} // namespace

int main()
{
  auto group = Group();
  // Members 1 to 6 are in leaves 0 to 5. The commit for the leave of member 4 gives
  // the parent node of leaves 0 to 3 a key.
  group.change(1, { 2, 3, 4, 5, 6 });
  group.change(1, {}, 4, 3);
  // Member 7 joins in that leaf, and never gets the key of that parent node.
  group.change(1, { 7 });
  // Member 5 is on the other side of the tree. It encrypts its path once to that parent
  // node and once to member 7's own leaf, and member 7 must take the second one.
  group.change(5, {}, 6, 5);
  // Member 7 holds the keys of the new epoch, so it can commit too.
  group.change(7, {}, 5, 4);

  std::puts("dave vacated leaf test passed");
  return 0;
}
