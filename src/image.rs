use crate::config::ResolvedProfile;
use crate::state::{sibling_temp_path, sync_parent_dir, write_atomic};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Ensure the shared base image exists and matches its pinned SHA-256.
pub fn ensure_base_image(profile: &ResolvedProfile) -> Result<()> {
    let path = &profile.base_image_path;
    if path.is_file() {
        verify_sha256(path, &profile.base_image_sha256)?;
        return Ok(());
    }

    let parent = path
        .parent()
        .with_context(|| format!("base image path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let tmp_path = sibling_temp_path(path)?;
    let result = (|| -> Result<()> {
        // Pre-create the download target with its final private mode so curl
        // never creates it briefly world-readable.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("creating {}", tmp_path.display()))?;
        let output = Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
            ])
            .arg("--output")
            .arg(&tmp_path)
            .arg(&profile.base_image_url)
            .output()
            .context("running curl to download base image")?;
        if !output.status.success() {
            bail!(
                "curl failed downloading {}: {}",
                profile.base_image_url,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let file = OpenOptions::new()
            .write(true)
            .open(&tmp_path)
            .with_context(|| format!("opening {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", tmp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting mode on {}", tmp_path.display()))?;
        verify_sha256(&tmp_path, &profile.base_image_sha256)?;
        fs::rename(&tmp_path, path)
            .with_context(|| format!("moving downloaded image to {}", path.display()))?;
        sync_parent_dir(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn uses_template(template_exists: bool, disk_gib: u32) -> bool {
    template_exists && disk_gib >= crate::config::TEMPLATE_DISK_GIB
}

/// Create a per-profile qcow2 overlay backed by the shared base image, or by
/// the profile's local template when one has been built.
pub fn ensure_overlay(profile: &ResolvedProfile) -> Result<()> {
    let backing = if uses_template(profile.template_path.is_file(), profile.disk_gib) {
        &profile.template_path
    } else {
        &profile.base_image_path
    };
    ensure_overlay_backed(profile, backing)
}

/// Create a per-profile qcow2 overlay backed by `backing`.
pub fn ensure_overlay_backed(profile: &ResolvedProfile, backing: &Path) -> Result<()> {
    if profile.disk_path.is_file() {
        return Ok(());
    }
    let parent = profile
        .disk_path
        .parent()
        .with_context(|| format!("disk path has no parent: {}", profile.disk_path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let backing = backing.display().to_string();
    let disk = profile.disk_path.display().to_string();
    let size = format!("{}G", profile.disk_gib);
    let output = Command::new(&profile.qemu_img_binary)
        .args(["create", "-f", "qcow2", "-F", "qcow2", "-b", &backing])
        .arg(&disk)
        .arg(&size)
        .output()
        .with_context(|| format!("running {}", profile.qemu_img_binary))?;
    if !output.status.success() {
        bail!(
            "{} create failed for {}: {}",
            profile.qemu_img_binary,
            profile.disk_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // Ensure the just-created overlay is private to the user.
    let _ = fs::set_permissions(&profile.disk_path, fs::Permissions::from_mode(0o600));
    sync_parent_dir(&profile.disk_path)?;
    Ok(())
}

pub fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        bail!(
            "SHA-256 mismatch for {}: expected {expected}, got {actual}",
            path.display()
        );
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut encoded, "{byte:02x}");
    }
    Ok(encoded)
}

/// Return the backing file recorded for a qcow2 image, if any.
pub fn backing_file(path: &Path, qemu_img: &str) -> Result<Option<PathBuf>> {
    let output = Command::new(qemu_img)
        .args(["info", "--output=json"])
        .arg(path)
        .output()
        .with_context(|| format!("running {qemu_img} info"))?;
    if !output.status.success() {
        bail!(
            "cannot inspect image {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("parsing {qemu_img} info output"))?;
    Ok(info
        .get("backing-filename")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from))
}

/// Write a small file to the state directory with restrictive permissions.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    write_atomic(path, contents, Some(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn verifies_sha256_case_insensitively() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("blob");
        fs::write(&path, b"hello").unwrap();
        let digest = sha256_file(&path).unwrap();
        assert_eq!(
            digest,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        verify_sha256(&path, &digest.to_uppercase()).unwrap();
        assert!(verify_sha256(&path, "deadbeef").is_err());
    }

    #[test]
    fn write_private_sets_mode() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/file");
        write_private(&path, b"secret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn template_requires_minimum_disk_size() {
        assert!(uses_template(true, crate::config::TEMPLATE_DISK_GIB));
        assert!(!uses_template(true, crate::config::TEMPLATE_DISK_GIB - 1));
        assert!(!uses_template(false, crate::config::TEMPLATE_DISK_GIB));
    }

    #[test]
    fn reads_backing_file_from_qemu_img_json() {
        let dir = TempDir::new().unwrap();
        let fake = dir.path().join("qemu-img");
        fs::write(
            &fake,
            "#!/bin/sh\nprintf '{\"backing-filename\":\"/images/template.qcow2\"}\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let disk = dir.path().join("disk.qcow2");
        fs::write(&disk, b"placeholder").unwrap();
        let backing = backing_file(&disk, fake.to_str().unwrap()).unwrap();
        assert_eq!(backing, Some(PathBuf::from("/images/template.qcow2")));
    }
}
