# Local and CI checks. VM boot/provision/devcontainer smoke tests require
# host KVM and a systemd user session, so they are intentionally not here.
default: ci

ci: ci-test ci-lint ci-musl

ci-test:
    cargo test --quiet

ci-lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

ci-musl:
    cargo build --release --target x86_64-unknown-linux-musl
    target/x86_64-unknown-linux-musl/release/alcove --version
