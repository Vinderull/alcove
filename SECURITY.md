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
boundaries and implementation details. In short:

- The QEMU guest is the primary isolation boundary for agents, devcontainers,
  and project commands.
- The configured `workspace` is shared read/write with the guest; guest
  workloads are expected to read and modify files there.
- QEMU, virtiofsd, and the controller run as the invoking user under a hardened
  systemd user unit; no host root, libvirt, TAP, or host-wide daemon is required.
- Guest networking uses rootless passt with host-loopback mapping disabled;
  host-loopback services are not exposed through the VM network. Host Landlock
  hardening is best-effort and detailed in the README.
- Environment variables listed in `forward_env` are forwarded over SSH and are
  readable by guest workloads.
- The guest account is non-root, password-locked, not in `wheel`, and has no
  `sudo` binary; root and password SSH login are disabled. Provisioning runs as
  root from cloud-init, and Fedora's native `dnf5-automatic.timer` applies
  security updates with `reboot = when-needed`.
- Profile configuration, provisioning recipes, and host tools (QEMU, virtiofsd,
  passt, xorriso, ssh, curl, systemd, coreutils) are trusted; keep host packages
  patched.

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
