# Security Policy

## Supported versions

Security fixes target the latest release and `main`.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub Security Advisories:

<https://github.com/Vinderull/alcove/security/advisories/new>

Do not open a public issue for a vulnerability. Include a minimal reproduction,
affected version/commit, host kernel, and any relevant profile settings with
secrets removed.

## Security model summary

See the [Security model](README.md#security-model) section for the full trust
boundaries. In short:

- The QEMU guest is the primary isolation boundary for agents, devcontainers,
  and project commands.
- The configured `workspace` is shared read/write with the guest. Guest workloads
  are expected to read and modify files there.
- QEMU, virtiofsd, and the controller run as the invoking user under a systemd
  user unit with a private PID namespace; no host root, libvirt, TAP, or
  host-wide daemon is required.
- Guest networking uses a rootless passt helper with host-loopback mapping
  disabled (`map-host-loopback=none`); host-loopback services are not exposed
  through the VM network. QEMU and virtiofsd receive the full Landlock policy;
  passt receives a separate network-only Landlock policy so guest egress ports
  are restricted without blocking `/proc/<pid>/uid_map` during its user-namespace
  setup. passt also retains its own privilege-drop and seccomp hardening.
 - Landlock confinement is best-effort. Unavailable or partial enforcement logs a
   warning and continues. With ABI V10 support it includes filesystem rules,
   TCP/UDP port rules, Unix socket path resolution, and signal/abstract-socket
   scopes.
- Environment variables listed in `forward_env` are forwarded over SSH to the
  guest and are readable by workloads there.
- The guest account is non-root with no password, no `wheel` membership, and no
  `sudo` binary; root SSH and password authentication are disabled. Guest
  provisioning runs as root from cloud-init at boot, not through the guest user.
- A root-owned systemd timer applies Fedora security updates daily
  (`dnf -y upgrade --security`); `alcove update` triggers a full package and
  tooling upgrade through cloud-init.
 - Profile configuration and provisioning recipes are trusted host input.
- Host tools invoked by Alcove (`qemu`, `virtiofsd`, `passt`, `xorriso`, `ssh`,
  `curl`, `systemd`, coreutils) are trusted host executables assumed to be kept
  patched by the host package manager.

## In scope

- Guest-to-host escapes or unauthorized access outside the configured workspace
  or intended runtime paths
- Bypass of host process hardening or configured profile/state isolation
- Leakage of forwarded secrets outside the intended guest connection
- Command or path injection in profile handling, seed generation, or
  provisioning
- Integrity-check bypasses for the base image or harness download (OMP/hax)

## Out of scope

- Malicious profile configuration or intentionally forwarded credentials
- Guest workloads modifying files in the configured shared workspace
- Vulnerabilities in third-party guest images, packages, OMP, hax, Podman, or
  devcontainers that do not cross the Alcove boundary
- Running Alcove on unsupported hosts (non-Linux, no KVM, no systemd user
  session)
