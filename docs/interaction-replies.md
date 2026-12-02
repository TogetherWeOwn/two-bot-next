# Interaction reply lifecycle

The router's async entry point is `two_bot_discord::dispatch_interaction`.
`route_interaction` remains the pure selection API; by itself it does not send
replies. The bot's `CommandRuntime` now receives gateway interactions and uses
`response_for_slash` for refusals and unknown slash names. Its sticky/feed
handlers still use their existing explicit defer/edit paths; adopting the shared
lifecycle there is separate feature wiring, not a second dispatcher hidden in
this change.

## Adapting existing feature functions

Construct `InteractionReplyTransport::new(&executor, &interaction)` and pass it
with the router, interaction and `DispatchOptions` to `dispatch_interaction`.
The closure receives the selected `RoutedInteraction` and a `ReplySession`:
call the existing feature function, then map its outcome to
`InteractionReply::new(content, ephemeral)`. Existing `InteractionHandler`
registration and feature function signatures are unchanged. No DB or REST
client is added to core routing.

Set `DispatchOptions.ephemeral` from the command/component's visibility policy
before execution. Do not infer it from user input. `reply_policy` defaults to
2 seconds; `ReplyPolicy::new(Duration::from_millis(...))` overrides it and
rejects budgets of 3 seconds or more. This is the time to **start** an ACK, not
a guarantee of delivery: callers must leave network headroom and dispatch
promptly after receiving the event. DB lookups performed before dispatch are
outside the timer. Handlers must yield and offload blocking work; an async
timer cannot interrupt synchronous CPU work.

Handlers that ACK early must use `session.respond(...)` or
`session.defer(ephemeral)`, not raw HTTP. The session serializes them with the
auto-defer timer, so exactly one initial callback is sent. On completion the
wrapper edits an acknowledged original instead of sending another callback.
If private progress replaces a public deferred original, the transport returns
that followup's message ID and subsequent progress/completion edits target that
same replacement, not the deleted `@original`. Feature handler signatures do
not change; the transport contract returns an optional created-followup ID.
It does not cancel the handler when the budget expires or detach tasks.

## Reply and error contract

| State at completion | Success | Error/panic |
| --- | --- | --- |
| No ACK | type 4 callback | type 4 ephemeral callback |
| Ephemeral type 5 defer | PATCH original | PATCH original (still private) |
| Public type 5 defer | PATCH original | DELETE public placeholder, POST ephemeral followup |
| Handler already replied | PATCH original | POST ephemeral followup |
| Private followup replaced original | PATCH followup by returned message ID | POST ephemeral followup |

Discord fixes visibility at the initial ACK; PATCH cannot turn a public
original ephemeral. A private success returned after a public defer also
replaces the placeholder with an ephemeral followup. For success after any
other ACK, visibility remains that of the original, so the adapter must use a
consistent policy. Errors after an early reply never overwrite that public
message with error content.

Every handler `Err` and unwind panic (both future construction and polling)
logs `reference` and the internal error at ERROR level. The only error text
sent to Discord is `Something went wrong (ref XXXXXXXXXXXXX). Please try again — if
it keeps happening, share this reference with a server admin.`. Inside an
interaction flow the reference is the flow's 13-character `ref`, the
interaction id in Crockford base-32 (`crates/core/src/reference.rs`), and the
same value is the `ref` field on every log line of the flow
(`docs/logging.md`). Outside a flow it falls back to eight random hex digits.
Neither form contains an interaction token or user data. Once a flow records a
failure, any later reply, edit or followup the executor sends for it ends with
a `-# Ref: <ref>` line (see "Member-visible references" in `docs/logging.md`). Transport failures
are returned to the caller, not falsely reported as successful replies.
Failed/uncertain callbacks are not retried: Discord may already have received
the ACK. Failed progress edits preserve that known ACK and any replacement
message identity so a propagated handler error can still send a private generic
followup. A failed callback abandons this wrapper's pending handler rather than
performing blind retries; a handler error/panic that finished during the
in-flight callback is logged with its reference even when the callback fails.
No delivery guarantee is made while Discord is
unavailable. Panic isolation needs `panic = "unwind"`, including the release
profile; it cannot isolate process aborts or double panics in destructors.

Unknown slash names and disabled/missing custom rows inside the configured
guild receive the ephemeral unknown-command reply (re-pick from `/`); unknown
component/modal IDs receive the ephemeral expired-control reply (re-run the
command for a fresh control). Permission denials name the Discord permission
and who grants it; disabled features name the admin-only host-setting enable
path. Guild fences, ping and autocomplete retain their existing behaviour.
Routing does not authorize any feature side effects.

