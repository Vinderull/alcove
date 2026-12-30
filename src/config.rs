use crate::harness::Harness;
use crate::paths::{
    Paths, canonicalize_path, expand_user_path, validate_guest_path, validate_state_dir,
    validate_text_path, validate_workspace,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_BASE_IMAGE_URL: &str = "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2";
pub const DEFAULT_BASE_IMAGE_NAME: &str = "Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2";
pub const DEFAULT_BASE_IMAGE_SHA256: &str =
    "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0";
pub const DEFAULT_VIRTIOFS_TAG: &str = "projects";
pub const DEFAULT_DEVCONTAINER_VERSION: &str = "0.93.0";
pub const DEFAULT_ALLOWED_TCP_PORTS: &[u16] = &[22, 53, 80, 443];
/// Minimum virtual disk size used for local templates. Larger profile disks
/// are created as larger overlays; smaller profiles fall back to the base image.
pub const TEMPLATE_DISK_GIB: u32 = 40;
pub const DEFAULT_ALLOWED_UDP_PORTS: &[u16] = &[53, 123];

/// Threat-model posture for how the guest and host exchange project files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    /// Semi-trusted: live virtiofs share of a host workspace (read-write, or
    /// read-only with `workspace_readonly`). The host directory is exposed to
    /// the guest, and guest writes land directly in it. Opt-in: profiles
    /// omitting `workspace_mode` default to `seed`.
    Shared,
    /// Untrusted (the default): no host share. `alcove up` snapshots
    /// `workspace` into the guest over the existing SSH channel (works for
    /// private repositories; no credentials are handled); changes return only
    /// as review-visible patches via `alcove collect` or a git push you
    /// configure yourself.
    #[default]
    Seed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub workspace: Option<PathBuf>,
    pub workspace_readonly: bool,
    pub workspace_mode: WorkspaceMode,
    pub state_dir: Option<PathBuf>,
    pub guest_workspace: Option<PathBuf>,
    pub ssh_port: u16,
    pub cpus: u32,
    pub ram_mb: u32,
    pub disk_gib: u32,
    pub guest_user: Option<String>,
    pub guest_uid: Option<u32>,
    pub base_image_url: String,
    pub base_image_name: String,
    pub base_image_sha256: String,
    pub harness: Harness,
    #[serde(alias = "omp_version", alias = "hax_version")]
    pub harness_version: Option<String>,
    pub devcontainer_version: String,
    pub ssh_key: Option<PathBuf>,
    pub ssh_alias: Option<String>,
    pub forward_env: Vec<String>,
    pub virtiofs_tag: String,
    pub landlock_network: bool,
    pub allowed_tcp_ports: Option<Vec<u16>>,
    pub allowed_udp_ports: Option<Vec<u16>>,
    pub qemu_binary: String,
    pub qemu_img_binary: String,
    pub virtiofsd_binary: String,
    pub xorriso_binary: String,
    pub passt_binary: String,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            workspace: None,
            workspace_readonly: false,
            workspace_mode: WorkspaceMode::default(),
            state_dir: None,
            guest_workspace: None,
            ssh_port: 2222,
            cpus: 4,
            ram_mb: 4096,
            disk_gib: 40,
            guest_user: None,
            guest_uid: None,
            base_image_url: DEFAULT_BASE_IMAGE_URL.to_string(),
            base_image_name: DEFAULT_BASE_IMAGE_NAME.to_string(),
            base_image_sha256: DEFAULT_BASE_IMAGE_SHA256.to_string(),
            harness: Harness::default(),
            harness_version: None,
            devcontainer_version: DEFAULT_DEVCONTAINER_VERSION.to_string(),
            ssh_key: None,
            ssh_alias: None,
            forward_env: vec!["OPENROUTER_API_KEY".to_string()],
            virtiofs_tag: DEFAULT_VIRTIOFS_TAG.to_string(),
            landlock_network: true,
            allowed_tcp_ports: None,
            allowed_udp_ports: None,
            qemu_binary: "qemu-system-x86_64".to_string(),
            qemu_img_binary: "qemu-img".to_string(),
            virtiofsd_binary: "/usr/libexec/virtiofsd".to_string(),
            xorriso_binary: "xorriso".to_string(),
            passt_binary: "passt".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub default_profile: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKey {
    pub identity: PathBuf,
    pub public_key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    pub name: String,
    pub workspace: PathBuf,
    pub workspace_readonly: bool,
    pub workspace_mode: WorkspaceMode,
    pub guest_workspace: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub base_image_url: String,
    pub base_image_name: String,
    pub base_image_sha256: String,
    pub base_image_path: PathBuf,
    pub template_path: PathBuf,
    pub disk_path: PathBuf,
    pub seed_iso_path: PathBuf,
    pub user_data_path: PathBuf,
    pub meta_data_path: PathBuf,
    pub logs_dir: PathBuf,
    pub console_log_path: PathBuf,
    pub virtiofsd_log_path: PathBuf,
    pub virtiofs_sock_path: PathBuf,
    pub qmp_sock_path: PathBuf,
    pub qemu_pidfile_path: PathBuf,
    pub known_hosts_path: PathBuf,
    pub lock_file_path: PathBuf,
    pub ssh_key: SshKey,
    pub ssh_alias: String,
    pub forward_env: Vec<String>,
    pub ssh_port: u16,
    pub cpus: u32,
    pub ram_mb: u32,
    pub disk_gib: u32,
    pub guest_user: String,
    pub guest_uid: u32,
    pub harness: Harness,
    pub harness_version: String,
    pub devcontainer_version: String,
    pub virtiofs_tag: String,
    pub landlock_network: bool,
    pub allowed_tcp_ports: Vec<u16>,
    pub allowed_udp_ports: Vec<u16>,
    pub qemu_binary: String,
    pub qemu_img_binary: String,
    pub virtiofsd_binary: String,
    pub xorriso_binary: String,
    pub passt_binary: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path).with_context(|| {
            format!(
                "reading config {} (create it with at least one [profiles.<name>] entry)",
                path.display()
            )
        })?;
        Self::parse(&contents).with_context(|| format!("parsing config {}", path.display()))
    }

    pub fn parse(contents: &str) -> Result<Self> {
        let config: Config = toml::from_str(contents)?;
        if config.profiles.is_empty() {
            bail!("config has no [profiles.<name>] entries");
        }
        if let Some(default) = &config.default_profile
            && !config.profiles.contains_key(default)
        {
            bail!("default_profile '{default}' does not exist in profiles");
        }
        Ok(config)
    }

    pub fn select(&self, requested: Option<&str>) -> Result<(&str, &Profile)> {
        let name = if let Some(name) = requested {
            name.to_string()
        } else if let Some(name) = &self.default_profile {
            name.clone()
        } else if self.profiles.len() == 1 {
            self.profiles.keys().next().expect("non-empty").clone()
        } else {
            bail!(
                "no profile selected; use --profile <name> or set default_profile (available: {})",
                self.profile_names()
            );
        };

        let (key, profile) = self.profiles.get_key_value(&name).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown profile '{name}' (available: {})",
                self.profile_names()
            )
        })?;
        Ok((key.as_str(), profile))
    }

    fn profile_names(&self) -> String {
        self.profiles.keys().cloned().collect::<Vec<_>>().join(", ")
    }
}

