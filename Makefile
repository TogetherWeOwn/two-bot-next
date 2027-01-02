SHELL := bash
.DEFAULT_GOAL := check
TEST_ARGS ?=

export RUSTC_WRAPPER ?= $(shell command -v sccache 2>/dev/null)

.PHONY: setup fmt fmt-check lint typecheck test deny build check check-changed staged staged-migrations staged-python python-check

setup:
	cargo fetch --locked
	git config --get core.hooksPath >/dev/null || git config core.hooksPath .githooks

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all --check

lint:
	cargo clippy --workspace --lib --bins --all-features --locked -- -D warnings
	cargo clippy --workspace --tests --examples --benches --all-features --locked -- \
	  -D warnings \
	  -A clippy::unwrap_used \
	  -A clippy::expect_used \
	  -A unfulfilled_lint_expectations

typecheck:
	cargo check --workspace --all-targets --locked

test:
	cargo test --workspace --locked $(TEST_ARGS)

deny:
	cargo deny check

build:
	cargo build --workspace --release --locked

check: fmt-check lint typecheck test deny

check-changed:
	bash scripts/check-changed.sh

python-check:
	bash scripts/lint-python.sh

staged-python:
	@bash scripts/lint-python.sh --staged

staged: staged-python staged-migrations fmt-check lint

# Checks a copy of the tree Git is about to commit, not the working files. `write-tree`
# follows `git commit <path>` and leaves out files marked with `git add -N`.
staged-migrations:
	@mkdir -p target/staged
	@tree=$$(git write-tree) && \
	GIT_DIR="$$(git rev-parse --absolute-git-dir)" GIT_INDEX_FILE="$(CURDIR)/target/staged.index" \
		GIT_WORK_TREE="$(CURDIR)/target/staged" git read-tree --reset -u "$$tree"
	@PYTHONDONTWRITEBYTECODE=1 python3 target/staged/scripts/check-migrations.py || \
		{ echo "Fix the reported migration errors, then stage the changes." >&2; exit 1; }
	@target/staged/scripts/shared-check migrations --staged || \
		{ echo "Fix the reported migration errors, then stage the changes." >&2; exit 1; }
