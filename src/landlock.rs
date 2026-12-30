use crate::config::{ResolvedProfile, WorkspaceMode};
use anyhow::{Context, Result};
use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, LandlockStatus, NetPort,
    PathBeneath, PathFd, RestrictionStatus, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use std::path::{Path, PathBuf};

/// Read-only paths needed by QEMU/virtiofsd and their libraries.
fn read_paths(profile: &ResolvedProfile) -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
        PathBuf::from("/lib"),
        PathBuf::from("/lib64"),
        PathBuf::from("/etc"),
        PathBuf::from("/run/systemd/resolve"),
        PathBuf::from("/proc"),
        PathBuf::from("/sys"),
        profile.state_dir.clone(),
        profile.base_image_path.clone(),
        profile.ssh_key.public_key.clone(),
        PathBuf::from("/dev/null"),
        PathBuf::from("/dev/zero"),
        PathBuf::from("/dev/full"),
        PathBuf::from("/dev/random"),
        PathBuf::from("/dev/urandom"),
        PathBuf::from("/dev/kvm"),
    ];
    if let Ok(resolv) = std::fs::canonicalize("/etc/resolv.conf") {
        paths.push(resolv);
    }
    for binary in [
        &profile.qemu_binary,
        &profile.qemu_img_binary,
        &profile.virtiofsd_binary,
        &profile.xorriso_binary,
    ] {
        let path = Path::new(binary);
        if path.is_absolute() {
            paths.push(path.to_path_buf());
        }
    }
    paths
}

/// Writable directories needed during VM execution.
fn write_dirs(profile: &ResolvedProfile) -> Vec<PathBuf> {
    let mut dirs = vec![
        profile.state_dir.clone(),
        profile.runtime_dir.clone(),
        PathBuf::from("/tmp"),
    ];
    if profile.workspace_mode == WorkspaceMode::Shared {
        dirs.push(profile.workspace.clone());
    }
    if let Some(images_dir) = profile.base_image_path.parent() {
        dirs.push(images_dir.to_path_buf());
    }
    dirs
}

/// Directories that virtiofsd must be able to traverse/open when opening
/// mount points on the way to the shared workspace.
fn mountpoint_ancestors(profile: &ResolvedProfile) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    if profile.workspace_mode != WorkspaceMode::Shared {
        return out;
    }
    let mut current = profile.workspace.as_path();
    while let Some(parent) = current.parent() {
        let (Ok(cur_meta), Ok(parent_meta)) = (current.metadata(), parent.metadata()) else {
            current = parent;
            continue;
        };
        if cur_meta.dev() != parent_meta.dev() {
            out.push(current.to_path_buf());
        }
        current = parent;
    }
    out
}

fn apply_inner(profile: &ResolvedProfile) -> Result<RestrictionStatus> {
    let abi = ABI::V10;
    let read_dir = AccessFs::from_read(abi);
    let read_file = AccessFs::from_file(abi);
    let all = AccessFs::from_all(abi);

    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(all)?;
    if profile.landlock_network {
        ruleset = ruleset.handle_access(AccessNet::from_all(abi))?;
    }
    // Prevent the confined process tree from signaling host processes outside
    // this domain or connecting to abstract UNIX sockets outside it.
    ruleset = ruleset.scope(Scope::from_all(abi))?;
    let mut ruleset = ruleset.create()?;

    for path in read_paths(profile) {
        if !path.exists() {
            tracing::debug!("landlock: skipping missing path {}", path.display());
            continue;
        }
        let access = if path.is_dir() { read_dir } else { read_file };
        let fd = PathFd::new(&path).with_context(|| format!("landlock path {}", path.display()))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .with_context(|| format!("landlock read rule {}", path.display()))?;
    }
    for path in write_dirs(profile) {
        if !path.exists() {
            tracing::debug!("landlock: skipping missing path {}", path.display());
            continue;
        }
        let fd = PathFd::new(&path).with_context(|| format!("landlock path {}", path.display()))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, all))
            .with_context(|| format!("landlock write rule {}", path.display()))?;
    }
    for path in mountpoint_ancestors(profile) {
        let fd = PathFd::new(&path).with_context(|| format!("landlock path {}", path.display()))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, AccessFs::ReadDir))
            .with_context(|| format!("landlock mountpoint rule {}", path.display()))?;
    }
    let rw_file = AccessFs::ReadFile | AccessFs::WriteFile;
    for path in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
    ] {
        let path = PathBuf::from(path);
        if !path.exists() {
            continue;
        }
        let fd = PathFd::new(&path).with_context(|| format!("landlock path {}", path.display()))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, rw_file))
            .with_context(|| format!("landlock device rule {}", path.display()))?;
    }
    let kvm = PathBuf::from("/dev/kvm");
    if kvm.exists() {
        let fd = PathFd::new(&kvm).with_context(|| "landlock path /dev/kvm")?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(
                fd,
                AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev,
            ))
            .with_context(|| "landlock device rule /dev/kvm")?;
    }
    if profile.landlock_network {
        ruleset = add_network_rules(ruleset, profile)?;
    }

    ruleset
        .restrict_self()
        .context("enforcing Landlock ruleset")
}

fn add_network_rules(
    mut ruleset: RulesetCreated,
    profile: &ResolvedProfile,
) -> Result<RulesetCreated> {
    ruleset = ruleset
        .add_rule(NetPort::new(profile.ssh_port, AccessNet::BindTcp))
        .with_context(|| format!("landlock tcp bind rule port {}", profile.ssh_port))?;
    for port in &profile.allowed_tcp_ports {
        ruleset = ruleset
            .add_rule(NetPort::new(*port, AccessNet::ConnectTcp))
            .with_context(|| format!("landlock tcp connect rule port {port}"))?;
    }
    // BestEffort compatibility causes kernels below ABI V10 to skip these
    // UDP rules while retaining filesystem and TCP restrictions.
    ruleset = ruleset
        .add_rule(NetPort::new(0, AccessNet::BindUdp))
        .context("landlock udp bind rule for ephemeral ports")?;
    for port in &profile.allowed_udp_ports {
        ruleset = ruleset
            .add_rule(NetPort::new(*port, AccessNet::ConnectSendUdp))
            .with_context(|| format!("landlock udp connect/send rule port {port}"))?;
    }
    Ok(ruleset)
}

