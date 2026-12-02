//! Reading the files that decide who may connect.
//!
//! The allowlist, the connector configuration and the agent executable are checked and read from
//! the same open file. A path swap between a `stat` and a later `read` would otherwise let a local
//! writer substitute a file after the check. Symlinks are followed (NixOS `/etc` and store paths
//! rely on it); the checks apply to the target.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context as _, Result, bail};

/// Read at most `max_bytes` from a regular file that neither group nor others may modify and that
/// is owned by root or the current user.
pub fn read_trusted_file(path: &Path, what: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let mut file = File::open(path).with_context(|| format!("open {what} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("stat {what} {}", path.display()))?;
    require_trusted_metadata(path, what, &metadata)?;

    let mut data = Vec::new();
    file.by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("read {what} {}", path.display()))?;
    if data.len() as u64 > max_bytes {
        bail!("{what} {} is larger than {max_bytes} bytes", path.display());
    }
    Ok(data)
}

/// Check an executable the connector is configured to spawn.
pub fn require_trusted_executable(path: &Path) -> Result<()> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("stat agent executable {}", path.display()))?;
    require_trusted_metadata(path, "agent executable", &metadata)?;
    if metadata.permissions().mode() & 0o111 == 0 {
        bail!("agent path {} is not executable", path.display());
    }
    Ok(())
}

fn require_trusted_metadata(path: &Path, what: &str, metadata: &std::fs::Metadata) -> Result<()> {
    if !metadata.is_file() {
        bail!("{what} {} is not a regular file", path.display());
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o022 != 0 {
        bail!(
            "{what} {} is group/other writable ({mode:04o}); refusing it",
            path.display()
        );
    }
    let owner = metadata.uid();
    let effective = unsafe { libc::geteuid() };
    if owner != 0 && owner != effective {
        bail!(
            "{what} {} is owned by uid {owner}, not root or uid {effective}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn accepts_a_private_file_and_rejects_loose_modes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("allowlist");
        std::fs::write(&path, b"peer\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_trusted_file(&path, "allowlist", 1024).unwrap(),
            b"peer\n".to_vec()
        );

        for mode in [0o666, 0o646, 0o664] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let error = read_trusted_file(&path, "allowlist", 1024).unwrap_err();
            assert!(
                error.to_string().contains("writable"),
                "{mode:04o}: {error}"
            );
        }
    }

    #[test]
    fn rejects_a_missing_file_and_an_oversized_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("allowlist");
        assert!(read_trusted_file(&path, "allowlist", 1024).is_err());

        std::fs::write(&path, vec![b'x'; 2048]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = read_trusted_file(&path, "allowlist", 1024).unwrap_err();
        assert!(error.to_string().contains("larger"), "{error}");
    }
}
