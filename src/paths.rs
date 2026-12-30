use anyhow::{Context, Result, bail};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Root directories used by alcove on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub systemd_user_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        Self::from_env_with(None, None)
    }

    pub fn from_env_with(
        config_dir_override: Option<&Path>,
        data_dir_override: Option<&Path>,
    ) -> Result<Self> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?;

        let config_dir = match config_dir_override {
            Some(path) => absolute_path(&home, path)?,
            None => xdg_dir(&home, "XDG_CONFIG_HOME", ".config").join("alcove"),
        };
        let data_dir = match data_dir_override {
            Some(path) => absolute_path(&home, path)?,
            None => xdg_dir(&home, "XDG_DATA_HOME", ".local/share").join("alcove"),
        };
        let runtime_dir = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())),
        };
        let systemd_user_dir = xdg_dir(&home, "XDG_CONFIG_HOME", ".config").join("systemd/user");

        Ok(Self {
            home,
            config_dir,
            data_dir,
            runtime_dir,
            systemd_user_dir,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn profiles_state_dir(&self) -> PathBuf {
        self.data_dir.join("profiles")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    pub fn templates_dir(&self) -> PathBuf {
        self.images_dir().join("templates")
    }
}

fn xdg_dir(home: &Path, var: &str, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(fallback))
}

/// Expand a leading `~` and reject relative paths, `..`, and non-absolute paths.
pub fn expand_user_path(home: &Path, path: &Path) -> Result<PathBuf> {
    let expanded = if path == Path::new("~") {
        home.to_path_buf()
    } else if let Ok(rest) = path.strip_prefix("~") {
        if rest.is_relative() {
            home.join(rest)
        } else {
            bail!("invalid tilde path: {}", path.display())
        }
    } else {
        path.to_path_buf()
    };

    if !expanded.is_absolute() {
        bail!("path must be absolute or start with ~/: {}", path.display());
    }
    if expanded
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!("path must not contain '..': {}", path.display());
    }
    Ok(clean_path(&expanded))
}

fn absolute_path(home: &Path, path: &Path) -> Result<PathBuf> {
    expand_user_path(home, path)
}

/// Resolve symlinks in existing components while preserving a not-yet-created
/// tail. Rejects dangling symlinks instead of silently treating them as absent.
pub fn canonicalize_path(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        match fs::canonicalize(&current) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if let Ok(metadata) = fs::symlink_metadata(&current)
                    && metadata.file_type().is_symlink()
                {
                    bail!("dangling symlink: {}", current.display());
                }
                let name = current
                    .file_name()
                    .with_context(|| format!("path has no component: {}", current.display()))?;
                missing.push(name.to_os_string());
                current = current
                    .parent()
                    .with_context(|| format!("path has no parent: {}", current.display()))?
                    .to_path_buf();
            }
            Err(err) => {
                return Err(err).with_context(|| format!("canonicalizing {}", current.display()));
            }
        }
    }
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Workspace must not be `/`, `$HOME`, or an ancestor of `$HOME`.
pub fn validate_workspace(home: &Path, workspace: &Path) -> Result<()> {
    if workspace == Path::new("/") || workspace == home || home.starts_with(workspace) {
        bail!(
            "workspace must be a project directory, not / or an ancestor of HOME: {}",
            workspace.display()
        );
    }
    Ok(())
}

/// State directory must not be `/`, `$HOME`, or an ancestor of `$HOME`.
pub fn validate_state_dir(home: &Path, state_dir: &Path) -> Result<()> {
    if state_dir == Path::new("/") || state_dir == home || home.starts_with(state_dir) {
        bail!(
            "state_dir must not be /, HOME, or an ancestor of HOME: {}",
            state_dir.display()
        );
    }
    Ok(())
}

/// Validate a host path that will be converted to a string for QEMU, SSH,
/// systemd, cloud-init, or shell script generation.
pub fn validate_text_path(path: &Path, field: &str) -> Result<()> {
    let value = path
        .to_str()
        .with_context(|| format!("{field} must be valid UTF-8: {}", path.display()))?;
    if value.chars().any(char::is_control) {
        bail!(
            "{field} must not contain control characters: {}",
            path.display()
        );
    }
    Ok(())
}

/// Guest workspace is a path inside the guest; require absolute, no `..`, not root.
pub fn validate_guest_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path == Path::new("/")
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("invalid guest path: {}", path.display());
    }
    let value = path
        .to_str()
        .with_context(|| format!("guest path must be valid UTF-8: {}", path.display()))?;
    if value.chars().any(char::is_control) {
        bail!(
            "guest path must not contain control characters: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    #[test]
    fn expands_tilde_and_cleans_dot() {
        assert_eq!(
            expand_user_path(&home(), Path::new("~/projects/./alcove")).unwrap(),
            PathBuf::from("/home/tester/projects/alcove")
        );
        assert_eq!(expand_user_path(&home(), Path::new("~")).unwrap(), home());
    }

    #[test]
    fn rejects_relative_and_parent_paths() {
        assert!(expand_user_path(&home(), Path::new("projects/alcove")).is_err());
        assert!(expand_user_path(&home(), Path::new("~/../etc")).is_err());
    }

    #[test]
    fn rejects_dangerous_workspaces() {
        assert!(validate_workspace(&home(), Path::new("/")).is_err());
        assert!(validate_workspace(&home(), &home()).is_err());
        assert!(validate_workspace(&home(), Path::new("/home")).is_err());
        assert!(validate_workspace(&home(), Path::new("/home/tester/projects")).is_ok());
    }

    #[test]
    fn validates_guest_paths() {
        assert!(validate_guest_path(Path::new("/home/tester/projects")).is_ok());
        assert!(validate_guest_path(Path::new("relative")).is_err());
        assert!(validate_guest_path(Path::new("/")).is_err());
        assert!(validate_guest_path(Path::new("/home/../etc")).is_err());
    }

    #[test]
    fn canonicalizes_symlinks_and_preserves_missing_tail() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("real");
        fs::create_dir_all(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            canonicalize_path(&link.join("future/state")).unwrap(),
            fs::canonicalize(&target).unwrap().join("future/state")
        );
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();
        assert!(canonicalize_path(&dangling).is_err());
    }

    #[test]
    fn rejects_non_utf8_and_control_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let non_utf8 = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
        assert!(validate_text_path(&non_utf8, "test").is_err());
        assert!(validate_guest_path(Path::new("/home/alice/bad\npath")).is_err());
        assert!(validate_text_path(Path::new("/home/alice/bad\npath"), "test").is_err());
    }
}