fn apply_passt_network_inner(profile: &ResolvedProfile) -> Result<RestrictionStatus> {
    let abi = ABI::V10;
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessNet::from_all(abi))?
        .create()?;
    let ruleset = add_network_rules(ruleset, profile)?;
    ruleset
        .restrict_self()
        .context("enforcing passt Landlock network ruleset")
}

fn apply_passt_inner(profile: &ResolvedProfile) -> bool {
    if !profile.landlock_network {
        return false;
    }
    match apply_passt_network_inner(profile) {
        Ok(status) => match status.landlock {
            LandlockStatus::NotEnabled | LandlockStatus::NotImplemented => {
                tracing::warn!(
                    status = ?status.landlock,
                    "passt Landlock policy is unavailable; continuing without it"
                );
                false
            }
            _ => {
                if !status.no_new_privs {
                    tracing::warn!(
                        "passt Landlock no_new_privs was not set; treating policy as inactive"
                    );
                    return false;
                }
                if status.ruleset == RulesetStatus::NotEnforced {
                    tracing::warn!("passt Landlock ruleset was not enforced by this kernel");
                    return false;
                }
                if status.ruleset != RulesetStatus::FullyEnforced {
                    tracing::warn!(
                        ruleset = ?status.ruleset,
                        "passt Landlock policy was only partially enforced by this kernel"
                    );
                }
                true
            }
        },
        Err(err) => {
            tracing::warn!("passt Landlock setup failed; continuing without it: {err:#}");
            false
        }
    }
}

/// Confine passt's host sockets with the network portion of the policy.
///
/// passt creates a user namespace and then its own empty-root sandbox with
/// pivot_root/remount. Landlock filesystem restrictions forbid mount topology
/// changes, so passing the full filesystem ruleset to passt makes its own
/// sandbox fail. Network-only Landlock is combined with passt's built-in
/// privilege drop, seccomp, and filesystem sandbox.
pub fn apply_passt(profile: &ResolvedProfile) -> bool {
    apply_passt_inner(profile)
}

/// Confine the current process (and all children) with Landlock.
///
/// This is irreversible. Landlock is best-effort hardening: setup or kernel
/// support failures only warn and let the VM start unconfined. Returns whether
/// Landlock is active for this process so callers can choose the right
/// virtiofsd sandbox mode.
pub fn apply(profile: &ResolvedProfile) -> bool {
    match apply_inner(profile) {
        Ok(status) => match status.landlock {
            LandlockStatus::NotEnabled | LandlockStatus::NotImplemented => {
                tracing::warn!(
                    status = ?status.landlock,
                    "Landlock is unavailable; continuing without Landlock hardening"
                );
                false
            }
            _ => {
                if !status.no_new_privs {
                    tracing::warn!(
                        "Landlock no_new_privs was not set; treating ruleset as inactive"
                    );
                    return false;
                }
                if status.ruleset == RulesetStatus::NotEnforced {
                    tracing::warn!("Landlock ruleset was not enforced by this kernel");
                    return false;
                }
                if status.ruleset != RulesetStatus::FullyEnforced {
                    tracing::warn!(
                        ruleset = ?status.ruleset,
                        "Landlock ruleset was only partially enforced by this kernel"
                    );
                } else {
                    tracing::debug!("Landlock ruleset fully enforced (requested ABI V10)");
                }
                true
            }
        },
        Err(err) => {
            tracing::warn!("Landlock setup failed; continuing without Landlock hardening: {err:#}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ResolvedProfile};
    use crate::paths::Paths;
    use std::fs;

    fn profile() -> ResolvedProfile {
        let dir = tempfile::TempDir::new().unwrap();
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
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        std::mem::forget(dir);
        ResolvedProfile::new(name, profile, &paths).unwrap()
    }

    fn seed_profile() -> ResolvedProfile {
        let dir = tempfile::TempDir::new().unwrap();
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
            "[profiles.dev]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects/demo\"\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        std::mem::forget(dir);
        ResolvedProfile::new(name, profile, &paths).unwrap()
    }

    #[test]
    fn seed_policy_omits_workspace_rules() {
        let profile = seed_profile();
        let write = write_dirs(&profile);
        assert!(write.contains(&profile.state_dir));
        assert!(write.contains(&profile.runtime_dir));
        assert!(!write.contains(&profile.workspace));
        assert!(mountpoint_ancestors(&profile).is_empty());
    }

    #[test]
    fn policy_covers_system_workspace_and_devices() {
        let profile = profile();
        let read = read_paths(&profile);
        assert!(read.contains(&PathBuf::from("/usr")));
        assert!(read.contains(&PathBuf::from("/proc")));
        assert!(read.contains(&PathBuf::from("/dev/kvm")));
        let write = write_dirs(&profile);
        assert!(write.contains(&profile.state_dir));
        assert!(write.contains(&profile.runtime_dir));
        assert!(write.contains(&profile.workspace));
        assert!(!write.contains(&PathBuf::from("/")));
        assert!(profile.landlock_network);
        assert_eq!(profile.allowed_tcp_ports, vec![22, 53, 80, 443]);
        assert_eq!(profile.allowed_udp_ports, vec![53, 123]);
    }
}
