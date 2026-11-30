//! Per-replica stat cache for cheap drift verification.
//!
//! At apply time the agent records `{ino, size, mtime_ns, ctime_ns}` (and the link target for a
//! symlink) for every managed non-directory entry. Verification is then O(managed paths) of
//! `lstat` calls and never hashes file content. Directories are not recorded: their mtime changes
//! whenever a child is created or removed.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::Manifest;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub ino: u64,
    pub size: u64,
    #[serde(rename = "mtimeNs")]
    pub mtime_ns: i64,
    #[serde(rename = "ctimeNs")]
    pub ctime_ns: i64,
    #[serde(default)]
    pub link: Option<String>,
    /// The managed path was absent when the baseline was captured. It is drift, not a baseline.
    #[serde(default)]
    pub missing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatCache {
    #[serde(default)]
    pub generation: u64,
    #[serde(rename = "manifestDigest", default)]
    pub manifest_digest: String,
    #[serde(default)]
    pub entries: Vec<StatEntry>,
}

impl StatCache {
    /// Whether this cache describes the given committed generation.
    pub fn describes(&self, generation: u64, manifest_digest: &str) -> bool {
        self.generation == generation && self.manifest_digest == manifest_digest
    }
}

pub fn mtime_ns(metadata: &fs::Metadata) -> i64 {
    (metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128) as i64
}

pub fn ctime_ns(metadata: &fs::Metadata) -> i64 {
    (metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128) as i64
}

/// Record every managed non-directory entry. Directories are intentionally absent.
pub fn capture(
    root: &Path,
    generation: u64,
    manifest_digest: &str,
    manifest: &Manifest,
) -> Result<StatCache, String> {
    let mut entries = Vec::new();
    for entry in &manifest.entries {
        if entry.is_dir() {
            continue;
        }
        let path = root.join(&entry.path);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                entries.push(StatEntry {
                    path: entry.path.clone(),
                    kind: "missing".into(),
                    ino: 0,
                    size: 0,
                    mtime_ns: 0,
                    ctime_ns: 0,
                    link: None,
                    missing: true,
                });
                continue;
            }
            Err(error) => return Err(format!("cannot stat {}: {error}", entry.path)),
        };
        if metadata.file_type().is_symlink() {
            let link = fs::read_link(&path)
                .map_err(|error| format!("cannot read link {}: {error}", entry.path))?;
            entries.push(StatEntry {
                path: entry.path.clone(),
                kind: "symlink".into(),
                ino: metadata.ino(),
                size: metadata.len(),
                mtime_ns: mtime_ns(&metadata),
                ctime_ns: ctime_ns(&metadata),
                link: Some(link.to_string_lossy().to_string()),
                missing: false,
            });
        } else {
            entries.push(StatEntry {
                path: entry.path.clone(),
                kind: if metadata.is_file() {
                    "file".into()
                } else {
                    "other".into()
                },
                ino: metadata.ino(),
                size: metadata.len(),
                mtime_ns: mtime_ns(&metadata),
                ctime_ns: ctime_ns(&metadata),
                link: None,
                missing: false,
            });
        }
    }
    Ok(StatCache {
        generation,
        manifest_digest: manifest_digest.to_string(),
        entries,
    })
}

pub fn read(path: &Path) -> Option<StatCache> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write(path: &Path, cache: &StatCache) -> Result<(), String> {
    crate::workspace::write_json_atomic(path, cache)
}

