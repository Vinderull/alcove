# Getting Started with Alcove

This guide walks through setting up a host, creating a profile, booting the VM,
connecting to it, and using OMP or hax and devcontainers.

## 1. Check host prerequisites

Alcove runs QEMU directly as your user and requires KVM:

```sh
command -v qemu-system-x86_64
command -v qemu-img
command -v xorriso
command -v passt
command -v curl
command -v ssh
command -v tail
command -v journalctl
command -v tar # seed mode (default): workspace snapshots
command -v git # seed mode: collect/sync commands
test -r /dev/kvm && test -w /dev/kvm
systemctl --user status >/dev/null && echo "systemd user session ok"
# Shared-mode profiles additionally need:
test -x /usr/libexec/virtiofsd
```

On Fedora-family hosts the packages are typically `qemu-system-x86`,
`virtiofsd` (shared mode), `xorriso`, `passt`, `curl`, `openssh-clients`,
`tar`, `git`, `systemd`, and `coreutils`. The exact package names vary by
distribution.

Landlock is optional. Alcove applies it when available and logs a warning
instead of refusing to start if Landlock is unavailable or only partially
supported.

## 2. Install the binary

### Static musl build

```sh
cargo build --release --target x86_64-unknown-linux-musl
install -Dm755 target/x86_64-unknown-linux-musl/release/alcove ~/.local/bin/alcove
```

Verify it is static:

```sh
file ~/.local/bin/alcove
ldd ~/.local/bin/alcove
```

### Debug build

For local development:

```sh
cargo build
target/debug/alcove --help
```

## 3. Prepare an SSH key

Alcove uses a host SSH key to connect to each VM. It checks for
`~/.ssh/id_ed25519`, `~/.ssh/id_ecdsa`, and `~/.ssh/id_rsa` in that order.

If none exists:

```sh
ssh-keygen -t ed25519 -f ~/.ssh/id_ed25519 -N ""
```

A profile can override the key with `ssh_key = "~/.ssh/my-key"`.

## 4. Create a profile

Create `~/.config/alcove/config.toml`:

```toml
default_profile = "omp-dev"

[profiles.omp-dev]
workspace_mode = "shared" # opt in to the live share; omitted means "seed" (default)
workspace = "~/projects"
ssh_alias = "omp-vm"
ssh_port = 2222
cpus = 4
ram_mb = 4096
disk_gib = 40
```

Key fields:

| Field | Meaning |
| --- | --- |
| `workspace` | Host directory: shared live (shared mode) or snapshotted into the guest at `up` (seed mode). Must exist. |
| `harness` | `omp` (default) or `hax`. |
| `harness_version` | Optional pinned harness version; defaults to the recipe's pin (`19.9.0` for OMP, `0.8.0` for hax). Legacy `omp_version`/`hax_version` keys are accepted as aliases. |
| `ssh_alias` | Optional `~/.ssh/config` host alias. Defaults to `alcove-<profile>`. |
| `ssh_port` | Loopback port forwarded to guest SSH. Defaults to `2222`. |
| `cpus`, `ram_mb`, `disk_gib` | QEMU resources and overlay disk size. |
| `landlock_network` | Default-on Landlock network port restrictions for QEMU/virtiofsd and passt; set `false` to disable. |
| `allowed_tcp_ports` | TCP destination ports QEMU/virtiofsd and passt may connect to under Landlock. Defaults to `[22, 53, 80, 443]`. |
| `allowed_udp_ports` | UDP destination ports QEMU/virtiofsd and passt may connect/send to under Landlock (ABI V10). Defaults to `[53, 123]`. |
| `passt_binary` | Optional `passt` executable path. Defaults to `passt`. |
| `guest_user` | Optional guest login name. Defaults to the host username. |
| `guest_uid` | Optional guest UID. Defaults to the host UID. |
| `guest_workspace` | Optional guest mount path. Defaults to `/home/<guest_user>/<workspace basename>`. |
| `workspace_readonly` | Optional (shared mode). Shares the workspace read-only into the guest, enforced by virtiofsd; for review/run-only profiles. Defaults to `false`. |
| `workspace_mode` | `seed` (default; untrusted — host snapshots the workspace at `up`; `alcove sync` sends committed host updates in, `alcove collect` returns guest changes) or `shared` (semi-trusted live virtiofs share, opt-in). See the README security model for each mode's residual risk. |
| `ssh_key` | Optional SSH private key path. |
| `forward_env` | Environment variables forwarded over SSH. Defaults to `["OPENROUTER_API_KEY"]`. |
| `state_dir` | Optional state directory override. |

The workspace should usually be a specific project or a directory containing
projects. Use one profile per VM so each VM has its own disk, SSH port, and
runtime files.

