use crate::config::ResolvedProfile;
use crate::harness::Harness;

/// Shell-quote a value for safe embedding in a remote bash script.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A harness recipe describes how to install, locate, and verify one agent CLI.
pub struct HarnessRecipe {
    pub binary: &'static str,
    pub default_version: &'static str,
    pub extra_packages: &'static [&'static str],
    pub check_script: &'static str,
    pub install_script: fn(&ResolvedProfile) -> String,
}

const OMP_CHECK: &str = "test -x \"$HOME/.local/bin/omp\"; command -v omp >/dev/null 2>&1";
const HAX_CHECK: &str = "test -x \"$HOME/.local/bin/hax\"; command -v hax >/dev/null 2>&1";

const OMP_RECIPE: HarnessRecipe = HarnessRecipe {
    binary: "omp",
    default_version: Harness::Omp.default_version(),
    extra_packages: &[],
    check_script: OMP_CHECK,
    install_script: omp_install_script,
};

const HAX_RECIPE: HarnessRecipe = HarnessRecipe {
    binary: "hax",
    default_version: Harness::Hax.default_version(),
    extra_packages: &["fzf"],
    check_script: HAX_CHECK,
    install_script: hax_install_script,
};

pub fn recipe(harness: Harness) -> &'static HarnessRecipe {
    match harness {
        Harness::Omp => &OMP_RECIPE,
        Harness::Hax => &HAX_RECIPE,
    }
}

/// Shell fragment that installs/updates the configured harness in the guest.
pub fn install_script(profile: &ResolvedProfile) -> String {
    (recipe(profile.harness).install_script)(profile)
}

pub fn check_script(harness: Harness) -> &'static str {
    recipe(harness).check_script
}

pub fn extra_packages(harness: Harness) -> String {
    recipe(harness).extra_packages.join(" ")
}

pub fn binary_name(harness: Harness) -> &'static str {
    recipe(harness).binary
}

fn omp_install_script(profile: &ResolvedProfile) -> String {
    let user = shell_quote(&profile.guest_user);
    let guest_home = shell_quote(&format!("/home/{}", profile.guest_user));
    format!(
        r#"# Install/update OMP {version_comment}
tmp=$(mktemp -d)
base="https://github.com/can1357/oh-my-pi/releases/download/v{version_plain}"
curl -fLsS "$base/omp-linux-x64" -o "$tmp/omp-linux-x64"
curl -fLsS "$base/SHA256SUMS.txt" -o "$tmp/SHA256SUMS.txt"
(cd "$tmp" && grep ' omp-linux-x64$' SHA256SUMS.txt | sha256sum -c - >/dev/null)
guest_user={user}
guest_home={guest_home}
guest_group=$(id -gn "$guest_user")
install -d -m 0755 -o "$guest_user" -g "$guest_group" "$guest_home/.local/bin"
install -m 0755 -o "$guest_user" -g "$guest_group" "$tmp/omp-linux-x64" "$guest_home/.local/bin/omp"
rm -f /usr/local/bin/omp
rm -rf "$tmp"
"#,
        version_comment = profile.harness_version,
        version_plain = profile.harness_version,
    )
}

fn hax_install_script(profile: &ResolvedProfile) -> String {
    let user = shell_quote(&profile.guest_user);
    let guest_home = shell_quote(&format!("/home/{}", profile.guest_user));
    format!(
        r#"# Install/update hax {version_comment}
tmp=$(mktemp -d)
version="{version_plain}"
base="https://github.com/OleksandrChekhovskyi/hax/releases/download/v${{version}}"
asset="hax-${{version}}-linux-x86_64.tar.gz"
curl -fLsS "$base/$asset" -o "$tmp/$asset"
curl -fLsS "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
(cd "$tmp" && grep -F "  $asset" SHA256SUMS | sha256sum -c - >/dev/null)
tar -xzf "$tmp/$asset" -C "$tmp"
guest_user={user}
guest_home={guest_home}
guest_group=$(id -gn "$guest_user")
install -d -m 0755 -o "$guest_user" -g "$guest_group" "$guest_home/.local/bin"
install -m 0755 -o "$guest_user" -g "$guest_group" "$tmp/hax" "$guest_home/.local/bin/hax"
rm -rf "$tmp"
"#,
        version_comment = profile.harness_version,
        version_plain = profile.harness_version,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ResolvedProfile};
    use crate::paths::Paths;

    fn resolved(config: &str) -> ResolvedProfile {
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
        let config = Config::parse(config).unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        std::mem::forget(dir);
        resolved
    }

    #[test]
    fn shell_quote_handles_quotes() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn omp_script_uses_pinned_version() {
        let resolved = resolved(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nomp_version = \"12.34.56\"\n",
        );
        assert_eq!(resolved.harness, Harness::Omp);
        let script = install_script(&resolved);
        assert!(script.contains("releases/download/v12.34.56"));
        assert!(script.contains("omp-linux-x64"));
        assert!(script.contains("sha256sum -c"));
        assert!(script.contains("install -m 0755"));
        assert!(script.contains("\"$guest_home/.local/bin/omp\""));
        assert!(script.contains("rm -f /usr/local/bin/omp"));
        assert!(!script.contains("sudo "));
    }

    #[test]
    fn hax_script_uses_pinned_version_and_asset() {
        let resolved = resolved(
            "[profiles.dev]\nworkspace = \"~/projects/demo\"\nharness = \"hax\"\nharness_version = \"1.2.3\"\n",
        );
        assert_eq!(resolved.harness, Harness::Hax);
        let script = install_script(&resolved);
        assert!(script.contains("releases/download/v${version}"));
        assert!(script.contains("hax-${version}-linux-x86_64.tar.gz"));
        assert!(script.contains("SHA256SUMS"));
        assert!(script.contains("sha256sum -c"));
        assert!(script.contains("install -m 0755 -o \"$guest_user\" -g \"$guest_group\" \"$tmp/hax\" \"$guest_home/.local/bin/hax\""));
        assert_eq!(resolved.harness_version, "1.2.3");
        assert!(extra_packages(Harness::Hax).contains("fzf"));
        assert!(check_script(Harness::Hax).contains("hax"));
    }
}
