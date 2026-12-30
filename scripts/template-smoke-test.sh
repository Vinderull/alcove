#!/usr/bin/env bash
# Gated real-KVM smoke test for local provisioning templates.
#
# Usage:
#   ALCOVE_BIN=target/debug/alcove scripts/template-smoke-test.sh
#     --fast  reuse an existing template from ~/.local/share/alcove/images/templates
#
# Without --fast this builds a fresh template (several minutes).
# Always uses an isolated config/data directory and a disposable profile.
set -euo pipefail

mode="${1:-build}"
case "$mode" in
  build|--fast) ;;
  *) echo "usage: $0 [--fast]" >&2; exit 2 ;;
esac

alcove="${ALCOVE_BIN:-target/debug/alcove}"
base_name="Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2"
source_data="${XDG_DATA_HOME:-$HOME/.local/share}/alcove"
base="$source_data/images/$base_name"
template_source="$source_data/images/templates"

[[ -x "$alcove" ]] || { echo "alcove binary not found: $alcove" >&2; exit 1; }
[[ -r "$base" ]] || { echo "base image not found: $base" >&2; exit 1; }
[[ -r /dev/kvm ]] || { echo "/dev/kvm is not readable" >&2; exit 1; }
for binary in qemu-img passt systemctl ssh; do
  command -v "$binary" >/dev/null 2>&1 || { echo "missing host tool: $binary" >&2; exit 1; }
done
systemctl --user show-environment >/dev/null 2>&1 || { echo "systemd user session unavailable" >&2; exit 1; }

root="$(mktemp -d "$source_data/smoke.XXXXXX")"
profile=smoke
cleanup() {
  "$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" down >/dev/null 2>&1 || true
  "$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" destroy --yes >/dev/null 2>&1 || true
  "$alcove" --config-dir "$root/config" --data-dir "$root/data" template-remove >/dev/null 2>&1 || true
  rm -rf "$root"
}
trap cleanup EXIT

mkdir -p "$root/config" "$root/workspace" "$root/data/images/templates"
( cd "$root/workspace" && git init -q )
ln -s "$base" "$root/data/images/$base_name"
cat > "$root/config/config.toml" <<EOF
default_profile = "$profile"

[profiles.$profile]
workspace = "$root/workspace"
ssh_port = 2399
EOF

seed_template=0
if [[ "$mode" == "--fast" ]]; then
  existing="$(find "$template_source" -maxdepth 1 -name '*.qcow2' -print -quit 2>/dev/null || true)"
  [[ -n "$existing" ]] || { echo "no existing template in $template_source" >&2; exit 1; }
  ln "$existing" "$root/data/images/templates/$(basename "$existing")" 2>/dev/null \
    || cp --sparse=always "$existing" "$root/data/images/templates/$(basename "$existing")"
  seed_template=1
fi

if [[ "$seed_template" -eq 0 ]]; then
  echo "smoke: building template (this is the slow path)"
  "$alcove" --config-dir "$root/config" --data-dir "$root/data" template-build
fi

echo "smoke: booting template-backed profile"
"$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" up
"$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" ssh -- sh -c 'id -un; hostname' \
  | grep -qx "$(id -un)"
qemu-img info "$root/data/profiles/$profile/disk.qcow2" | grep -q 'backing-filename: .*images/templates/'
"$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" down
"$alcove" --config-dir "$root/config" --data-dir "$root/data" -p "$profile" destroy --yes
"$alcove" --config-dir "$root/config" --data-dir "$root/data" template-remove
echo "smoke: template path OK"
