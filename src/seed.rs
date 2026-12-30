use crate::config::ResolvedProfile;
use crate::state::write_atomic;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::Command;

/// Render cloud-init user-data for a profile.
pub fn render_user_data(profile: &ResolvedProfile) -> Result<String> {
    let public_key = fs::read_to_string(&profile.ssh_key.public_key).with_context(|| {
        format!(
            "reading SSH public key {}",
            profile.ssh_key.public_key.display()
        )
    })?;
    let public_key = public_key.trim();
    if public_key.is_empty() {
        bail!(
            "SSH public key {} is empty",
            profile.ssh_key.public_key.display()
        );
    }
    if public_key.chars().any(char::is_control) {
        bail!(
            "SSH public key {} contains control characters",
            profile.ssh_key.public_key.display()
        );
    }

    let public_key_yaml =
        serde_json::to_string(public_key).context("encoding cloud-init SSH key")?;
    let tag_yaml =
        serde_json::to_string(&profile.virtiofs_tag).context("encoding cloud-init virtiofs tag")?;
    let guest_workspace_yaml = serde_json::to_string(&profile.guest_workspace.to_string_lossy())
        .context("encoding cloud-init guest workspace")?;
    let guest_home_yaml = serde_json::to_string(&format!("/home/{}", profile.guest_user))
        .context("encoding cloud-init guest home")?;
    let guest_owner_yaml =
        serde_json::to_string(&format!("{}:{}", profile.guest_user, profile.guest_user))
            .context("encoding cloud-init guest owner")?;

    Ok(format!(
        r#"#cloud-config
hostname: {hostname}
manage_etc_hosts: true
users:
  - name: {user}
    uid: {uid}
    gecos: {gecos}
    shell: /bin/bash
    groups: [wheel]
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    lock_passwd: true
    ssh_authorized_keys:
      - {public_key_yaml}
ssh_pwauth: false
disable_root: true
growpart:
  mode: auto
  devices: ['/']
resize_rootfs: true
package_update: false
mounts:
  - [{tag_yaml}, {guest_workspace_yaml}, "virtiofs", "defaults,nofail,x-systemd.device-timeout=10s", "0", "0"]
runcmd:
  - [chown, {guest_owner_yaml}, {guest_home_yaml}]
"#,
        hostname = profile.name,
        user = profile.guest_user,
        uid = profile.guest_uid,
        gecos = profile.guest_user,
        public_key_yaml = public_key_yaml,
        tag_yaml = tag_yaml,
        guest_workspace_yaml = guest_workspace_yaml,
        guest_owner_yaml = guest_owner_yaml,
        guest_home_yaml = guest_home_yaml,
    ))
}

pub fn render_meta_data(profile: &ResolvedProfile) -> String {
    format!(
        "instance-id: alcove-{name}-1\nlocal-hostname: {name}\n",
        name = profile.name
    )
}

/// Ensure user-data, meta-data, and the NoCloud seed ISO exist.
pub fn ensure_seed(profile: &ResolvedProfile) -> Result<()> {
    fs::create_dir_all(&profile.state_dir)
        .with_context(|| format!("creating {}", profile.state_dir.display()))?;

    let user_data = render_user_data(profile)?;
    let meta_data = render_meta_data(profile);
    write_if_changed(&profile.user_data_path, user_data.as_bytes(), 0o600)?;
    write_if_changed(&profile.meta_data_path, meta_data.as_bytes(), 0o600)?;

    let needs_iso = !profile.seed_iso_path.is_file()
        || mtime(&profile.user_data_path)? > mtime(&profile.seed_iso_path)?
        || mtime(&profile.meta_data_path)? > mtime(&profile.seed_iso_path)?;
    if !needs_iso {
        return Ok(());
    }

    let state_dir = &profile.state_dir;
    let output = Command::new(&profile.xorriso_binary)
        .current_dir(state_dir)
        .args([
            "-as",
            "mkisofs",
            "-output",
            profile
                .seed_iso_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("seed.iso"),
            "-volid",
            "cidata",
            "-joliet",
            "-rock",
            "user-data",
            "meta-data",
        ])
        .output()
        .with_context(|| format!("running {}", profile.xorriso_binary))?;
    if !output.status.success() {
        bail!(
            "{} failed creating {}: {}",
            profile.xorriso_binary,
            profile.seed_iso_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if !profile.seed_iso_path.is_file() {
        bail!(
            "seed ISO was not created: {}",
            profile.seed_iso_path.display()
        );
    }
    Ok(())
}

fn write_if_changed(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    if fs::read(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    write_atomic(path, contents, Some(mode))
}

fn mtime(path: &Path) -> Result<std::time::SystemTime> {
    fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .modified()
        .with_context(|| format!("mtime {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_data_is_stable() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(
            home.join(".ssh/id_ed25519.pub"),
            "ssh-ed25519 AAAATEST test@example\n",
        )
        .unwrap();
        let paths = crate::paths::Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = crate::config::Config::parse(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let meta = render_meta_data(&resolved);
        assert!(meta.contains("instance-id: alcove-dev-1"));
        let user_data = render_user_data(&resolved).unwrap();
        assert!(user_data.contains("users:\n  - name: alice\n    uid: 1000\n"));
        assert!(user_data.contains("ssh-ed25519 AAAATEST test@example"));
        assert!(user_data.contains("\"projects\", \"/home/alice/demo\", \"virtiofs\""));
        assert!(user_data.contains("runcmd:\n  - [chown, \"alice:alice\", \"/home/alice\"]"));
    }

    #[test]
    fn quotes_special_guest_workspace_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(
            home.join(".ssh/id_ed25519.pub"),
            "ssh-ed25519 AAAATEST test@example # comment\n",
        )
        .unwrap();
        let paths = crate::paths::Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = crate::config::Config::parse(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\nguest_workspace = \"/home/alice/my project\"\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let user_data = render_user_data(&resolved).unwrap();
        assert!(user_data.contains("\"projects\", \"/home/alice/my project\", \"virtiofs\""));
        assert!(user_data.contains("runcmd:\n  - [chown, \"alice:alice\", \"/home/alice\"]"));
        assert!(user_data.contains("\"ssh-ed25519 AAAATEST test@example # comment\""));
    }
}
