//! Endpoint key files.
//!
//! A key file is the raw 32-byte Ed25519 secret. New files are created with mode 0600; created
//! parent directories get 0700. The connector's key may be created on first use. The controller
//! helper's connect mode requires an existing key without group or other permission bits.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use iroh::SecretKey;

/// Load a key, creating it on first use. An existing key with group or other permission bits is
/// refused rather than silently used.
pub fn load_or_create(path: &Path) -> Result<SecretKey> {
    match fs::metadata(path) {
        Ok(_) => load_existing_strict(path),
        Err(error) if error.kind() == ErrorKind::NotFound => create(path),
        Err(error) => Err(error).with_context(|| format!("stat key {}", path.display())),
    }
}

/// Load an existing key without creating one, and require mode 0600-style permissions.
pub fn load_existing_strict(path: &Path) -> Result<SecretKey> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            bail!(
                "key {} does not exist; run `fleet-connector id` to create it",
                path.display()
            );
        }
        Err(error) => {
            return Err(error).with_context(|| format!("stat key {}", path.display()));
        }
    };
    if !metadata.is_file() {
        bail!("key {} is not a regular file", path.display());
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "key {} has group or other permission bits ({mode:04o}); run chmod 600 {}",
            path.display(),
            path.display()
        );
    }
    read(path)
}

fn read(path: &Path) -> Result<SecretKey> {
    let bytes = fs::read(path).with_context(|| format!("read key {}", path.display()))?;
    parse(path, &bytes)
}

fn parse(path: &Path, bytes: &[u8]) -> Result<SecretKey> {
    let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
        anyhow::anyhow!(
            "key {} must contain exactly 32 raw bytes, found {}",
            path.display(),
            bytes.len()
        )
    })?;
    Ok(SecretKey::from_bytes(&bytes))
}

fn create(path: &Path) -> Result<SecretKey> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create key directory {}", parent.display()))?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("restrict key directory {}", parent.display()))?;
        }
    }

    let key = SecretKey::generate();
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(&key.to_bytes())
                .with_context(|| format!("write key {}", path.display()))?;
            file.sync_all()
                .with_context(|| format!("sync key {}", path.display()))?;
            // `mode` on open is filtered through the umask; make the contract explicit.
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restrict key {}", path.display()))?;
            Ok(key)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => load_existing_strict(path),
        Err(error) => Err(error).with_context(|| format!("create key {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_a_private_raw_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("connector.key");
        let key = load_or_create(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), key.to_bytes());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn reload_is_stable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connector.key");
        let first = load_or_create(&path).unwrap();
        let second = load_or_create(&path).unwrap();
        assert_eq!(first.public(), second.public());
    }

    #[test]
    fn strict_load_rejects_group_or_other_bits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("helper.key");
        load_or_create(&path).unwrap();
        assert!(load_existing_strict(&path).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let error = load_existing_strict(&path).unwrap_err();
        assert!(error.to_string().contains("permission"), "{error}");
    }

    #[test]
    fn load_or_create_refuses_a_loose_existing_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connector.key");
        load_or_create(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = load_or_create(&path).unwrap_err();
        assert!(error.to_string().contains("permission"), "{error}");
    }

    #[test]
    fn strict_load_never_creates_a_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("absent.key");
        let error = load_existing_strict(&path).unwrap_err();
        assert!(error.to_string().contains("does not exist"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn reject_wrong_length() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("short.key");
        fs::write(&path, b"short").unwrap();
        assert!(load_or_create(&path).is_err());
    }
}
