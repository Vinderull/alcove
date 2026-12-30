use crate::cloudinit::ensure_seed;
use crate::config::{ResolvedProfile, WorkspaceMode};
use crate::image::{ensure_base_image, ensure_overlay};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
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
    if profile.workspace_mode == WorkspaceMode::Shared {
        require_binary(&profile.virtiofsd_binary)?;
    }
    require_binary(&profile.xorriso_binary)?;
    require_binary(&profile.passt_binary)?;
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

/// Create or truncate a log file with mode 0600 from the start, tightening
/// pre-existing wider files. The 0700 parent directory already blocks other
/// users; this keeps the logs private even if that directory changes.
fn create_private_log(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("truncating {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting mode on {}", path.display()))?;
    Ok(file)
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    // Create with 0700 already applied so a new directory is never briefly
    // world-readable; recursive creation applies the mode to missing parents.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    // Tighten pre-existing directories that may have been created wider.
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
    let passt_sock = passt_socket_path(profile).display().to_string();
    let netdev = format!("stream,id=net0,server=off,addr.type=unix,addr.path={passt_sock}");

    let mut args: Vec<OsString> = [
        "-name",
        &profile.name,
        "-machine",
        "q35,accel=kvm",
        "-nodefaults",
        "-cpu",
        "host,-vmx,-svm",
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
        &netdev,
        "-device",
        "virtio-net-pci,netdev=net0",
        "-sandbox",
        "on,obsolete=deny,spawn=deny,resourcecontrol=deny",
        "-display",
        "none",
        "-vga",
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
    .collect::<Vec<_>>();

    // The workspace share exists only in shared mode; seed mode runs QEMU
    // without exposing any host filesystem to the guest.
    if profile.workspace_mode == WorkspaceMode::Shared {
        args.push("-chardev".into());
        args.push(format!("socket,id=char0,path={vfs_sock}").into());
        args.push("-device".into());
        args.push(
            format!(
                "vhost-user-fs-pci,chardev=char0,tag={}",
                profile.virtiofs_tag
            )
            .into(),
        );
    }
    args
}