impl ResolvedProfile {
    pub fn new(name: &str, profile: &Profile, paths: &Paths) -> Result<Self> {
        validate_profile_name(name)?;

        let home_canonical = canonicalize_path(&paths.home)?;
        validate_text_path(&home_canonical, "home")?;

        let workspace = profile
            .workspace
            .as_ref()
            .with_context(|| format!("profile '{name}' is missing workspace"))?;
        let workspace = canonicalize_path(&expand_user_path(&paths.home, workspace)?)?;
        validate_workspace(&home_canonical, &workspace)?;
        if profile.workspace_mode == WorkspaceMode::Seed && profile.workspace_readonly {
            bail!("profile '{name}': workspace_readonly requires workspace_mode = \"shared\"");
        }

        let guest_user = match &profile.guest_user {
            Some(user) => user.clone(),
            None => default_guest_user(paths)?,
        };
        let guest_uid = profile.guest_uid.unwrap_or_else(host_uid);
        let harness_version = profile
            .harness_version
            .clone()
            .unwrap_or_else(|| profile.harness.default_version().to_string());
        let allowed_tcp_ports = profile
            .allowed_tcp_ports
            .clone()
            .unwrap_or_else(|| DEFAULT_ALLOWED_TCP_PORTS.to_vec());
        let allowed_udp_ports = profile
            .allowed_udp_ports
            .clone()
            .unwrap_or_else(|| DEFAULT_ALLOWED_UDP_PORTS.to_vec());

        let state_dir = match &profile.state_dir {
            Some(path) => expand_user_path(&paths.home, path)?,
            None => paths.profiles_state_dir().join(name),
        };
        let state_dir = canonicalize_path(&state_dir)?;
        validate_state_dir(&home_canonical, &state_dir)?;
        if state_dir == workspace
            || state_dir.starts_with(&workspace)
            || workspace.starts_with(&state_dir)
        {
            bail!(
                "profile '{name}': workspace and state_dir must not contain each other ({} vs {})",
                workspace.display(),
                state_dir.display()
            );
        }

        let guest_workspace = match &profile.guest_workspace {
            Some(path) => {
                validate_guest_path(path)?;
                path.clone()
            }
            None => {
                let name = workspace.file_name().with_context(|| {
                    format!("workspace has no directory name: {}", workspace.display())
                })?;
                PathBuf::from(format!("/home/{}/{}", guest_user, name.to_string_lossy()))
            }
        };
        validate_guest_path(&guest_workspace)?;

        validate_positive(profile, name)?;
        validate_base_image_name(&profile.base_image_name)?;
        validate_sha256(&profile.base_image_sha256, name)?;
        validate_tag(&profile.virtiofs_tag, name)?;
        validate_ports(&allowed_tcp_ports, "allowed_tcp_ports", name)?;
        validate_ports(&allowed_udp_ports, "allowed_udp_ports", name)?;
        if let Some(alias) = &profile.ssh_alias {
            validate_ssh_alias(alias, name)?;
        }
        validate_non_empty(&guest_user, "guest_user", name)?;
        if guest_uid == 0 {
            bail!("profile '{name}': guest_uid must be non-zero");
        }
        validate_non_empty(&harness_version, "harness_version", name)?;
        validate_non_empty(&profile.devcontainer_version, "devcontainer_version", name)?;
        validate_https_url(&profile.base_image_url, name)?;
        for (field, value) in [
            ("qemu_binary", &profile.qemu_binary),
            ("qemu_img_binary", &profile.qemu_img_binary),
            ("virtiofsd_binary", &profile.virtiofsd_binary),
            ("xorriso_binary", &profile.xorriso_binary),
            ("passt_binary", &profile.passt_binary),
        ] {
            validate_non_empty(value, field, name)?;
            validate_control_free(value, field, name)?;
        }

        let ssh_key = discover_ssh_key(&paths.home, profile.ssh_key.as_deref())?;
        for env_name in &profile.forward_env {
            validate_env_name(env_name, name)?;
        }
        validate_username(&guest_user, name)?;
        validate_version(&harness_version, "harness_version", name)?;
        validate_version(&profile.devcontainer_version, "devcontainer_version", name)?;

        let ssh_alias = profile
            .ssh_alias
            .clone()
            .unwrap_or_else(|| format!("alcove-{name}"));
        let runtime_dir = paths.runtime_dir.join(format!("alcove-{name}"));
        let base_image_path = paths.images_dir().join(&profile.base_image_name);
        let mut template_digest = Sha256::new();
        template_digest.update(profile.base_image_sha256.as_bytes());
        template_digest.update(b"\0");
        template_digest.update(profile.devcontainer_version.as_bytes());
        template_digest.update(b"\0template-v2");
        let digest = template_digest.finalize();
        let template_key: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
        let template_path = paths.templates_dir().join(format!("{template_key}.qcow2"));
        let disk_path = state_dir.join("disk.qcow2");
        let seed_iso_path = state_dir.join("seed.iso");
        let user_data_path = state_dir.join("user-data");
        let meta_data_path = state_dir.join("meta-data");
        let logs_dir = state_dir.join("logs");
        let console_log_path = logs_dir.join("console.log");
        let virtiofsd_log_path = logs_dir.join("virtiofsd.log");
        let virtiofs_sock_path = runtime_dir.join("virtiofs.sock");
        let qmp_sock_path = runtime_dir.join("qmp.sock");
        let qemu_pidfile_path = runtime_dir.join("qemu.pid");
        let known_hosts_path = state_dir.join("known_hosts");
        let lock_file_path = state_dir.join(".lock");
        for (field, path) in [
            ("workspace", &workspace),
            ("state_dir", &state_dir),
            ("guest_workspace", &guest_workspace),
            ("base_image_path", &base_image_path),
            ("template_path", &template_path),
            ("disk_path", &disk_path),
            ("seed_iso_path", &seed_iso_path),
            ("user_data_path", &user_data_path),
            ("meta_data_path", &meta_data_path),
            ("logs_dir", &logs_dir),
            ("console_log_path", &console_log_path),
            ("virtiofsd_log_path", &virtiofsd_log_path),
            ("virtiofs_sock_path", &virtiofs_sock_path),
            ("qmp_sock_path", &qmp_sock_path),
            ("qemu_pidfile_path", &qemu_pidfile_path),
            ("known_hosts_path", &known_hosts_path),
            ("lock_file_path", &lock_file_path),
            ("ssh_identity", &ssh_key.identity),
            ("ssh_public_key", &ssh_key.public_key),
        ] {
            validate_text_path(path, field)?;
        }
        for (field, path) in [
            ("template_path", &template_path),
            ("disk_path", &disk_path),
            ("seed_iso_path", &seed_iso_path),
            ("console_log_path", &console_log_path),
            ("qmp_sock_path", &qmp_sock_path),
            ("virtiofs_sock_path", &virtiofs_sock_path),
            ("qemu_pidfile_path", &qemu_pidfile_path),
        ] {
            validate_qemu_path(path, field, name)?;
        }

        Ok(Self {
            name: name.to_string(),
            workspace,
            workspace_readonly: profile.workspace_readonly,
            workspace_mode: profile.workspace_mode,
            guest_workspace,
            state_dir,
            runtime_dir,
            base_image_url: profile.base_image_url.clone(),
            base_image_name: profile.base_image_name.clone(),
            base_image_sha256: profile.base_image_sha256.clone(),
            base_image_path,
            template_path,
            disk_path,
            seed_iso_path,
            user_data_path,
            meta_data_path,
            logs_dir,
            console_log_path,
            virtiofsd_log_path,
            virtiofs_sock_path,
            qmp_sock_path,
            qemu_pidfile_path,
            known_hosts_path,
            lock_file_path,
            ssh_key,
            ssh_alias,
            forward_env: profile.forward_env.clone(),
            ssh_port: profile.ssh_port,
            cpus: profile.cpus,
            ram_mb: profile.ram_mb,
            disk_gib: profile.disk_gib,
            guest_user,
            guest_uid,
            harness: profile.harness,
            harness_version,
            devcontainer_version: profile.devcontainer_version.clone(),
            virtiofs_tag: profile.virtiofs_tag.clone(),
            landlock_network: profile.landlock_network,
            allowed_tcp_ports,
            allowed_udp_ports,
            qemu_binary: profile.qemu_binary.clone(),
            qemu_img_binary: profile.qemu_img_binary.clone(),
            virtiofsd_binary: profile.virtiofsd_binary.clone(),
            xorriso_binary: profile.xorriso_binary.clone(),
            passt_binary: profile.passt_binary.clone(),
        })
    }

