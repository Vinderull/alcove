//! Seed-mode data paths: workspace snapshot seeding during `up`, the
//! `collect`/`sync`/`reseed` commands, their shared preflight, and the
//! terminal-safety sanitizers applied to guest-controlled bytes. Host-to-
//! guest transfers (snapshot tar, bundles) are the safe direction; every
//! guest-to-host crossing renders through review-visible, control-character-
//! escaped surfaces. Distinct from [`crate::cloudinit`] (NoCloud seed media).

use crate::config::{ResolvedProfile, WorkspaceMode};
use crate::recipes::shell_quote;
use crate::ssh;
use crate::state::write_atomic;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Shared preflight for the seed-mode data-path commands: posture, guest
/// reachability, and host git. Centralized so the checks and wording cannot
/// drift between collect, sync, and reseed.
fn require_seed_profile(profile: &ResolvedProfile, command: &str) -> Result<()> {
    if profile.workspace_mode != WorkspaceMode::Seed {
        bail!("{command} requires workspace_mode = \"seed\"");
    }
    if !ssh::is_ready(profile) {
        bail!(
            "VM for profile '{}' is not reachable; run `alcove up` first",
            profile.name
        );
    }
    require_host_git(command)?;
    Ok(())
}

/// Fail early with an actionable message when the host git binary is missing;
/// without this probe, downstream calls degrade into confusing "not a
/// repository" or "no baseline" errors.
fn require_host_git(context: &str) -> Result<()> {
    let ok = Command::new("git")
        .arg("--version")
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("{context}: running git --version"))?;
    if !ok.status.success() {
        bail!("{context}: host git failed `git --version`");
    }
    Ok(())
}

/// Confirmation gate for mutating/destructive data-path actions: `--yes`
/// bypasses, a non-tty demands the flag, interactive input must affirm.
fn confirmed(yes: bool, action: &str, prompt: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        bail!("{action} requires confirmation; pass --yes for non-interactive use");
    }
    eprintln!("{prompt} [y/N]");
    let mut reply = String::new();
    io::stdin()
        .read_line(&mut reply)
        .context("reading confirmation")?;
    if !matches!(reply.trim(), "y" | "Y" | "yes" | "YES") {
        bail!("Aborted.");
    }
    Ok(())
}

/// Guest-side marker recording a completed workspace seed, and the sync
/// bundle landing path. Both live inside the guest repo's `.git`: they share
/// the repo's lifetime (a reseed wipe removes them atomically) and need no
/// assumptions about dot-directory ownership — Fedora first boot can leave
/// `~/.local` root-owned, which broke `$HOME/.local/state` layouts with
/// "Permission denied" even for the correct guest user.
fn seed_marker_path(profile: &ResolvedProfile) -> PathBuf {
    profile.guest_workspace.join(".git/alcove-seeded")
}

fn sync_bundle_path(profile: &ResolvedProfile) -> PathBuf {
    profile.guest_workspace.join(".git/alcove-sync.bundle")
}

/// Render the guest-side script that turns an extracted snapshot into a git
/// repository tagged `alcove-base` — the diff baseline `collect` compares
/// against.
///
/// A `.git` copied from the host workspace keeps its history. Otherwise (or
/// when the snapshot has no commits yet) the content is initialized and
/// committed as the base. Dirty host state is absorbed into the base commit
/// so `collect` diffs show only guest work. Ignored files stay uncommitted,
/// matching collect's never-cross-ignored-files property.
fn render_seed_script(profile: &ResolvedProfile) -> String {
    let repo = shell_quote(&profile.guest_workspace.to_string_lossy());
    format!(
        r#"set -eu
cd {repo}
[ -d .git ] || git init -q -b main
git add -A
if ! git diff --cached --quiet; then
  git -c user.name=alcove -c user.email=alcove@localhost commit -qm "alcove seed base"
fi
git rev-parse -q --verify HEAD >/dev/null 2>&1 || git -c user.name=alcove -c user.email=alcove@localhost commit -qm "alcove seed base" --allow-empty
# Force-move: a copied host repo may carry an unrelated pre-existing tag.
git tag -f alcove-base HEAD
date -u +%Y-%m-%dT%H:%M:%SZ > .git/alcove-seeded
"#
    )
}

