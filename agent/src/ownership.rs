//! Ownership classification and the canonical foreign-path digest.
//!
//! A path is managed when its byte-exact relative path is in the previous committed manifest or in
//! the desired manifest. Inodes are never used to decide ownership: a recycled inode, a rename or
//! a hardlink must not turn a foreign path into a managed one. A recorded `(dev, ino)` is only a
//! time-of-check/time-of-use guard for a planned delete.
//!
//! An adopted replica owns the paths in its previous manifest plus paths that do not exist. Any
//! other existing, non-excluded path is foreign and needs a durable grant. A created replica owns
//! the whole non-excluded area, so its foreign paths are swept without a grant; the one exception
//! on every origin is an exclusion that was removed while an existing path sits under it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{CompiledPolicy, Entry, Manifest, Policy};
use crate::probe::{self, FsProbe};
use crate::workspace::{AppliedPolicy, Origin};

/// A scan failure. Most are I/O; an entry that cannot be represented in a manifest is
/// `UNSUPPORTED_METADATA` with its path and reason.
#[derive(Debug)]
pub enum ScanError {
    Io(String),
    Unsupported { path: String, reason: &'static str },
}

impl ScanError {
    fn io(error: impl std::fmt::Display) -> Self {
        Self::Io(error.to_string())
    }