    pub fn unit_name(&self) -> String {
        format!("alcove@{}.service", self.name)
    }

    pub fn ssh_config_block(&self) -> String {
        format!(
            "Host {}\n    HostName 127.0.0.1\n    Port {}\n    User {}\n    IdentityFile {}\n    IdentitiesOnly yes\n    UserKnownHostsFile {}\n    StrictHostKeyChecking accept-new\n",
            self.ssh_alias,
            self.ssh_port,
            self.guest_user,
            self.ssh_key.identity.display(),
            self.known_hosts_path.display()
        )
    }
}

fn default_guest_user(paths: &Paths) -> Result<String> {
    if let Ok(user) = std::env::var("USER").or_else(|_| std::env::var("LOGNAME"))
        && !user.trim().is_empty()
    {
        return Ok(user);
    }
    paths
        .home
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .with_context(|| {
            format!(
                "cannot derive guest_user from USER/LOGNAME or home {}; set profile guest_user",
                paths.home.display()
            )
        })
}

fn host_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("invalid profile name '{name}': use 1-64 ASCII letters, digits, '-' or '_'");
    }
    Ok(())
}

fn validate_positive(profile: &Profile, name: &str) -> Result<()> {
    if profile.ssh_port == 0 {
        bail!("profile '{name}': ssh_port must be non-zero");
    }
    if profile.cpus == 0 {
        bail!("profile '{name}': cpus must be > 0");
    }
    if profile.ram_mb < 256 {
        bail!("profile '{name}': ram_mb must be at least 256");
    }
    if profile.disk_gib < 5 {
        bail!("profile '{name}': disk_gib must be at least 5");
    }
    Ok(())
}

