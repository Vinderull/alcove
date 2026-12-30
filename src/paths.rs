use anyhow::{Context, Result, bail};
use std::env;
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
            None => PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })),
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

/// Guest workspace is a path inside the guest; require absolute, no `..`, not root.
pub fn validate_guest_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path == Path::new("/")
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("invalid guest path: {}", path.display());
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
}
