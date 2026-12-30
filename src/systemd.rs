use crate::paths::Paths;
use crate::state::write_atomic;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub const UNIT_TEMPLATE: &str = "alcove@.service";

fn render_unit_exec(exec: &str) -> String {
    let exec_field = if exec.starts_with("%h/") {
        exec.to_string()
    } else {
        format!("\"{exec}\"")
    };
    format!(
        "[Unit]\n\
Description=Alcove VM %i\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec_field} run --profile %i\n\
KillMode=control-group\n\
TimeoutStopSec=30\n\
Restart=no\n\
RuntimeDirectory=alcove-%i\n\
RuntimeDirectoryMode=0700\n\
PrivateTmp=yes\n\
NoNewPrivileges=yes\n\
UMask=0077\n\
LockPersonality=yes\n\
RestrictSUIDSGID=yes\n\
ProtectKernelTunables=yes\n\
ProtectKernelModules=yes\n\
ProtectControlGroups=yes\n\
ProtectClock=yes\n\
PrivatePIDs=yes\n\
RestrictRealtime=yes\n\
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK\n\
SystemCallArchitectures=native\n\
SystemCallFilter=~@reboot @module @raw-io @swap @cpu-emulation @obsolete @debug\n\
SystemCallErrorNumber=EPERM\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

pub fn render_unit_template(binary: &Path) -> String {
    render_unit_exec(&binary.display().to_string())
}

fn unit_exec(paths: &Paths, binary: &Path) -> String {
    let installed = paths.home.join(".local/bin/alcove");
    let same = match (fs::canonicalize(binary), fs::canonicalize(&installed)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        "%h/.local/bin/alcove".to_string()
    } else {
        binary.display().to_string()
    }
}

pub fn ensure_unit(paths: &Paths, binary: &Path) -> Result<PathBuf> {
    fs::create_dir_all(&paths.systemd_user_dir)
        .with_context(|| format!("creating {}", paths.systemd_user_dir.display()))?;
    let unit_path = paths.systemd_user_dir.join(UNIT_TEMPLATE);
    let rendered = render_unit_exec(&unit_exec(paths, binary));
    write_atomic(&unit_path, rendered.as_bytes(), Some(0o644))?;
    Ok(unit_path)
}

pub fn daemon_reload() -> Result<()> {
    run_systemctl(&["daemon-reload"]).map(|_| ())
}

pub fn start(unit: &str) -> Result<()> {
    run_systemctl(&["start", unit]).map(|_| ())
}

pub fn stop(unit: &str) -> Result<()> {
    run_systemctl(&["stop", unit]).map(|_| ())
}

pub fn enable(unit: &str) -> Result<()> {
    run_systemctl(&["enable", unit]).map(|_| ())
}

pub fn disable(unit: &str) -> Result<()> {
    run_systemctl(&["disable", unit]).map(|_| ())
}

pub fn reset_failed(unit: &str) {
    let _ = run_systemctl(&["reset-failed", unit]);
}

pub fn is_active(unit: &str) -> Result<bool> {
    let status = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running systemctl --user is-active")?;
    Ok(status.success())
}

fn run_systemctl(args: &[&str]) -> Result<Output> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("running systemctl --user")?;
    if !output.status.success() {
        bail!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_template_has_hardening_and_profile_specifier() {
        let unit = render_unit_template(Path::new("/home/tester/.local/bin/alcove"));
        assert!(unit.contains("ExecStart=\"/home/tester/.local/bin/alcove\" run --profile %i"));
        assert!(unit.contains("RuntimeDirectory=alcove-%i"));
        assert!(unit.contains("PrivateTmp=yes"));
        assert!(unit.contains("NoNewPrivileges=yes"));
        assert!(unit.contains("UMask=0077"));
        assert!(unit.contains("KillMode=control-group"));
        let home_unit = render_unit_exec("%h/.local/bin/alcove");
        assert!(home_unit.contains("ExecStart=%h/.local/bin/alcove run --profile %i"));
        assert!(home_unit.contains("ProtectKernelTunables=yes"));
        assert!(home_unit.contains("PrivatePIDs=yes"));
        assert!(unit.contains("RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK"));
        assert!(unit.contains(
            "SystemCallFilter=~@reboot @module @raw-io @swap @cpu-emulation @obsolete @debug"
        ));
        assert!(unit.contains("SystemCallErrorNumber=EPERM"));
    }
}