fn validate_base_image_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    if name.is_empty()
        || name.chars().any(char::is_control)
        || path.file_name().is_none()
        || path.file_name().and_then(|n| n.to_str()) != Some(name)
        || name == "."
        || name == ".."
    {
        bail!("base_image_name must be a plain file name: {name}");
    }
    Ok(())
}

fn validate_sha256(sha: &str, profile: &str) -> Result<()> {
    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("profile '{profile}': base_image_sha256 must be 64 hex characters");
    }
    Ok(())
}

fn validate_ssh_alias(alias: &str, profile: &str) -> Result<()> {
    if alias.is_empty()
        || !alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("profile '{profile}': ssh_alias must match [A-Za-z0-9._-]+");
    }
    Ok(())
}

fn validate_tag(tag: &str, profile: &str) -> Result<()> {
    if tag.is_empty()
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("profile '{profile}': virtiofs_tag must match [A-Za-z0-9._-]+");
    }
    Ok(())
}

fn validate_qemu_path(path: &Path, field: &str, profile: &str) -> Result<()> {
    let value = path
        .to_str()
        .with_context(|| format!("profile '{profile}': {field} must be valid UTF-8"))?;
    if value.chars().any(|c| matches!(c, ',' | '\n' | '\r' | '\0')) {
        bail!(
            "profile '{profile}': {field} contains a character unsupported by QEMU option syntax: {}",
            path.display()
        );
    }
    Ok(())
}