/// Seed the guest workspace snapshot if not already seeded (seed mode only).
///
/// Runs from the host after cloud-init provisioning: streams a `tar` of the
/// workspace over the existing SSH channel into the guest repo path, then
/// runs the base-tag script. Idempotent via a guest-side marker inside the
/// repo; a reseed wipes marker and repo together, so unpushed agent work is
/// never silently overwritten.
pub fn ensure_workspace_seeded(profile: &ResolvedProfile) -> Result<()> {
    if profile.workspace_mode != WorkspaceMode::Seed {
        return Ok(());
    }
    require_host_git("seeding")?;
    let marker = shell_quote(&seed_marker_path(profile).to_string_lossy());
    let check = ssh::run_output(
        profile,
        &[
            "sh".to_string(),
            "-c".to_string(),
            format!("test -f {marker}"),
        ],
    )?;
    if check.status.success() {
        tracing::debug!("workspace already seeded; skipping");
        return Ok(());
    }
    tracing::info!(
        "seeding guest workspace {} -> {}",
        profile.workspace.display(),
        profile.guest_workspace.display()
    );
    push_workspace(profile)?;
    finish_seed(profile)
}

/// Run the guest-side base script, then record the sync baseline unless the
/// host workspace was dirty at seed time. A dirty seed absorbs uncommitted
/// state into a base commit that exists only in the guest, so any later host
/// commit would diverge from it and every sync would be refused; dirty seeds
/// keep `collect` pure and disable `sync` until the user commits and reseeds.
fn finish_seed(profile: &ResolvedProfile) -> Result<()> {
    run_seed_script(profile)?;
    if workspace_dirty(&profile.workspace)? {
        remove_sync_base(profile);
        tracing::warn!(
            "host workspace was dirty at seed time; `alcove sync` stays disabled until you commit and run `alcove reseed`"
        );
    } else {
        record_sync_base(profile)?;
    }
    Ok(())
}

/// True when the workspace repository has uncommitted changes that the guest
/// seed base would absorb: tracked modifications plus non-ignored untracked
/// files. Ignored paths are skipped by the seed script's `git add -A` and
/// never enter the base, so they do not count.
fn workspace_dirty(dir: &Path) -> Result<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .with_context(|| format!("running git in {}", dir.display()))?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(!output.stdout.is_empty())
}

/// Run the guest-side base-tag script and surface its failure output.
fn run_seed_script(profile: &ResolvedProfile) -> Result<()> {
    let output = ssh::run_output(
        profile,
        &[
            "sh".to_string(),
            "-c".to_string(),
            render_seed_script(profile),
        ],
    )
    .context("running guest seed script")?;
    if !output.status.success() {
        bail!(
            "guest seed script failed: {}",
            display_diagnostics(&output.stderr)
        );
    }
    Ok(())
}