/// Build the full virtiofsd argument vector (excluding argv[0]).
///
/// If Landlock is active, it already confines virtiofsd and the namespace
/// sandbox's /proc/self/uid_map writes are denied by the Landlock policy.
/// Without Landlock, keep virtiofsd's own namespace sandbox as fallback.
///
/// A read-only profile adds `--readonly`, which makes virtiofsd reject guest
/// write accesses at the FUSE layer. Guest mount options alone are not
/// sufficient: the guest could remount the export read-write.
pub fn virtiofs_args(profile: &ResolvedProfile, landlock_active: bool) -> Vec<OsString> {
    let sandbox = if landlock_active { "none" } else { "namespace" };
    let mut args: Vec<OsString> = vec![
        "--socket-path".into(),
        profile.virtiofs_sock_path.as_os_str().to_owned(),
        "--shared-dir".into(),
        profile.workspace.as_os_str().to_owned(),
        "--cache=auto".into(),
        format!("--sandbox={sandbox}").into(),
        "--xattr".into(),
        "--log-level=error".into(),
    ];
    if profile.workspace_readonly {
        args.push("--readonly".into());
    }
    args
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
    cleanup_runtime_files(profile)?;

    // passt needs to write /proc/<pid>/uid_map while setting up its user
    // namespace, so this first ruleset permits /proc writes; QEMU/virtiofsd
    // inherit a second, stricter filesystem/network/scope ruleset below.
    let _passt_landlock = crate::landlock::apply_passt(profile);

    let passt_sock = passt_socket_path(profile);
    let passt_forward = format!("127.0.0.1/{0}:22", profile.ssh_port);
    let mut passt_command = Command::new(&profile.passt_binary);
    passt_command
        .arg("--foreground")
        .arg("--socket")
        .arg(&passt_sock)
        .arg("--map-host-loopback=none")
        .arg("--tcp-ports")
        .arg(&passt_forward)
        .arg("--udp-ports=none")
        .arg("--dns")
        .arg("10.0.2.3")
        .arg("--dns-forward")
        .arg("10.0.2.3");
    if let Some(nameserver) = host_nameserver() {
        passt_command.arg("--dns-host").arg(nameserver);
    }
    let mut passt = passt_command
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning {}", profile.passt_binary))?;
    if let Err(err) = wait_for_socket(&passt_sock, Duration::from_secs(10), &mut passt, "passt") {
        let _ = passt.kill();
        let _ = passt.wait();
        return Err(err);
    }
    let _passt_guard = ChildGuard::new(passt, "passt");

    // Landlock confines QEMU and virtiofsd. passt is spawned before the
    // confinement is installed so it can create its user namespace, and its
    // own seccomp/privilege-drop hardening applies to the network helper.
    let landlock_active = crate::landlock::apply(profile);
    prepare_files(profile)?;

    let _ = create_private_log(&profile.console_log_path)?;
    // Seed mode exposes no host filesystem to the guest: skip virtiofsd
    // entirely; `alcove up` snapshots the workspace over SSH instead.
    let _vfs_guard = if profile.workspace_mode == WorkspaceMode::Shared {
        let vfs_log = create_private_log(&profile.virtiofsd_log_path)?;
        let vfs_err = vfs_log.try_clone().context("cloning virtiofsd log")?;

        tracing::info!(
            "starting virtiofsd for {} (read-only: {})",
            profile.workspace.display(),
            profile.workspace_readonly
        );
        let mut vfs_child = Command::new(&profile.virtiofsd_binary)
            .args(virtiofs_args(profile, landlock_active))
            .stdin(Stdio::null())
            .stdout(Stdio::from(vfs_log))
            .stderr(Stdio::from(vfs_err))
            .spawn()
            .with_context(|| format!("spawning {}", profile.virtiofsd_binary))?;

        if let Err(err) = wait_for_socket(
            &profile.virtiofs_sock_path,
            Duration::from_secs(10),
            &mut vfs_child,
            "virtiofsd",
        ) {
            let _ = vfs_child.kill();
            let _ = vfs_child.wait();
            let log = fs::read_to_string(&profile.virtiofsd_log_path).unwrap_or_default();
            if !log.trim().is_empty() {
                tracing::error!("virtiofsd log:\n{log}");
            }
            return Err(err);
        }
        Some(ChildGuard::new(vfs_child, "virtiofsd"))
    } else {
        tracing::info!(
            "workspace_mode = \"seed\": no workspace share; the workspace is snapshotted by `alcove up`"
        );
        None
    };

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
    let _ = cleanup_runtime_files(profile);

    if status.success() || status.code().is_none() {
        Ok(())
    } else {
        bail!("QEMU exited with status {status}")
    }
}

/// A foreground template-build VM. It runs QEMU/passt directly because
/// Landlock confinement is irreversible for the calling CLI process; the
/// build VM is trusted provisioning code and QEMU retains its own sandbox.
pub struct TemplateVm {
    qemu: Child,
    _passt: ChildGuard,
    qmp_sock: std::path::PathBuf,
}