In seed mode (the default), iterate with git: commit host edits and run
`alcove sync` to fast-forward the guest snapshot (divergence from guest-side
commits is reported, never auto-merged); `alcove reseed` deletes and re-pushes
the snapshot when you want a clean slate. Bring guest work back with
`alcove collect` (add `--patch` to review the full diff before applying).
Seeding while the workspace has uncommitted changes (tracked modifications
or non-ignored untracked files) disables `sync` until you commit and reseed,
and linked git worktrees are not supported as a seed source.

## 5. First boot

```sh
alcove up
```

On the first run Alcove:

1. Creates the generated systemd user template
   `~/.config/systemd/user/alcove@.service`.
2. Downloads the Fedora Cloud base image into
   `~/.local/share/alcove/images/` and verifies its SHA-256.
3. Creates the qcow2 overlay and cloud-init NoCloud seed in
   `~/.local/share/alcove/profiles/<profile>/`, including the guest user, the
   root provisioning script, and — in shared mode — the declarative virtiofs
   workspace mount.
4. Starts `alcove@<profile>.service`; cloud-init applies the seed on first boot.
5. Waits for SSH and for cloud-init provisioning to complete.
6. In seed mode, streams the workspace snapshot into the guest and tags it
   `alcove-base` (idempotent — skipped when already seeded).

Cloud-init root provisioning upgrades Fedora packages and installs:

- the non-sudo guest user (`wheel` removed, locked password, no `sudo` package)
- Fedora's native `dnf5-automatic.timer` configured for security upgrades and
  `reboot = when-needed`
- rootless Podman and subuid/subgid mappings
- the devcontainer CLI
- the configured harness (OMP or hax) from a pinned GitHub release with
  checksum verification
- sshd `AcceptEnv` entries for configured forwarded environment variables
- `/usr/local/bin/with-dev`

The guest user cannot use `sudo`; host operations never provision through the
guest user.

When finished, `alcove up` prints SSH and VS Code connection details.

Additional profiles can be selected with `-p/--profile`:

```sh
alcove -p other-profile up
```

## 6. Connect and use a harness

Open an interactive shell in the guest:

```sh
alcove ssh
```

 Run a single command:

```sh
alcove ssh -- omp --version
```

OMP is installed in the guest at `~/.local/bin/omp`, owned by the guest user,
so its built-in `omp update` can replace the binary. `alcove provision`/`update`
restarts the VM and reruns cloud-init to upgrade Fedora packages and reapply the
profile's pinned `harness_version`, overwriting a self-updated binary; use
`alcove update` when you want the pinned version and current Fedora packages, or
`omp update` inside the guest when you want OMP's latest release.

hax is installed at `~/.local/bin/hax` from its static Linux release archive.
Its config lives in `~/.config/hax/config.json` and state/auth/sessions in
`~/.local/state/hax/` inside the guest. Run `hax`, `hax -p "..."`, or
`alcove ssh -- hax -p "..."`; provider credentials such as
`OPENROUTER_API_KEY` are forwarded through `forward_env`.

To forward an OpenRouter key from the host, set it before running SSH:

```sh
OPENROUTER_API_KEY=... alcove ssh
# or, if you wrap provider credentials with a host shell helper:
with-openrouter alcove ssh
```

The variable is forwarded over SSH and accepted by the guest's `sshd` when it
is listed in `forward_env` (which defaults to `OPENROUTER_API_KEY`).

For VS Code Remote-SSH, append the generated host block once:

```sh
alcove ssh-config >> ~/.ssh/config
ssh omp-vm
```

Then use **Remote-SSH: Connect to Host** and choose the alias printed by
`alcove ssh-config` or `alcove up`.

## 7. Use devcontainers inside the VM

Inside the guest (shared mode), the host `workspace` is mounted over virtiofs at the
corresponding guest path. With `workspace = "~/projects"` and the default
derived guest user, host `~/projects/<repo>` appears at
`/home/<guest_user>/projects/<repo>` (equivalently `~/projects/<repo>` inside
the guest).

From an `alcove ssh` shell (paths assume shared-mode defaults; in seed mode the
snapshot lives at `~/<workspace basename>`):

```sh
cd ~/projects/my-project
with-dev bash
```

`with-dev` runs the devcontainer CLI against rootless Podman, starts or reuses
the project's container, and executes the requested command. If no command is
given, it opens bash inside the container:

```sh
with-dev
with-dev cargo test
```

The first run for a project builds/pulls its devcontainer image. Subsequent
runs reuse it.

In shared mode, the project is shared over virtiofs, so host edits and guest
container writes to the workspace are visible on both sides; files outside
`workspace` are not mounted into the guest. In seed mode the guest works on a
snapshot instead: bring committed host edits in with `alcove sync`, and return
guest changes as a review-visible patch with `alcove collect`.

## 8. Day-to-day lifecycle

