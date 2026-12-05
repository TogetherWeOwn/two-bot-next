# Statbot pre-apply evidence record

Draft for one protected history page. The protected run fills the placeholders
using restricted evidence references. Keep credentials, raw Discord payloads
and member data out of this record.

Complete the record against a release with the
[protected runner and its 120-second cap](https://github.com/TogetherWeOwn/two-bot-next/pull/3104)
and [live capture readiness](https://github.com/TogetherWeOwn/two-bot-next/pull/3154).

| Evidence | Protected-run record |
| --- | --- |
| Same-release disclosure | `[release SHA]`, `[published policy URL and revision]`, `[publication verified at UTC]`. Confirm the live policy covers the approved Discord history scope before any apply. Use the [website disclosure draft](#website-disclosure-draft). |
| Approved scope | `[guild ID]`, `[announcement channel ID]`, `[reviewer and approval reference]`, `[365-day public-history evidence]`. Verify this one channel stayed public throughout the lookback and passes the current channel and parent eligibility checks. Record the protected Environment's scoped database and Discord access checks at `[evidence reference]`. |
| Capture readiness | `[qualified deployment SHA]`, `[readiness and controlled capture smoke evidence with UTC time]`, `[retention Execute evidence]`. Confirm HTTP 200 with `statbot_capture_active: true` from `/readyz` on that deployment and verify retention is executing. |
| Cursor and preview | `[exclusive capture-start snowflake]`, `[stored checkpoint or start]`, `[row and time caps]`, `[approved dry-run link]`, `[source row count and verdict]`. Use the same scope, cutoff, checkpoint and caps for preview and apply. Use `start` only with no stored checkpoint. Otherwise pin the exact stored snowflake. Cap the run at one page, 100 source rows and 120 seconds. |
| Scoped restore rehearsal | `[backup reference and UTC time]`, `[isolated copy branch and readback evidence]`, `[rehearsal verdict]`. At apply, the backup must be from the same UTC day and at most two hours old. On the isolated copy, check the cursor and affected-day baseline, then verify the page and its inverse against the expected raw keys, daily counts and cursor. The protected runner requires the rehearsal to pass before it commits the page. |

Hold on missing or mismatched evidence. An empty preview calls for no history
write. Recheck the checkpoint before retrying an uncertain run. For a committed
page, retain `[run link and scoped receipt]` with the same backup reference.
The receipt binds the checkpoint timestamp, baseline hash, raw row count and affected
day count for recovery.

The [scoped preview and restore fixtures](../crates/cutover/tests/backfill_metadata_storage.rs)
exercise checkpoint refusal, an empty preview with untouched history tables,
and isolated apply and reversal with unrelated scope preserved. Live values
and verdicts come from the protected run.

## Website disclosure draft

Privacy policy copy for `[release revision]`. Fill in the effective date and
approved channel for the same website release.

### Discord activity history

Effective [date], Together We Own uses Discord activity metadata to measure
server and channel activity. To fill gaps in the activity totals, we may read
up to 365 days of message history from [approved public announcements channel].
This import is limited to that channel and to messages sent before live
activity capture began.

For recent messages, we may keep the message, channel and author IDs and the
message timestamp within the 30-day window for individual records. Older
eligible messages contribute only to daily totals for the channel. Those totals
contain no author IDs or individual message records. We do not store message
text, attachments or embeds from this import.

You can use `/privacy opt-out` in the server to stop analytics linked to your
account and remove existing analytics records that identify you there. The
history import honors analytics opt-outs and covered deletion requests.
Anonymous totals can remain because they contain no information identifying
who contributed to them.
