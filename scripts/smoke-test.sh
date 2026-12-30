#!/usr/bin/env bash
# Host-only Alcove smoke test.
#
# Requires KVM, a systemd user session, and an already configured profile.
# Starts/uses the profile, verifies guest tooling, exercises the profile's
# workspace data path, and optionally runs a devcontainer command when
# ALCOVE_SMOKE_DEVCONTAINER_DIR is set to a guest path.
#
# Workspace data-path coverage:
#   shared mode - virtiofsd is required on the host; the guest virtiofs mount
#                 is verified to reflect the host workspace.
#   seed mode   - virtiofsd is not required; verifies the seeded snapshot
#                 (guest repository + alcove-base tag), runs a full collect
#                 cycle (guest change -> reviewed patch -> temporary host
#                 destination), and checks the sync no-op path.
#                 ALCOVE_SMOKE_SYNC=1 additionally runs a mutating bundle
#                 sync: commits a marker file in the host workspace, syncs
#                 it into the guest, verifies the fast-forward, then forces
#                 a divergence and verifies sync refuses to merge. Requires
#                 a clean git workspace (no uncommitted or untracked files);
#                 restores host HEAD on every exit path, but the guest keeps
#                 its smoke commits (clean up with 'alcove reseed --yes' or
#                 destroy).
#
# Usage:
#   scripts/smoke-test.sh <profile>
#   ALCOVE_SMOKE_DEVCONTAINER_DIR=/home/<user>/projects/my-project \
#     scripts/smoke-test.sh <profile>
#   ALCOVE_BIN=target/debug/alcove scripts/smoke-test.sh <profile>
#   ALCOVE_SMOKE_SYNC=1 scripts/smoke-test.sh <seed-profile>
set -euo pipefail

die() {
    printf 'smoke-test: %s\n' "$*" >&2
    exit 1
}

