use crate::config::ResolvedProfile;
use crate::datapath::sanitize_for_display;
use crate::recipes::{self, shell_quote};
use crate::ssh;
use anyhow::{Context, Result, bail};
use std::fs;
use std::time::{Duration, Instant};

const PROVISION_MARKER: &str = "/var/lib/alcove/provisioned";
const PROVISION_FAILED_MARKER: &str = "/var/lib/alcove/provision-failed";
const TEMPLATE_READY_MARKER: &str = "/var/lib/alcove/template-ready";
const TEMPLATE_FAILED_MARKER: &str = "/var/lib/alcove/template-failed";

fn expected_instance_id(profile: &ResolvedProfile) -> Result<String> {
    let meta = fs::read_to_string(&profile.meta_data_path)
        .with_context(|| format!("reading {}", profile.meta_data_path.display()))?;
    meta.lines()
        .find_map(|line| line.strip_prefix("instance-id: "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .with_context(|| format!("{} has no instance-id", profile.meta_data_path.display()))
}

/// Check whether cloud-init provisioning completed for the current seed.
pub fn is_provisioned(profile: &ResolvedProfile) -> Result<bool> {
    let expected = shell_quote(&expected_instance_id(profile)?);
    let harness_check = recipes::check_script(profile.harness);
    let check = format!(
        "set -e; export PATH=\"$HOME/.local/bin:$PATH\"; export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; test \"$(cat {PROVISION_MARKER} 2>/dev/null)\" = {expected}; {harness_check}; command -v devcontainer >/dev/null 2>&1; command -v podman >/dev/null 2>&1; test -x /usr/local/bin/with-dev; systemctl --user is-active --quiet podman.socket"
    );
    let output = ssh::run_output(profile, &["sh".to_string(), "-c".to_string(), check])?;
    Ok(output.status.success())
}

/// Return true when Fedora needs-restarting reports a reboot is required (with
/// a running-vs-installed kernel fallback).
pub fn kernel_reboot_pending(profile: &ResolvedProfile) -> Result<bool> {
    let check = "if command -v needs-restarting >/dev/null 2>&1; then needs-restarting -r >/dev/null 2>&1; rc=$?; if [ \"$rc\" -eq 1 ]; then printf 'reboot\\n'; exit 0; fi; if [ \"$rc\" -eq 0 ]; then printf 'current\\n'; exit 0; fi; fi; running=$(uname -r); latest=$(rpm -q --qf '%{VERSION}-%{RELEASE}.%{ARCH}\\n' kernel-core 2>/dev/null | sort -V | tail -n 1); if [ -n \"$latest\" ] && [ \"$running\" != \"$latest\" ]; then printf 'reboot\\n'; else printf 'current\\n'; fi";
    let output = ssh::run_output(
        profile,
        &["sh".to_string(), "-c".to_string(), check.to_string()],
    )?;
    if !output.status.success() {
        bail!(
            "checking guest kernel version failed: {}",
            sanitize_for_display(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "reboot")
}

/// Wait for the cloud-init root provisioning script to finish for the current seed.
pub fn wait_provisioned(profile: &ResolvedProfile, timeout: Duration) -> Result<()> {
    let expected = shell_quote(&expected_instance_id(profile)?);
    let check = format!(
        r#"if [ -r {PROVISION_FAILED_MARKER} ]; then
  printf 'failed: '
  cat {PROVISION_FAILED_MARKER}
  exit 10
fi
if [ "$(cat {PROVISION_MARKER} 2>/dev/null)" = {expected} ]; then
  exit 0
fi
if cloud-init status 2>/dev/null | grep -q 'status: error'; then
  printf 'cloud-init-error: '
  cloud-init status --long 2>/dev/null | tr '\n' ' '
  exit 11
fi
exit 1
"#
    );
    let start = Instant::now();
    loop {
        let output = ssh::run_output(
            profile,
            &["sh".to_string(), "-c".to_string(), check.clone()],
        )?;
        if output.status.success() {
            return Ok(());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let text = stdout.trim();
        if let Some(detail) = text.strip_prefix("failed:") {
            let detail = sanitize_for_display(detail.trim().as_bytes());
            bail!(
                "cloud-init provisioning failed: {}\nRun `alcove logs` or `alcove console` for guest output.",
                detail.trim()
            );
        }
        if let Some(detail) = text.strip_prefix("cloud-init-error:") {
            let detail = sanitize_for_display(detail.trim().as_bytes());
            bail!(
                "cloud-init failed: {}\nRun `alcove logs` or `alcove console` for guest output.",
                detail.trim()
            );
        }
        if start.elapsed() >= timeout {
            bail!(
                "timed out waiting for cloud-init provisioning; run `alcove logs` or `alcove console`"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Wait for a template build VM to report completion on the serial console.
/// The build has no SSH identity, so the console is the only control channel.
pub fn wait_template_console(profile: &ResolvedProfile, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        if let Ok(console) = fs::read_to_string(&profile.console_log_path) {
            match template_console_status(&console) {
                Some(Ok(())) => return Ok(()),
                Some(Err(detail)) => bail!("template provisioning failed: {}", detail.trim()),
                None => {}
            }
        }
        if start.elapsed() >= timeout {
            let tail = fs::read_to_string(&profile.console_log_path).unwrap_or_default();
            let lines: Vec<&str> = tail.lines().rev().take(20).collect();
            let lines: Vec<&str> = lines.into_iter().rev().collect();
            bail!(
                "timed out waiting for template provisioning{}",
                if lines.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", lines.join("\n"))
                }
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn template_console_status(console: &str) -> Option<Result<(), String>> {
    if console.contains("template: sealed") {
        return Some(Ok(()));
    }
    console
        .lines()
        .find(|line| line.contains("template: failed"))
        .map(|line| Err(sanitize_for_display(line.as_bytes())))
}

fn base_body(profile: &ResolvedProfile) -> String {
    format!(
        r#"# Upgrade Fedora packages and install base packages as root.
dnf -y upgrade >/dev/null
dnf -y install git podman nodejs npm curl jq tar gzip unzip dnf-utils dnf5-plugin-automatic fzf >/dev/null

# Use Fedora's native automatic updates with security-only upgrades and
# needs-based reboot handling.
mkdir -p /etc/dnf/automatic.conf.d
cat > /etc/dnf/automatic.conf.d/99-alcove.conf <<'ALCOVEAUTOMATIC'
[commands]
apply_updates = yes
download_updates = yes
upgrade_type = security
reboot = when-needed
ALCOVEAUTOMATIC
# Remove the old custom timer/script if migrating an existing guest.
systemctl disable --now alcove-security-updates.timer >/dev/null 2>&1 || true
rm -f /etc/systemd/system/alcove-security-updates.service /etc/systemd/system/alcove-security-updates.timer /usr/local/sbin/alcove-security-updates
systemctl daemon-reload
systemctl enable --now dnf5-automatic.timer >/dev/null

# devcontainer CLI (pinned, system-wide).
npm install -g "@devcontainers/cli@{devcontainer_version_plain}" >/dev/null

# Keep user-local binaries (OMP self-updates) on PATH for login/interactive shells.
cat > /etc/profile.d/alcove-path.sh <<'PATHC'
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *) export PATH="$HOME/.local/bin:$PATH" ;;
esac
PATHC
chmod 0644 /etc/profile.d/alcove-path.sh

# Forward selected host environment variables over SSH and disable password/root SSH login.
install -d -m 0755 /etc/ssh/sshd_config.d
cat > /etc/ssh/sshd_config.d/10-alcove.conf <<'SSHDC'
PubkeyAuthentication yes
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
SSHDC
chmod 0644 /etc/ssh/sshd_config.d/10-alcove.conf
systemctl reload sshd

# Executable wrapper for rootless devcontainers.
cat > /usr/local/bin/with-dev <<'DEVC'
#!/usr/bin/env bash
set -euo pipefail
export XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}"
export DOCKER_HOST="unix://${{XDG_RUNTIME_DIR}}/podman/podman.sock"
if ! devcontainer exec --docker-path podman --workspace-folder . true >/dev/null 2>&1; then
  devcontainer up --docker-path podman --workspace-folder . --remove-existing-container
fi
if [ "$#" -eq 0 ]; then set -- bash; fi
exec devcontainer exec --docker-path podman --workspace-folder . "$@"
DEVC
chmod 0755 /usr/local/bin/with-dev

# Remove all guest privilege escalation paths.
rm -f /etc/sudoers.d/90-cloud-init-users /etc/sudoers.d/10-alcove-users
if rpm -q sudo >/dev/null 2>&1; then
  rpm -e --nodeps sudo >/dev/null
fi
passwd -l root >/dev/null 2>&1 || true
"#,
        devcontainer_version_plain = profile.devcontainer_version,
    )
}

fn profile_body(profile: &ResolvedProfile) -> Result<String> {
    let accept_env = profile
        .forward_env
        .iter()
        .map(|name| format!("AcceptEnv {name}"))
        .collect::<Vec<_>>()
        .join("\n");
    let harness_install = recipes::install_script(profile);

    Ok(format!(
        r#"# cloud-init mounts runs before users_groups, so a mount under /home can
# create the home directory as root. Repair ownership before writing user files.
install -d -m 0755 -o "$alcove_user" -g "$alcove_group" "$alcove_home"
chown "$alcove_user:$alcove_group" "$alcove_home"

# Rootless Podman mappings and lingering user manager.
if ! grep -q "^${{alcove_user}}:" /etc/subuid 2>/dev/null; then
  usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$alcove_user"
fi
loginctl enable-linger "$alcove_user" >/dev/null 2>&1 || true
systemctl start "user@${{alcove_uid}}.service" >/dev/null 2>&1 || true
for _ in $(seq 1 100); do
  [ -S "/run/user/${{alcove_uid}}/bus" ] && break
  sleep 0.1
done
runuser -u "$alcove_user" -- env HOME="$alcove_home" XDG_RUNTIME_DIR="/run/user/${{alcove_uid}}" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/${{alcove_uid}}/bus" systemctl --user enable --now podman.socket >/dev/null

# Keep user-local binaries (OMP self-updates) on PATH for interactive shells.
for rc in "$alcove_home/.bashrc" "$alcove_home/.bash_profile"; do
  touch "$rc"
  if ! grep -q '# alcove: user-local binaries' "$rc"; then
    # shellcheck disable=SC2016
    printf '\n# alcove: user-local binaries\ncase ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) export PATH="$HOME/.local/bin:$PATH" ;; esac\n' >> "$rc"
  fi
  chown "$alcove_user:$alcove_group" "$rc"
done

# Harness recipe (installs into the guest user's ~/.local/bin).
{harness_install}

# Profile-specific SSH environment forwarding.
cat > /etc/ssh/sshd_config.d/20-alcove-env.conf <<'SSHDENV'
{accept_env}
SSHDENV
chmod 0644 /etc/ssh/sshd_config.d/20-alcove-env.conf
systemctl reload sshd

# Remove remaining privilege escalation paths for the guest user.
primary_group="$alcove_group"
for group in $(id -nG "$alcove_user"); do
  if [ "$group" != "$primary_group" ]; then
    gpasswd -d "$alcove_user" "$group" >/dev/null 2>&1 || true
  fi
done
passwd -l "$alcove_user" >/dev/null 2>&1 || true
groups_out="$(id -nG "$alcove_user")"
case " $groups_out " in
  *" wheel "*)
    echo "guest user remains in wheel" >&2
    exit 1
    ;;
esac
if command -v sudo >/dev/null 2>&1; then
  echo "sudo remains installed" >&2
  exit 1
fi
"#,
        harness_install = harness_install,
        accept_env = accept_env,
    ))
}

fn profile_preamble(profile: &ResolvedProfile) -> String {
    let user = shell_quote(&profile.guest_user);
    let guest_home = shell_quote(&format!("/home/{}", profile.guest_user));
    format!(
        r#"alcove_user={user}
alcove_uid={uid}
alcove_home={guest_home}
alcove_group=$(id -gn "$alcove_user")"#,
        uid = profile.guest_uid,
    )
}

/// Render the root script used when no local template is available: base
/// packages plus profile setup.
pub fn render_provision_script(profile: &ResolvedProfile) -> Result<String> {
    let base = base_body(profile);
    let profile_body = profile_body(profile)?;
    Ok(format!(
        r#"set -euo pipefail

{profile_preamble}

install -d -m 0755 /var/lib/alcove
rm -f {PROVISION_FAILED_MARKER} {PROVISION_MARKER}

mark_failed() {{
  status=$?
  if [ "$status" -ne 0 ]; then
    install -d -m 0755 /var/lib/alcove 2>/dev/null || true
    printf 'rc=%s\n' "$status" > {PROVISION_FAILED_MARKER} 2>/dev/null || true
    chmod 0644 {PROVISION_FAILED_MARKER} 2>/dev/null || true
  fi
}}
trap mark_failed EXIT

{base}
{profile_body}

instance_id=$(cat /var/lib/cloud/data/instance-id 2>/dev/null || true)
if [ -z "$instance_id" ]; then
  echo "missing cloud-init instance-id" >&2
  exit 1
fi
rm -f {PROVISION_FAILED_MARKER}
printf '%s\n' "$instance_id" > {PROVISION_MARKER}
chmod 0644 {PROVISION_MARKER}
trap - EXIT
echo "provision: done"
"#,
        profile_preamble = profile_preamble(profile),
        base = base,
        profile_body = profile_body,
    ))
}

/// Render the profile-only script used when booting a disk derived from a
/// local template.
pub fn render_template_applied_script(profile: &ResolvedProfile) -> Result<String> {
    let profile_body = profile_body(profile)?;
    Ok(format!(
        r#"set -euo pipefail

{profile_preamble}

install -d -m 0755 /var/lib/alcove
rm -f {PROVISION_FAILED_MARKER} {PROVISION_MARKER}

mark_failed() {{
  status=$?
  if [ "$status" -ne 0 ]; then
    install -d -m 0755 /var/lib/alcove 2>/dev/null || true
    printf 'rc=%s\n' "$status" > {PROVISION_FAILED_MARKER} 2>/dev/null || true
    chmod 0644 {PROVISION_FAILED_MARKER} 2>/dev/null || true
  fi
}}
trap mark_failed EXIT

{profile_body}

instance_id=$(cat /var/lib/cloud/data/instance-id 2>/dev/null || true)
if [ -z "$instance_id" ]; then
  echo "missing cloud-init instance-id" >&2
  exit 1
fi
rm -f {PROVISION_FAILED_MARKER}
printf '%s\n' "$instance_id" > {PROVISION_MARKER}
chmod 0644 {PROVISION_MARKER}
trap - EXIT
echo "provision: done"
"#,
        profile_preamble = profile_preamble(profile),
        profile_body = profile_body,
    ))
}

/// Render the root script that builds and seals a local template image.
pub fn render_template_script(profile: &ResolvedProfile) -> Result<String> {
    let base = base_body(profile);
    Ok(format!(
        r#"set -euo pipefail

install -d -m 0755 /var/lib/alcove
rm -f {TEMPLATE_FAILED_MARKER} {TEMPLATE_READY_MARKER}

mark_failed() {{
  status=$?
  if [ "$status" -ne 0 ]; then
    install -d -m 0755 /var/lib/alcove 2>/dev/null || true
    printf 'rc=%s\n' "$status" > {TEMPLATE_FAILED_MARKER} 2>/dev/null || true
    chmod 0644 {TEMPLATE_FAILED_MARKER} 2>/dev/null || true
    echo "template: failed rc=$status" >&2
  fi
}}
trap mark_failed EXIT

{base}

# Seal the template for cloning. The clone's fresh cloud-init instance-id
# causes cloud-init to run again; keep its installed state intact. Clone-
# unique material must not be shared: cloud-init regenerates SSH host keys
# on first boot, and the saved random seed is masked so shutdown cannot
# re-persist the build VM's entropy (clones get entropy from virtio-rng).
truncate -s 0 /etc/machine-id
rm -f /etc/ssh/ssh_host_*
systemctl mask systemd-random-seed.service >/dev/null 2>&1 || true
rm -f /var/lib/systemd/random-seed
rm -f /root/.bash_history /home/*/.bash_history
# Remove any default cloud-image user (e.g. fedora) so the profile's
# cloud-init can create its own user with the configured UID without a
# UID collision.
while IFS= read -r u; do
  userdel -r "$u" >/dev/null 2>&1 || true
done < <(awk -F: '$3 >= 1000 && $3 < 65534 {{print $1}}' /etc/passwd)

printf 'ok\n' > {TEMPLATE_READY_MARKER}
chmod 0644 {TEMPLATE_READY_MARKER}
trap - EXIT
echo "template: sealed"
"#,
        base = base,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ResolvedProfile};
    use crate::paths::Paths;

    fn resolved() -> ResolvedProfile {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        std::fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let paths = Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = Config::parse(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\nforward_env = [\"OPENROUTER_API_KEY\", \"OTHER_KEY\"]\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        // Keep the tempdir alive by leaking it for the test's lifetime; tests are short.
        std::mem::forget(dir);
        resolved
    }

    #[test]
    fn script_contains_root_provisioning_and_no_sudo() {
        let profile = resolved();
        let script = render_provision_script(&profile).unwrap();
        assert!(script.contains("dnf -y upgrade"));
        assert!(script.contains("dnf -y install git podman nodejs npm"));
        assert!(script.contains("dnf5-plugin-automatic"));
        assert!(script.contains("/etc/dnf/automatic.conf.d/99-alcove.conf"));
        assert!(script.contains("upgrade_type = security"));
        assert!(script.contains("reboot = when-needed"));
        assert!(script.contains("systemctl enable --now dnf5-automatic.timer"));
        assert!(script.contains("@devcontainers/cli@0.93.0"));
        assert!(script.contains("PubkeyAuthentication yes"));
        assert!(script.contains("AcceptEnv OPENROUTER_API_KEY"));
        assert!(script.contains("AcceptEnv OTHER_KEY"));
        assert!(script.contains("with-dev"));
        assert!(script.contains("omp-linux-x64"));
        assert!(script.contains("/etc/profile.d/alcove-path.sh"));
        assert!(script.contains("usermod --add-subuids"));
        assert!(script.contains("loginctl enable-linger"));
        assert!(script.contains("runuser -u \"$alcove_user\""));
        assert!(script.contains("rpm -e --nodeps sudo"));
        assert!(script.contains("rm -f /etc/sudoers.d/90-cloud-init-users"));
        assert!(script.contains("passwd -l \"$alcove_user\""));
        assert!(!script.contains("sudo dnf"));
        assert!(!script.contains("sudo true"));
        assert!(!script.contains("sudo tee"));
        assert!(!script.contains("mount -t virtiofs"));
    }

    #[test]
    fn generated_provision_scripts_pass_syntax_check() {
        let profile = resolved();
        let scripts = [
            ("full", render_provision_script(&profile).unwrap()),
            ("template", render_template_script(&profile).unwrap()),
            ("applied", render_template_applied_script(&profile).unwrap()),
        ];
        let dir = tempfile::TempDir::new().unwrap();
        for (name, script) in scripts {
            let path = dir.path().join(format!("{name}.sh"));
            fs::write(&path, script).unwrap();
            let output = std::process::Command::new("bash")
                .args(["-n", path.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{name} script failed bash -n: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if std::process::Command::new("shellcheck")
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success())
            {
                let output = std::process::Command::new("shellcheck")
                    .args(["-s", "bash", path.to_str().unwrap()])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{name} script failed shellcheck: {}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
        }
    }

    #[test]
    fn template_console_status_reports_sealed_failed_and_pending() {
        assert!(matches!(
            template_console_status("boot\n[ ok ] template: sealed\n"),
            Some(Ok(()))
        ));
        assert!(matches!(
            template_console_status("cloud-init: template: failed rc=1\n"),
            Some(Err(_))
        ));
        assert!(template_console_status("booting...\n").is_none());
    }

    #[test]
    fn template_script_seals_without_profile_harness() {
        let profile = resolved();
        let script = render_template_script(&profile).unwrap();
        assert!(script.contains("dnf -y upgrade"));
        assert!(script.contains("@devcontainers/cli@0.93.0"));
        assert!(script.contains("rm -f /etc/ssh/ssh_host_*"));
        assert!(script.contains("systemctl mask systemd-random-seed.service"));
        assert!(script.contains("template: sealed"));
        assert!(!script.contains("omp-linux-x64"));
        assert!(!script.contains("AcceptEnv OPENROUTER_API_KEY"));
        assert!(!script.contains("usermod --add-subuids"));
    }

    #[test]
    fn template_applied_script_skips_base_packages() {
        let profile = resolved();
        let script = render_template_applied_script(&profile).unwrap();
        assert!(!script.contains("dnf -y upgrade"));
        assert!(!script.contains("npm install -g"));
        assert!(script.contains("AcceptEnv OPENROUTER_API_KEY"));
        assert!(script.contains("omp-linux-x64"));
        assert!(script.contains("provision: done"));
    }
}