/// Stream a tar of the host workspace into the guest repo path over SSH.
///
/// Host-to-guest direction only: content entering the guest cannot harm the
/// host. That is why seeding replaces guest-side cloning — no credentials are
/// handled, and private repositories work without guest-side auth.
fn push_workspace(profile: &ResolvedProfile) -> Result<()> {
    // A linked worktree stores a `.git` pointer file with a host-only gitdir
    // path; the guest cannot resolve it and `git init` refuses to overwrite a
    // gitfile. Fail before transferring anything.
    if profile.workspace.join(".git").is_file() {
        bail!(
            "workspace {} looks like a linked git worktree: the guest cannot resolve the gitdir pointer; point workspace at the main checkout or a full clone",
            profile.workspace.display()
        );
    }
    let workspace = profile
        .workspace
        .to_str()
        .context("workspace path must be valid UTF-8")?;
    let repo_q = shell_quote(&profile.guest_workspace.to_string_lossy());
    let mut tar = Command::new("tar")
        // The trailing "." member is essential: without it GNU tar refuses
        // with "Cowardly refusing to create an empty archive".
        .args(["-C", workspace, "-cf", "-", "."])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting tar (tar is required on the host for seeding)")?;
    let mut ssh_cmd = ssh::ssh_command(profile, true, false);
    ssh_cmd
        .arg(format!("mkdir -p {repo_q} && tar -xf - -C {repo_q}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut ssh_child = ssh_cmd.spawn().context("spawning ssh for workspace seed")?;
    let mut tar_out = tar.stdout.take().context("opening tar stdout")?;
    let mut ssh_in = ssh_child.stdin.take().context("opening ssh stdin")?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = tar_out.read(&mut buf).context("reading tar stream")?;
        if read == 0 {
            break;
        }
        ssh_in
            .write_all(&buf[..read])
            .context("writing to ssh stdin")?;
    }
    // EOF on the pipe tells the guest tar there is no more input.
    drop(tar_out);
    drop(ssh_in);
    let tar_status = tar.wait().context("waiting for tar")?;
    if !tar_status.success() {
        bail!("tar exited with status {tar_status}");
    }
    let ssh_status = ssh_child.wait().context("waiting for ssh")?;
    if !ssh_status.success() {
        bail!("guest extraction failed: ssh exited with status {ssh_status}");
    }
    Ok(())
}

/// Host state file recording the workspace HEAD at the last seed/sync.
fn sync_base_path(profile: &ResolvedProfile) -> PathBuf {
    profile.state_dir.join("sync-base")
}

fn read_sync_base(profile: &ResolvedProfile) -> Result<Option<String>> {
    match fs::read_to_string(sync_base_path(profile)) {
        Ok(value) => Ok(Some(value.trim().to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(err).with_context(|| format!("reading {}", sync_base_path(profile).display()))
        }
    }
}

fn write_sync_base(profile: &ResolvedProfile, sha: &str) -> Result<()> {
    write_atomic(
        &sync_base_path(profile),
        format!("{sha}\n").as_bytes(),
        Some(0o600),
    )
}

fn remove_sync_base(profile: &ResolvedProfile) {
    let _ = fs::remove_file(sync_base_path(profile));
}

/// Current HEAD sha of a git repository; `None` when the directory is not a
/// repository (including a missing directory or unborn HEAD). Callers behind
/// [`require_host_git`] need not distinguish a missing binary from this.
fn head_sha(dir: &Path) -> Result<Option<String>> {
    let output = match Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(dir)
        .output()
    {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("running git in {}", dir.display()));
        }
        Ok(output) => output,
    };
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
    ))
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<bool> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("running git in {}", dir.display()))?;
    Ok(output.status.success())
}

/// Record the host workspace HEAD as the sync baseline; non-git workspaces
/// clear any stale baseline (sync then directs the user to reseed).
fn record_sync_base(profile: &ResolvedProfile) -> Result<()> {
    match head_sha(&profile.workspace)? {
        Some(sha) => write_sync_base(profile, &sha),
        None => {
            remove_sync_base(profile);
            Ok(())
        }
    }
}

/// Build an incremental bundle of `base..HEAD`. The range's right side must be
/// a named ref: git refuses bundles ending in a bare object ID with
/// "fatal: Refusing to create empty bundle".
fn build_bundle(workspace: &Path, base: &str) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .args(["bundle", "create", "-", &format!("{base}..HEAD")])
        .current_dir(workspace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("running git bundle create")?;
    if !output.status.success() {
        bail!(
            "git bundle create failed: {}",
            display_diagnostics(&output.stderr)
        );
    }
    Ok(output.stdout)
}

