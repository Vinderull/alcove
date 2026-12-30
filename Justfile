# Local and CI checks. VM boot/provision/devcontainer smoke tests require
# host KVM and a systemd user session, so they are intentionally not here.
default: ci

ci: ci-test ci-lint ci-musl ci-audit

ci-test:
    cargo test --locked --quiet

ci-lint:
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings

ci-musl:
    cargo build --release --locked --target x86_64-unknown-linux-musl
    target/x86_64-unknown-linux-musl/release/alcove --version

ci-audit:
    cargo audit

# Host-only VM smoke test; requires KVM, systemd user session, and a profile.
smoke profile:
    ./scripts/smoke-test.sh {{quote(profile)}}

# Template clone smoke test; requires KVM and a disposable profile/config.
smoke-template:
    ./scripts/template-smoke-test.sh

# Fast template clone check reusing an existing local template.
smoke-template-fast:
    ./scripts/template-smoke-test.sh --fast

# Build the static release binary under a stable upload filename.
build-release:
    cargo build --release --locked --target x86_64-unknown-linux-musl
    install -m 0755 target/x86_64-unknown-linux-musl/release/alcove target/alcove-x86_64-unknown-linux-musl
    cd target && sha256sum alcove-x86_64-unknown-linux-musl > alcove-x86_64-unknown-linux-musl.sha256

# Verify VERSION is plain X.Y.Z and equals the Cargo.toml [package] version.
release-check version:
    printf '%s\n' {{quote(version)}} | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
        || { printf 'error: release-check VERSION must be plain X.Y.Z, got %s\n' {{quote(version)}} >&2; exit 1; } \
        ; actual="$(sed -n '/^\[package\]$/,/^\[/s/^version = "\([^"]*\)"$/\1/p' Cargo.toml)" \
        ; test -n "$actual" \
        || { printf 'error: no [package] version found in Cargo.toml\n' >&2; exit 1; } \
        ; test "$actual" = {{quote(version)}} \
        || { printf 'error: VERSION %s does not match the Cargo.toml package version %s\n' {{quote(version)}} "$actual" >&2; exit 1; }

# Create and push the validated vVERSION tag; the release workflow publishes it.
release version: (release-check version)
    git tag v{{quote(version)}}
    git push origin v{{quote(version)}}
