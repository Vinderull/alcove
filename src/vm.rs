use crate::config::ResolvedProfile;
use crate::image::{ensure_base_image, ensure_overlay};
use crate::seed::ensure_seed;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KVM_DEVICE: &str = "/dev/kvm";

pub fn prepare_dirs(profile: &ResolvedProfile) -> Result<()> {
    check_prereqs(profile)?;
    ensure_private_dir(&profile.state_dir)?;
    ensure_private_dir(&profile.runtime_dir)?;
    ensure_private_dir(&profile.logs_dir)?;
    if let Some(images_dir) = profile.base_image_path.parent() {
        ensure_private_dir(images_dir)?;
    }
    Ok(())
}

pub fn prepare_files(profile: &ResolvedProfile) -> Result<()> {
    ensure_base_image(profile)?;
    ensure_overlay(profile)?;
    ensure_seed(profile)?;
    Ok(())
}

pub fn prepare(profile: &ResolvedProfile) -> Result<()> {
    prepare_dirs(profile)?;
    prepare_files(profile)
}

pub fn check_prereqs(profile: &ResolvedProfile) -> Result<()> {
    require_binary(&profile.qemu_binary)?;
    require_binary(&profile.qemu_img_binary)?;
    require_binary(&profile.virtiofsd_binary)?;
    require_binary(&profile.xorriso_binary)?;
    for binary in ["curl", "ssh", "systemctl", "tail", "journalctl"] {
        require_binary(binary)?;
    }
    if !Path::new(KVM_DEVICE).exists() {
        bail!("{KVM_DEVICE} not found; KVM is required");
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(KVM_DEVICE)
        .with_context(|| format!("opening {KVM_DEVICE} read/write"))?;
    if !profile.workspace.is_dir() {
        bail!(
            "workspace directory {} does not exist",
            profile.workspace.display()
        );
    }
    Ok(())
}

fn require_binary(binary: &str) -> Result<()> {
    let path = Path::new(binary);
    let found = if binary.contains('/') {
        path.is_file() && is_executable(path)
    } else {
        std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths).any(|dir| {
                    let candidate = dir.join(path);
                    candidate.is_file() && is_executable(&candidate)
                })
            })
            .unwrap_or(false)
    };
    if !found {
        bail!("required executable not found: {binary}");
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting mode on {}", path.display()))?;
    Ok(())
}

/// Build the full QEMU argument vector (excluding argv[0]).
pub fn qemu_args(profile: &ResolvedProfile) -> Vec<OsString> {
    let ram = format!("{}M", profile.ram_mb);
    let disk = profile.disk_path.display().to_string();
    let seed = profile.seed_iso_path.display().to_string();
    let vfs_sock = profile.virtiofs_sock_path.display().to_string();
    let qmp_sock = profile.qmp_sock_path.display().to_string();
    let console = profile.console_log_path.display().to_string();
    let pidfile = profile.qemu_pidfile_path.display().to_string();
    let hostfwd = format!(
        "user,id=net0,hostfwd=tcp:127.0.0.1:{}-:22",
        profile.ssh_port
    );

    [
        "-name",
        &profile.name,
        "-machine",
        "q35,accel=kvm",
        "-cpu",
        "host",
        "-smp",
        &profile.cpus.to_string(),
        "-m",
        &ram,
        "-object",
        &format!("memory-backend-memfd,id=mem,size={ram},share=on"),
        "-numa",
        "node,memdev=mem",
        "-drive",
        &format!("if=virtio,file={disk},format=qcow2,discard=unmap"),
        "-drive",
        &format!("if=virtio,file={seed},format=raw,readonly=on"),
        "-device",
        "virtio-rng-pci",
        "-netdev",
        &hostfwd,
        "-device",
        "virtio-net-pci,netdev=net0",
        "-chardev",
        &format!("socket,id=char0,path={vfs_sock}"),
        "-device",
        &format!(
            "vhost-user-fs-pci,chardev=char0,tag={}",
            profile.virtiofs_tag
        ),
        "-display",
        "none",
        "-serial",
        &format!("file:{console}"),
        "-qmp",
        &format!("unix:{qmp_sock},server=on,wait=off"),
        "-pidfile",
        &pidfile,
    ]
    .iter()
    .map(|s| OsString::from(*s))
    .collect()
}

struct ChildGuard {
    child: Child,
    name: &'static str,
}

impl ChildGuard {
    fn new(child: Child, name: &'static str) -> Self {
        Self { child, name }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        tracing::debug!("stopped {}", self.name);
    }
}

