use clap::{ArgAction, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "alcove",
    version,
    about = "User-space QEMU VMs for coding agents and devcontainers"
)]
pub struct Cli {
    /// Profile name (defaults to config default_profile if set)
    #[arg(short = 'p', long, global = true, env = "ALCOVE_PROFILE")]
    pub profile: Option<String>,

    /// Override the config directory (default: ~/.config/alcove)
    #[arg(long, global = true, env = "ALCOVE_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    /// Override the data directory (default: ~/.local/share/alcove)
    #[arg(long, global = true, env = "ALCOVE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Increase log verbosity (-v debug, -vv trace)
    #[arg(short = 'v', long, global = true, action = ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Start the VM and wait for SSH and cloud-init provisioning
    Up,
    /// Power off / stop the VM
    Down,
    /// Graceful stop then start the VM
    Restart,
    /// Show service and SSH status
    Status,
    /// Run a command in the VM (default: interactive shell)
    Ssh {
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Show/follow unit journal and guest console
    Logs {
        #[arg(short, long)]
        follow: bool,
    },
    /// Show/follow the guest serial console
    Console {
        #[arg(short, long)]
        follow: bool,
    },
    /// Restart the VM and rerun cloud-init provisioning (includes Fedora upgrades)
    Provision,
    /// Alias for provision (restarts and reruns cloud-init provisioning)
    Update,
    /// Build a local provisioning template shared by matching profiles
    TemplateBuild,
    /// Remove all local provisioning templates
    TemplateRemove,
    /// Enable login auto-start for the profile's systemd user unit
    Enable,
    /// Disable login auto-start for the profile's systemd user unit
    Disable,
    /// Stop, disable auto-start, and delete VM state
    Destroy {
        #[arg(long)]
        yes: bool,
    },
    /// Apply reviewed guest changes onto the host (workspace_mode = "seed" only)
    Collect {
        /// Host directory receiving the changes (default: current directory)
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Verify the patch applies cleanly without writing anything
        #[arg(long)]
        check: bool,
        /// Print the full patch before asking for confirmation
        #[arg(long)]
        patch: bool,
        /// Apply without interactive confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Stream committed host-workspace updates into the seeded guest repo (seed mode)
    Sync,
    /// Delete and re-push the guest workspace snapshot (seed mode; destructive)
    Reseed {
        #[arg(long)]
        yes: bool,
    },
    /// Print a Host block for ~/.ssh/config (VS Code Remote-SSH)
    SshConfig,
    /// Internal service entrypoint run by systemd
    #[command(hide = true)]
    Run,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_global_profile_and_command() {
        let cli = Cli::try_parse_from(["alcove", "-p", "omp-dev", "up"]).unwrap();
        assert_eq!(cli.profile.as_deref(), Some("omp-dev"));
        assert_eq!(cli.command, Command::Up);
    }

    #[test]
    fn parses_ssh_command_payload() {
        let cli = Cli::try_parse_from(["alcove", "ssh", "--", "omp", "-p", "hello"]).unwrap();
        assert_eq!(
            cli.command,
            Command::Ssh {
                command: vec!["omp".into(), "-p".into(), "hello".into()]
            }
        );
    }

    #[test]
    fn parses_collect_flags() {
        let cli = Cli::try_parse_from([
            "alcove", "collect", "--dest", "/tmp/x", "--check", "--patch",
        ])
        .unwrap();
        assert_eq!(
            cli.command,
            Command::Collect {
                dest: Some(PathBuf::from("/tmp/x")),
                check: true,
                patch: true,
                yes: false,
            }
        );
    }

    #[test]
    fn parses_sync_and_reseed() {
        let cli = Cli::try_parse_from(["alcove", "sync"]).unwrap();
        assert_eq!(cli.command, Command::Sync);
        let cli = Cli::try_parse_from(["alcove", "reseed", "--yes"]).unwrap();
        assert_eq!(cli.command, Command::Reseed { yes: true });
    }

    #[test]
    fn parses_flags() {
        let cli = Cli::try_parse_from(["alcove", "logs", "-f"]).unwrap();
        assert_eq!(cli.command, Command::Logs { follow: true });
        let cli = Cli::try_parse_from(["alcove", "destroy", "--yes"]).unwrap();
        assert_eq!(cli.command, Command::Destroy { yes: true });
    }

    #[test]
    fn parses_template_commands() {
        let cli = Cli::try_parse_from(["alcove", "-p", "dev", "template-build"]).unwrap();
        assert_eq!(cli.profile.as_deref(), Some("dev"));
        assert_eq!(cli.command, Command::TemplateBuild);
        let cli = Cli::try_parse_from(["alcove", "template-remove"]).unwrap();
        assert_eq!(cli.command, Command::TemplateRemove);
    }
}
