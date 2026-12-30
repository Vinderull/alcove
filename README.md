# alcove

User-space, profile-based QEMU VMs for coding agents and devcontainers.

For a full host setup, first-boot, OMP, devcontainer, and troubleshooting
walkthrough, see [docs/getting-started.md](docs/getting-started.md).

`alcove` runs one lightweight Fedora Cloud VM per profile using direct QEMU/KVM,
rootless `virtiofsd` workspace sharing, cloud-init, QMP, and a systemd user
service. It does not require root, libvirt, TAP devices, or a host-wide daemon.
The guest runs rootless Podman and the devcontainer CLI; built-in harness
recipes install OMP or hax.

## Why alcove?

Coding agents need broad shell access, network access, persistent state, and
often rootless containers. Running that directly on a developer workstation
gives the agent a large host blast radius and mixes per-project state. Baking
an agent harness into a devcontainer image instead couples short-lived project
images to a fast-moving, stateful tool.

Alcove keeps the agent and project containers inside a per-profile QEMU VM while
sharing only the configured host workspace. The VM is the isolation boundary;
the harness stays out of the devcontainer image; and the host does not need root,
libvirt, TAP devices, or a host-wide daemon. Direct QEMU/KVM keeps the approach
fast, and separating the runtime from harness recipes lets other agents reuse
the same VM lifecycle and devcontainer environment later.

### How this differs from Lima

