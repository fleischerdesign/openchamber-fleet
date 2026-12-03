//! Per-replica stat cache for cheap drift verification, and the object identity used by the
//! journal.
//!
//! At apply time the agent records `{ino, size, mtime_ns, ctime_ns}` (and the link target for a
//! symlink) for every managed non-directory entry. Verification is then O(managed paths) of
//! `lstat` calls and never hashes file content. Directories are not recorded: their mtime changes
//! whenever a child is created or removed.
//!
//! [`ObjectIdentity`] is a different question: it answers "is the object at this path still the
//! one the journal recorded at commit?" and is therefore deliberately narrower than the stat
//! cache. It never includes ctime, the link count, the mode or atime.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::Manifest;

/// Nanosecond birth time when the filesystem reports one. `symlink_metadata` already asks statx
/// for it, so this costs no extra syscall. `None` on a filesystem or kernel without a birth time.
pub fn birth_ns(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos() as i64)
}

/// The birth-time rule shared by object and root identity: a recorded birth time must be reported
/// again, so a current object without one fails closed; an unrecorded birth time is not checked.
pub fn birth_matches(recorded: Option<i64>, current: Option<i64>) -> bool {
    match recorded {
        Some(value) => current == Some(value),
        None => true,
    }
}

/// The identity type of a path. `other` covers FIFOs, sockets and devices; it is recorded so a
/// journal can say what was there, and it never matches anything.
pub fn object_type(metadata: &fs::Metadata) -> &'static str {
    if metadata.file_type().is_symlink() {
        "symlink"
    } else if metadata.is_dir() {
        "dir"
    } else if metadata.is_file() {
        "file"
    } else {
        "other"
    }
}

/// The object identity recorded in the journal at commit and re-checked at resume.
///
/// Regular files and symlinks carry `size` and `mtimeNs`; directories only carry the identity of
/// the directory itself because writing a child changes their size and mtime. ctime, the link
/// count, the mode and atime are never part of it: Tug's own unlink or rename of one hardlink
/// changes the ctime of the other link, and a directory's ctime changes whenever a child changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectIdentity {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub ino: u64,
    /// Birth time; absent when the filesystem does not report one.
    #[serde(default, rename = "birthNs")]
    pub birth_ns: Option<i64>,
    #[serde(default)]
    pub size: u64,
    #[serde(default, rename = "mtimeNs")]
    pub mtime_ns: i64,
}

impl ObjectIdentity {
    pub fn of(metadata: &fs::Metadata) -> Self {
        Self {
            kind: object_type(metadata).to_string(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            birth_ns: birth_ns(metadata),
            size: metadata.len(),
            mtime_ns: mtime_ns(metadata),
        }
    }

    /// Whether the current object is still the recorded one.
    ///
    /// Type, device and inode must be equal. A recorded birth time must be present and equal on
    /// the current object (fail closed when the current value is missing); an unrecorded one is
    /// not checked. For a non-directory, size and mtime must also be equal. `other` never matches,
    /// even against another `other`.
    pub fn matches(&self, current: &Self) -> bool {
        if self.kind == "other" || current.kind == "other" {
            return false;
        }
        if self.kind != current.kind || self.dev != current.dev || self.ino != current.ino {
            return false;
        }
        if !birth_matches(self.birth_ns, current.birth_ns) {
            return false;
        }
        self.kind == "dir" || (self.size == current.size && self.mtime_ns == current.mtime_ns)
    }
}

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

/// Cache layout version. A cache without this value is from 0.16.2 or earlier and is untrusted
/// once, then rebuilt. Any other value is untrusted too; never read a cache whose shape this binary
/// does not know.
pub const STAT_SCHEMA: u64 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatCache {
    /// Cache layout version; 0 for a cache written before the field existed.
    #[serde(default)]
    pub schema: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(rename = "manifestDigest", default)]
    pub manifest_digest: String,
    #[serde(default)]
    pub entries: Vec<StatEntry>,
}

impl StatCache {
    /// Whether this cache describes the given committed generation. A missing or unknown schema
    /// means the cache is not a trusted baseline; the caller re-verifies by content hash and
    /// rebuilds it.
    pub fn describes(&self, generation: u64, manifest_digest: &str) -> bool {
        self.schema == STAT_SCHEMA
            && self.generation == generation
            && self.manifest_digest == manifest_digest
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
        schema: STAT_SCHEMA,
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

/// Serialize tests that force inode reuse. Tests run in parallel, and another thread can take the
/// freed inode between the remove and the create; the fixture then fails although the filesystem
/// does reuse inodes. Test-only.
#[cfg(test)]
pub(crate) fn inode_reuse_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};
    use std::io::Write;