    fn unsupported(path: impl Into<String>, reason: &'static str) -> Self {
        Self::Unsupported {
            path: path.into(),
            reason,
        }
    }
}

/// One path a plan would remove or overwrite. `docs` call this the ownership set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// `delete` for a foreign path that disappears, `overwrite` for an existing path the new
    /// manifest writes.
    pub action: String,
    /// Identity observed while planning. It guards the delete against a path replaced by another
    /// process after the plan; it is not an ownership key.
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedEntry {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct OwnershipScan {
    /// Sorted by the byte order of `path`.
    pub entries: Vec<OwnershipEntry>,
    pub digest: String,
    /// At least one entry needs a grant.
    pub required: bool,
    /// Paths that are deliberately kept (a mount point) and must be reported.
    pub retained: Vec<RetainedEntry>,
}

/// Canonical digest: SHA-256 over `action\0type\0path\n`, sorted by path bytes.
pub fn digest(entries: &[OwnershipEntry]) -> String {
    let mut sorted: Vec<&OwnershipEntry> = entries.iter().collect();
    sorted.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let mut hasher = Sha256::new();
    for entry in sorted {
        hasher.update(entry.action.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.kind.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.path.as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub struct ScanInput<'a> {
    pub root: &'a Path,
    pub previous: &'a Manifest,
    pub desired: &'a Manifest,
    pub policy: &'a CompiledPolicy,
    pub origin: Origin,
    pub previous_policy: Option<&'a AppliedPolicy>,
    pub previous_policy_digest: Option<&'a str>,
    pub current_policy_digest: &'a str,
    pub probe: &'a FsProbe,
}

/// Classify the disk against the previous and desired manifests.
pub fn scan(input: &ScanInput<'_>) -> Result<OwnershipScan, ScanError> {
    let previous_compiled = match input.previous_policy {
        Some(policy) => Some(
            Policy {
                excludes: policy.excludes.clone(),
                preserve: policy.preserve.clone(),
                delete_managed: policy.delete_managed,
            }
            .compile()
            .map_err(ScanError::io)?,
        ),
        None => None,
    };

    let previous_paths: HashSet<&str> = input
        .previous
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let desired_by_path: HashMap<&str, &Entry> = input
        .desired
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut managed_paths = previous_paths.clone();
    managed_paths.extend(desired_by_path.keys().copied());

    // Names per logical directory, for alias detection. A disk name that folds to a managed
    // sibling is the same entry on this filesystem and is never deleted.
    let mut managed_names: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for path in &managed_paths {
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", *path),
        };
        managed_names.entry(parent).or_default().push((name, *path));
    }
    // A managed path implies its parent directories even when the manifest omits a directory
    // entry. They take part in alias detection only, so a folded parent spelling is never treated
    // as a foreign directory holding managed content.
    let mut implied_directories: HashSet<&str> = HashSet::new();
    for path in &managed_paths {
        let mut prefix = *path;
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            implied_directories.insert(parent);
            prefix = parent;
        }
    }
    for directory in implied_directories {
        if managed_paths.contains(directory) {
            continue;
        }
        let (parent, name) = directory.rsplit_once('/').unwrap_or(("", directory));
        managed_names
            .entry(parent)
            .or_default()
            .push((name, directory));
    }

    let root_metadata = fs::metadata(input.root)
        .map_err(|error| ScanError::io(format!("cannot stat the replica root: {error}")))?;
    let root_dev = root_metadata.dev();
    let mut entries = Vec::new();
    let mut required = false;
    let mut retained = Vec::new();

    walk(
        input,
        input.root,
        "",
        root_dev,
        &previous_paths,
        &desired_by_path,
        &managed_paths,
        &managed_names,
        previous_compiled.as_ref(),
        &mut entries,
        &mut required,
        &mut retained,
    )?;

    entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let digest = digest(&entries);
    Ok(OwnershipScan {
        entries,
        digest,
        required,
        retained,
    })
}

/// Walk one directory. `disk_dir` is where the entries are read; `logical_dir` is the manifest
/// prefix they are compared under. The two differ for an alias of a managed directory, where a
/// disk spelling such as `dir` maps to the managed prefix `Dir`.
///
/// Returns whether any content below this directory stays (excluded, preserved, aliased, mounted,
/// managed and still desired, or kept by its own retained descendant). A parent directory can be
/// removed only when this is false.
#[allow(clippy::too_many_arguments)]
fn walk(
    input: &ScanInput<'_>,
    disk_dir: &Path,
    logical_dir: &str,
    root_dev: u64,
    previous_paths: &HashSet<&str>,
    desired_by_path: &HashMap<&str, &Entry>,
    managed_paths: &HashSet<&str>,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    previous_policy: Option<&CompiledPolicy>,
    entries: &mut Vec<OwnershipEntry>,
    required: &mut bool,
    retained: &mut Vec<RetainedEntry>,
) -> Result<bool, ScanError> {
    #[cfg(test)]
    SWEEP_READ_DIRS.with(|count| count.set(count.get() + 1));
    let mut children: Vec<_> = fs::read_dir(disk_dir)
        .map_err(|error| ScanError::io(format!("cannot read {}: {error}", disk_dir.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(ScanError::io)?;
    children.sort_by_key(|entry| entry.file_name());

    let mut retained_below = false;
    for child in children {
        let name = child.file_name();
        if let Some(name) = name.to_str() {
            if name.starts_with(".fleet-probe-") {
                continue;
            }
        }
        let relative = match name.to_str() {
            Some(name) if logical_dir.is_empty() => name.to_string(),
            Some(name) => format!("{logical_dir}/{name}"),
            None => {
                // A name outside UTF-8 cannot be represented in a manifest. Refuse loudly instead
                // of silently keeping or deleting it.
                let lossy = String::from_utf8_lossy(name.as_bytes());
                let path = if logical_dir.is_empty() {
                    lossy.into_owned()
                } else {
                    format!("{logical_dir}/{lossy}")
                };
                return Err(ScanError::unsupported(path, "non-utf8"));
            }
        };
        let target = child.path();
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(ScanError::io(error)),
        };
        let kind = entry_type(&metadata);
        let is_dir = metadata.is_dir() && !metadata.file_type().is_symlink();
        let excluded = input.policy.is_excluded(&relative, is_dir)
            || input.policy.is_preserved(&relative, is_dir);
        if excluded {
            // Never delete and never enter an excluded or preserved subtree. It keeps its parent.
            retained_below = true;
            continue;
        }
        if kind == "other" {
            // A FIFO, socket, device or similar cannot be represented in a manifest. Refuse
            // loudly rather than deleting it as foreign.
            return Err(ScanError::unsupported(relative, "special-file"));
        }
        let child_retains = if managed_paths.contains(relative.as_str()) {
            walk_managed(
                input,
                &target,
                &relative,
                root_dev,
                previous_paths,
                desired_by_path,
                managed_paths,
                managed_names,
                previous_policy,
                entries,
                required,
                retained,
                &metadata,
                kind,
                is_dir,
            )?
        } else {
            walk_foreign(
                input,
                name.as_os_str(),
                &target,
                &relative,
                logical_dir,
                root_dev,
                previous_paths,
                desired_by_path,
                managed_paths,
                managed_names,
                previous_policy,
                entries,
                required,
                retained,
                &metadata,
                kind,
                is_dir,
            )?
        };
        retained_below |= child_retains;
    }
    Ok(retained_below)
}

/// One managed path. A managed directory may still contain foreign children, so recursion happens
/// even when the directory itself is kept; the return value says whether the path stays.
#[allow(clippy::too_many_arguments)]
fn walk_managed(
    input: &ScanInput<'_>,
    target: &Path,
    relative: &str,
    root_dev: u64,
    previous_paths: &HashSet<&str>,
    desired_by_path: &HashMap<&str, &Entry>,
    managed_paths: &HashSet<&str>,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    previous_policy: Option<&CompiledPolicy>,
    entries: &mut Vec<OwnershipEntry>,
    required: &mut bool,
    retained: &mut Vec<RetainedEntry>,
    metadata: &fs::Metadata,
    kind: &'static str,
    is_dir: bool,
) -> Result<bool, ScanError> {
    let desired = desired_by_path.get(relative).copied();
    if let Some(_desired) = desired {
        if !previous_paths.contains(relative) {
            let escalation = removal_suspicion(
                relative,
                is_dir,
                previous_policy,
                input.previous_policy_digest,
                input.current_policy_digest,
                input.policy,
            );
            entries.push(OwnershipEntry {
                path: relative.to_string(),
                kind: kind.into(),
                action: "overwrite".into(),
                dev: metadata.dev(),
                ino: metadata.ino(),
            });
            if input.origin == Origin::Adopted || escalation {
                *required = true;
            }
        }
        if is_dir {
            if let Some(mount) = mount_reason(target, metadata, root_dev) {
                retained.push(RetainedEntry {
                    path: relative.to_string(),
                    reason: mount,
                });
                return Ok(true);
            }
            walk(
                input,
                target,
                relative,
                root_dev,
                previous_paths,
                desired_by_path,
                managed_paths,
                managed_names,
                previous_policy,
                entries,
                required,
                retained,
            )?;
        }
        // The path is in M_new and stays.
        return Ok(true);
    }

    if !input.policy.delete_managed {
        // A managed path outside M_new is kept, and never cleaned, when managed deletes are off.
        return Ok(true);
    }
    if is_dir {
        if let Some(mount) = mount_reason(target, metadata, root_dev) {
            retained.push(RetainedEntry {
                path: relative.to_string(),
                reason: mount,
            });
            return Ok(true);
        }
        return walk(
            input,
            target,
            relative,
            root_dev,
            previous_paths,
            desired_by_path,
            managed_paths,
            managed_names,
            previous_policy,
            entries,
            required,
            retained,
        );
    }
    Ok(false)
}

/// One path outside the previous and desired manifests. An alias is always kept; a directory is
/// deletable only when nothing below it stays.
#[allow(clippy::too_many_arguments)]
fn walk_foreign(
    input: &ScanInput<'_>,
    name: &std::ffi::OsStr,
    target: &Path,
    relative: &str,
    logical_dir: &str,
    root_dev: u64,
    previous_paths: &HashSet<&str>,
    desired_by_path: &HashMap<&str, &Entry>,
    managed_paths: &HashSet<&str>,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    previous_policy: Option<&CompiledPolicy>,
    entries: &mut Vec<OwnershipEntry>,
    required: &mut bool,
    retained: &mut Vec<RetainedEntry>,
    metadata: &fs::Metadata,
    kind: &'static str,
    is_dir: bool,
) -> Result<bool, ScanError> {
    if let Some(sibling) = alias_of(name, logical_dir, managed_names, input.probe) {
        // A different spelling of a managed sibling. It is the same entry and is never deleted.
        // A directory alias is recursed with the managed spelling as its logical prefix, so its
        // children are compared against the managed names.
        if is_dir {
            if let Some(mount) = mount_reason(target, metadata, root_dev) {
                retained.push(RetainedEntry {
                    path: relative.to_string(),
                    reason: mount,
                });
                return Ok(true);
            }
            walk(
                input,
                target,
                sibling,
                root_dev,
                previous_paths,
                desired_by_path,
                managed_paths,
                managed_names,
                previous_policy,
                entries,
                required,
                retained,
            )?;
        }
        return Ok(true);
    }
    if is_dir {
        if let Some(mount) = mount_reason(target, metadata, root_dev) {
            retained.push(RetainedEntry {
                path: relative.to_string(),
                reason: mount,
            });
            return Ok(true);
        }
        let retains = walk(
            input,
            target,
            relative,
            root_dev,
            previous_paths,
            desired_by_path,
            managed_paths,
            managed_names,
            previous_policy,
            entries,
            required,
            retained,
        )?;
        if retains {
            // A parent whose content stays would fail rmdir; the plan must not claim it.
            retained.push(RetainedEntry {
                path: relative.to_string(),
                reason: "content".into(),
            });
            return Ok(true);
        }
    }
    entries.push(OwnershipEntry {
        path: relative.to_string(),
        kind: kind.into(),
        action: "delete".into(),
        dev: metadata.dev(),
        ino: metadata.ino(),
    });
    // A sweep delete is not an exclusion removal: there is no path the new manifest writes.
    // A created replica owns it; an adopted replica needs a grant.
    if input.origin == Origin::Adopted {
        *required = true;
    }
    Ok(false)
}

fn entry_type(metadata: &fs::Metadata) -> &'static str {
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

/// The managed sibling a disk name folds to, if any.
fn alias_of<'a>(
    name: &std::ffi::OsStr,
    parent: &str,
    managed_names: &HashMap<&str, Vec<(&'a str, &'a str)>>,
    probe: &FsProbe,
) -> Option<&'a str> {
    if !probe.folds() {
        return None;
    }
    let name = name.to_str()?;
    let siblings = managed_names.get(parent)?;
    siblings
        .iter()
        .find(|(sibling, _)| *sibling != name && probe::fold_kind(name, sibling, probe).is_some())
        .map(|(_, path)| *path)
}

fn mount_reason(path: &Path, metadata: &fs::Metadata, root_dev: u64) -> Option<String> {
    #[cfg(not(test))]
    let _ = path;
    if metadata.dev() != root_dev {
        return Some("mount".into());
    }
    #[cfg(test)]
    if test_mount().as_deref() == Some(path) {
        return Some("mount".into());
    }
    None
}

/// Whether writing this existing path would lift an exclusion that used to cover it.
fn removal_suspicion(
    path: &str,
    is_dir: bool,
    previous_policy: Option<&CompiledPolicy>,
    previous_policy_digest: Option<&str>,
    current_policy_digest: &str,
    policy: &CompiledPolicy,
) -> bool {
    match previous_policy {
        Some(previous) => previous.is_excluded(path, is_dir) && !policy.is_excluded(path, is_dir),
        None => match previous_policy_digest {
            Some(digest) => digest != current_policy_digest,
            None => true,
        },
    }
}

#[cfg(test)]
thread_local! {
    static SWEEP_READ_DIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub fn reset_sweep_reads() {
    SWEEP_READ_DIRS.with(|count| count.set(0));
}

#[cfg(test)]
pub fn sweep_reads() -> usize {
    SWEEP_READ_DIRS.with(|count| count.get())
}

#[cfg(test)]
thread_local! {
    static TEST_MOUNT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_mount() -> Option<PathBuf> {
    TEST_MOUNT.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
pub struct TestMountGuard {
    previous: Option<PathBuf>,
}

#[cfg(test)]
impl Drop for TestMountGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_MOUNT.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// Treat one path as a mount point in tests, without needing a privileged mount.
#[cfg(test)]
pub fn set_test_mount(path: PathBuf) -> TestMountGuard {
    let previous = TEST_MOUNT.with(|cell| cell.replace(Some(path)));
    TestMountGuard { previous }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sha256_hex;

    fn entry(path: &str, kind: &str, action: &str) -> OwnershipEntry {
        OwnershipEntry {
            path: path.into(),
            kind: kind.into(),
            action: action.into(),
            dev: 0,
            ino: 0,
        }
    }

    #[test]
    fn the_canonical_digest_sorts_by_path_bytes() {
        let mut entries = vec![
            entry("vendor/lib", "symlink", "delete"),
            entry("src/generated.rs", "file", "overwrite"),
            entry("notes.txt", "file", "delete"),
            entry("build", "dir", "delete"),
        ];
        let first = digest(&entries);
        entries.reverse();
        assert_eq!(digest(&entries), first);
        let expected = format!(
            "sha256:{}",
            sha256_hex(
                b"delete\0dir\0build\ndelete\0file\0notes.txt\noverwrite\0file\0src/generated.rs\ndelete\0symlink\0vendor/lib\n"
            )
        );
        assert_eq!(first, expected);
    }

    #[test]
    fn the_fixture_digest_matches_the_normative_example() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../protocol/fixtures/ownership.json"
        );
        let fixture: serde_json::Value = serde_json::from_slice(
            &std::fs::read(path).unwrap_or_else(|error| panic!("read {path}: {error}")),
        )
        .expect("ownership fixture is valid JSON");
        let entries: Vec<OwnershipEntry> =
            serde_json::from_value(fixture["entries"].clone()).expect("ownership fixture entries");
        assert_eq!(
            digest(&entries),
            fixture["digest"].as_str().expect("digest string")
        );
    }

    #[test]
    fn aliases_are_detected_by_fold_not_by_inode() {
        // Placeholder: the probe-aware scan test lives beside the sweep tests.
        let probe = crate::probe::FsProbe::folding();
        assert_eq!(probe::fold_name("Foo", &probe), "foo");
    }
}
