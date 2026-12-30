//! Cloud-init NoCloud seed media: user-data/meta-data rendering, reprovision
//! revisions, and the seed ISO builder. Distinct from [`crate::datapath`],
//! which handles workspace-snapshot seeding and the collect/sync/reseed data
//! paths.

use crate::config::{ResolvedProfile, WorkspaceMode};
use crate::image;
use crate::provision;
use crate::state::write_atomic;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Render cloud-init user-data for a profile.
pub fn render_user_data(profile: &ResolvedProfile) -> Result<String> {
    // The partial (template-applied) script is only correct when this disk
    // actually inherits the template; base-backed disks must run the full
    // provisioning script.
    let templated = profile.template_path.is_file()
        && profile.disk_path.is_file()
        && image::backing_file(&profile.disk_path, &profile.qemu_img_binary)?
            .is_some_and(|backing| backing == profile.template_path);
    let provision_script = if templated {
        provision::render_template_applied_script(profile)?
    } else {
        provision::render_provision_script(profile)?
    };
    render_user_data_with_script(profile, &provision_script)
}

/// Render cloud-init user-data for a template build VM. No user or SSH key is
/// materialized; the template is configured entirely by the root script.
pub fn render_template_build_user_data(profile: &ResolvedProfile) -> Result<String> {
    let provision_script = provision::render_template_script(profile)?;
    let provision_script_yaml =
        serde_json::to_string(&provision_script).context("encoding cloud-init provision script")?;
    Ok(format!(
        r#"#cloud-config
hostname: {hostname}
manage_etc_hosts: true
ssh_pwauth: false
ssh_deletekeys: false
disable_root: true
growpart:
  mode: auto
  devices: ['/']
resize_rootfs: true
package_update: false
write_files:
  - path: /usr/local/sbin/alcove-provision.sh
    owner: root:root
    permissions: '0755'
    content: {provision_script_yaml}
runcmd:
  - [bash, /usr/local/sbin/alcove-provision.sh]
"#,
        hostname = profile.name,
        provision_script_yaml = provision_script_yaml,
    ))
}

fn render_user_data_with_script(
    profile: &ResolvedProfile,
    provision_script: &str,
) -> Result<String> {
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
    // virtiofsd enforces read-only exports with --readonly; mirroring `ro` in
    // the guest mount options keeps guest tools from attempting writes that
    // would fail anyway.
    let mount_options = if profile.workspace_readonly {
        "defaults,nofail,ro,x-systemd.device-timeout=10s"
    } else {
        "defaults,nofail,x-systemd.device-timeout=10s"
    };

    // Seed mode exposes no live host filesystem: omit the virtiofs mount.
    let mounts_block = if profile.workspace_mode == WorkspaceMode::Shared {
        format!(
            "mounts:\n  - [{tag_yaml}, {guest_workspace_yaml}, \"virtiofs\", \"{mount_options}\", \"0\", \"0\"]\n"
        )
    } else {
        String::new()
    };

    let provision_script_yaml =
        serde_json::to_string(provision_script).context("encoding cloud-init provision script")?;

    Ok(format!(
        r#"#cloud-config
hostname: {hostname}
manage_etc_hosts: true
users:
  - name: {user}
    uid: {uid}
    gecos: {gecos}
    shell: /bin/bash
    lock_passwd: true
    ssh_authorized_keys:
      - {public_key_yaml}
ssh_pwauth: false
ssh_deletekeys: false
disable_root: true
growpart:
  mode: auto
  devices: ['/']
resize_rootfs: true
package_update: false
{mounts_block}write_files:
  - path: /usr/local/sbin/alcove-provision.sh
    owner: root:root
    permissions: '0755'
    content: {provision_script_yaml}
runcmd:
  - [chown, {guest_owner_yaml}, {guest_home_yaml}]
  - [bash, /usr/local/sbin/alcove-provision.sh]
"#,
        hostname = profile.name,
        user = profile.guest_user,
        uid = profile.guest_uid,
        gecos = profile.guest_user,
        public_key_yaml = public_key_yaml,
        mounts_block = mounts_block,
        guest_owner_yaml = guest_owner_yaml,
        guest_home_yaml = guest_home_yaml,
        provision_script_yaml = provision_script_yaml,
    ))
}

/// Return a stable cloud-init instance ID derived from the seed contents and
/// the explicit reprovision revision.
pub fn render_meta_data(profile: &ResolvedProfile, user_data: &str, revision: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(user_data.as_bytes());
    hasher.update(b"\0");
    hasher.update(revision.as_bytes());
    let digest = hasher.finalize();
    let mut hash = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write;
        let _ = write!(&mut hash, "{byte:02x}");
    }
    format!(
        "instance-id: alcove-{name}-{hash}\nlocal-hostname: {name}\n",
        name = profile.name
    )
}

pub fn revision_path(profile: &ResolvedProfile) -> std::path::PathBuf {
    profile.state_dir.join("cloud-init-revision")
}

pub fn read_revision(profile: &ResolvedProfile) -> Result<String> {
    match fs::read_to_string(revision_path(profile)) {
        Ok(value) => Ok(value),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => {
            Err(err).with_context(|| format!("reading {}", revision_path(profile).display()))
        }
    }
}

/// Force cloud-init to rerun profile provisioning on the next boot.
pub fn bump_revision(profile: &ResolvedProfile) -> Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let value = format!("{}-{nanos}\n", std::process::id());
    write_atomic(&revision_path(profile), value.as_bytes(), Some(0o600))
}

