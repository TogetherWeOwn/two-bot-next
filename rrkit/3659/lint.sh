cd ~/w3659/clean; export PATH=/usr/local/cargo/bin:$PATH CARGO_TARGET_DIR=~/w3651/target-lint CARGO_INCREMENTAL=0; rustc -V
cargo clippy -q --locked -p two-bot-core -p two-bot-discord --features two-bot-core/db,two-bot-discord/db --all-targets -- -D warnings 2>&1 | tail -5; echo "clippy core+discord exit=${PIPESTATUS[0]}"
cargo clippy -q --locked -p two-bot --all-targets -- -D warnings 2>&1 | tail -5; echo "clippy bot exit=${PIPESTATUS[0]}"