impl TemplateVm {
    /// Ask the guest to power off and wait for QEMU to exit.
    pub fn powerdown(&mut self) -> Result<()> {
        let mut qmp = crate::qmp::QmpClient::connect(&self.qmp_sock)
            .context("connecting to template VM QMP socket")?;
        qmp.system_powerdown()
            .context("requesting template VM powerdown")?;

        let start = Instant::now();
        loop {
            if let Some(status) = self.qemu.try_wait().context("waiting for QEMU")? {
                if status.success() {
                    return Ok(());
                }
                bail!("template QEMU exited with status {status}");
            }
            if start.elapsed() >= Duration::from_secs(60) {
                let _ = self.qemu.kill();
                let _ = self.qemu.wait();
                bail!("timed out waiting for template VM to power down");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for TemplateVm {
    fn drop(&mut self) {
        if matches!(self.qemu.try_wait(), Ok(None)) {
            let _ = self.qemu.kill();
            let _ = self.qemu.wait();
        }
    }
}

/// Start a temporary VM used to build a local template. The caller is
/// responsible for waiting for SSH, requesting powerdown, and collecting the
/// resulting disk.
pub fn start_template_vm(profile: &ResolvedProfile) -> Result<TemplateVm> {
    cleanup_runtime_files(profile)?;

    let passt_sock = passt_socket_path(profile);
    let mut passt_command = Command::new(&profile.passt_binary);
    passt_command
        .arg("--foreground")
        .arg("--socket")
        .arg(&passt_sock)
        .arg("--map-host-loopback=none")
        .arg("--tcp-ports=none")
        .arg("--udp-ports=none")
        .arg("--dns")
        .arg("10.0.2.3")
        .arg("--dns-forward")
        .arg("10.0.2.3");
    if let Some(nameserver) = host_nameserver() {
        passt_command.arg("--dns-host").arg(nameserver);
    }
    let mut passt = passt_command
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning {}", profile.passt_binary))?;
    if let Err(err) = wait_for_socket(&passt_sock, Duration::from_secs(10), &mut passt, "passt") {
        let _ = passt.kill();
        let _ = passt.wait();
        return Err(err);
    }
    let passt_pid = passt.id().to_string();
    let passt_guard = ChildGuard::new(passt, "passt");
    let _ = fs::write(profile.runtime_dir.join("passt.pid"), passt_pid);

    let _ = create_private_log(&profile.console_log_path)?;
    tracing::info!(
        "starting template build VM for profile '{}' ({} vCPU, {} MiB)",
        profile.name,
        profile.cpus,
        profile.ram_mb
    );
    let qemu = Command::new(&profile.qemu_binary)
        .args(qemu_args(profile))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning {}", profile.qemu_binary))?;

    Ok(TemplateVm {
        qemu,
        _passt: passt_guard,
        qmp_sock: profile.qmp_sock_path.clone(),
    })
}

/// Terminate QEMU/passt processes orphaned by an interrupted template build.
/// A PID is only signalled when its command line references the given runtime
/// directory, so PID reuse cannot hit unrelated processes.
pub fn reap_stale_build_processes(runtime_dir: &Path) -> Result<()> {
    for pid_file in [runtime_dir.join("qemu.pid"), runtime_dir.join("passt.pid")] {
        let Ok(text) = fs::read_to_string(&pid_file) else {
            continue;
        };
        let Ok(pid) = text.trim().parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let proc_dir = format!("/proc/{pid}");
        let Ok(cmdline) = fs::read_to_string(format!("{proc_dir}/cmdline")) else {
            continue;
        };
        if !cmdline.contains(&runtime_dir.display().to_string()) {
            continue;
        }
        let Some(pid) = rustix::process::Pid::from_raw(pid) else {
            continue;
        };
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Path::new(&proc_dir).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if Path::new(&proc_dir).exists() {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        let _ = fs::remove_file(&pid_file);
    }
    Ok(())
}

fn passt_socket_path(profile: &ResolvedProfile) -> std::path::PathBuf {
    profile.runtime_dir.join("passt.socket")
}

/// Read the host resolver address so passt can forward guest DNS even when
/// /etc/resolv.conf points at a loopback stub resolver such as systemd-resolved.
fn host_nameserver() -> Option<String> {
    let contents = fs::read_to_string("/etc/resolv.conf").ok()?;
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("nameserver") {
            fields.next().map(str::to_string)
        } else {
            None
        }
    })
}

fn wait_for_socket(path: &Path, timeout: Duration, child: &mut Child, name: &str) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if fs::metadata(path)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
        {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("checking {name}"))?
        {
            bail!("{name} exited early with status {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("timed out waiting for virtiofsd socket {}", path.display())
}

/// Sweep stale sockets/pidfiles from a previous run but keep the runtime
/// directory itself: passt, virtiofsd, and QEMU create their files inside
/// it, and removing it here broke cold boots with socket-bind ENOENTs
/// ("Failed to bind UNIX domain socket"). Recreate defensively so the
/// invariant holds even if something removed the directory meanwhile.
fn cleanup_runtime_files(profile: &ResolvedProfile) -> Result<()> {
    for path in [
        &profile.virtiofs_sock_path,
        &profile.qmp_sock_path,
        &profile.qemu_pidfile_path,
        &passt_socket_path(profile),
    ] {
        let _ = fs::remove_file(path);
    }
    ensure_private_dir(&profile.runtime_dir)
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
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\nssh_port = 2323\ncpus = 2\nram_mb = 4096\n",
        );
        let args: Vec<String> = qemu_args(&profile)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-machine q35,accel=kvm"));
        assert!(joined.contains("-nodefaults"));
        assert!(joined.contains("-vga none"));
        assert!(joined.contains("-cpu host,-vmx,-svm"));
        assert!(joined.contains("-sandbox on,obsolete=deny,spawn=deny,resourcecontrol=deny"));
        assert!(joined.contains("-smp 2"));
        assert!(joined.contains("-m 4096M"));
        assert!(joined.contains("stream,id=net0,server=off,addr.type=unix,addr.path="));
        assert!(joined.contains("passt.socket"));
        assert!(joined.contains("vhost-user-fs-pci,chardev=char0,tag=projects"));
        assert!(joined.contains("memory-backend-memfd,id=mem,size=4096M,share=on"));
        assert!(joined.contains(&profile.disk_path.display().to_string()));
        assert!(joined.contains(&profile.seed_iso_path.display().to_string()));
        assert!(!joined.contains("vhost-net"));
        assert!(!joined.contains("usb"));
        assert!(!joined.contains("virtio-gpu"));
        assert!(!joined.contains("e1000"));
        assert!(!joined.contains("rtl8139"));
    }

    #[test]
    fn virtiofs_args_follow_sandbox_mode_and_readonly_flag() {
        let (_dir, profile) = resolved(
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\n",
        );
        let args: Vec<String> = virtiofs_args(&profile, false)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.first().map(String::as_str), Some("--socket-path"));
        assert!(args.contains(&"--shared-dir".to_string()));
        assert!(args.contains(&profile.workspace.display().to_string()));
        assert!(args.contains(&"--sandbox=namespace".to_string()));
        assert!(!args.contains(&"--readonly".to_string()));

        let confined: Vec<String> = virtiofs_args(&profile, true)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(confined.contains(&"--sandbox=none".to_string()));

        let (_dir, ro_profile) = resolved(
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\nworkspace_readonly = true\n",
        );
        let ro_args: Vec<String> = virtiofs_args(&ro_profile, true)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(ro_args.contains(&"--readonly".to_string()));
    }

    #[test]
    fn seed_mode_omits_workspace_share() {
        let (_dir, profile) = resolved(
            "[profiles.dev]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects/demo\"\n",
        );
        let args: Vec<String> = qemu_args(&profile)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(!joined.contains("vhost-user-fs-pci"));
        assert!(!joined.contains("virtiofs.sock"));
        assert!(joined.contains("-machine q35,accel=kvm"));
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

    #[test]
    fn create_private_log_creates_and_tightens_to_0600() {
        let dir = TempDir::new().unwrap();
        let fresh = dir.path().join("console.log");
        drop(create_private_log(&fresh).unwrap());
        let mode = fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let existing = dir.path().join("existing.log");
        fs::write(&existing, "old").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
        drop(create_private_log(&existing).unwrap());
        let meta = fs::metadata(&existing).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.len(), 0);
    }

    #[test]
    fn ensure_private_dir_creates_and_tightens_to_0700() {
        let dir = TempDir::new().unwrap();
        let fresh = dir.path().join("new-parent/leaf");
        ensure_private_dir(&fresh).unwrap();
        for path in [&dir.path().join("new-parent"), &fresh] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }

        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&existing).unwrap();
        let mode = fs::metadata(&existing).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
