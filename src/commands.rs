use crate::cli::{Cli, Command};
use crate::cloudinit;
use crate::config::{Config, ResolvedProfile, WorkspaceMode};
use crate::datapath;
use crate::paths::Paths;
use crate::provision;
use crate::qmp::QmpClient;
use crate::ssh;
use crate::state::StateLock;
use crate::systemd;
use crate::template;
use crate::vm;
use anyhow::{Context, Result, bail};
use clap::Parser;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};
use tracing::Level;

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);
    let paths = Paths::from_env_with(cli.config_dir.as_deref(), cli.data_dir.as_deref())?;
    let config = Config::load(&paths.config_file())?;
    let (name, profile) = config.select(cli.profile.as_deref())?;
    let resolved = ResolvedProfile::new(name, profile, &paths)?;

    match &cli.command {
        Command::SshConfig => {
            print!("{}", resolved.ssh_config_block());
            Ok(())
        }
        Command::Run => vm::run(&resolved),
        Command::Up => cmd_up(&resolved, &paths),
        Command::Down => cmd_down(&resolved),
        Command::Restart => {
            cmd_down(&resolved)?;
            cmd_up(&resolved, &paths)
        }
        Command::Status => cmd_status(&resolved),
        Command::Ssh { command } => {
            let status = ssh::run_interactive(&resolved, command)?;
            if status.success() {
                Ok(())
            } else {
                bail!("ssh exited with status {status}")
            }
        }
        Command::Logs { follow } => cmd_logs(&resolved, *follow),
        Command::Console { follow } => cmd_console(&resolved, *follow),
        Command::Provision | Command::Update => cmd_provision(&resolved, &paths),
        Command::TemplateBuild => template::build(&resolved, &paths),
        Command::TemplateRemove => template::remove(&paths, &config),
        Command::Enable => cmd_enable(&resolved, &paths),
        Command::Disable => cmd_disable(&resolved, &paths),
        Command::Destroy { yes } => cmd_destroy(&resolved, &paths, *yes),
        Command::Collect {
            dest,
            check,
            patch,
            yes,
        } => datapath::collect(&resolved, dest.as_deref(), *check, *patch, *yes),
        Command::Sync => datapath::sync_host_commits(&resolved),
        Command::Reseed { yes } => datapath::reseed(&resolved, *yes),
    }
}

fn current_binary() -> Result<std::path::PathBuf> {
    std::env::current_exe().context("resolving current executable")
}

fn ensure_unit(paths: &Paths) -> Result<String> {
    let binary = current_binary()?;
    systemd::ensure_unit(paths, &binary)?;
    systemd::daemon_reload()?;
    Ok(binary.display().to_string())
}

fn cmd_up(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    cmd_up_once(profile, paths)?;
    if provision::kernel_reboot_pending(profile)? {
        println!("Guest kernel update installed; restarting VM onto the new kernel...");
        cmd_down(profile)?;
        cmd_up_once(profile, paths)?;
        if provision::kernel_reboot_pending(profile)? {
            tracing::warn!(
                "guest kernel still differs from the newest installed kernel after restart; run `alcove restart`"
            );
        }
    }
    print_connection_info(profile);
    Ok(())
}

fn cmd_up_once(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    let _lock = StateLock::acquire(&profile.lock_file_path)?;
    ensure_unit(paths)?;
    let unit = profile.unit_name();
    if !systemd::is_active(&unit)? {
        systemd::start(&unit)?;
    }
    if !ssh::wait_ready(profile, Duration::from_secs(90)) {
        let console = fs::read_to_string(&profile.console_log_path).unwrap_or_default();
        if !console.trim().is_empty() {
            // Console bytes are guest-controlled serial output.
            let sanitized = datapath::sanitize_for_display(console.as_bytes());
            let tail: Vec<&str> = sanitized.lines().rev().take(40).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            eprintln!("--- guest console tail ---\n{}", tail.join("\n"));
        }
        bail!("SSH did not become ready for profile '{}'", profile.name);
    }
    if !provision::is_provisioned(profile).unwrap_or(false) {
        println!("Waiting for cloud-init provisioning...");
        provision::wait_provisioned(profile, Duration::from_secs(600))?;
        if !provision::is_provisioned(profile).unwrap_or(false) {
            bail!(
                "cloud-init finished, but the guest tooling check failed; run `alcove ssh` and `alcove logs`"
            );
        }
    }
    // Seed mode: snapshot the host workspace into the guest (idempotent).
    datapath::ensure_workspace_seeded(profile)?;
    Ok(())
}

