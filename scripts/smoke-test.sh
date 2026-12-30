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

for binary in qemu-system-x86_64 qemu-img xorriso passt curl ssh systemctl; do
    command -v "$binary" >/dev/null 2>&1 || die "missing host prerequisite: $binary"
done
[[ -x /usr/libexec/virtiofsd ]] || die "missing host prerequisite: /usr/libexec/virtiofsd"
[[ -r /dev/kvm && -w /dev/kvm ]] || die "/dev/kvm is not readable/writable"
[[ -n "${XDG_RUNTIME_DIR:-}" && -d "$XDG_RUNTIME_DIR" ]] || die "XDG_RUNTIME_DIR is not set or missing"
systemctl --user show-environment >/dev/null 2>&1 || die "systemd user session is not available"

echo "smoke-test: starting profile '$profile'"
"$alcove_bin" -p "$profile" up
"$alcove_bin" -p "$profile" status

remote_script='
set -e
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
hostname
if id -nG | tr " " "\n" | grep -qx wheel; then
  echo "smoke-test: guest user must not be in wheel" >&2
  exit 1
fi
if command -v sudo >/dev/null 2>&1; then
  echo "smoke-test: sudo must not be installed in the guest" >&2
  exit 1
fi
echo "guest privilege check: no wheel membership, no sudo"
devcontainer --version
podman --version
test -x /usr/local/bin/with-dev
echo "with-dev: present"
systemctl --user is-active --quiet podman.socket
echo "podman.socket: active"
systemctl is-enabled --quiet alcove-security-updates.timer
echo "security update timer: enabled"
candidates="${ALCOVE_SMOKE_HARNESS:-omp hax}"
harness_ok=""
for candidate in $candidates; do
  if command -v "$candidate" >/dev/null 2>&1; then
    test -x "$HOME/.local/bin/$candidate"
    echo "$candidate: $(command -v "$candidate")"
    "$candidate" --version
    harness_ok=1
    break
  fi
done
test "$harness_ok" = 1
'
echo "smoke-test: checking guest tooling"
if [[ -n "${ALCOVE_SMOKE_HARNESS:-}" ]]; then
    "$alcove_bin" -p "$profile" ssh -- env "ALCOVE_SMOKE_HARNESS=$ALCOVE_SMOKE_HARNESS" sh -c "$remote_script"
else
    "$alcove_bin" -p "$profile" ssh -- sh -c "$remote_script"
fi

if [[ -n "${ALCOVE_SMOKE_DEVCONTAINER_DIR:-}" ]]; then
    remote_dir="$ALCOVE_SMOKE_DEVCONTAINER_DIR"
    echo "smoke-test: running devcontainer in $remote_dir"
    remote_cmd="cd $(printf '%q' "$remote_dir") && with-dev sh -c 'echo devcontainer-ok'"
    "$alcove_bin" -p "$profile" ssh -- bash -lc "$remote_cmd"
fi

echo "smoke-test: ok (profile '$profile' left running; use 'alcove -p $profile down' to stop)"