/// Return every managed path whose current stat differs from the cache. Directories are checked
/// for existence and type only. A cache entry for a path that is not in the manifest is ignored.
pub fn mismatches(
    root: &Path,
    manifest: &Manifest,
    cache: &StatCache,
) -> Result<Vec<String>, String> {
    let cached: HashMap<&str, &StatEntry> = cache
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut drift = Vec::new();
    for entry in &manifest.entries {
        if cached
            .get(entry.path.as_str())
            .map(|previous| previous.missing)
            .unwrap_or(false)
        {
            drift.push(entry.path.clone());
            continue;
        }
        let target = root.join(&entry.path);
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(_) => {
                drift.push(entry.path.clone());
                continue;
            }
        };
        if entry.is_dir() {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                drift.push(entry.path.clone());
            }
            continue;
        }
        let Some(previous) = cached.get(entry.path.as_str()) else {
            drift.push(entry.path.clone());
            continue;
        };
        if entry.is_symlink() {
            if !metadata.file_type().is_symlink() {
                drift.push(entry.path.clone());
                continue;
            }
            let Ok(link) = fs::read_link(&target) else {
                drift.push(entry.path.clone());
                continue;
            };
            let link = link.to_string_lossy().to_string();
            if previous.kind != "symlink"
                || previous.link.as_deref() != Some(link.as_str())
                || entry.link.as_deref() != Some(link.as_str())
            {
                drift.push(entry.path.clone());
            }
            continue;
        }
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            drift.push(entry.path.clone());
            continue;
        }
        if previous.kind != "file"
            || previous.ino != metadata.ino()
            || previous.size != metadata.len()
            || previous.mtime_ns != mtime_ns(&metadata)
            || previous.ctime_ns != ctime_ns(&metadata)
        {
            drift.push(entry.path.clone());
        }
    }
    Ok(drift)
}

/// Identity mode: permission bits only. Setuid, setgid and sticky are outside the identity, so a
/// replica file that gained one of those bits is not drift and never costs a rewrite.
fn expected_mode(mode: &str) -> u32 {
    u32::from_str_radix(mode, 8).unwrap_or(0) & 0o777
}

fn file_digest(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Compare a managed tree against the committed manifest without a trusted stat baseline. This is
/// used when a cache is missing or belongs to another generation: missing paths, wrong types,
/// symlink targets, sizes and modes are drift. When `hash_contents` is true, regular files are also
/// hashed against the manifest digest, which is the only way to detect a same-size rewrite without
/// a stat history. The normal trusted-cache path never hashes.
pub fn manifest_mismatches(
    root: &Path,
    manifest: &Manifest,
    hash_contents: bool,
) -> Result<Vec<String>, String> {
    let mut drift = Vec::new();
    for entry in &manifest.entries {
        let target = root.join(&entry.path);
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                drift.push(entry.path.clone());
                continue;
            }
            Err(error) => return Err(format!("cannot stat {}: {error}", entry.path)),
        };
        if entry.is_dir() {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                drift.push(entry.path.clone());
            }
            continue;
        }
        if entry.is_symlink() {
            if !metadata.file_type().is_symlink() {
                drift.push(entry.path.clone());
                continue;
            }
            let link = fs::read_link(&target)
                .map_err(|error| format!("cannot read link {}: {error}", entry.path))?;
            if entry.link.as_deref() != Some(link.to_string_lossy().as_ref()) {
                drift.push(entry.path.clone());
            }
            continue;
        }
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != entry.size
            || metadata.permissions().mode() & 0o777 != expected_mode(&entry.mode)
        {
            drift.push(entry.path.clone());
            continue;
        }
        if hash_contents {
            // A legacy manifest may predate content digests. Size/type/mode still apply, but there
            // is no content identity to hash against; the next sync supplies one.
            if let Some(expected) = entry.digest.as_deref() {
                if file_digest(&target)? != expected {
                    drift.push(entry.path.clone());
                }
            }
        }
    }
    Ok(drift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};
    use std::io::Write;

    fn temp(name: &str) -> std::path::PathBuf {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-stat-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn file_entry(path: &str, content: &str) -> Entry {
        Entry {
            path: path.into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: content.len() as u64,
            mtime_ms: 0,
            digest: Some(format!("sha256:{}", sha256_hex(content.as_bytes()))),
            link: None,
        }
    }

    #[test]
    fn capture_and_verify_detects_changes() {
        let root = temp("verify");
        fs::write(root.join("a.txt"), b"one").unwrap();
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "one")]).unwrap();
        let cache = capture(&root, 1, &manifest.digest, &manifest).unwrap();
        assert_eq!(cache.entries.len(), 1);
        assert!(mismatches(&root, &manifest, &cache).unwrap().is_empty());

        // A content change with the same size still changes ctime/mtime.
        fs::write(root.join("a.txt"), b"two").unwrap();
        let drift = mismatches(&root, &manifest, &cache).unwrap();
        assert_eq!(drift, vec!["a.txt".to_string()]);

        // Deleting the file is drift too.
        fs::remove_file(root.join("a.txt")).unwrap();
        assert_eq!(
            mismatches(&root, &manifest, &cache).unwrap(),
            vec!["a.txt".to_string()]
        );
    }

    #[test]
    fn rewritten_identical_content_is_drift() {
        let root = temp("rewrite");
        let mut file = fs::File::create(root.join("a.txt")).unwrap();
        file.write_all(b"same").unwrap();
        drop(file);
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "same")]).unwrap();
        let cache = capture(&root, 1, &manifest.digest, &manifest).unwrap();
        // Rewriting the same bytes changes ctime; the stat cache is intentionally strict.
        fs::write(root.join("a.txt"), b"same").unwrap();
        assert!(!mismatches(&root, &manifest, &cache).unwrap().is_empty());
    }

    #[test]
    fn setuid_bits_are_outside_the_mode_identity() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp("special-mode");
        fs::write(root.join("a.txt"), b"x").unwrap();
        let mut expected = file_entry("a.txt", "x");
        expected.mode = "0755".into();
        let manifest = Manifest::from_entries(vec![expected]).unwrap();

        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o4755)).unwrap();
        assert!(
            manifest_mismatches(&root, &manifest, false)
                .unwrap()
                .is_empty(),
            "0o7000 bits are not drift"
        );

        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o0700)).unwrap();
        assert_eq!(
            manifest_mismatches(&root, &manifest, false).unwrap(),
            vec!["a.txt".to_string()]
        );
    }
}

