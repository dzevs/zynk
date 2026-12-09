lint:
    cargo fmt --check
    cargo clippy --all-targets --locked --offline -- -D warnings

check: lint
    cargo test --locked --offline
