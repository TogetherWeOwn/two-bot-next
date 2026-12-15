// Runs the B3 permission cases against the probe (b3-probe.ts) and restores every overwrite it sets.
// Receipts carry case names and statuses only, never a room, member or guild ID.
const VIEW = 1n << 10n, CONNECT = 1n << 20n, APP_COMMANDS = 1n << 31n;

/** Each case: which overwrite to set on the member in the fixture room, where the member is, and the answer per revision.
 * 422 means the start passed presence and permission and stopped at the offline NNTune lookup; 403 is a refusal. */
export const CASES = [
  { name: "present, permitted", room: "room", deny: 0n, expect: { baseline: 422, candidate: 422 } },
  { name: "resume without a session", room: "room", deny: 0n, action: "resume", expect: { baseline: 404, candidate: 404 } },
  { name: "previous without a session", room: "room", deny: 0n, action: "previous", expect: { baseline: 404, candidate: 404 } },
  { name: "present, Use Application Commands denied", room: "room", deny: APP_COMMANDS, expect: { baseline: 422, candidate: 403 } },
  { name: "present, Connect denied", room: "room", deny: CONNECT, expect: { baseline: 422, candidate: 403 } },
  // Last of the overwrites: Discord may drop a member from a room they can no longer see, so `present` is recorded per case.
  { name: "present, View Channel denied", room: "room", deny: VIEW, expect: { baseline: 422, candidate: 403 } },
  { name: "absent from the target room", room: "other", deny: 0n, expect: { baseline: 422, candidate: 403 } },
];

/**
 * @param {{ revision: "baseline" | "candidate", fixture: { room: string, other: string, member: string },
 *   probe: (action: string, channel: string, member: string) => Promise<{ status: number, kind: string | null }>,
 *   discord: { deny: (room: string, member: string, bits: bigint) => Promise<void>, clear: (room: string, member: string) => Promise<boolean>,
 *     voice: (member: string) => Promise<string | null> } }} run
 */
export async function runCases({ revision, fixture, probe, discord }) {
  const receipts = [];
  try {
    for (const { name, room, deny, action = "play", expect } of CASES) {
      const channel = fixture[room];
      let answer, present, restored, error = null;
      try {
        if (deny) await discord.deny(fixture.room, fixture.member, deny);
        present = (await discord.voice(fixture.member)) === channel;
        answer = await probe(action, channel, fixture.member);
      } catch (failure) {
        error = failure instanceof Error ? failure.message : "failed";
      } finally {
        if (deny) restored = await discord.clear(fixture.room, fixture.member);
      }
      const expected = expect[revision];
      receipts.push({ case: name, action, present: present ?? null, status: answer?.status ?? null, kind: answer?.kind ?? null,
        expected, ok: !error && answer?.status === expected && (deny ? restored === true : true), ...(deny ? { restored } : {}), ...(error ? { error } : {}) });
      if (error) break;
    }
  } finally {
    receipts.push({ case: "final restore", restored: await discord.clear(fixture.room, fixture.member).catch(() => false) });
  }
  return receipts;
}

const SNOWFLAKE = /^[1-9][0-9]{16,19}$/;

/** Live use from the workflow: PROBE_URL, PROBE_KEY, B3_FIXTURE (JSON) and ADMIN_TOKEN, plus B3_REVISION and GUILD_ID. */
async function main() {
  const { PROBE_URL, PROBE_KEY, B3_FIXTURE, ADMIN_TOKEN, B3_REVISION, GUILD_ID } = process.env;
  const fixture = JSON.parse(B3_FIXTURE ?? "null");
  if (!PROBE_URL?.startsWith("https://") || !/^[a-f0-9]{64}$/.test(PROBE_KEY ?? "") || !ADMIN_TOKEN || !SNOWFLAKE.test(GUILD_ID ?? "")
    || (B3_REVISION !== "baseline" && B3_REVISION !== "candidate")
    || ![fixture?.room, fixture?.other, fixture?.member].every((id) => SNOWFLAKE.test(id ?? "")) || fixture.room === fixture.other) {
    console.error("b3 run: incomplete configuration");
    process.exit(2);
  }
  const api = (path, init = {}) => fetch(`https://discord.com/api/v10${path}`, {
    ...init, redirect: "manual", signal: AbortSignal.timeout(10_000),
    headers: { authorization: `Bot ${ADMIN_TOKEN}`, "content-type": "application/json", "x-audit-log-reason": "TWO Staging B3 music permission probe" },
  });
  const discord = {
    deny: async (room, member, bits) => {
      const response = await api(`/channels/${room}/permissions/${member}`, { method: "PUT", body: JSON.stringify({ type: 1, allow: "0", deny: String(bits) }) });
      if (response.status !== 204) throw Error(`overwrite refused (${response.status})`);
    },
    clear: async (room, member) => {
      const response = await api(`/channels/${room}/permissions/${member}`, { method: "DELETE" });
      return response.status === 204 || response.status === 404;
    },
    voice: async (member) => {
      const response = await api(`/guilds/${GUILD_ID}/voice-states/${member}`);
      return response.status === 200 ? (await response.json()).channel_id ?? null : null;
    },
  };
  const probe = async (action, channel_id, member_id) => {
    const response = await fetch(`${PROBE_URL}/b3-probe`, { method: "POST", redirect: "manual", signal: AbortSignal.timeout(20_000),
      headers: { authorization: `Bearer ${PROBE_KEY}`, "content-type": "application/json" }, body: JSON.stringify({ action, channel_id, member_id }) });
    if (response.status !== 200) throw Error(`probe answered ${response.status}`);
    return response.json();
  };
  const receipts = await runCases({ revision: B3_REVISION, fixture, probe, discord });
  console.log(JSON.stringify({ revision: B3_REVISION, receipts }, null, 2));
  if (!receipts.every((receipt) => receipt.ok ?? receipt.restored)) process.exit(1);
}

if (import.meta.url === `file://${process.argv[1]}`) await main();
