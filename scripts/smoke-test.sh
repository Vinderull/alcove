#!/usr/bin/env bash
# Host-only Alcove smoke test.
#
# Requires KVM, a systemd user session, and an already configured profile.
# Starts/uses the profile, verifies guest tooling, and optionally runs a
# devcontainer command when ALCOVE_SMOKE_DEVCONTAINER_DIR is set to a guest path.
#
# Usage:
#   scripts/smoke-test.sh <profile>
#   ALCOVE_SMOKE_DEVCONTAINER_DIR=/home/<user>/projects/my-project \
#     scripts/smoke-test.sh <profile>
#   ALCOVE_BIN=target/debug/alcove scripts/smoke-test.sh <profile>
set -euo pipefail

die() {
    printf 'smoke-test: %s\n' "$*" >&2
    exit 1
}

profile="${1:-${ALCOVE_SMOKE_PROFILE:-}}"
if [[ -z "$profile" ]]; then
    die "usage: $0 <profile> (or set ALCOVE_SMOKE_PROFILE)"
fi

alcove_bin="${ALCOVE_BIN:-alcove}"
command -v "$alcove_bin" >/dev/null 2>&1 || die "alcove binary not found: $alcove_bin"

for binary in qemu-system-x86_64 qemu-img xorriso curl ssh systemctl; do
    command -v "$binary" >/dev/null 2>&1 || die "missing host prerequisite: $binary"
done
[[ -x /usr/libexec/virtiofsd ]] || die "missing host prerequisite: /usr/libexec/virtiofsd"
[[ -r /dev/kvm && -w /dev/kvm ]] || die "/dev/kvm is not readable/writable"
[[ -n "${XDG_RUNTIME_DIR:-}" && -d "$XDG_RUNTIME_DIR" ]] || die "XDG_RUNTIME_DIR is not set or missing"
systemctl --user show-environment >/dev/null 2>&1 || die "systemd user session is not available"

echo "smoke-test: starting profile '$profile'"
"$alcove_bin" -p "$profile" up
"$alcove_bin" -p "$profile" status

echo "smoke-test: checking guest tooling"
"$alcove_bin" -p "$profile" ssh -- sh -c '
set -e
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
hostname
test -x "$HOME/.local/bin/omp"
test "$(command -v omp)" = "$HOME/.local/bin/omp"
echo "omp: $(command -v omp)"
omp --version
devcontainer --version
podman --version
test -x /usr/local/bin/with-dev
echo "with-dev: present"
systemctl --user is-active --quiet podman.socket
echo "podman.socket: active"
'

if [[ -n "${ALCOVE_SMOKE_DEVCONTAINER_DIR:-}" ]]; then
    remote_dir="$ALCOVE_SMOKE_DEVCONTAINER_DIR"
    echo "smoke-test: running devcontainer in $remote_dir"
    remote_cmd="cd $(printf '%q' "$remote_dir") && with-dev sh -c 'echo devcontainer-ok'"
    "$alcove_bin" -p "$profile" ssh -- bash -lc "$remote_cmd"
fi

echo "smoke-test: ok (profile '$profile' left running; use 'alcove -p $profile down' to stop)"
