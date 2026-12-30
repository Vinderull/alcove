use crate::config::ResolvedProfile;
use anyhow::{Result, bail};

/// Shell-quote a value for safe embedding in a remote bash script.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn validate_harness(profile: &ResolvedProfile) -> Result<()> {
    match profile.harness.as_str() {
        "omp" => Ok(()),
        other => {
            bail!("unsupported harness '{other}' (supported: omp); set profile harness = \"omp\"")
        }
    }
}

/// Shell fragment that installs/updates the configured harness in the guest.
pub fn install_script(profile: &ResolvedProfile) -> Result<String> {
    match profile.harness.as_str() {
        "omp" => Ok(omp_install_script(profile)),
        other => bail!("unsupported harness '{other}'"),
    }
}

fn omp_install_script(profile: &ResolvedProfile) -> String {
    format!(
        r#"# Install/update OMP {version_comment}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
base="https://github.com/can1357/oh-my-pi/releases/download/v{version_plain}"
curl -fLsS "$base/omp-linux-x64" -o "$tmp/omp-linux-x64"
curl -fLsS "$base/SHA256SUMS.txt" -o "$tmp/SHA256SUMS.txt"
(cd "$tmp" && grep ' omp-linux-x64$' SHA256SUMS.txt | sha256sum -c - >/dev/null)
install -Dm 0755 "$tmp/omp-linux-x64" "$HOME/.local/bin/omp"
sudo rm -f /usr/local/bin/omp
rm -rf "$tmp"
trap - EXIT
"#,
        version_comment = profile.omp_version,
        version_plain = profile.omp_version,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_quotes() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn omp_script_uses_pinned_version() {
        use crate::config::{Config, ResolvedProfile};
        use crate::paths::Paths;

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
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nomp_version = \"12.34.56\"\n",
        )
        .unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        validate_harness(&resolved).unwrap();
        let script = install_script(&resolved).unwrap();
        assert!(script.contains("releases/download/v12.34.56"));
        assert!(script.contains("omp-linux-x64"));
        assert!(script.contains("sha256sum -c"));
        assert!(script.contains("install -Dm 0755"));
        assert!(script.contains("\"$HOME/.local/bin/omp\""));
        assert!(script.contains("sudo rm -f /usr/local/bin/omp"));
    }
}
