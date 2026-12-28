# Voice ownership and worker reply tests

Both suites run with the library's unit tests:

- `crates/bot/src/voice_ownership_receipt_acceptance_tests.rs`
- `crates/bot/src/voice_worker_reply_acceptance_tests.rs`

```sh
cargo test --locked -p two-bot --lib -- ownership_receipt_acceptance worker_reply_acceptance
```

The handoff record that used to be here is in this file's Git history.