Text replies cap content at 2000 Unicode scalars and suppress all mentions.
The transport carries the selected interaction's IDs/token and deliberately
has no Debug implementation. Callback, edit, deletion and followup operations
use the existing ActionExecutor's unpaced interaction lane, not moderation
pacing or retry loops.

### Stale-control ownership and fallthrough

`CommandRuntime::on_interaction` answers exactly one expired-control reply
(type 4, ephemeral, `EXPIRED_COMPONENT_REPLY`) for genuinely unowned,
in-scope controls, and stays silent everywhere else:

- Router-`Unknown` components and modal submits in the configured guild are
  unowned and get the reply. Foreign/missing guilds route `Ignore` and stay
  silent, as do known ids on disabled surfaces (the router yields `Ignore`
  while the surface gate is off).
- Stale self-role references — a `two:self-role:` id that parses but names
  a removed panel, a replaced source message (in any channel), or a removed
  option — get the reply with zero role/store mutation. Malformed ids and
  shapes stay silent.
- Voice-owned controls belong to the voice sink, which answers each exactly
  once: the runtime stays silent and never double-acknowledges. Ownership is
  `voice_claims_custom_id`, shared with the sink: bare `two:voice:` ids that
  parse, runtime join buttons with the 32-hex worker-epoch suffix, and
  `votekick:<vote>:yes|no` ballots. A `two:voice:`-prefixed id that fails
  `parse_voice_custom_id` is unowned (a prefix alone never claims ownership)
  and gets the reply.
- Router-claimed controls on live surfaces (onboarding pickers, tickets)
  stay silent even with no service attached: recognized but unserved is not
  stale.
- Bot authors stay silent, and foreign applications stay silent once boot
  arms the application fence. Slash behavior is untouched: unknown names
  keep `UNKNOWN_COMMAND_REPLY`.

Pinned by `crates/bot/src/stale_control_expired_reply_acceptance_tests.rs`
(9 stale-reply cases, 12 silence/ownership controls) driving
`CommandRuntime::on_interaction` against a loopback mock.

## Legacy source parity

Read against `TogetherWeOwn/two-bot` main on 2026-09-30:

- `src/discord/onboarding.ts` defers with `MessageFlags.Ephemeral` then calls
  `editReply({ content })`. This corresponds to callback type 5, flags 64,
  followed by PATCH `/webhooks/{application}/{token}/messages/@original`.
- `test/unit.interaction-reply.test.ts` does **not** test generic error copy or
  universal auto-defer. It tests `test/helpers/interactionReply.ts`: an edit of
  the selected interaction token is final delivery, accepting either literal
  `@original` or percent-encoded `%40original`. A type 5 deferred callback alone
  is not completion. GETs, other tokens and `@original-extra` are ignored.
- That test intentionally returns captured empty content rather than treating
  it as missing, and selects the **first** matching edit: a later correct edit
  must not conceal a wrong first reply. The new wire regression likewise
  asserts the first callback/edit and the exact selected token/original path.
- Intentional improvements, not claims of legacy byte parity: deadline-driven
  rather than unconditional defer; correlation-only generic errors with a retry
  hint; private error followups for already-public ACKs; split unknown-command
  vs expired-control replies; actionable denial copy (Discord permission names,
  who to ask, admin-only host-setting enable path).

## Evidence

`crates/core/tests/reply_lifecycle.rs` uses paused time and an in-memory
transport: slow/fast handlers, configurable budget, early ACK races, errors
with matching captured logs, private/public deferred failures, construction
and polling panics followed by a healthy interaction, early-reply failure,
uncertain transport failure and Unicode limits.

`crates/discord/tests/interaction_routing.rs` sends through the real executor
and Twilight request builders into `MockRest` on loopback. It asserts type 5
then PATCH original for both visibility policies, mention suppression,
consistent unknown/refusal callbacks, guild fencing and the DELETE/private
followup sequence. These tests do not contact production/staging or a DB.

`crates/bot/src/command_runtime_tests.rs` additionally verifies the current
sticky/feed runtime's immediate unknown-command callback: type 4, flags 64,
the same uniform text, no mentions, and no other REST effects. Unknown and known
non-moderation commands in foreign/missing guilds still produce no callbacks.