#[cfg(test)]
mod missing_tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};

    fn temp(name: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "fleet-agent-stat-missing-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn file_entry(path: &str, content: &str) -> Entry {
        Entry {
            path: path.into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: content.len() as u64,
            mtime_ms: 0,
            digest: Some(format!("sha256:{}", sha256_hex(content.as_bytes()))),
            link: None,
        }
    }

    #[test]
    fn capture_records_a_missing_path_and_mismatches_reports_it() {
        let root = temp("capture");
        let manifest = Manifest::from_entries(vec![file_entry("gone.txt", "x")]).unwrap();
        let cache = capture(&root, 1, &manifest.digest, &manifest).unwrap();
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries[0].missing);
        assert_eq!(
            mismatches(&root, &manifest, &cache).unwrap(),
            vec!["gone.txt".to_string()]
        );
    }

    #[test]
    fn a_hashed_stale_baseline_detects_a_same_size_rewrite() {
        let root = temp("hash-stale");
        fs::write(root.join("a.txt"), b"GOOD").unwrap();
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "GOOD")]).unwrap();
        assert!(manifest_mismatches(&root, &manifest, true)
            .unwrap()
            .is_empty());
        fs::write(root.join("a.txt"), b"BAD!").unwrap();
        assert!(manifest_mismatches(&root, &manifest, false)
            .unwrap()
            .is_empty());
        assert_eq!(
            manifest_mismatches(&root, &manifest, true).unwrap(),
            vec!["a.txt".to_string()]
        );
    }

    #[test]
    fn a_stale_baseline_is_checked_against_the_manifest_not_blessed() {
        let root = temp("stale");
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "one")]).unwrap();
        let mut stale = capture(&root, 1, &manifest.digest, &manifest).unwrap();
        stale.generation = 0;
        stale.manifest_digest = "sha256:other".into();
        assert_eq!(
            manifest_mismatches(&root, &manifest, false).unwrap(),
            vec!["a.txt".to_string()]
        );
    }
}