fn ship_bundle(profile: &ResolvedProfile, bundle: &[u8]) -> Result<()> {
    let bundle_q = shell_quote(&sync_bundle_path(profile).to_string_lossy());
    let mut ssh_cmd = ssh::ssh_command(profile, true, false);
    ssh_cmd
        .arg(format!("cat > {bundle_q}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = ssh_cmd
        .spawn()
        .context("spawning ssh to ship the sync bundle")?;
    child
        .stdin
        .take()
        .context("opening ssh stdin")?
        .write_all(bundle)
        .context("writing bundle to ssh")?;
    let status = child.wait().context("waiting for ssh bundle ship")?;
    if !status.success() {
        bail!("guest bundle upload failed: ssh exited with {status}");
    }
    Ok(())
}

/// Render the guest script that fetches the shipped bundle and fast-forwards
/// the checked-out branch onto it. Exits 2 when guest-side commits diverge
/// (the incoming ref is kept for manual resolution); git's own refusal rules
/// protect uncommitted guest work from being overwritten.
fn render_sync_fetch_script(profile: &ResolvedProfile) -> String {
    let repo = shell_quote(&profile.guest_workspace.to_string_lossy());
    let bundle_q = shell_quote(&sync_bundle_path(profile).to_string_lossy());
    format!(
        r#"set -eu
cd {repo}
git fetch {bundle_q} "+HEAD:refs/alcove/incoming"
set -- $(git rev-list --left-right --count HEAD...refs/alcove/incoming)
guest_only=$1
host_new=$2
if [ "$host_new" -eq 0 ]; then
  echo "already up to date"
  git update-ref -d refs/alcove/incoming >/dev/null 2>&1 || true
  exit 0
fi
if [ "$guest_only" -ne 0 ]; then
  echo "diverged: guest has $guest_only commit(s) the host lacks; host has $host_new new commit(s)" >&2
  echo "refusing to merge automatically; resolve in the guest (git merge refs/alcove/incoming), collect guest work, or run alcove reseed" >&2
  exit 2
fi
git merge --ff-only refs/alcove/incoming
git update-ref -d refs/alcove/incoming >/dev/null 2>&1 || true
"#
    )
}

/// Stream committed host-workspace updates into the seeded guest repository.
///
/// Commit-level only: uncommitted host edits are not synced (commit them
/// first). The guest fast-forwards onto the fetched tip; divergence from
/// guest-side commits is reported, never auto-merged, and git refuses merges
/// that would clobber uncommitted guest work. The host workspace must be a
/// git repository; file-level refreshes use `alcove reseed`. No credentials
/// are involved: the bundle travels over the existing SSH channel.
pub fn sync_host_commits(profile: &ResolvedProfile) -> Result<()> {
    require_seed_profile(profile, "sync")?;
    let Some(base) = read_sync_base(profile)? else {
        // A non-git host workspace can never record a baseline; pointing its
        // user at reseed would loop forever.
        if head_sha(&profile.workspace)?.is_none() {
            bail!(
                "sync requires the host workspace {} to be a git repository with at least one commit",
                profile.workspace.display()
            );
        }
        bail!(
            "no sync baseline recorded for this profile; commit any workspace changes and run `alcove reseed`"
        );
    };
    let workspace = &profile.workspace;
    if !git_ok(workspace, &["merge-base", "--is-ancestor", &base, "HEAD"])? {
        bail!("host workspace history diverged from the sync baseline {base}; run `alcove reseed`");
    }
    let count_output = Command::new("git")
        .args(["rev-list", "--count", &format!("{base}..HEAD")])
        .current_dir(workspace)
        .output()
        .with_context(|| format!("running git in {}", workspace.display()))?;
    if !count_output.status.success() {
        bail!(
            "counting new commits failed: {}",
            display_diagnostics(&count_output.stderr)
        );
    }
    let count: usize = String::from_utf8_lossy(&count_output.stdout)
        .trim()
        .parse()
        .context("parsing git rev-list count")?;
    if count == 0 {
        println!("Guest already has all host commits; nothing to sync.");
        return Ok(());
    }
    // Bundle the named HEAD range, then re-read HEAD so the recorded baseline
    // provably matches what was shipped; a concurrent commit bails instead.
    let tip = head_sha(workspace)?.context("host workspace HEAD vanished")?;
    let bundle = build_bundle(workspace, &base)?;
    let tip_after = head_sha(workspace)?.context("host workspace HEAD vanished")?;
    if tip != tip_after {
        bail!("host workspace changed during sync; rerun `alcove sync`");
    }
    tracing::info!("streaming {count} host commit(s) into the guest");
    ship_bundle(profile, &bundle)?;
    let output = ssh::run_output(
        profile,
        &[
            "sh".to_string(),
            "-c".to_string(),
            render_sync_fetch_script(profile),
        ],
    )
    .context("running guest sync script")?;
    match output.status.code() {
        Some(0) => {}
        Some(2) => bail!(
            "guest diverged from host history:\n{}",
            display_diagnostics(&output.stderr)
        ),
        other => bail!(
            "guest sync failed (status {other:?}):\n{}",
            display_diagnostics(&output.stderr)
        ),
    }
    write_sync_base(profile, &tip)?;
    println!("Synced {count} host commit(s) into the guest (now at {tip}).");
    Ok(())
}

/// Fetch the guest repository's changes since the seed base and apply them
/// to a host directory as a review-visible patch.
///
/// Seed mode only: shared-mode profiles expose the host workspace directly
/// over virtiofs, so there is nothing to collect. The guest-side diff covers
/// committed and uncommitted work relative to the `alcove-base` tag created
/// when the workspace snapshot was seeded; ignored files never cross the
/// boundary, and `.git` internals (hooks, local config) are excluded by git
/// itself, so they cannot leave the guest. The host applies the patch with
/// `git apply`, which refuses paths escaping the destination. With
/// `show_patch`, the full patch is printed before confirmation.
pub fn collect(
    profile: &ResolvedProfile,
    dest: Option<&Path>,
    check_only: bool,
    show_patch: bool,
    yes: bool,
) -> Result<()> {
    require_seed_profile(profile, "collect")?;
    let dest = match dest {
        Some(path) => fs::canonicalize(path)
            .with_context(|| format!("destination {} does not exist", path.display()))?,
        None => std::env::current_dir().context("resolving current directory")?,
    };
    if !dest.is_dir() {
        bail!("destination {} is not a directory", dest.display());
    }

    let repo = shell_quote(&profile.guest_workspace.to_string_lossy());
    let script = format!(
        "set -eu\ncd {repo}\ngit add -N . >/dev/null 2>&1 || true\ngit rev-parse -q --verify alcove-base >/dev/null || {{ printf 'missing alcove-base tag; run `alcove reseed`\\n' >&2\nexit 3; }}\ngit diff --binary alcove-base\n"
    );
    let output = ssh::run_output(profile, &["sh".to_string(), "-c".to_string(), script])
        .context("fetching guest diff over SSH")?;
    if !output.status.success() {
        bail!(
            "collect fetch failed: {}",
            display_diagnostics(&output.stderr)
        );
    }
    let patch = output.stdout;
    if patch.is_empty() {
        println!("No changes to collect since alcove-base.");
        return Ok(());
    }

    let stat = git_apply(&patch, &dest, &["apply", "--stat"])?;
    if !stat.status.success() {
        bail!(
            "git apply --stat failed:\n{}",
            display_diagnostics(&stat.stderr)
        );
    }
    print!("{}", sanitize_for_display(&stat.stdout));
    if show_patch {
        println!("--- full patch ---");
        print!("{}", sanitize_for_display(&patch));
        println!("--- end patch ---");
    }

    if !yes && !show_patch {
        eprintln!("hint: rerun with --patch to review the full diff before answering");
    }
    confirmed(
        yes,
        "collect",
        &format!("Apply these changes to {}?", dest.display()),
    )?;

    let check = git_apply(&patch, &dest, &["apply", "--check", "--whitespace=nowarn"])?;
    if !check.status.success() {
        bail!(
            "patch does not apply cleanly to {}:\n{}",
            dest.display(),
            display_diagnostics(&check.stderr)
        );
    }
    if check_only {
        println!(
            "Patch applies cleanly to {}; nothing written (--check).",
            dest.display()
        );
        return Ok(());
    }

    let applied = git_apply(&patch, &dest, &["apply", "--whitespace=nowarn"])?;
    if !applied.status.success() {
        bail!(
            "git apply failed for {}:\n{}",
            dest.display(),
            display_diagnostics(&applied.stderr)
        );
    }
    println!("Applied guest changes to {}.", dest.display());
    Ok(())
}

/// Confirm and run a destructive guest-snapshot reseed (seed mode).
///
/// Wipes the guest repository — the seed marker and any landed sync bundle
/// live inside its `.git` and die with it — then re-runs the seeding pipeline
/// and records a fresh sync baseline when the host workspace is a git
/// repository. Unpushed guest work is lost — callers must confirm
/// interactively or pass `--yes`.
pub fn reseed(profile: &ResolvedProfile, yes: bool) -> Result<()> {
    require_seed_profile(profile, "reseed")?;
    confirmed(
        yes,
        "reseed",
        &format!(
            "Delete the guest snapshot {} and push a fresh one from {}? Unpushed guest work is lost.",
            profile.guest_workspace.display(),
            profile.workspace.display()
        ),
    )?;
    let repo_q = shell_quote(&profile.guest_workspace.to_string_lossy());
    let output = ssh::run_output(
        profile,
        &[
            "sh".to_string(),
            "-c".to_string(),
            format!("rm -rf {repo_q}"),
        ],
    )
    .context("wiping guest snapshot")?;
    if !output.status.success() {
        bail!("guest wipe failed: {}", display_diagnostics(&output.stderr));
    }
    tracing::info!(
        "reseeding guest workspace {}",
        profile.guest_workspace.display()
    );
    push_workspace(profile)?;
    finish_seed(profile)?;
    println!(
        "Reseeded guest workspace from {}.",
        profile.workspace.display()
    );
    Ok(())
}

/// Render untrusted patch/stat bytes for terminal display, escaping control
/// characters so a hostile guest cannot rewrite, conceal, or obscure the
/// review output (ESC sequences, CR overwrites, OSC payloads). Only `\n` and
/// `\t` survive verbatim; consumers that feed raw bytes onward (e.g.
/// `git apply`) must not use this rendering.
pub(crate) fn sanitize_for_display(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = u32::from(ch);
        match ch {
            '\n' | '\t' => out.push(ch),
            _ if code < 0x20 || code == 0x7f => {
                out.push_str(&format!("\\x{code:02x}"));
            }
            _ if (0x80..=0x9f).contains(&code) => {
                out.push_str(&format!("\\u{code:04x}"));
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Render diagnostic bytes for display (guest command stderr, host git
/// messages quoting guest-authored paths): sanitized and trimmed.
fn display_diagnostics(raw: &[u8]) -> String {
    sanitize_for_display(raw).trim().to_string()
}

/// Pump `reader` through [`sanitize_for_display`] onto stdout until EOF on a
/// detached thread. Used for streaming guest-controlled log output (console
/// tails). Escape sequences split across chunk boundaries render as separate
/// escapes — cosmetic only; no raw control byte ever reaches the terminal.
pub(crate) fn spawn_sanitized_pump<R: Read + Send + 'static>(mut reader: R) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let stdout = io::stdout();
        let mut sink = stdout.lock();
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            let _ = sink.write_all(sanitize_for_display(&buf[..n]).as_bytes());
            let _ = sink.flush();
        }
    });
}

fn git_apply(patch: &[u8], dest: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git apply")?;
    child
        .stdin
        .take()
        .context("opening git apply stdin")?
        .write_all(patch)
        .context("writing patch to git apply")?;
    child.wait_with_output().context("waiting for git apply")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const SEED_CONFIG: &str = "[profiles.s]\nworkspace_mode = \"seed\"\nworkspace = \"~/projects/demo\"\nguest_user = \"alice\"\nguest_uid = 1000\n";

    fn resolved_for(contents: &str) -> ResolvedProfile {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "private").unwrap();
        fs::write(home.join(".ssh/id_ed25519.pub"), "public").unwrap();
        let paths = crate::paths::Paths {
            home: home.clone(),
            config_dir: home.join(".config/alcove"),
            data_dir: home.join(".local/share/alcove"),
            runtime_dir: home.join(".run"),
            systemd_user_dir: home.join(".config/systemd/user"),
        };
        let config = Config::parse(contents).unwrap();
        let (name, profile) = config.select(None).unwrap();
        let resolved = ResolvedProfile::new(name, profile, &paths).unwrap();
        std::mem::forget(dir);
        resolved
    }

    /// Run git in `dir` with a fixed commit identity so tests never depend on
    /// global git config.
    fn git_at(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap()
    }

    #[test]
    fn sync_and_reseed_require_seed_mode() {
        let profile = resolved_for(
            "[profiles.dev]\nworkspace_mode = \"shared\"\nworkspace = \"~/projects/demo\"\n",
        );
        assert!(
            sync_host_commits(&profile)
                .unwrap_err()
                .to_string()
                .contains("seed")
        );
        assert!(
            reseed(&profile, true)
                .unwrap_err()
                .to_string()
                .contains("seed")
        );
    }

    #[test]
    fn sync_baseline_tracks_git_history() {
        let profile = resolved_for(SEED_CONFIG);
        fs::create_dir_all(&profile.workspace).unwrap();

        // Not a git repository: no baseline is recorded, stale ones cleared.
        write_sync_base(&profile, "deadbeef").unwrap();
        record_sync_base(&profile).unwrap();
        assert!(read_sync_base(&profile).unwrap().is_none());

        assert!(git_at(&profile.workspace, &["init", "-q"]).status.success());
        fs::write(profile.workspace.join("f.txt"), "one\n").unwrap();
        assert!(
            git_at(&profile.workspace, &["add", "f.txt"])
                .status
                .success()
        );
        let commit = git_at(&profile.workspace, &["commit", "-qm", "c1"]);
        assert!(
            commit.status.success(),
            "{}",
            String::from_utf8_lossy(&commit.stderr)
        );

        record_sync_base(&profile).unwrap();
        let head =
            String::from_utf8_lossy(&git_at(&profile.workspace, &["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string();
        assert_eq!(
            read_sync_base(&profile).unwrap().as_deref(),
            Some(head.as_str())
        );
    }

    #[test]
    fn render_sync_script_is_ff_only_and_reports_divergence() {
        let profile = resolved_for(SEED_CONFIG);
        let script = render_sync_fetch_script(&profile);
        assert!(script.contains("cd '/home/alice/demo'"));
        assert!(script.contains("+HEAD:refs/alcove/incoming"));
        assert!(script.contains("git merge --ff-only refs/alcove/incoming"));
        assert!(script.contains("rev-list --left-right --count"));
        assert!(script.contains("exit 2"));
        assert!(script.contains("'/home/alice/demo/.git/alcove-sync.bundle'"));
    }

    #[test]
    fn seed_script_marks_snapshot_as_base() {
        let profile = resolved_for(SEED_CONFIG);
        let script = render_seed_script(&profile);
        assert!(script.contains("cd '/home/alice/demo'"));
        assert!(script.contains("git init -q -b main"));
        assert!(script.contains("commit -qm \"alcove seed base\""));
        assert!(script.contains("--allow-empty"));
        assert!(script.contains("tag -f alcove-base HEAD"));
        assert!(script.contains(".git/alcove-seeded"));
    }

    #[test]
    fn build_bundle_streams_a_named_ref_bundle() {
        // Regression: ranges ending in a bare object ID make git refuse the
        // bundle ("Refusing to create empty bundle"), breaking every non-empty
        // sync. The right side must be the named HEAD.
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("f.txt"), "one\n").unwrap();
        assert!(
            git_at(dir.path(), &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(git_at(dir.path(), &["add", "f.txt"]).status.success());
        assert!(
            git_at(dir.path(), &["commit", "-qm", "c1"])
                .status
                .success()
        );
        let base = String::from_utf8_lossy(&git_at(dir.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        fs::write(dir.path().join("f.txt"), "two\n").unwrap();
        assert!(git_at(dir.path(), &["add", "f.txt"]).status.success());
        assert!(
            git_at(dir.path(), &["commit", "-qm", "c2"])
                .status
                .success()
        );

        let bundle = build_bundle(dir.path(), &base).unwrap();
        let header = String::from_utf8_lossy(&bundle[..usize::min(64, bundle.len())]);
        assert!(header.starts_with("# v2 git bundle\n"), "got: {header}");
    }

    #[test]
    fn workspace_dirty_counts_tracked_and_untracked_but_not_ignored() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!workspace_dirty(dir.path()).unwrap());
        fs::write(dir.path().join("f.txt"), "one\n").unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        assert!(git_at(dir.path(), &["init", "-q"]).status.success());
        assert!(
            git_at(dir.path(), &["add", "f.txt", ".gitignore"])
                .status
                .success()
        );
        assert!(
            git_at(dir.path(), &["commit", "-qm", "c1"])
                .status
                .success()
        );
        assert!(!workspace_dirty(dir.path()).unwrap());

        // Ignored files are skipped by the seed script's `git add -A` and
        // never enter the base commit: not dirty.
        fs::write(dir.path().join("ignored.txt"), "x").unwrap();
        assert!(!workspace_dirty(dir.path()).unwrap());

        // Non-ignored untracked files are committed into the guest base, so
        // they must disable sync (otherwise the base diverges from the host).
        fs::write(dir.path().join("noise.txt"), "x").unwrap();
        assert!(workspace_dirty(dir.path()).unwrap());
        fs::remove_file(dir.path().join("noise.txt")).unwrap();

        fs::write(dir.path().join("f.txt"), "changed\n").unwrap();
        assert!(workspace_dirty(dir.path()).unwrap());
    }

    #[test]
    fn display_diagnostics_sanitizes_and_trims() {
        assert_eq!(
            display_diagnostics(b"fatal: bad \x1b[31mref\x1b[0m\n\n"),
            "fatal: bad \\x1b[31mref\\x1b[0m"
        );
    }

    #[test]
    fn git_apply_modifies_destination_files() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "old\n").unwrap();
        let patch =
            b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let output = git_apply(patch, dir.path(), &["apply", "--whitespace=nowarn"]).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "new\n"
        );
    }

    #[test]
    fn display_sanitizer_escapes_control_characters() {
        // Build the input from a str so U+009B is valid UTF-8 and actually
        // exercises the C1 branch; a lone 0x9b byte would lossily decode to
        // U+FFFD instead.
        let raw = "a\x1b[2Jb\r\nc\x07\tok\n\u{009b}".as_bytes();
        let clean = sanitize_for_display(raw);
        assert_eq!(clean, "a\\x1b[2Jb\\x0d\nc\\x07\tok\n\\u009b");
        assert!(
            !clean
                .chars()
                .any(|c| u32::from(c) < 0x20 && c != '\n' && c != '\t'),
            "raw control characters survived: {clean:?}"
        );
        // Invalid UTF-8 decodes to visible replacement chars, never raw bytes.
        assert_eq!(sanitize_for_display(&[0x9b]), "\u{fffd}");
    }

    #[test]
    fn git_apply_rejects_paths_escaping_destination() {
        let dir = tempfile::TempDir::new().unwrap();
        let escape_target = dir
            .path()
            .parent()
            .unwrap()
            .join("alcove-collect-escape-check.txt");
        let _ = fs::remove_file(&escape_target);
        let patch = b"diff --git a/../../alcove-collect-escape-check.txt b/../../alcove-collect-escape-check.txt\nnew file mode 100644\n--- /dev/null\n+++ b/../../alcove-collect-escape-check.txt\n@@ -0,0 +1 @@\n+x\n";
        let output = git_apply(patch, dir.path(), &["apply"]).unwrap();
        assert!(!output.status.success());
        assert!(!escape_target.exists());
    }
}
