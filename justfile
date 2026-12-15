lint:
    cargo fmt --check
    cargo clippy --all-targets --locked --offline -- -D warnings

check: lint
    cargo nextest run --all-targets --locked --offline --retries 0 --no-fail-fast --no-tests fail
    cargo test --doc --locked --offline
    node --test scripts/*.test.mjs

gate:
    node scripts/gate.mjs

# Additional contract subsets, never a replacement for check or full.
parity:
    node scripts/parity.mjs

full:
    cargo nextest run --all-targets --locked --offline --retries 0 --no-fail-fast --no-tests fail
    cargo test --doc --locked --offline
    cargo clippy --all-targets --features fastembed --locked --offline -- -D warnings
    cargo nextest run --all-targets --features fastembed --locked --offline --retries 0 --no-fail-fast --no-tests fail
    cargo test --doc --features fastembed --locked --offline
    node --test scripts/*.test.mjs

release-audit:
    cargo build --release --locked --offline
    node scripts/release-audit.mjs "${CARGO_TARGET_DIR:?set an isolated CARGO_TARGET_DIR}/release/zynk"

# Explicit invocation avoids any change to this repository's shared Git config.
pre-commit:
    sh .githooks/pre-commit

commit-message file:
    sh .githooks/commit-msg "{{file}}"