fn cmd_down(profile: &ResolvedProfile) -> Result<()> {
    let _lock = StateLock::acquire(&profile.lock_file_path)?;
    let unit = profile.unit_name();

    let mut powerdown_sent = false;
    if profile.qmp_sock_path.exists() {
        match QmpClient::connect(&profile.qmp_sock_path) {
            Ok(mut qmp) => match qmp.system_powerdown() {
                Ok(()) => powerdown_sent = true,
                Err(err) => tracing::warn!("QMP system_powerdown failed: {err:#}"),
            },
            Err(err) => tracing::warn!("QMP connection failed: {err:#}"),
        }
    }
    if powerdown_sent {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if !systemd::is_active(&unit)? {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    systemd::stop(&unit)?;
    systemd::reset_failed(&unit);
    Ok(())
}

fn cmd_status(profile: &ResolvedProfile) -> Result<()> {
    let unit = profile.unit_name();
    let active = systemd::is_active(&unit)?;
    println!(
        "unit:     {unit} ({})",
        if active { "active" } else { "inactive" }
    );
    println!("profile:  {}", profile.name);
    match profile.workspace_mode {
        WorkspaceMode::Shared => {
            println!("workspace: {} (live share)", profile.workspace.display())
        }
        WorkspaceMode::Seed => println!(
            "seed:      {} -> {} (snapshot)",
            profile.workspace.display(),
            profile.guest_workspace.display()
        ),
    }
    println!("state:    {}", profile.state_dir.display());
    if ssh::is_ready(profile) {
        let output = ssh::run_output(
            profile,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "hostname; uptime; printf 'kernel:   %s\\n' \"$(uname -r)\"; installed=$(rpm -q --qf '%{VERSION}-%{RELEASE}.%{ARCH}\\n' kernel-core 2>/dev/null | sort -V | tail -n 1); if [ -n \"$installed\" ]; then printf 'kernel-installed: %s\\n' \"$installed\"; fi; if command -v needs-restarting >/dev/null 2>&1; then needs-restarting -r >/dev/null 2>&1; rc=$?; else rc=0; if [ -n \"$installed\" ] && [ \"$(uname -r)\" != \"$installed\" ]; then rc=1; fi; fi; if [ \"$rc\" -eq 1 ]; then printf 'reboot:   required (run alcove restart or alcove up)\\n'; else printf 'reboot:   not required\\n'; fi; if systemctl is-enabled dnf5-automatic.timer >/dev/null 2>&1; then printf 'security-updates: enabled\\n'; else printf 'security-updates: disabled\\n'; fi".to_string(),
            ],
        )?;
        if output.status.success() {
            // Guest command output: escape control characters before display.
            print!("{}", datapath::sanitize_for_display(&output.stdout));
        }
    } else {
        println!("ssh:      not ready");
    }
    Ok(())
}

fn cmd_logs(profile: &ResolvedProfile, follow: bool) -> Result<()> {
    if follow {
        return follow_logs(profile);
    }
    let unit = profile.unit_name();
    if let Ok(output) = ProcessCommand::new("journalctl")
        .args(["--user", "-u", &unit, "-n", "30", "--no-pager"])
        .stderr(Stdio::null())
        .output()
        && output.status.success()
    {
        println!("=== unit journal ===");
        // The unit journal can include daemon messages quoting guest data.
        print!("{}", datapath::sanitize_for_display(&output.stdout));
    }
    println!("=== guest console ===");
    tail_file(&profile.console_log_path, 30)
}

fn cmd_console(profile: &ResolvedProfile, follow: bool) -> Result<()> {
    if follow {
        return tail_follow(&profile.console_log_path, 100);
    }
    tail_file(&profile.console_log_path, 100)
}

fn tail_file(path: &Path, lines: usize) -> Result<()> {
    if !path.is_file() {
        bail!("no console log at {}", path.display());
    }
    let output = ProcessCommand::new("tail")
        .args(["-n", &lines.to_string()])
        .arg(path)
        .output()
        .context("running tail")?;
    // Console bytes are guest-controlled: escape control characters before
    // displaying them (same threat class as collect's review display).
    print!("{}", datapath::sanitize_for_display(&output.stdout));
    if output.status.success() {
        Ok(())
    } else {
        bail!("tail exited with status {}", output.status)
    }
}

fn follow_logs(profile: &ResolvedProfile) -> Result<()> {
    let console = &profile.console_log_path;
    if !console.is_file() {
        bail!("no console log at {}", console.display());
    }
    let unit = profile.unit_name();
    let mut journal = ProcessCommand::new("journalctl")
        .args(["--user", "-u", &unit, "-n", "30", "-f", "--no-pager"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting journalctl")?;
    let mut console_tail = ProcessCommand::new("tail")
        .args(["-n", "100", "-f"])
        .arg(console)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting tail")?;
    // Journal (which can include daemon messages quoting guest data) and
    // console bytes both render through the sanitizer.
    if let Some(stdout) = journal.stdout.take() {
        datapath::spawn_sanitized_pump(stdout);
    }
    if let Some(stdout) = console_tail.stdout.take() {
        datapath::spawn_sanitized_pump(stdout);
    }
    loop {
        if let Some(status) = journal.try_wait().context("waiting for journalctl")? {
            let _ = console_tail.kill();
            let _ = console_tail.wait();
            if status.success() {
                return Ok(());
            }
            bail!("journalctl exited with status {status}");
        }
        if let Some(status) = console_tail.try_wait().context("waiting for tail")? {
            let _ = journal.kill();
            let _ = journal.wait();
            if status.success() {
                return Ok(());
            }
            bail!("tail exited with status {status}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn tail_follow(path: &Path, lines: usize) -> Result<()> {
    if !path.is_file() {
        bail!("no console log at {}", path.display());
    }
    let mut child = ProcessCommand::new("tail")
        .args(["-n", &lines.to_string(), "-f"])
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .context("starting tail")?;
    if let Some(stdout) = child.stdout.take() {
        datapath::spawn_sanitized_pump(stdout);
    }
    let status = child.wait().context("waiting for tail")?;
    if status.success() {
        Ok(())
    } else {
        bail!("tail exited with status {status}")
    }
}

fn cmd_enable(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    ensure_unit(paths)?;
    let unit = profile.unit_name();
    systemd::enable(&unit)?;
    println!("enabled {unit}");
    Ok(())
}

fn cmd_disable(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    ensure_unit(paths)?;
    let unit = profile.unit_name();
    systemd::disable(&unit)?;
    println!("disabled {unit}");
    Ok(())
}

fn cmd_destroy(profile: &ResolvedProfile, paths: &Paths, yes: bool) -> Result<()> {
    if !yes {
        if !io::stdin().is_terminal() {
            bail!("destroy requires confirmation; pass --yes for non-interactive use");
        }
        eprintln!(
            "Destroy VM '{}' and delete {} (disk, seed, images, logs)? Host workspace {} is not deleted. [y/N]",
            profile.name,
            profile.state_dir.display(),
            profile.workspace.display()
        );
        let mut reply = String::new();
        io::stdin()
            .read_line(&mut reply)
            .context("reading confirmation")?;
        let reply = reply.trim();
        if !matches!(reply, "y" | "Y" | "yes" | "YES") {
            bail!("Aborted.");
        }
    }

    ensure_unit(paths)?;
    let unit = profile.unit_name();
    if systemd::is_active(&unit)? {
        cmd_down(profile)?;
    }
    let _lock = StateLock::acquire(&profile.lock_file_path)?;
    systemd::disable(&unit).ok();
    if systemd::is_active(&unit)? {
        bail!(
            "VM unit is still active; refusing to delete {}",
            profile.state_dir.display()
        );
    }
    if profile.state_dir.exists() {
        fs::remove_dir_all(&profile.state_dir)
            .with_context(|| format!("removing {}", profile.state_dir.display()))?;
    }
    if profile.runtime_dir.exists() {
        let _ = fs::remove_dir_all(&profile.runtime_dir);
    }
    systemd::reset_failed(&unit);
    println!(
        "Destroyed VM '{}' (removed {}).",
        profile.name,
        profile.state_dir.display()
    );
    println!("Launcher and unit remain; 'alcove up' will create a fresh VM.");
    Ok(())
}

fn cmd_provision(profile: &ResolvedProfile, paths: &Paths) -> Result<()> {
    if systemd::is_active(&profile.unit_name())? {
        println!("Restarting VM to rerun cloud-init provisioning...");
        cmd_down(profile)?;
    }
    cloudinit::bump_revision(profile)?;
    cmd_up(profile, paths)
}

fn print_connection_info(profile: &ResolvedProfile) {
    println!("VM ready: {}", profile.name);
    println!("  CLI:       alcove -p {} ssh [cmd...]", profile.name);
    println!(
        "  SSH:       ssh -p {} {}@127.0.0.1",
        profile.ssh_port, profile.guest_user
    );
    println!(
        "  VS Code:   Remote-SSH -> Host {} (see: alcove -p {} ssh-config)",
        profile.ssh_alias, profile.name
    );
    match profile.workspace_mode {
        WorkspaceMode::Shared => println!(
            "  workspace: {} -> {} (live share)",
            profile.workspace.display(),
            profile.guest_workspace.display()
        ),
        WorkspaceMode::Seed => {
            println!(
                "  seed:      {} -> {} (snapshot at up; collect to return changes)",
                profile.workspace.display(),
                profile.guest_workspace.display()
            );
            println!(
                "  collect:   alcove -p {} collect [--dest DIR]",
                profile.name
            );
        }
    }
}

fn init_tracing(verbosity: u8) {
    let default_level = match verbosity {
        0 => Level::INFO,
        1 => Level::DEBUG,
        _ => Level::TRACE,
    };
    let env_level = std::env::var("ALCOVE_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Level::TRACE),
            "debug" => Some(Level::DEBUG),
            "info" => Some(Level::INFO),
            "warn" => Some(Level::WARN),
            "error" => Some(Level::ERROR),
            _ => None,
        });
    let level = env_level.unwrap_or(default_level);
    let _ = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(io::stderr)
        .try_init();
}
