use crate::config::ResolvedProfile;
use crate::paths::escape_fstab_path;
use crate::recipes::{self, shell_quote};
use crate::ssh;
use anyhow::{Context, Result, bail};

/// Check whether the guest has the expected tooling installed.
pub fn is_provisioned(profile: &ResolvedProfile) -> Result<bool> {
    let harness_check = recipes::check_script(profile.harness);
    let check = format!(
        "set -e; export PATH=\"$HOME/.local/bin:$PATH\"; export XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"; {harness_check}; command -v devcontainer >/dev/null 2>&1; command -v podman >/dev/null 2>&1; test -x /usr/local/bin/with-dev; systemctl --user is-active --quiet podman.socket"
    );
    let output = ssh::run_script(profile, &check)?;
    Ok(output.status.success())
}

/// Install/update packages, rootless Podman, devcontainer CLI, harness, and wrappers.
pub fn provision(profile: &ResolvedProfile) -> Result<()> {
    let script = render_provision_script(profile)?;
    let output =
        ssh::run_script(profile, &script).context("running provisioning script over SSH")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "provisioning failed (exit {}):\n{}\n{}",
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

pub fn render_provision_script(profile: &ResolvedProfile) -> Result<String> {
    let user = shell_quote(&profile.guest_user);
    let guest_workspace_raw = profile.guest_workspace.display().to_string();
    let guest_workspace = shell_quote(&guest_workspace_raw);
    let virtiofs_tag = shell_quote(&profile.virtiofs_tag);
    let fstab_entry = shell_quote(&format!(
        "{} {} virtiofs defaults,nofail,x-systemd.device-timeout=10s 0 0",
        profile.virtiofs_tag,
        escape_fstab_path(&guest_workspace_raw)
    ));
    let accept_env = profile
        .forward_env
        .iter()
        .map(|name| format!("AcceptEnv {name}"))
        .collect::<Vec<_>>()
        .join("\n");
    let harness_install = recipes::install_script(profile);
    let extra_packages = recipes::extra_packages(profile.harness);
    let uid_expression = format!("$(id -u {})", profile.guest_user);

    Ok(format!(
        r#"set -euo pipefail
export XDG_RUNTIME_DIR=/run/user/{uid_expression}
sudo true
sudo dnf -y install git podman nodejs npm curl jq tar gzip unzip {extra_packages} >/dev/null
if ! id -nG {user} | grep -qw wheel; then
  sudo usermod -aG wheel {user}
fi
if ! grep -q "^{user_plain}:" /etc/subuid; then
  sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 {user}
fi
sudo loginctl enable-linger {user} 2>/dev/null || true
systemctl --user enable --now podman.socket >/dev/null 2>&1 || true

# devcontainer CLI (pinned)
sudo npm install -g "@devcontainers/cli@{devcontainer_version_plain}" >/dev/null

# Keep user-local binaries (OMP self-updates) on PATH for login/interactive shells.
sudo tee /etc/profile.d/alcove-path.sh >/dev/null <<'PATHC'
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *) export PATH="$HOME/.local/bin:$PATH" ;;
esac
PATHC
for rc in "$HOME/.bashrc" "$HOME/.bash_profile"; do
  touch "$rc"
  if ! grep -q '# alcove: user-local binaries' "$rc"; then
    printf '\n# alcove: user-local binaries\ncase ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) export PATH="$HOME/.local/bin:$PATH" ;; esac\n' >> "$rc"
  fi
done

# Harness recipe
{harness_install}

# Forward selected host environment variables over SSH.
sudo mkdir -p /etc/ssh/sshd_config.d
printf '%s\n' {accept_env_quoted} | sudo tee /etc/ssh/sshd_config.d/10-alcove.conf >/dev/null
sudo systemctl reload sshd

# Workspace virtiofs mount (cloud-init normally does this first).
if ! mountpoint -q {guest_workspace}; then
  sudo mkdir -p {guest_workspace}
  grep -Fqx -- {fstab_entry} /etc/fstab || echo {fstab_entry} | sudo tee -a /etc/fstab >/dev/null
  sudo mount -t virtiofs {virtiofs_tag} {guest_workspace} || true
fi

# Executable wrapper for rootless devcontainers.
sudo tee /usr/local/bin/with-dev >/dev/null <<'DEVC'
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
sudo chmod 0755 /usr/local/bin/with-dev

# Remove an older bash-function copy if it exists.
if grep -q '^with-dev() {{' "$HOME/.bashrc" 2>/dev/null; then
  sed -i '/^with-dev() {{/,/^}}$/d' "$HOME/.bashrc"
fi
echo "provision: done"
"#,
        uid_expression = uid_expression,
        user = user,
        user_plain = profile.guest_user,
        devcontainer_version_plain = profile.devcontainer_version,
        harness_install = harness_install,
        extra_packages = extra_packages,
        accept_env_quoted = shell_quote(&accept_env),
        guest_workspace = guest_workspace,
        fstab_entry = fstab_entry,
        virtiofs_tag = virtiofs_tag,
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
    fn script_contains_expected_provisioning_pieces() {
        let profile = resolved();
        let script = render_provision_script(&profile).unwrap();
        assert!(script.contains("dnf -y install git podman nodejs npm"));
        assert!(script.contains("@devcontainers/cli@0.93.0"));
        assert!(script.contains("AcceptEnv OPENROUTER_API_KEY"));
        assert!(script.contains("AcceptEnv OTHER_KEY"));
        assert!(script.contains("with-dev"));
        assert!(script.contains("omp-linux-x64"));
        assert!(script.contains("$HOME/.local/bin/omp"));
        assert!(script.contains("/etc/profile.d/alcove-path.sh"));
        assert!(script.contains("/home/alice/demo"));
        assert!(script.contains("mount -t virtiofs 'projects'"));
    }
}