/// Ensure user-data, meta-data, and the NoCloud seed ISO exist.
pub fn ensure_seed(profile: &ResolvedProfile) -> Result<()> {
    let user_data = render_user_data(profile)?;
    let revision = read_revision(profile)?;
    write_user_data_and_iso(profile, &user_data, &revision)
}

/// Ensure a seed ISO for a template-build VM.
pub fn ensure_template_seed(profile: &ResolvedProfile) -> Result<()> {
    let user_data = render_template_build_user_data(profile)?;
    write_user_data_and_iso(profile, &user_data, "template-build")
}

fn write_user_data_and_iso(
    profile: &ResolvedProfile,
    user_data: &str,
    revision: &str,
) -> Result<()> {
    fs::create_dir_all(&profile.state_dir)
        .with_context(|| format!("creating {}", profile.state_dir.display()))?;

    let meta_data = render_meta_data(profile, user_data, revision);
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
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let user_data = render_user_data(&resolved).unwrap();
        let meta = render_meta_data(&resolved, &user_data, "");
        assert!(meta.starts_with("instance-id: alcove-dev-"));
        assert_ne!(meta, render_meta_data(&resolved, &user_data, "rev-2"));
        assert_eq!(meta, render_meta_data(&resolved, &user_data, ""));
        assert!(user_data.contains("users:\n  - name: alice\n    uid: 1000\n"));
        assert!(!user_data.contains("sudo:"));
        assert!(!user_data.contains("groups: [wheel]"));
        assert!(user_data.contains("ssh-ed25519 AAAATEST test@example"));
        assert!(user_data.contains("\"projects\", \"/home/alice/demo\", \"virtiofs\""));
        assert!(user_data.contains("\"defaults,nofail,x-systemd.device-timeout=10s\""));
        assert!(user_data.contains("ssh_deletekeys: false"));
        assert!(user_data.contains("write_files:\n  - path: /usr/local/sbin/alcove-provision.sh"));
        assert!(user_data.contains("runcmd:\n  - [chown, \"alice:alice\", \"/home/alice\"]\n  - [bash, /usr/local/sbin/alcove-provision.sh]"));
        assert!(user_data.contains("rpm -e --nodeps sudo"));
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
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\nguest_workspace = \"/home/alice/my project\"\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let user_data = render_user_data(&resolved).unwrap();
        assert!(user_data.contains("\"projects\", \"/home/alice/my project\", \"virtiofs\""));
        assert!(user_data.contains("runcmd:\n  - [chown, \"alice:alice\", \"/home/alice\"]\n  - [bash, /usr/local/sbin/alcove-provision.sh]"));
        assert!(user_data.contains("\"ssh-ed25519 AAAATEST test@example # comment\""));
    }

    #[test]
    fn readonly_profile_mounts_workspace_read_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let paths = crate::paths::Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = crate::config::Config::parse(
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\nworkspace_readonly = true\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let user_data = render_user_data(&resolved).unwrap();
        assert!(user_data.contains("\"defaults,nofail,ro,x-systemd.device-timeout=10s\""));
    }

    #[test]
    fn seed_mode_omits_virtiofs_mount() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let paths = crate::paths::Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = crate::config::Config::parse(
            "[profiles.dev]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let user_data = render_user_data(&resolved).unwrap();
        assert!(!user_data.contains("virtiofs"));
        assert!(!user_data.contains("mounts:"));
        assert!(!user_data.contains("git clone"));
    }

    #[test]
    fn generated_cloud_init_is_valid_yaml() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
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

        let user_data = render_user_data(&resolved).unwrap();
        let keys = top_level_yaml_keys(&user_data);
        assert!(keys.contains(&"write_files"));
        assert!(keys.contains(&"runcmd"));
        assert!(keys.contains(&"users"));

        let template_data = render_template_build_user_data(&resolved).unwrap();
        let template_keys = top_level_yaml_keys(&template_data);
        assert!(!template_keys.contains(&"users"));
        assert!(template_keys.contains(&"runcmd"));
    }

    fn top_level_yaml_keys(document: &str) -> Vec<&str> {
        document
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with(' ') && !line.starts_with('#'))
            .filter_map(|line| line.strip_suffix(':'))
            .collect()
    }

    #[test]
    fn bump_revision_changes_instance_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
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
        let user_data = render_user_data(&resolved).unwrap();
        let first = render_meta_data(&resolved, &user_data, &read_revision(&resolved).unwrap());
        bump_revision(&resolved).unwrap();
        let second = render_meta_data(&resolved, &user_data, &read_revision(&resolved).unwrap());
        assert_ne!(first, second);
    }

    #[test]
    fn seed_iso_contains_rendered_user_data() {
        if Command::new("xorriso").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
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
        ensure_seed(&resolved).unwrap();
        let extracted = dir.path().join("extracted");
        fs::create_dir(&extracted).unwrap();
        let status = Command::new("xorriso")
            .args(["-osirrox", "on", "-indev"])
            .arg(&resolved.seed_iso_path)
            .args(["-extract", "/user-data"])
            .arg(extracted.join("user-data"))
            .status()
            .unwrap();
        assert!(status.success());
        let content = fs::read_to_string(extracted.join("user-data")).unwrap();
        assert_eq!(content, render_user_data(&resolved).unwrap());
    }
}
