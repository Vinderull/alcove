use crate::config::ResolvedProfile;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

pub fn common_args(profile: &ResolvedProfile, batch_mode: bool, tty: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-F".into(),
        "/dev/null".into(),
        "-p".into(),
        profile.ssh_port.to_string().into(),
        "-o".into(),
        format!("User={}", profile.guest_user).into(),
        // Do not disable the host agent: passphrase-protected keys may only be
        // usable through it. IdentitiesOnly keeps the explicit -i identity
        // authoritative for authentication.
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-i".into(),
        profile.ssh_key.identity.clone().into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", profile.known_hosts_path.display()).into(),
        "-o".into(),
        "GlobalKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
        "-o".into(),
        "ConnectTimeout=4".into(),
    ];
    if batch_mode {
        args.push("-o".into());
        args.push("BatchMode=yes".into());
    }
    for name in &profile.forward_env {
        if std::env::var_os(name).is_some() {
            args.push("-o".into());
            args.push(format!("SendEnv={name}").into());
        }
    }
    if tty {
        args.push("-t".into());
    }
    args
}

pub fn ssh_command(profile: &ResolvedProfile, batch_mode: bool, tty: bool) -> Command {
    let mut command = Command::new("ssh");
    command.args(common_args(profile, batch_mode, tty));
    command.arg("127.0.0.1");
    command
}

pub fn is_ready(profile: &ResolvedProfile) -> bool {
    let status = ssh_command(profile, true, false)
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success())
}

pub fn wait_ready(profile: &ResolvedProfile, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if is_ready(profile) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

const REMOTE_PATH_PREFIX: &str = "export PATH=\"$HOME/.local/bin:$PATH\"; ";

/// OpenSSH joins remote argv with spaces without shell quoting. When more
/// than one argument is supplied, quote each so `sh -c '...'` and similar
/// commands arrive intact; a single argument keeps standard ssh string
/// semantics. Remote commands also include the guest's user-local bin
/// directory because non-interactive SSH sessions do not source shell startup
/// files.
fn append_remote_command(cmd: &mut Command, command: &[String]) {
    match command {
        [] => {}
        [single] => {
            cmd.arg(format!("{REMOTE_PATH_PREFIX}{single}"));
        }
        many => {
            let joined = many
                .iter()
                .map(|arg| crate::recipes::shell_quote(arg))
                .collect::<Vec<_>>()
                .join(" ");
            cmd.arg(format!("{REMOTE_PATH_PREFIX}{joined}"));
        }
    }
}

/// Run a remote command without a TTY and capture its output.
pub fn run_output(profile: &ResolvedProfile, command: &[String]) -> Result<Output> {
    let mut cmd = ssh_command(profile, true, false);
    append_remote_command(&mut cmd, command);
    cmd.stdin(Stdio::null());
    cmd.output().context("running ssh")
}

/// Run a remote command with a TTY attached to the local terminal.
pub fn run_interactive(profile: &ResolvedProfile, command: &[String]) -> Result<ExitStatus> {
    let mut cmd = ssh_command(profile, false, true);
    append_remote_command(&mut cmd, command);
    cmd.status().context("running ssh")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ResolvedProfile};
    use crate::paths::Paths;
    use std::fs;

    #[test]
    fn common_args_disable_host_ssh_configuration() {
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
        let config = Config::parse("[profiles.dev]\nworkspace = \"~/projects/demo\"\n").unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        let args: Vec<String> = common_args(&resolved, true, false)
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|pair| pair == ["-F", "/dev/null"]));
        assert!(
            args.iter()
                .any(|arg| arg == "GlobalKnownHostsFile=/dev/null")
        );
        assert!(args.iter().any(|arg| arg == "BatchMode=yes"));
    }
}