```sh
alcove status          # unit state, SSH readiness, guest hostname/uptime
alcove ssh             # interactive guest shell
alcove up              # start/restart after a stop; waits for SSH and cloud-init
alcove down            # graceful poweroff, then stop the systemd unit
alcove restart         # down + up
alcove logs            # recent unit journal and guest console
alcove logs -f         # follow the guest console
alcove console         # show serial console tail
alcove provision       # restart VM, rerun cloud-init, upgrade Fedora packages
alcove update          # alias for provision
alcove template-build  # optional: build a local base-tooling template
alcove template-remove # remove all local templates when unused
alcove collect         # seed mode: review + apply guest changes (--patch: full diff)
alcove sync            # seed mode: stream committed host updates into the guest
alcove reseed          # seed mode: rebuild the guest snapshot (destructive)
alcove enable          # start the profile at user login
alcove disable         # disable login auto-start
alcove destroy --yes   # stop and delete the profile's VM state
```

VM state is persistent across `down` and `up`:

- `~/.local/share/alcove/images/` - shared base images
- `~/.local/share/alcove/images/templates/` after `alcove template-build`
   (optional; shared by profiles with matching base image and devcontainer
   version and a disk of at least 40 GiB)
- `~/.local/share/alcove/profiles/<profile>/` - disk overlay, seed, logs,
  known_hosts, and the sync baseline (`sync-base`)
- `$XDG_RUNTIME_DIR/alcove-<profile>/` - sockets and PID file while running

`destroy` removes the profile state directory, including the guest disk and
installed guest state. Host workspace files are untouched.

## 9. Multiple profiles

Add another profile with a separate workspace and SSH port:

```toml
[profiles.other-project]
workspace_mode = "shared" # omitted means "seed" (default); see the table above
workspace = "~/projects/other-project"
ssh_port = 2323
cpus = 2
ram_mb = 2048
disk_gib = 20
```

Start it independently:

```sh
alcove -p other-project up
alcove -p other-project ssh
alcove -p other-project down
```

Each profile gets its own disk, state directory, systemd unit instance
(`alcove@<profile>.service`), runtime directory, QEMU process, and host key
entry.

## 10. Troubleshooting

Inspect the instance:

```sh
alcove status
alcove logs
alcove console
systemctl --user status alcove@<profile>.service
journalctl --user -u alcove@<profile>.service -n 50 --no-pager
```

Logs are also under:

```text
~/.local/share/alcove/profiles/<profile>/logs/console.log
~/.local/share/alcove/profiles/<profile>/logs/virtiofsd.log   # shared mode only
```

Common issues:

- **`/dev/kvm` not found or not read/write** - enable KVM in the kernel/BIOS
  and ensure your user can access `/dev/kvm`.
- **SSH does not become ready** - check `alcove console` and the unit journal;
  verify the configured `ssh_port` is not already in use.
- **`Host key verification failed`** - the guest was recreated with a new host
  key. Remove the old entry from the profile's `known_hosts` (or delete the
  file) and reconnect; the next connection accepts the new key.
 - **Workspace is not mounted** (shared mode) - confirm `workspace` exists on
   the host and inspect the guest console. The guest mount path defaults to
   `/home/<guest_user>/<workspace basename>`.
 - **Seed snapshot missing or stale** - check `alcove up` output for seeding
   errors; `alcove status` shows the snapshot source and target. Bring
   committed host changes in with `alcove sync`, or rebuild from scratch with
   `alcove reseed --yes` (destructive).
- **Provisioning fails** - inspect `alcove logs` and `alcove console`, verify the
   guest has network access and that `curl`/GitHub/Fedora repositories are
   reachable; `alcove update` restarts the VM to rerun cloud-init provisioning.
   The guest user intentionally has no `sudo`; use host-side `alcove update`
   instead.
- **Fedora updates** - `alcove update` runs `dnf upgrade` as root during
   cloud-init provisioning and reinstalls the pinned tooling. If a newer kernel
   was installed, `alcove up`/`provision`/`update` perform one automatic restart
   to boot it. The native security timer also reboots when Fedora reports it is
   required.
- **Automatic security updates** - Fedora's native `dnf5-automatic.timer`
  applies security updates daily from
  `/etc/dnf/automatic.conf.d/99-alcove.conf` (`upgrade_type = security`,
  `reboot = when-needed`); `alcove update` remains the full package/tooling
  upgrade path. `alcove status` shows the running/installed kernel, reboot
  state, and timer enabled state.
- **Landlock warning** - the VM continues without Landlock or with partial
  enforcement; this is intentional best-effort hardening.
- **Network connections fail on a custom port** - Landlock network rules are
  enabled by default and allow TCP connect on `22, 53, 80, 443` and UDP on
  `53, 123`. Add the required port to `allowed_tcp_ports` or
  `allowed_udp_ports`, or set `landlock_network = false`.