fn validate_control_free(value: &str, field: &str, profile: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        bail!("profile '{profile}': {field} must not contain control characters");
    }
    Ok(())
}

fn validate_https_url(value: &str, profile: &str) -> Result<()> {
    if !value.starts_with("https://")
        || value.len() <= "https://".len()
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        bail!(
            "profile '{profile}': base_image_url must be a non-empty https:// URL without whitespace or control characters"
        );
    }
    Ok(())
}

fn validate_ports(ports: &[u16], field: &str, profile: &str) -> Result<()> {
    if ports.contains(&0) {
        bail!("profile '{profile}': {field} must not contain port 0");
    }
    Ok(())
}

fn validate_username(value: &str, profile: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        bail!("profile '{profile}': invalid guest_user '{value}'");
    }
    Ok(())
}

fn validate_version(value: &str, field: &str, profile: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!("profile '{profile}': invalid {field} '{value}'");
    }
    Ok(())
}

fn validate_env_name(value: &str, profile: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("profile '{profile}': invalid environment variable name '{value}'");
    }
    Ok(())
}

fn validate_non_empty(value: &str, field: &str, profile: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("profile '{profile}': {field} must not be empty");
    }
    Ok(())
}

pub fn discover_ssh_key(home: &Path, override_path: Option<&Path>) -> Result<SshKey> {
    if let Some(path) = override_path {
        let path = expand_user_path(home, path)?;
        let (identity, public_key) = if path.extension().is_some_and(|e| e == "pub") {
            let identity = path.with_extension("");
            (identity, path)
        } else {
            let public_key = PathBuf::from(format!("{}.pub", path.display()));
            (path, public_key)
        };
        if !identity.is_file() {
            bail!("SSH identity key not found: {}", identity.display());
        }
        if !public_key.is_file() {
            bail!("SSH public key not found: {}", public_key.display());
        }
        return Ok(SshKey {
            identity,
            public_key,
        });
    }

    let ssh_dir = home.join(".ssh");
    for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        let identity = ssh_dir.join(name);
        let public_key = ssh_dir.join(format!("{name}.pub"));
        if identity.is_file() && public_key.is_file() {
            return Ok(SshKey {
                identity,
                public_key,
            });
        }
    }
    bail!(
        "no SSH key found in {} (looked for id_ed25519, id_ecdsa, id_rsa); set profile ssh_key",
        ssh_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_home() -> (TempDir, PathBuf, Paths) {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let config_dir = home.join(".config/alcove");
        let data_dir = home.join(".local/share/alcove");
        let runtime_dir = home.join(".run");
        let paths = Paths {
            home: home.clone(),
            config_dir,
            data_dir,
            runtime_dir,
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        (dir, home, paths)
    }

    fn basic_config(workspace: &str) -> String {
        format!(
            "default_profile = \"omp-dev\"\n\n[profiles.omp-dev]\nworkspace = \"{workspace}\"\nguest_user = \"alice\"\nguest_uid = 1000\n"
        )
    }

    #[test]
    fn parses_defaults_and_resolves_paths() {
        let (_dir, home, paths) = test_home();
        let config = Config::parse(&basic_config("~/projects/alcove")).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert_eq!(name, "omp-dev");
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        assert_eq!(resolved.workspace, home.join("projects/alcove"));
        assert_eq!(
            resolved.guest_workspace,
            PathBuf::from("/home/alice/alcove")
        );
        assert_eq!(resolved.ssh_port, 2222);
        assert_eq!(resolved.cpus, 4);
        assert_eq!(resolved.ram_mb, 4096);
        assert_eq!(resolved.disk_gib, 40);
        assert!(!resolved.workspace_readonly);
        assert_eq!(resolved.workspace_mode, WorkspaceMode::Seed);
        assert_eq!(resolved.ssh_key.identity, home.join(".ssh/id_ed25519"));
        assert_eq!(
            resolved.base_image_path,
            paths.images_dir().join(DEFAULT_BASE_IMAGE_NAME)
        );
        assert_eq!(resolved.unit_name(), "alcove@omp-dev.service");
    }

    #[test]
    fn template_path_is_content_addressed() {
        let (_dir, _home, paths) = test_home();
        let config = Config::parse(&basic_config("~/projects/alcove")).unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let file_name = resolved
            .template_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(file_name.len(), "000000000000000000000000.qcow2".len());
        assert!(!file_name.contains("alice"));
        assert_eq!(
            resolved.template_path.parent(),
            Some(paths.templates_dir().as_path())
        );
    }

    #[test]
    fn seed_mode_resolves_snapshot_source() {
        let (_dir, home, paths) = test_home();
        let config = Config::parse(
            "[profiles.s]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        assert_eq!(resolved.workspace_mode, WorkspaceMode::Seed);
        assert_eq!(resolved.workspace, home.join("projects/demo"));
        assert_eq!(resolved.guest_workspace, PathBuf::from("/home/alice/demo"));
    }

    #[test]
    fn seed_mode_rejects_readonly_and_stale_repo_keys() {
        let (_dir, _home, paths) = test_home();
        let readonly = Config::parse(
            "[profiles.s]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects\"\nworkspace_readonly = true\n",
        )
        .unwrap();
        let (name, profile) = readonly.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());

        // Removed clone-mode keys are rejected by deny_unknown_fields.
        assert!(
            Config::parse(
                "[profiles.s]\nworkspace = \"~/p\"\nrepo_url = \"https://e.com/a.git\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_workspace_readonly_flag() {
        let (_dir, _home, paths) = test_home();
        let config =
            Config::parse(            "[profiles.x]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects\"\nworkspace_readonly = true\n",)
                .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        assert!(resolved.workspace_readonly);
    }

    #[test]
    fn derives_guest_user_and_uid_when_omitted() {
        let (_dir, _home, paths) = test_home();
        let config = Config::parse("[profiles.dev]\nworkspace = \"~/projects/demo\"\n").unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        assert!(!resolved.guest_user.trim().is_empty());
        assert_ne!(resolved.guest_uid, 0);
        assert_eq!(
            resolved.guest_workspace,
            PathBuf::from(format!("/home/{}/demo", resolved.guest_user))
        );
    }

    #[test]
    fn rejects_unknown_profile_fields() {
        let config = format!("{}bogus = true\n", basic_config("~/projects"));
        assert!(Config::parse(&config).is_err());
    }

    #[test]
    fn selects_single_profile_without_default() {
        let (_dir, _home, _paths) = test_home();
        let config = Config::parse("[profiles.only]\nworkspace = \"~/projects\"\n").unwrap();
        assert_eq!(config.select(None).unwrap().0, "only");
    }

    #[test]
    fn rejects_ambiguous_and_unknown_profiles() {
        let two = "[profiles.a]\nworkspace = \"~/a\"\n[profiles.b]\nworkspace = \"~/b\"\n";
        let config = Config::parse(two).unwrap();
        assert!(config.select(None).is_err());
        assert!(config.select(Some("a")).is_ok());
        assert!(config.select(Some("nope")).is_err());
    }

    #[test]
    fn rejects_unsafe_workspace_and_state_overlap() {
        let (_dir, _home, paths) = test_home();
        let config = Config::parse(&basic_config("~")).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());

        let overlap =
            "[profiles.x]\nworkspace = \"~/projects\"\nstate_dir = \"~/projects/.state\"\n";
        let config = Config::parse(overlap).unwrap();
        let (name, profile) = config.select(Some("x")).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());
    }

    #[test]
    fn validates_sha_and_tags() {
        let (_dir, _home, paths) = test_home();
        let bad_sha = "[profiles.x]\nworkspace = \"~/projects\"\nbase_image_sha256 = \"abc\"\n";
        let config = Config::parse(bad_sha).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());

        let bad_tag = "[profiles.x]\nworkspace = \"~/projects\"\nvirtiofs_tag = \"a/b\"\n";
        let config = Config::parse(bad_tag).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());

        let http = "[profiles.x]\nworkspace = \"~/projects\"\nbase_image_url = \"http://example.com/image.qcow2\"\n";
        let config = Config::parse(http).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());

        let control = "[profiles.x]\nworkspace = \"~/projects\"\nguest_workspace = \"/home/alice/bad\\npath\"\n";
        let config = Config::parse(control).unwrap();
        let (name, profile) = config.select(None).unwrap();
        assert!(ResolvedProfile::new(name, profile, &paths).is_err());
    }

    #[test]
    fn renders_ssh_config() {
        let (_dir, home, paths) = test_home();
        let config = Config::parse(&basic_config("~/projects/alcove")).unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let output = resolved.ssh_config_block();
        assert!(output.contains("Host alcove-omp-dev"));
        assert!(output.contains(&format!(
            "IdentityFile {}",
            home.join(".ssh/id_ed25519").display()
        )));
        assert!(output.contains("Port 2222"));
        assert!(output.contains("User alice"));
    }

    #[test]
    fn requires_ssh_key_unless_overridden() {
        let (dir, home, _paths) = test_home();
        fs::remove_file(home.join(".ssh/id_ed25519")).unwrap();
        fs::remove_file(home.join(".ssh/id_ed25519.pub")).unwrap();
        assert!(discover_ssh_key(&home, None).is_err());

        let custom = dir.path().join("keys/work");
        fs::create_dir_all(custom.parent().unwrap()).unwrap();
        fs::write(&custom, "private").unwrap();
        fs::write(format!("{}.pub", custom.display()), "public").unwrap();
        let key = discover_ssh_key(&home, Some(&custom)).unwrap();
        assert_eq!(key.identity, custom);
        assert_eq!(
            key.public_key,
            PathBuf::from(format!("{}.pub", custom.display()))
        );
    }

    #[test]
    fn profile_name_is_validated() {
        assert!(validate_profile_name("omp-dev").is_ok());
        assert!(validate_profile_name("omp_dev.1").is_err());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("../x").is_err());
    }
}