trim() {
    local value="$1"
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    printf '%s' "$value"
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
[[ -r /dev/kvm && -w /dev/kvm ]] || die "/dev/kvm is not readable/writable"
[[ -n "${XDG_RUNTIME_DIR:-}" && -d "$XDG_RUNTIME_DIR" ]] || die "XDG_RUNTIME_DIR is not set or missing"
systemctl --user show-environment >/dev/null 2>&1 || die "systemd user session is not available"

# Resolve the workspace mode from status output before enforcing mode-specific
# host prerequisites (seed mode never starts virtiofsd).
echo "smoke-test: resolving profile '$profile'"
status_output="$("$alcove_bin" -p "$profile" status)"
seed_mode=0
mode_seen=0
host_ws=""
guest_repo=""
while IFS= read -r line; do
    if [[ "$line" == seed:* ]]; then
        seed_mode=1
        mode_seen=1
    elif [[ "$line" == workspace:* ]]; then
        mode_seen=1
    fi
done <<<"$status_output"
(( mode_seen )) || die "could not determine workspace mode from status output"
if (( seed_mode )); then
    seed_line="$(grep '^seed:' <<<"$status_output" | head -n1)"
    seed_rest="${seed_line#seed:}"
    [[ "$seed_rest" == *'->'* ]] || die "could not parse seed-mode paths from status output"
    host_ws="$(trim "${seed_rest%%->*}")"
    guest_repo="$(trim "${seed_rest#*->}")"
    guest_repo="${guest_repo% (snapshot)}"
    guest_repo="$(trim "$guest_repo")"
    [[ -n "$host_ws" && -n "$guest_repo" ]] || die "could not parse seed-mode paths from status output"
    # Path parsing reads presentation text; paths containing "->" stay
    # ambiguous by design, so fail fast on anything implausible.
    [[ -d "$host_ws" ]] || die "parsed seed source is not a directory: $host_ws"
    [[ "$guest_repo" == /* ]] || die "parsed seed target is not absolute: $guest_repo"
    for binary in tar git; do
        command -v "$binary" >/dev/null 2>&1 || die "missing host prerequisite for seed mode: $binary"
    done
    echo "smoke-test: seed mode ($host_ws -> $guest_repo)"
else
    shared_line="$(grep '^workspace:' <<<"$status_output" | head -n1)"
    shared_rest="${shared_line#workspace:}"
    host_ws="$(trim "${shared_rest% (live share)}")"
    [[ -n "$host_ws" && -d "$host_ws" ]] || die "could not parse shared-mode workspace from status output"
    [[ -x /usr/libexec/virtiofsd ]] || die "missing host prerequisite: /usr/libexec/virtiofsd"
    echo "smoke-test: shared mode ($host_ws)"
fi

# Cleanup state for every scratch artifact the run creates. Best-effort on
# every exit path (failure mid-run included).
smoke_dest=""
sync_pre_head=""
mount_marker=""
smoke_cleanup() {
    if [[ -n "$smoke_dest" ]]; then
        rm -rf "$smoke_dest"
    fi
    if [[ -n "$mount_marker" ]]; then
        rm -f "$mount_marker"
    fi
    if [[ -n "$sync_pre_head" ]]; then
        git -C "$host_ws" reset --hard "$sync_pre_head" >/dev/null 2>&1 || true
    fi
}
trap smoke_cleanup EXIT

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
systemctl is-enabled --quiet dnf5-automatic.timer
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

if (( ! seed_mode )); then
    echo "smoke-test: verifying virtiofs workspace mount"
    # `nofail` mounts let provisioning succeed with a dead share, so check the
    # guest mount directly and prove it reflects the host workspace.
    mount_target="$("$alcove_bin" -p "$profile" ssh -- sh -c 'findmnt -t virtiofs -no TARGET | head -n1')"
    [[ -n "$mount_target" ]] || die "no virtiofs mount found in the guest"
    mount_guest_file="$mount_target/.alcove-smoke-mount-$$"
    mount_marker="$host_ws/.alcove-smoke-mount-$$"
    [[ ! -e "$mount_marker" ]] || die "refusing to overwrite existing $mount_marker"
    echo "mount-ok" > "$mount_marker"
    "$alcove_bin" -p "$profile" ssh -- sh -c "test \"\$(cat $(printf '%q' "$mount_guest_file"))\" = mount-ok" \
        || die "guest virtiofs mount at $mount_target does not reflect the host workspace"
    rm -f "$mount_marker"
    mount_marker=""
    echo "virtiofs: guest mount at $mount_target reflects the host workspace"
fi

if (( seed_mode )); then
    echo "smoke-test: checking seeded snapshot"
    "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && test -d .git && git rev-parse --verify alcove-base >/dev/null && echo 'snapshot: guest repository with alcove-base tag present'"

    echo "smoke-test: collect cycle"
    smoke_dest="$(mktemp -d)"
    smoke_file="alcove-smoke-collect.txt"
    if "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && test -e $(printf '%q' "$smoke_file")" 2>/dev/null; then
        die "guest file $guest_repo/$smoke_file already exists; remove it and rerun"
    fi

    "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && echo smoke > $(printf '%q' "$smoke_file")"
    # --patch --check subsumes the plain dry run: prints stat plus the full
    # patch (grep proves it), verifies applicability, writes nothing.
    patch_out="$("$alcove_bin" -p "$profile" collect --dest "$smoke_dest" --patch --check --yes)"
    grep -q "diff --git" <<<"$patch_out" || die "--patch did not print the full diff"
    "$alcove_bin" -p "$profile" collect --dest "$smoke_dest" --yes >/dev/null
    [[ "$(cat "$smoke_dest/$smoke_file")" == "smoke" ]] || die "collect did not deliver the smoke file"
    echo "collect: guest change applied to $smoke_dest"
    "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && rm -f $(printf '%q' "$smoke_file")"
    collect_out="$("$alcove_bin" -p "$profile" collect --dest "$smoke_dest" --yes)"
    grep -q "No changes to collect" <<<"$collect_out" || die "expected a clean collect after removing the smoke file"
    echo "collect: clean-state path verified"

    echo "smoke-test: sync baseline (no-op path)"
    sync_out="$("$alcove_bin" -p "$profile" sync)" || die "sync failed: $sync_out"
    if grep -q "Synced" <<<"$sync_out"; then
        # First call normalized a pending host commit; the no-op path is only
        # proven by a second call.
        sync_out="$("$alcove_bin" -p "$profile" sync)" || die "second sync failed: $sync_out"
    fi
    grep -q "nothing to sync" <<<"$sync_out" || die "expected no-op sync output: $sync_out"
    echo "sync: baseline and ancestry checks passed"

    if [[ "${ALCOVE_SMOKE_SYNC:-0}" == "1" ]]; then
        echo "smoke-test: mutating sync cycle (ALCOVE_SMOKE_SYNC=1)"
        [[ -d "$host_ws/.git" ]] || die "mutating sync requires the host workspace to be a git repository"
        porcelain="$(git -C "$host_ws" status --porcelain)"
        [[ -z "$porcelain" ]] || die "refusing to mutate a workspace with uncommitted or untracked changes; commit, stash, or clean first"
        sync_pre_head="$(git -C "$host_ws" rev-parse HEAD)"
        sync_marker=".alcove-smoke-sync.txt"
        [[ ! -e "$host_ws/$sync_marker" ]] || die "refusing to overwrite existing $sync_marker"

        echo "smoke-sync-host" >"$host_ws/$sync_marker"
        git -C "$host_ws" add -- "$sync_marker"
        git -C "$host_ws" -c user.name=alcove-smoke -c user.email=smoke@localhost commit --no-verify -qm "alcove smoke sync test" >/dev/null
        sync_out="$("$alcove_bin" -p "$profile" sync)" || die "sync failed: $sync_out"
        grep -q "Synced 1 host commit" <<<"$sync_out" || die "unexpected sync output: $sync_out"
        "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && test \"\$(git log -1 --format=%s)\" = 'alcove smoke sync test' && test \"\$(cat $(printf '%q' "$sync_marker"))\" = 'smoke-sync-host'"
        echo "sync: guest fast-forwarded onto the host commit"

        # Divergence guard: a guest-only commit plus a newer host commit must
        # be refused, never auto-merged.
        if "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && test -e alcove-smoke-guest.txt" 2>/dev/null; then
            die "guest file $guest_repo/alcove-smoke-guest.txt already exists; remove it and rerun"
        fi
        "$alcove_bin" -p "$profile" ssh -- sh -c "cd $(printf '%q' "$guest_repo") && echo guest > alcove-smoke-guest.txt && git add alcove-smoke-guest.txt && git -c user.name=alcove-smoke -c user.email=smoke@localhost commit --no-verify -qm 'alcove smoke guest commit'"
        echo "smoke-sync-host-2" >>"$host_ws/$sync_marker"
        git -C "$host_ws" add -- "$sync_marker"
        git -C "$host_ws" -c user.name=alcove-smoke -c user.email=smoke@localhost commit --no-verify -qm "alcove smoke sync test 2" >/dev/null
        if diverge_out="$("$alcove_bin" -p "$profile" sync 2>&1)"; then
            die "sync unexpectedly succeeded on diverged histories"
        fi
        grep -qi "diverged" <<<"$diverge_out" || {
            printf '%s\n' "$diverge_out" >&2
            die "expected a divergence refusal"
        }
        echo "sync: divergence correctly refused (guest incoming ref kept for manual resolution)"

        smoke_cleanup
        trap - EXIT
        echo "NOTE: host HEAD restored to $sync_pre_head; the guest repo keeps its smoke commits - clean up with 'alcove -p $profile reseed --yes' or destroy"
    else
        echo "sync: mutating bundle cycle skipped (ALCOVE_SMOKE_SYNC=1 enables it; requires a clean git workspace)"
    fi
fi

echo "smoke-test: ok (profile '$profile' left running; use 'alcove -p $profile down' to stop)"