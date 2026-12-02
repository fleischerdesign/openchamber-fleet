//! Controller allowlist.
//!
//! One `<hex64> [label]` per line, `#` comments and blank lines. The endpoint ID is
//! canonicalized to lowercase hex. The connector re-reads the file for every accept and for every
//! revalidation; a missing, unreadable, malformed or group/other-writable file admits nobody.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use iroh::EndpointId;

#[derive(Debug, Clone, Default)]
pub struct Allowlist {
    peers: HashSet<EndpointId>,
}

impl Allowlist {
    /// Load and validate the file. Any error means "deny everyone"; callers decide whether that
    /// is fatal (`check`) or a deny-all state logged and continued (`run`).
    pub fn load(path: &Path) -> Result<Self> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                bail!("allowlist {} does not exist", path.display());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("stat allowlist {}", path.display()));
            }
        };
        if !metadata.is_file() {
            bail!("allowlist {} is not a regular file", path.display());
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "allowlist {} is group/other writable ({mode:04o}); refusing every peer",
                path.display()
            );
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read allowlist {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parse allowlist {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut peers = HashSet::new();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let id = fields.next().expect("a non-empty line has a first field");
            if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("line {}: endpoint id must be 64 hex characters", index + 1);
            }
            let peer: EndpointId = id.to_ascii_lowercase().parse().map_err(|error| {
                anyhow::anyhow!("line {}: invalid endpoint id: {error}", index + 1)
            })?;
            // `EndpointId::Display` is lowercase hex, so parsing canonicalizes the spelling.
            peers.insert(peer);
        }
        Ok(Allowlist { peers })
    }

    pub fn contains(&self, peer: &EndpointId) -> bool {
        self.peers.contains(peer)
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn id(n: u8) -> EndpointId {
        // Deterministic 32-byte secret; every byte pattern is a valid Ed25519 key here.
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn comments_labels_and_blank_lines() {
        let peer = id(7);
        let text = format!(
            "# controller keys\n\n  {}  workstation  \n{} other\n",
            peer,
            peer.to_string().to_uppercase()
        );
        let allow = Allowlist::parse(&text).unwrap();
        assert!(allow.contains(&peer));
        assert_eq!(allow.peers.len(), 1, "duplicates collapse");
    }

    #[test]
    fn canonicalizes_uppercase_hex() {
        let peer = id(9);
        let upper = peer.to_string().to_uppercase();
        let allow = Allowlist::parse(&upper).unwrap();
        assert!(allow.contains(&peer));
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(Allowlist::parse("not-a-key").is_err());
        assert!(Allowlist::parse("abc").is_err());
        assert!(Allowlist::parse(&format!("{}x label", id(1))).is_err());
    }

    #[test]
    fn empty_file_admits_nobody() {
        assert!(Allowlist::parse("").unwrap().is_empty());
        assert!(Allowlist::parse("# only a comment\n").unwrap().is_empty());
    }

    #[test]
    fn missing_file_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        assert!(Allowlist::load(&directory.path().join("absent")).is_err());
    }

    #[test]
    fn group_or_other_writable_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("allowlist");
        std::fs::write(&path, format!("{}\n", id(2))).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            Allowlist::load(&path).is_ok(),
            "0644 is readable, not writable"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let error = Allowlist::load(&path).unwrap_err();
        assert!(error.to_string().contains("writable"), "{error}");
    }
}
