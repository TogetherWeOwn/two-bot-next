# First round: 3 of 10 music runs failed

The command for this round ran on 2026-12-22 from 23:41:45 to 23:54:04 UTC, including any wait for a lock shared with other jobs. It alternated the old and new images five times.
It is separate from the final round in [`final-round.jsonl`](final-round.jsonl), which ran later with a changed test harness.

| check | image | passed | failed |
|---|---|---|---|
| bot | before | 5 | 0 |
| bot | after | 5 | 0 |
| music | before | 3 | 2 |
| music | after | 4 | 1 |

All three failures had the same message: `the listener heard 59`. The check expected 60 encrypted datagrams.
Both images failed, so this round does not point to the smaller image as the cause.

## What survives

The blocks below are copied from the saved command output. `base` is the old image and `trim` is the new one.
No quoted line was edited. The lines around them were left out: start and end times, a load line, the exit status, and row counts that named a private file path.

The summary, printed when the round ended:

```text
{'check': 'music', 'image': 'base', 'failed': 'FAIL the listener heard 59\n'}
{'check': 'music', 'image': 'trim', 'failed': 'FAIL the listener heard 59\n'}
{'check': 'music', 'image': 'base', 'failed': 'FAIL the listener heard 59\n'}
exp3460-bot:base sigterm_to_exit_s median 0.73 range 0.47 2.48 n 5
exp3460-bot:trim sigterm_to_exit_s median 0.92 range 0.16 2.83 n 5
exp3460-bot:base start_to_ready_s median 1.0 range 0.75 3.33 n 5
exp3460-bot:trim start_to_ready_s median 1.6 range 0.63 3.31 n 5
exp3460-music:base listener_sigterm_to_exit_s median 1.65 range 0.71 2.4 n 3
exp3460-music:trim listener_sigterm_to_exit_s median 0.535 range 0.18 0.79 n 4
exp3460-music:base median_gap_ms median 20.1 range 19.9 20.2 n 3
exp3460-music:trim median_gap_ms median 20.2 range 20.1 20.2 n 4
exp3460-music:base session_sigterm_to_exit_s median 2.73 range 1.61 4.36 n 3
exp3460-music:trim session_sigterm_to_exit_s median 3.2800000000000002 range 1.38 5.75 n 4
```

Rows 13 to 16 of 20, printed at 23:51:52. The command cut each row at 200 characters:

```text
{"check": "bot", "image": "exp3460-bot:base", "readyz": 200, "components": {"process": "ready", "gateway": "ready", "database": "ready", "token_invalid": "ready"}, "start_to_ready_s": 0.77, "sigterm_t
{"check": "music", "image": "exp3460-music:base", "receipt": 200, "opus_frames_sent": 55, "voice_server_frames": 60, "listener_datagrams": 60, "dave_group": true, "opus_payload_bytes": 14046, "rtp_byt
{"check": "bot", "image": "exp3460-bot:trim", "readyz": 200, "components": {"process": "ready", "gateway": "ready", "database": "ready", "token_invalid": "ready"}, "start_to_ready_s": 0.64, "sigterm_t
{"check": "music", "image": "exp3460-music:trim", "receipt": 200, "opus_frames_sent": 55, "voice_server_frames": 60, "listener_datagrams": 60, "dave_group": true, "opus_payload_bytes": 14046, "rtp_byt
```

## Missing raw records

None of these can be recovered, and nothing here replaces them with an estimate.

- **MISSING: the 20 result rows of this round.** The file was deleted during cleanup and was never committed. Only the text above is left.
- **MISSING: which repetition each failure belongs to.** The fourth repetition passed for both music images. The other positions are unknown.
- **MISSING: how many datagrams the fake voice server sent on in the failed runs.** The failure message printed only the listener's count.
- **MISSING: the fake server's record and the worker logs of the failed runs.** They were deleted with the containers.
- **MISSING: which datagram the listener did not count.** No version of the harness records that.

## The announcement delay experiment

The player announces its audio stream with a Speaking message over TLS, then sends audio over UDP.
In `crates/music-worker/src/voice.rs`, the listener counts a datagram only after it has read that message and its encrypted group is ready.
So a datagram that overtakes the message is not counted.

The experiment made the fake server wait 0.1 seconds before it passed the Speaking message on. It ran three times, on the old music image only.
The saved output keeps the last line of each run:

```text
FAIL the listener heard 53
FAIL the listener heard 53
FAIL the listener heard 53
 23:55:17 up 58 days,  1:49,  1 user,  load average: 30.92, 43.91, 44.89
```

This shows that a late Speaking message lowers the count. It does not prove what caused the three failures at 59.
The experiment had no undelayed runs beside it, and it did not test the new image. At one packet per 20 ms, 0.1 seconds accounts for about 5 datagrams, not 7. The other 2 are unexplained.

The experiment was repeated on 2026-12-23 with a full build of the old image. The first-round harness counted 60 without the delay, in one run on each image.
With the 0.1 second delay on the old image, all three runs counted 53. [`repeat-runs.jsonl`](repeat-runs.jsonl) has these new rows.
The repeat supports the same conclusion. It did not reproduce a count of 59.

## What changed before the final round

Three changes went in together, so the final round cannot show whether any one of them mattered:

1. **Relay delay.** The fake server holds each audio datagram for 0.25 seconds before it sends it to the listener.
2. **Leave delay.** The fake server waits 0.5 seconds before it tells the listener that the player left. The listener stops counting when it reads that message.
3. **A wait in `run.py`.** The check stops the listener only after the fake server has sent on all 60 datagrams.

These delays put messages in an order that a real voice server does not promise. The final round therefore tests transport in that fixed order. It does not test the first round's undelayed order.

## Repeat the first round's harness

[`first-round-harness.patch`](first-round-harness.patch) undoes those three changes. Its code was compared with the harness recovered from the saved edit history, and only comments and one constant's name differ.
[`announcement-delay.patch`](announcement-delay.patch) adds the 0.1 second wait on top. The [README](../README.md#repeat-it) has the commands.
