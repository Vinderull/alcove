use crate::cloudinit;
use crate::config::{Config, ResolvedProfile, WorkspaceMode};
use crate::image;
use crate::paths::Paths;
use crate::provision;
use crate::state::{StateLock, sync_parent_dir};
use crate::vm;
use anyhow::{Context, Result, bail};
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const BUILD_TIMEOUT: Duration = Duration::from_secs(900);

/// Build a sealed local template for the selected profile's base image and
/// devcontainer version. Templates are content-keyed and shared by every
/// profile with the same base image and devcontainer version.
pub fn build(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    let _lock = StateLock::acquire(&template_lock_path(paths))?;
    if profile.template_path.is_file() {
        bail!(
            "template already exists at {}; remove templates first with `alcove template-remove`",
            profile.template_path.display()
        );
    }

    let key = template_key(profile)?;
    let root = paths.data_dir.join("template-build").join(key.as_str());
    let runtime_dir = paths
        .runtime_dir
        .join(format!("alcove-template-{}", key.as_str()));
    // A previous build killed mid-run can leave QEMU/passt alive against
    // these directories; terminate them before removing state underneath.
    vm::reap_stale_build_processes(&runtime_dir)?;
    cleanup_dir(&root)?;
    cleanup_dir(&runtime_dir)?;
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;

    let mut build = profile.clone();
    build.state_dir = root.clone();
    build.runtime_dir = runtime_dir.clone();
    build.disk_path = root.join("disk.qcow2");
    build.seed_iso_path = root.join("seed.iso");
    build.user_data_path = root.join("user-data");
    build.meta_data_path = root.join("meta-data");
    build.logs_dir = root.join("logs");
    build.console_log_path = build.logs_dir.join("console.log");
    build.virtiofsd_log_path = build.logs_dir.join("virtiofsd.log");
    build.virtiofs_sock_path = build.runtime_dir.join("virtiofs.sock");
    build.qmp_sock_path = build.runtime_dir.join("qmp.sock");
    build.qemu_pidfile_path = build.runtime_dir.join("qemu.pid");
    build.known_hosts_path = root.join("known_hosts");
    build.lock_file_path = root.join(".lock");
    build.disk_gib = crate::config::TEMPLATE_DISK_GIB;
    build.workspace_mode = WorkspaceMode::Seed;

    let result = (|| -> Result<()> {
        vm::prepare_dirs(&build)?;
        image::ensure_base_image(&build)?;
        image::ensure_overlay_backed(&build, &build.base_image_path)?;
        cloudinit::ensure_template_seed(&build)?;

        let running = vm::start_template_vm(&build)?;
        finish_template(profile, &build, running)
    })();

    let _ = cleanup_dir(&root);
    let _ = cleanup_dir(&runtime_dir);
    result?;
    println!("Template built: {}", profile.template_path.display());
    Ok(())
}

trait BuildVm {
    fn wait_for_seal(&mut self, profile: &ResolvedProfile) -> Result<()>;
    fn powerdown(&mut self) -> Result<()>;
}

impl BuildVm for vm::TemplateVm {
    fn wait_for_seal(&mut self, profile: &ResolvedProfile) -> Result<()> {
        provision::wait_template_console(profile, BUILD_TIMEOUT)
    }

    fn powerdown(&mut self) -> Result<()> {
        vm::TemplateVm::powerdown(self)
    }
}

