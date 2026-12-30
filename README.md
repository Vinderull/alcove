# alcove

User-space, profile-based QEMU VMs for coding agents and devcontainers.

For a full host setup, first-boot, OMP, devcontainer, and troubleshooting
walkthrough, see [docs/getting-started.md](docs/getting-started.md).

`alcove` runs one lightweight Fedora Cloud VM per profile using direct QEMU/KVM,
rootless `virtiofsd` workspace sharing, cloud-init, QMP, and a systemd user
service. It does not require root, libvirt, TAP devices, or a host-wide daemon.
The guest runs rootless Podman and the devcontainer CLI; the built-in harness
recipe installs OMP.

## Requirements

Host prerequisites:

- Linux x86_64 with `/dev/kvm`
- `qemu-system-x86_64`
- `qemu-img`
- `virtiofsd` (default `/usr/libexec/virtiofsd`)
- `xorriso`
- `curl`
- OpenSSH client
- a systemd user session
- an SSH key in `~/.ssh` (`id_ed25519`, `id_ecdsa`, or `id_rsa`)

Landlock is applied on a best-effort basis. If Landlock is unavailable or setup
fails, `alcove` warns and continues without it. When active, it confines the
QEMU/virtiofsd process tree and virtiofsd runs with `--sandbox=none`; otherwise
virtiofsd falls back to its namespace sandbox.

## Build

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
ram_mb = 6144
disk_gib = 100
```

Profile defaults use:

- Fedora Cloud Base 45 (`Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2`)
- guest user `ryan`, UID 1000
- OMP `19.9.0`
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
alcove up                 # start VM, wait for SSH, provision if needed
alcove ssh                # interactive shell in the guest
alcove ssh -- omp         # run a command in the guest
alcove status             # service, SSH, hostname, uptime
alcove logs -f            # follow unit journal and guest console
alcove console            # show serial console tail
alcove restart
alcove provision          # install/update Podman, devcontainer CLI, OMP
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

- **QEMU:** direct KVM launch, user-mode networking with loopback SSH forwarding
  (`127.0.0.1:<ssh_port>`), virtiofs workspace share, QMP Unix socket at
  `$XDG_RUNTIME_DIR/alcove-<profile>/qmp.sock`.
- **systemd:** generated user template `~/.config/systemd/user/alcove@.service`
  runs `alcove run --profile %i` with `PrivateTmp`, `NoNewPrivileges`,
  `RestrictSUIDSGID`, `LockPersonality`, a per-profile runtime directory, and
  cgroup-wide cleanup.
- **Guest:** Fedora Cloud Base with cloud-init provisioning, rootless Podman,
  devcontainer CLI, OMP, `AcceptEnv` for configured forwarded environment
  variables, and an executable `/usr/local/bin/with-dev`.
- **Workspace:** the host workspace directory is shared over virtiofs at the
  configured guest workspace path; host files outside the configured workspace
  are not mounted into the guest.

## Harness recipes

The current built-in recipe is OMP (`harness = "omp"`). It installs the pinned
OMP release from GitHub with SHA-256 verification into `/usr/local/bin/omp` and
expects state in `~/.omp`. The architecture separates the VM/runtime lifecycle
from harness recipes so additional agent harnesses can be added without
changing QEMU, seed, QMP, SSH, or systemd management.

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