[Lima](https://lima-vm.io/) is a widely used general-purpose local Linux VM
manager for macOS and Linux, and is a good fit for general VM management,
cross-platform use, templates, and host/guest networking features. Alcove is
not trying to replace it.

Alcove is deliberately narrower: it targets one developer on a Linux x86_64
workstation who wants a small, hardened VM per coding-agent profile. Its
specific focus is:

- **Minimal host control plane:** direct QEMU/KVM under a per-profile systemd
  user unit, QMP over a Unix socket, and loopback SSH forwarding, without a
  separate host-agent daemon.
- **Host-side confinement:** best-effort Landlock rules around the QEMU and
  `virtiofsd` process tree, in addition to systemd hardening (`PrivateTmp`,
  `NoNewPrivileges`, `RestrictSUIDSGID`, `LockPersonality`) and cgroup cleanup.
- **Workspace sharing by default:** a dedicated rootless `virtiofsd` share for
  the configured workspace, rather than a general-purpose mount abstraction.
- **Agent-aware provisioning:** a built-in Fedora Cloud guest recipe that
  installs rootless Podman, the devcontainer CLI, OMP, `with-dev`, and SSH
  environment forwarding, while keeping the harness out of project
  devcontainer images.
- **No general VM platform features:** no snapshots, checkpoint/restore, macOS
  or Windows hosts, non-Fedora guests, or multi-distro templates yet. Those are
  intentional scope limits, not attempts to match Lima's feature set.

If you need portable local VMs across hosts or a mature general VM manager, use
Lima. Use Alcove when you want the narrow Linux-only, systemd/Landlock
hardening and agent/devcontainer recipe defaults described here.

## Requirements

Host prerequisites:

- Linux x86_64 with `/dev/kvm`
- `qemu-system-x86_64`
- `qemu-img`
- `virtiofsd` (default `/usr/libexec/virtiofsd`)
- `xorriso`
- `passt` (rootless network helper)
- `curl`
- OpenSSH client (`ssh`)
- a systemd user session (`systemctl`, `journalctl`)
- `tail` (coreutils)
- an SSH key in `~/.ssh` (`id_ed25519`, `id_ecdsa`, or `id_rsa`)

Landlock is applied on a best-effort basis. If Landlock is unavailable or setup
fails, `alcove` warns and continues without it. When active, it confines the
QEMU/virtiofsd process tree and virtiofsd runs with `--sandbox=none`; otherwise
virtiofsd falls back to its namespace sandbox.

## Install

### From a release

Once a tagged release is published, download the static musl binary and its
checksum from GitHub Releases:

```sh
tmp="$(mktemp -d)"
base="https://github.com/Vinderull/alcove/releases/latest/download"
asset="alcove-x86_64-unknown-linux-musl"
curl -fsSL "$base/$asset" -o "$tmp/$asset"
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"
(cd "$tmp" && sha256sum -c "$asset.sha256")
install -Dm755 "$tmp/$asset" ~/.local/bin/alcove
```

The release asset is a static `x86_64-unknown-linux-musl` executable; verify it
with `file ~/.local/bin/alcove` and `ldd ~/.local/bin/alcove`.

### Build from source

The release binary builds as a static musl executable:

```sh
cargo build --release --target x86_64-unknown-linux-musl
install -Dm755 target/x86_64-unknown-linux-musl/release/alcove ~/.local/bin/alcove
```

`.cargo/config.toml` enables `+crt-static` for the musl target. Verify with:

```sh
file ~/.local/bin/alcove
ldd ~/.local/bin/alcove
```

## Configuration

Configuration lives in `~/.config/alcove/config.toml`:

```toml
default_profile = "omp-dev"

[profiles.omp-dev]
workspace = "~/projects"
ssh_alias = "omp-vm" # optional; defaults to "alcove-<profile>"
ssh_port = 2222
cpus = 4
ram_mb = 4096
disk_gib = 40
```

Profile defaults use:

- Fedora Cloud Base 45 (`Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2`)
- guest user derived from the host username (`USER`/`LOGNAME`), with the host UID;
  override with `guest_user` / `guest_uid`
- OMP `19.9.0` or hax `0.8.0` (selected by `harness = "omp"` / `"hax"`)
- devcontainer CLI `0.93.0`
- workspace shared read/write in the guest at
  `/home/<guest_user>/<workspace basename>` (override with `guest_workspace`)
- `forward_env = ["OPENROUTER_API_KEY"]`

State is stored under `~/.local/share/alcove/`:

- `images/` - shared verified base image cache
- `profiles/<profile>/` - disk overlay, cloud-init seed, logs, known_hosts,
  lock file

Per-profile runtime files live under `$XDG_RUNTIME_DIR/alcove-<profile>/`.

## Usage

For a step-by-step walkthrough, see [Getting Started](docs/getting-started.md).

```sh
alcove up                 # start VM, wait for SSH and cloud-init provisioning
alcove ssh                # interactive shell in the guest
alcove ssh -- omp         # run a command in the guest
alcove status             # service, SSH, hostname, uptime, kernel/reboot state
alcove logs -f            # follow unit journal and guest console
alcove console            # show serial console tail
alcove restart
alcove provision          # restart VM, rerun cloud-init, upgrade Fedora packages
alcove update             # alias for provision
alcove ssh-config         # print Host block for ~/.ssh/config
alcove enable             # enable the systemd user unit at login
alcove disable
alcove down
alcove destroy --yes      # delete profile state (VM disk, seed, logs)
```

Select a profile with `-p/--profile` or `ALCOVE_PROFILE`. `--config-dir` and
`--data-dir` override the default locations for testing or alternate setups.

Typical first run:

```sh
alcove up
alcove ssh-config >> ~/.ssh/config
ssh omp-vm
```

## VM layout

- **QEMU:** direct KVM launch with a minimal Q35 device model (`-nodefaults -vga none`),
  nested virtualization masked from the guest (`-cpu host,-vmx,-svm`), QEMU's
  own seccomp sandbox (`-sandbox on,obsolete=deny,spawn=deny,resourcecontrol=deny`),
  a passt user-mode network backend (`map-host-loopback=none`), loopback SSH
  forwarding (`127.0.0.1:<ssh_port>`), virtiofs workspace share, and QMP Unix
  socket at `$XDG_RUNTIME_DIR/alcove-<profile>/qmp.sock`. Only virtio-blk,
  virtio-net, virtio-fs, and virtio-rng devices are added; there is no VGA,
  USB/xHCI, vhost-net, e1000/rtl8139, or virtio-gpu device.
- **systemd:** generated user template `~/.config/systemd/user/alcove@.service`
  runs `alcove run --profile %i` with `PrivateTmp`, `NoNewPrivileges`,
  `RestrictSUIDSGID`, `LockPersonality`, a per-profile runtime directory,
  `SystemCallFilter=~@reboot @module @raw-io @swap @cpu-emulation @obsolete @debug`
  with `EPERM` errors, and cgroup-wide cleanup.
- **Guest:** Fedora Cloud Base provisioned as root by cloud-init, with a
  non-sudo guest user, rootless Podman, devcontainer CLI, OMP, `AcceptEnv` for
  configured forwarded environment variables, and an executable
  `/usr/local/bin/with-dev`. `alcove update` restarts the VM and runs Fedora
  package upgrades as root through cloud-init; Fedora's native
  `dnf5-automatic.timer` also applies security updates daily with
  `reboot = when-needed`. The guest user has no `sudo`.
- **Workspace:** the host workspace directory is shared over virtiofs at the
  configured guest workspace path; host files outside the configured workspace
  are not mounted into the guest.

## Security model

- **Primary boundary:** the QEMU guest. Agents, devcontainers, and untrusted
  project commands run inside the guest as a non-root user; rootless Podman and
  `/usr/local/bin/with-dev` run there.
- **Guest privilege:** the guest user has no password, is removed from all
  supplementary groups (including `wheel`), and `sudo` is removed during
  cloud-init provisioning. Root SSH login and password authentication are
  disabled. Guest tooling is installed by a root cloud-init script at boot;
  host commands never provision through the guest user or guest sudo.
- **Host workspace:** `workspace` is shared read/write over virtiofs. Anything
  running in the guest can read or modify files in that directory. Host files
  outside the configured workspace are not mounted.
- **Host processes:** QEMU and virtiofsd run as the invoking user under a
  systemd user unit with `PrivateTmp`, `NoNewPrivileges`, `RestrictSUIDSGID`,
  `LockPersonality`, kernel tunable/module/control-group/clock protection,
  `PrivatePIDs=yes` (a private PID namespace hiding unrelated host processes),
  `RestrictRealtime`, and restricted address families. No host root, libvirt, TAP
  devices, or host-wide daemon is required.
- **Landlock:** applied on a best-effort basis to the QEMU/virtiofsd process
  tree at ABI V10. If Landlock is unavailable or fails setup, `alcove` warns and
  continues without it. When active, virtiofsd uses `--sandbox=none`; otherwise
  it falls back to its namespace sandbox. Network port rules are enabled by
  default for the combined policy: TCP connect is limited to
  `22, 53, 80, 443`, TCP bind only to the profile's SSH port, UDP connect/send
  to `53, 123`, and UDP ephemeral binds are allowed. passt gets its own
  **network-only** Landlock ruleset before it starts, so the same port
  restrictions govern guest egress through passt. passt's own sandbox performs
  `pivot_root`/remount and empty-root setup, which Landlock filesystem rules
  forbid; it supplies the filesystem isolation plus seccomp and privilege drop.
  QEMU/virtiofsd receive the full filesystem, network, and scope ruleset.
  Landlock scopes also
  prevent the confined process tree from signaling host processes outside its
  domain or connecting to abstract UNIX sockets outside it. Set
  `landlock_network = false` to disable network restrictions, or override
  `allowed_tcp_ports` / `allowed_udp_ports`.
- **Network:** a rootless passt helper provides guest outbound access and
  loopback SSH forwarding (`127.0.0.1:<ssh_port>`). Guest gateway/loopback
  mapping is disabled (`map-host-loopback=none`), so host-loopback services are
  not reachable through the VM network; there is no guest inbound listener
  other than the forwarded SSH port. passt runs under its own network-only
  Landlock policy plus its empty-root sandbox, privilege drop, and seccomp
  hardening; QEMU/virtiofsd run under the full Landlock policy and connect to
  passt over a runtime Unix socket.
- **Secrets:** `forward_env` defaults to `OPENROUTER_API_KEY`. Variables are
  forwarded over SSH only when present in the host environment at connection
  time and accepted by the guest's `sshd`; they are not written to profile config
  or VM state. Anything running in the guest can read forwarded variables, so
  only forward credentials intended for the guest workload.
- **Trusted inputs:** profile config, provisioning recipes, and the configured
  base-image URL/SHA-256 are trusted host input. Host tools (`qemu`, `virtiofsd`,
  `passt`, `xorriso`, `ssh`, `curl`, `systemd`, coreutils) are trusted host
  executables and should be kept updated by the host package manager. Harness
  binaries are downloaded from their pinned GitHub releases and verified against
  upstream checksum files (`SHA256SUMS.txt` for OMP, `SHA256SUMS` for hax).
- **Landlock kernel support:** fully enforced filesystem and network rules
  require a kernel supporting Landlock ABI V10; older kernels receive a warning
  and partial or no enforcement.

See [SECURITY.md](SECURITY.md) for vulnerability reporting.

## Limitations

- **Host support:** Linux x86_64 only, with KVM, `virtiofsd`, and a systemd user
  session. macOS, Windows, non-x86_64 hosts, and non-systemd hosts are not
  supported.
- **Guest/harness support:** the built-in guest image and provisioning are
  Fedora Cloud Base 45 + OMP/hax recipes. Other Linux distributions and additional
  harness recipes are not implemented yet.
- **Lifecycle:** no VM snapshots, checkpoint/restore, or disk cloning yet;
  lifecycle is `up`, `down`, `restart`, and `destroy`.
- **CI coverage:** CI runs formatting, linting, unit tests, and the static musl
  build. VM boot, provisioning, and devcontainer smoke tests require host KVM and
  a systemd user session and are run on the host via
  [`scripts/smoke-test.sh`](scripts/smoke-test.sh).
- **Landlock:** privilege and network-port hardening in the host process tree is
   best-effort; a missing or partial Landlock kernel feature logs a warning and
   continues. UDP port restrictions require ABI V10 support.
- **`/proc` visibility:** the VM service runs in a private PID namespace
  (`PrivatePIDs=yes`), so QEMU/virtiofsd cannot see unrelated host processes in
  `/proc`. Processes in the same service namespace remain visible to each other;
  Landlock retains `/proc` read access needed by QEMU.

## Harness recipes

The built-in recipes are:

- **OMP** (`harness = "omp"`, default): installs the pinned release into the
  guest user's `~/.local/bin/omp` (user-owned, so `omp update` can self-update)
  and expects state in `~/.omp`. A legacy `/usr/local/bin/omp` is removed.
- **hax** (`harness = "hax"`): installs the static Linux x86_64 release archive
  into `~/.local/bin/hax`, verifies it against the release `SHA256SUMS`, and
  installs `fzf` for optional `@file` completion. hax keeps its config in
  `~/.config/hax/config.json` and state/auth/sessions in `~/.local/state/hax/`.

Both recipes install user-owned binaries under `~/.local/bin`, which is added to
PATH for login/interactive shells and `alcove ssh` commands. `alcove provision`
and `alcove update` restart the VM and force cloud-init to reapply the profile's
pinned tooling and `harness_version` (defaults: OMP `19.9.0`, hax `0.8.0`) and
upgrade Fedora packages and automatically restart once if a newer kernel was
installed, booting it. Legacy `omp_version` / `hax_version` profile keys are accepted as aliases for
`harness_version`. The architecture separates the VM/runtime lifecycle from
harness recipes so additional agent harnesses can be added without changing
QEMU, seed, QMP, SSH, or systemd management.

Example hax profile:

```toml
[profiles.web-hax]
workspace = "~/projects/web"
harness = "hax"
harness_version = "0.8.0"
ssh_port = 2224
cpus = 2
ram_mb = 2048
disk_gib = 20
forward_env = ["OPENROUTER_API_KEY"]
```

## Development

```sh
cargo fmt --check
cargo test --quiet
cargo clippy --all-targets -- -D warnings
```

A `.devcontainer/` configuration is included for editing, building, and running
unit tests with the pinned Rust image and musl target. A devcontainer does not
have host KVM/systemd user access, so full VM boot/provisioning smoke tests must
run on the host outside the container.

CI runs the same checks through `.github/workflows/ci.yml` using
`devcontainers/ci` and the recipes in `Justfile` (`just ci-test`, `just ci-lint`,
`just ci-musl`, or `just ci`).

### Host smoke test

The VM/provision/devcontainer smoke test is host-only and uses an already
configured profile:

```sh
scripts/smoke-test.sh omp-dev
# Also exercise a devcontainer (path is inside the guest):
ALCOVE_SMOKE_DEVCONTAINER_DIR=/home/<user>/projects/my-project \
  scripts/smoke-test.sh omp-dev
# Harness selection defaults to probing omp then hax; override for hax profiles:
ALCOVE_SMOKE_HARNESS=hax scripts/smoke-test.sh web
# Or via Just:
just smoke omp-dev
```

The script verifies host prerequisites, runs `alcove up`, checks the configured
harness (autodetects `omp` then `hax`, or set `ALCOVE_SMOKE_HARNESS`),
devcontainer CLI, Podman, `with-dev`, and the Podman socket in the guest, and
optionally runs `with-dev` in the specified project directory. It does not
destroy the profile; stop it afterward with `alcove -p omp-dev down`.

## Updating pinned guest components

Dependabot covers Cargo dependencies, GitHub Actions, the devcontainer base image,
and devcontainer features. The following guest pins are manual and are defined in
`src/config.rs` (and overridable per profile in `config.toml`):

- **Fedora Cloud base image:** `DEFAULT_BASE_IMAGE_URL`,
  `DEFAULT_BASE_IMAGE_NAME`, `DEFAULT_BASE_IMAGE_SHA256`
  1. Download the new qcow2 and compute `sha256sum`.
  2. Update all three constants (and docs using the default name).
  3. Note that existing profile `disk.qcow2` files store an absolute backing-file
     path. Either recreate the profile or update the backing file with
     `qemu-img rebase -u -f qcow2 -b <new-base> -F qcow2 <disk.qcow2>`.
  4. Run `just ci` and the host smoke test.
- **Harness versions:** `DEFAULT_OMP_VERSION` and `DEFAULT_HAX_VERSION` (profile
  `harness_version`, with legacy `omp_version` / `hax_version` aliases)
  1. For OMP, check the new GitHub release and `SHA256SUMS.txt`; for hax, check
     the new GitHub release and `SHA256SUMS` plus the `hax-<version>-linux-x86_64.tar.gz`
     asset.
  2. Update the corresponding `DEFAULT_*_VERSION` constant.
  3. Run `alcove provision`/`update` in a test VM (restarts and reruns
     cloud-init), verify the binary in `~/.local/bin/`, and run the smoke test
     (use `ALCOVE_SMOKE_HARNESS=hax` for hax profiles).
- **devcontainer CLI:** `DEFAULT_DEVCONTAINER_VERSION` (profile
  `devcontainer_version`)
  1. Check the new npm release of `@devcontainers/cli`.
  2. Update `DEFAULT_DEVCONTAINER_VERSION`.
  3. Run `alcove provision`/`update` in a test VM and exercise `with-dev`.

After any pin update, run `just ci`; run the host smoke test when the change
affects guest provisioning, the image, or devcontainer behavior.

## Releasing

The release workflow (`.github/workflows/release.yml`) runs on pushed `v*` tags.
It refuses to build unless the tag is exactly `v` + the `Cargo.toml` package
version and resolves to the current `origin/main` commit, then builds the static
musl binary in the devcontainer and publishes `alcove-x86_64-unknown-linux-musl`
plus its `.sha256` checksum to a GitHub Release.

```sh
just release-check 0.1.0   # verify Cargo.toml version matches
just release 0.1.0         # tag and push v0.1.0; workflow publishes the release
```

## License

Apache License 2.0. See [LICENSE](LICENSE).