    fn temp(name: &str) -> std::path::PathBuf {
        let base =
            std::env::temp_dir().join(format!("tug-agent-stat-{}-{}", name, std::process::id()));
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

        let mut special_mode = None;
        for mode in [0o4755, 0o2755, 0o1755] {
            match fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(mode)) {
                Ok(()) => {
                    // Linux may accept the chmod but silently drop the requested bit. Only a bit
                    // that survives on the object exercises the mask.
                    let actual = fs::metadata(root.join("a.txt"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o7000;
                    if actual != 0 {
                        special_mode = Some(actual);
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(error) => panic!("setting mode {mode:o} failed: {error}"),
            }
        }
        let special_mode = special_mode.expect("no special permission bit can be set here");
        assert!(
            manifest_mismatches(&root, &manifest, false)
                .unwrap()
                .is_empty(),
            "0o7000 bits are not drift (set {special_mode:o})"
        );

        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o0700)).unwrap();
        assert_eq!(
            manifest_mismatches(&root, &manifest, false).unwrap(),
            vec!["a.txt".to_string()]
        );
    }

    #[test]
    fn object_identity_ignores_the_unlink_of_a_hardlink_sibling() {
        let root = temp("identity-hardlink");
        fs::write(root.join("a"), b"one").unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let recorded = ObjectIdentity::of(&fs::symlink_metadata(root.join("a")).unwrap());
        fs::remove_file(root.join("b")).unwrap();
        assert!(
            recorded.matches(&ObjectIdentity::of(
                &fs::symlink_metadata(root.join("a")).unwrap()
            )),
            "unlinking b changes a's ctime but not its identity"
        );
    }

    #[test]
    fn a_missing_recorded_birth_time_is_not_checked() {
        let root = temp("identity-no-birth");
        fs::write(root.join("a"), b"one").unwrap();
        let metadata = fs::symlink_metadata(root.join("a")).unwrap();
        let mut recorded = ObjectIdentity::of(&metadata);
        recorded.birth_ns = None;
        let current = ObjectIdentity::of(&metadata);
        assert!(
            recorded.matches(&current),
            "a filesystem without a birth time falls back to type/dev/ino/size/mtime"
        );
    }

    #[test]
    fn a_recorded_birth_time_fails_closed_when_the_current_value_is_missing() {
        let root = temp("identity-birth-closed");
        fs::write(root.join("a"), b"one").unwrap();
        let metadata = fs::symlink_metadata(root.join("a")).unwrap();
        let recorded = ObjectIdentity::of(&metadata);
        let Some(birth) = recorded.birth_ns else {
            eprintln!("skipping birth-time assertions: the filesystem reports no birth time");
            return;
        };

        let mut current = recorded.clone();
        current.birth_ns = None;
        assert!(
            !recorded.matches(&current),
            "a missing current birth time fails closed"
        );

        current.birth_ns = Some(birth + 1);
        assert!(
            !recorded.matches(&current),
            "a different birth time is a replacement"
        );

        let mut unrecorded = recorded.clone();
        unrecorded.birth_ns = None;
        let mut current_without = recorded.clone();
        current_without.birth_ns = None;
        assert!(unrecorded.matches(&current_without));
    }

    #[test]
    fn a_directory_identity_ignores_size_and_mtime_and_other_never_matches() {
        let root = temp("identity-directory");
        fs::create_dir(root.join("d")).unwrap();
        let metadata = fs::symlink_metadata(root.join("d")).unwrap();
        let recorded = ObjectIdentity::of(&metadata);
        assert_eq!(recorded.kind, "dir");
        let mut current = recorded.clone();
        current.size += 1;
        current.mtime_ns += 1;
        assert!(
            recorded.matches(&current),
            "a child write changes a directory's size and mtime but not its identity"
        );

        let mut other = ObjectIdentity::of(&metadata);
        other.kind = "other".into();
        assert!(!other.matches(&other), "other never matches anything");

        let mut file = recorded.clone();
        file.kind = "file".into();
        assert!(!recorded.matches(&file));
    }
}

#[cfg(test)]
mod missing_tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};

    fn temp(name: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "tug-agent-stat-missing-{}-{}",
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
    fn a_cache_without_the_current_schema_is_untrusted() {
        let root = temp("schema");
        fs::write(root.join("a.txt"), b"one").unwrap();
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "one")]).unwrap();
        let cache = capture(&root, 1, &manifest.digest, &manifest).unwrap();
        assert_eq!(cache.schema, STAT_SCHEMA);
        assert!(cache.describes(1, &manifest.digest));

        let mut legacy = cache.clone();
        legacy.schema = 0;
        assert!(
            !legacy.describes(1, &manifest.digest),
            "a pre-schema cache is untrusted"
        );
        let mut future = cache.clone();
        future.schema = STAT_SCHEMA + 1;
        assert!(!future.describes(1, &manifest.digest));

        // A 0.16.2 cache has no `schema` key at all; serde defaults it to 0 and it is rebuilt.
        let text = format!(
            "{{\"generation\":1,\"manifestDigest\":\"{}\",\"entries\":[]}}",
            manifest.digest
        );
        let parsed: StatCache = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.schema, 0);
        assert!(!parsed.describes(1, &manifest.digest));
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