fn finish_template<V: BuildVm>(
    profile: &ResolvedProfile,
    build: &ResolvedProfile,
    mut running: V,
) -> Result<()> {
    running.wait_for_seal(build)?;
    running.powerdown()?;

    let parent = profile.template_path.parent().with_context(|| {
        format!(
            "template path has no parent: {}",
            profile.template_path.display()
        )
    })?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    fs::set_permissions(&build.disk_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting mode on {}", build.disk_path.display()))?;
    fs::rename(&build.disk_path, &profile.template_path)
        .with_context(|| format!("installing template {}", profile.template_path.display()))?;
    sync_parent_dir(&profile.template_path)?;
    Ok(())
}

/// Remove all local templates. Refuses if any configured profile disk still
/// depends on a template. Holds every profile's lifecycle lock so a
/// concurrent `up` cannot create a template-backed overlay between the
/// dependency scan and the deletion.
pub fn remove(paths: &Paths, config: &Config) -> Result<()> {
    let _lock = StateLock::acquire(&template_lock_path(paths))?;
    let templates = list_templates(paths)?;
    if templates.is_empty() {
        println!("No local templates.");
        cleanup_build_dirs(paths);
        return Ok(());
    }

    let mut profile_locks = Vec::new();
    let mut checked = Vec::new();
    for (name, profile) in &config.profiles {
        let resolved = match ResolvedProfile::new(name, profile, paths) {
            Ok(resolved) => resolved,
            Err(err) => {
                tracing::warn!(
                    profile = %name,
                    error = %err,
                    "skipping unresolvable profile while checking template dependencies"
                );
                continue;
            }
        };
        let lock = StateLock::acquire(&resolved.lock_file_path)
            .with_context(|| format!("profile '{name}' is busy; retry `alcove template-remove`"))?;
        profile_locks.push(lock);
        checked.push((name.clone(), resolved));
    }

    for (name, resolved) in &checked {
        if !resolved.disk_path.is_file() {
            continue;
        }
        let Some(backing) = image::backing_file(&resolved.disk_path, &resolved.qemu_img_binary)?
        else {
            continue;
        };
        if templates.iter().any(|template| template == &backing) {
            bail!(
                "profile '{name}' disk {} depends on template {}; destroy that VM first with `alcove -p {name} destroy --yes`",
                resolved.disk_path.display(),
                backing.display(),
            );
        }
    }

    for template in &templates {
        fs::remove_file(template)
            .with_context(|| format!("removing template {}", template.display()))?;
        sync_parent_dir(template)?;
        println!("Removed template: {}", template.display());
    }
    cleanup_build_dirs(paths);
    Ok(())
}

fn template_lock_path(paths: &Paths) -> PathBuf {
    paths.data_dir.join("template-build.lock")
}

fn template_key(profile: &ResolvedProfile) -> Result<TemplateKey> {
    let value = profile
        .template_path
        .file_stem()
        .and_then(|name| name.to_str())
        .with_context(|| {
            format!(
                "template path has no file name: {}",
                profile.template_path.display()
            )
        })?;
    TemplateKey::parse(value)
}

/// Validated content key for a local template. Keeping this as a type prevents
/// arbitrary path fragments or display strings from becoming template IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TemplateKey(String);

impl TemplateKey {
    fn parse(value: &str) -> Result<Self> {
        if value.len() != 24
            || !value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            bail!("invalid template key '{value}'");
        }
        Ok(Self(value.to_string()))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TemplateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn list_templates(paths: &Paths) -> Result<Vec<PathBuf>> {
    let dir = paths.templates_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", dir.display())),
    };
    let mut templates = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading directory entry in {}", dir.display()))?
            .path();
        if path.extension().is_some_and(|ext| ext == "qcow2") && path.is_file() {
            templates.push(path);
        }
    }
    templates.sort();
    Ok(templates)
}

fn cleanup_build_dirs(paths: &Paths) {
    let _ = cleanup_dir(&paths.data_dir.join("template-build"));
    if let Ok(entries) = fs::read_dir(&paths.runtime_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("alcove-template-") {
                let dir = entry.path();
                let _ = vm::reap_stale_build_processes(&dir);
                let _ = cleanup_dir(&dir);
            }
        }
    }
}

fn cleanup_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn template_key_rejects_non_hex_and_uppercase_values() {
        assert!(TemplateKey::parse("0123456789abcdef01234567").is_ok());
        assert!(TemplateKey::parse("0123456789ABCDEF01234567").is_err());
        assert!(TemplateKey::parse("../template").is_err());
        assert!(TemplateKey::parse("short").is_err());
    }

    fn test_profile(dir: &TempDir) -> ResolvedProfile {
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let paths = Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = Config::parse(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        ResolvedProfile::new(name, profile, &paths).unwrap()
    }

    struct FakeVm {
        fail_wait: bool,
        powered: bool,
    }

    impl BuildVm for FakeVm {
        fn wait_for_seal(&mut self, _profile: &ResolvedProfile) -> Result<()> {
            if self.fail_wait {
                bail!("fake seal failure");
            }
            Ok(())
        }

        fn powerdown(&mut self) -> Result<()> {
            self.powered = true;
            Ok(())
        }
    }

    #[test]
    fn finish_template_installs_after_seal() {
        let dir = TempDir::new().unwrap();
        let profile = test_profile(&dir);
        let mut build = profile.clone();
        build.disk_path = dir.path().join("disk.qcow2");
        fs::write(&build.disk_path, b"template").unwrap();
        let vm = FakeVm {
            fail_wait: false,
            powered: false,
        };
        finish_template(&profile, &build, vm).unwrap();
        assert_eq!(fs::read(&profile.template_path).unwrap(), b"template");
        assert!(!build.disk_path.exists());
    }

    #[test]
    fn finish_template_does_not_install_after_failed_seal() {
        let dir = TempDir::new().unwrap();
        let profile = test_profile(&dir);
        let mut build = profile.clone();
        build.disk_path = dir.path().join("disk.qcow2");
        fs::write(&build.disk_path, b"incomplete").unwrap();
        assert!(
            finish_template(
                &profile,
                &build,
                FakeVm {
                    fail_wait: true,
                    powered: false,
                }
            )
            .is_err()
        );
        assert!(!profile.template_path.exists());
        assert!(build.disk_path.exists());
    }
}