/// Run virtiofsd and QEMU in the foreground until QEMU exits.
pub fn run(profile: &ResolvedProfile) -> Result<()> {
    prepare_dirs(profile)?;
    cleanup_runtime_files(profile);
    let landlock_active = crate::landlock::apply(profile);
    prepare_files(profile)?;

    let _ = File::create(&profile.console_log_path)
        .with_context(|| format!("truncating {}", profile.console_log_path.display()))?;
    let vfs_log = File::create(&profile.virtiofsd_log_path)
        .with_context(|| format!("truncating {}", profile.virtiofsd_log_path.display()))?;
    let vfs_err = vfs_log.try_clone().context("cloning virtiofsd log")?;

    tracing::info!("starting virtiofsd for {}", profile.workspace.display());
    // If Landlock is active, it already confines virtiofsd and the namespace
    // sandbox's /proc/self/uid_map writes are denied by the Landlock policy.
    // Without Landlock, keep virtiofsd's own namespace sandbox as fallback.
    let vfs_sandbox = if landlock_active { "none" } else { "namespace" };
    let mut vfs_child = Command::new(&profile.virtiofsd_binary)
        .args(["--socket-path"])
        .arg(&profile.virtiofs_sock_path)
        .args(["--shared-dir"])
        .arg(&profile.workspace)
        .args(["--cache=auto"])
        .arg(format!("--sandbox={vfs_sandbox}"))
        .args(["--xattr", "--log-level=error"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(vfs_log))
        .stderr(Stdio::from(vfs_err))
        .spawn()
        .with_context(|| format!("spawning {}", profile.virtiofsd_binary))?;

    if let Err(err) = wait_for_socket(
        &profile.virtiofs_sock_path,
        Duration::from_secs(10),
        &mut vfs_child,
    ) {
        let _ = vfs_child.kill();
        let _ = vfs_child.wait();
        let log = fs::read_to_string(&profile.virtiofsd_log_path).unwrap_or_default();
        if !log.trim().is_empty() {
            tracing::error!("virtiofsd log:\n{log}");
        }
        return Err(err);
    }
    let _vfs_guard = ChildGuard::new(vfs_child, "virtiofsd");

    tracing::info!(
        "starting QEMU for profile '{}' ({} vCPU, {} MiB)",
        profile.name,
        profile.cpus,
        profile.ram_mb
    );
    let mut qemu = Command::new(&profile.qemu_binary)
        .args(qemu_args(profile))
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning {}", profile.qemu_binary))?;
    let status = qemu.wait().context("waiting for QEMU")?;
    cleanup_runtime_files(profile);

    if status.success() || status.code().is_none() {
        Ok(())
    } else {
        bail!("QEMU exited with status {status}")
    }
}

fn wait_for_socket(path: &Path, timeout: Duration, child: &mut Child) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if fs::metadata(path)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
        {
            return Ok(());
        }
        if let Some(status) = child.try_wait().context("checking virtiofsd")? {
            bail!("virtiofsd exited early with status {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("timed out waiting for virtiofsd socket {}", path.display())
}

fn cleanup_runtime_files(profile: &ResolvedProfile) {
    for path in [
        &profile.virtiofs_sock_path,
        &profile.qmp_sock_path,
        &profile.qemu_pidfile_path,
    ] {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_dir(&profile.runtime_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ResolvedProfile};
    use crate::paths::Paths;
    use tempfile::TempDir;

    fn resolved(profile_toml: &str) -> (TempDir, ResolvedProfile) {
        let dir = TempDir::new().unwrap();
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
        let config = Config::parse(profile_toml).unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        (dir, resolved)
    }

    #[test]
    fn qemu_args_cover_core_devices() {
        let (_dir, profile) = resolved(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nssh_port = 2323\ncpus = 2\nram_mb = 4096\n",
        );
        let args: Vec<String> = qemu_args(&profile)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-machine q35,accel=kvm"));
        assert!(joined.contains("-cpu host"));
        assert!(joined.contains("-smp 2"));
        assert!(joined.contains("-m 4096M"));
        assert!(joined.contains("hostfwd=tcp:127.0.0.1:2323-:22"));
        assert!(joined.contains("vhost-user-fs-pci,chardev=char0,tag=projects"));
        assert!(joined.contains("memory-backend-memfd,id=mem,size=4096M,share=on"));
        assert!(joined.contains(&profile.disk_path.display().to_string()));
        assert!(joined.contains(&profile.seed_iso_path.display().to_string()));
    }

    #[test]
    fn require_binary_reports_missing_and_finds_path() {
        assert!(require_binary("definitely-not-an-alcove-binary").is_err());
        assert!(require_binary("sh").is_ok());
        let dir = TempDir::new().unwrap();
        let fake = dir.path().join("fake");
        fs::write(&fake, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        require_binary(&fake.display().to_string()).unwrap();
    }
}
