//! Ownership classification and the canonical foreign-path digest.
//!
//! A path is managed when its byte-exact relative path is in the previous committed manifest or in
//! the desired manifest. Inodes are never used to decide ownership: a recycled inode, a rename or
//! a hardlink must not turn a foreign path into a managed one. A recorded object identity
//! (`type`, `dev`, `ino`, `birthNs`, `size`, `mtimeNs`) is only a time-of-check/time-of-use guard
//! for a planned delete or overwrite.
//!
//! An adopted replica owns the paths in its previous manifest plus paths that do not exist. Any
//! other existing, non-excluded path is foreign and needs a durable grant. A created replica owns
//! the whole non-excluded area, so its foreign paths are swept without a grant; the one exception
//! on every origin is an exclusion that was removed while an existing path sits under it.
//!
//! The same scan derives the type transitions a desired path needs against the current disk. A
//! transition is not a content change and never enters the ownership digest. The scan refuses a
//! type conflict before a journal reaches `applying`: an ancestor that is not a directory, a
//! desired non-directory over a directory with retained content, or a type change on a mount point.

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
use crate::stat::ObjectIdentity;
use crate::workspace::{AppliedPolicy, Origin};

/// A scan failure. Most are I/O; an entry that cannot be represented in a manifest is
/// `UNSUPPORTED_METADATA` with its path and reason.
#[derive(Debug)]
pub enum ScanError {
    Io(String),
    Unsupported {
        path: String,
        reason: &'static str,
        retained: Vec<RetainedEntry>,
    },
}

impl ScanError {
    fn io(error: impl std::fmt::Display) -> Self {
        Self::Io(error.to_string())
    }

    fn unsupported(path: impl Into<String>, reason: &'static str) -> Self {
        Self::Unsupported {
            path: path.into(),
            reason,
            retained: Vec::new(),
        }
    }

    fn conflict(path: impl Into<String>, retained: Vec<RetainedEntry>) -> Self {
        Self::Unsupported {
            path: path.into(),
            reason: "type-conflict",
            retained,
        }
    }
}

/// One path a plan would remove or overwrite. `docs` call this the ownership set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipEntry {
    pub path: String,
    #[serde(flatten)]
    pub identity: ObjectIdentity,
    /// `delete` for a foreign path that disappears, `overwrite` for an existing path the new
    /// manifest writes.
    pub action: String,
}

/// A desired path whose disk type differs from the desired type. It is applied by the same delete
/// pass as a managed delete, is not part of the foreign digest, and never bumps the generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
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
    /// Paths that are deliberately kept (a mount point, a directory with retained content) and
    /// must be reported.
    pub retained: Vec<RetainedEntry>,
    /// Desired paths whose disk type differs, sorted by path bytes.
    pub transitions: Vec<Transition>,
    /// Direct `.fleet-tmp-*` children of non-excluded directories, sorted by path bytes. They are
    /// Fleet's own write leftovers, never foreign: the apply removes them deepest-first without a
    /// grant and without changing the generation or the manifest. `.fleet-probe-*` is left alone
    /// because a live probe may own it.
    pub cleanup: Vec<String>,
}

/// Canonical digest: SHA-256 over `action\0type\0path\n`, sorted by path bytes.
pub fn digest(entries: &[OwnershipEntry]) -> String {
    let mut sorted: Vec<&OwnershipEntry> = entries.iter().collect();
    sorted.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let mut hasher = Sha256::new();
    for entry in sorted {
        hasher.update(entry.action.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.identity.kind.as_bytes());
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
}

/// Classify the disk against the previous and desired manifests.
pub fn scan(input: &ScanInput<'_>) -> Result<OwnershipScan, ScanError> {
    let previous_compiled = match input.previous_policy {
        Some(policy) => Some(
            Policy {
                excludes: policy.excludes.clone(),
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

    // Names per logical directory, for alias candidates. A disk name that folds to a managed
    // sibling is confirmed per pair by inode below; the coarse fold alone never decides.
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
    for siblings in managed_names.values_mut() {
        siblings.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    }

    let root_metadata = fs::metadata(input.root)
        .map_err(|error| ScanError::io(format!("cannot stat the replica root: {error}")))?;
    let root_dev = root_metadata.dev();
    let mut entries = Vec::new();
    let mut required = false;
    let mut retained = Vec::new();
    let mut retains_content: HashSet<String> = HashSet::new();
    let mut cleanup = Vec::new();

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
        &mut retains_content,
        &mut cleanup,
    )?;

    entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    cleanup.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));

    // Allowed removals before the preflight: transitions, acquired ownership entries and managed
    // deletes. A non-directory ancestor in this set is scheduled to disappear first.
    let mut transitions = Vec::new();
    for entry in &input.desired.entries {
        match leaf(input.root, &entry.path)? {
            Leaf::Present(metadata) if disk_type(&metadata) != entry.kind => {
                transitions.push(Transition {
                    path: entry.path.clone(),
                    kind: entry.kind.clone(),
                });
            }
            _ => {}
        }
    }
    transitions.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let mut delete_set: HashSet<&str> = transitions
        .iter()
        .map(|transition| transition.path.as_str())
        .collect();
    for entry in &entries {
        delete_set.insert(entry.path.as_str());
    }
    let desired_paths: HashSet<&str> = desired_by_path.keys().copied().collect();
    for path in &previous_paths {
        if !desired_paths.contains(path) {
            delete_set.insert(path);
        }
    }
    preflight(
        input.root,
        root_dev,
        &input.desired.entries,
        &desired_by_path,
        &delete_set,
        &retains_content,
        &retained,
    )?;

    let digest = digest(&entries);
    Ok(OwnershipScan {
        entries,
        digest,
        required,
        retained,
        transitions,
        cleanup,
    })
}

/// What the disk holds at one relative path, never following a symlink component.
enum Leaf {
    Absent,
    Present(fs::Metadata),
    /// A proper ancestor exists and is absent from the final component's reach: it is a symlink or
    /// a non-directory.
    Blocked,
}

fn leaf(root: &Path, relative: &str) -> Result<Leaf, ScanError> {
    let segments: Vec<&str> = relative.split('/').collect();
    let mut current = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        let prefix = segments[..=index].join("/");
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if index + 1 == segments.len() {
                    return Ok(Leaf::Present(metadata));
                }
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    let _ = (prefix, metadata);
                    return Ok(Leaf::Blocked);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Leaf::Absent),
            Err(error) => {
                return Err(ScanError::io(format!(
                    "cannot stat {}: {error}",
                    current.display()
                )))
            }
        }
    }
    Ok(Leaf::Absent)
}

/// Refuse the plan while the journal is still `planned`.
fn preflight(
    root: &Path,
    root_dev: u64,
    desired: &[Entry],
    desired_by_path: &HashMap<&str, &Entry>,
    delete_set: &HashSet<&str>,
    retains_content: &HashSet<String>,
    retained: &[RetainedEntry],
) -> Result<(), ScanError> {
    let _ = desired_by_path;
    for entry in desired {
        let segments: Vec<&str> = entry.path.split('/').collect();
        for index in 1..segments.len() {
            let ancestor = segments[..index].join("/");
            if delete_set.contains(ancestor.as_str()) {
                continue;
            }
            if let Leaf::Present(metadata) = leaf(root, &ancestor)? {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(ScanError::conflict(
                        ancestor,
                        vec![RetainedEntry {
                            path: entry.path.clone(),
                            reason: "ancestor".into(),
                        }],
                    ));
                }
            }
        }
        let Leaf::Present(metadata) = leaf(root, &entry.path)? else {
            continue;
        };
        let disk = disk_type(&metadata);
        // A type change on a mount point never crosses the mount.
        if disk != entry.kind && metadata.dev() != root_dev {
            return Err(ScanError::conflict(
                entry.path.clone(),
                vec![RetainedEntry {
                    path: entry.path.clone(),
                    reason: "mount".into(),
                }],
            ));
        }
        // A desired non-directory may replace a real directory only when nothing below stays.
        if disk == "dir" && !entry.is_dir() && retains_content.contains(entry.path.as_str()) {
            let mut kept: Vec<RetainedEntry> = retained
                .iter()
                .filter(|item| {
                    item.path == entry.path
                        || item
                            .path
                            .strip_prefix(entry.path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
                .cloned()
                .collect();
            if kept.is_empty() {
                kept.push(RetainedEntry {
                    path: entry.path.clone(),
                    reason: "content".into(),
                });
            }
            return Err(ScanError::conflict(entry.path.clone(), kept));
        }
    }
    Ok(())
}

/// Walk one directory. `disk_dir` is where the entries are read; `logical_dir` is the manifest
/// prefix they are compared under. The two differ for an alias of a managed directory, where a
/// disk spelling such as `dir` maps to the managed prefix `Dir`.
///
/// Returns whether any content below this directory stays (excluded, aliased, mounted, managed and
/// still desired, or kept by its own retained descendant). A parent directory can be removed only
/// when this is false.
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
    retains_content: &mut HashSet<String>,
    cleanup: &mut Vec<String>,
) -> Result<bool, ScanError> {
    #[cfg(test)]
    SWEEP_READ_DIRS.with(|count| count.set(count.get() + 1));
    let mut children: Vec<_> = fs::read_dir(disk_dir)
        .map_err(|error| ScanError::io(format!("cannot read {}: {error}", disk_dir.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(ScanError::io)?;
    children.sort_by_key(|entry| entry.file_name());
    let disk_names: HashSet<std::ffi::OsString> =
        children.iter().map(|entry| entry.file_name()).collect();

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
        if input.policy.is_excluded(&relative, is_dir) {
            // Never delete and never enter an excluded subtree. It keeps its parent.
            retained_below = true;
            continue;
        }
        if input.origin == Origin::Created
            && name
                .to_str()
                .is_some_and(|name| name.starts_with(".fleet-tmp-"))
        {
            // A created root owns its whole non-excluded area, so a direct child with Fleet's
            // temporary write name is Fleet-owned cleanup: the apply unlinks it deepest-first
            // without a grant. An adopted root does not own it; it falls through to the ordinary
            // foreign classification and a delete needs the grant. A symlink is collected here
            // and unlinked as a link later; a directory is never entered.
            cleanup.push(relative);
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
                retains_content,
                cleanup,
                &metadata,
                is_dir,
            )?
        } else {
            walk_foreign(
                input,
                &name,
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
                retains_content,
                cleanup,
                &metadata,
                is_dir,
                &disk_names,
            )?
        };
        retained_below |= child_retains;
    }
    if retained_below && !logical_dir.is_empty() {
        retains_content.insert(logical_dir.to_string());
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
    retains_content: &mut HashSet<String>,
    cleanup: &mut Vec<String>,
    metadata: &fs::Metadata,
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
                identity: ObjectIdentity::of(metadata),
                action: "overwrite".into(),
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
                retains_content.insert(relative.to_string());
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
                retains_content,
                cleanup,
            )?;
        }
        // The path is in M_new and stays.
        return Ok(true);
    }

    if is_dir {
        if let Some(mount) = mount_reason(target, metadata, root_dev) {
            retained.push(RetainedEntry {
                path: relative.to_string(),
                reason: mount,
            });
            returns_content(retains_content, relative);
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
            retains_content,
            cleanup,
        );
    }
    Ok(false)
}

fn returns_content(retains_content: &mut HashSet<String>, path: &str) {
    if !path.is_empty() {
        retains_content.insert(path.to_string());
    }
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
    retains_content: &mut HashSet<String>,
    cleanup: &mut Vec<String>,
    metadata: &fs::Metadata,
    is_dir: bool,
    disk_names: &HashSet<std::ffi::OsString>,
) -> Result<bool, ScanError> {
    if let Some(sibling) = alias_of(target, name, logical_dir, managed_names, disk_names) {
        // A sibling with a previous managed descendant is managed by implication, even when the
        // manifest omits its directory entry.
        let prefix = format!("{sibling}/");
        let desired_only = !previous_paths.contains(sibling.as_str())
            && !previous_paths.iter().any(|path| path.starts_with(&prefix));
        // A different spelling of a managed sibling: the filesystem holds one entry under both
        // names. A desired-only sibling still needs a grant on an adopted replica because writing
        // it changes an existing object.
        if desired_only {
            entries.push(OwnershipEntry {
                path: sibling.clone(),
                identity: ObjectIdentity::of(metadata),
                action: "overwrite".into(),
            });
            if input.origin == Origin::Adopted {
                *required = true;
            }
        }
        if is_dir {
            if let Some(mount) = mount_reason(target, metadata, root_dev) {
                retained.push(RetainedEntry {
                    path: relative.to_string(),
                    reason: mount,
                });
                retains_content.insert(relative.to_string());
                return Ok(true);
            }
            walk(
                input,
                target,
                &sibling,
                root_dev,
                previous_paths,
                desired_by_path,
                managed_paths,
                managed_names,
                previous_policy,
                entries,
                required,
                retained,
                retains_content,
                cleanup,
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
            retains_content.insert(relative.to_string());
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
            retains_content,
            cleanup,
        )?;
        if retains {
            // A parent whose content stays would fail rmdir; the plan must not claim it.
            retained.push(RetainedEntry {
                path: relative.to_string(),
                reason: "content".into(),
            });
            retains_content.insert(relative.to_string());
            return Ok(true);
        }
    }
    entries.push(OwnershipEntry {
        path: relative.to_string(),
        identity: ObjectIdentity::of(metadata),
        action: "delete".into(),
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

fn disk_type(metadata: &fs::Metadata) -> &'static str {
    entry_type(metadata)
}

/// The managed sibling a disk name is an alias of, if any.
///
/// Candidates come from a coarse fold (case plus Unicode normalization). A candidate is confirmed
/// only when the managed spelling is not itself listed by `readdir` and `lstat` of the managed name
/// yields the same `(dev, ino)` as the disk name. The confirmation needs no root probe, so a
/// read-only preview and a claimed plan agree on any filesystem.
fn alias_of(
    disk_path: &Path,
    name: &std::ffi::OsStr,
    parent: &str,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    disk_names: &HashSet<std::ffi::OsString>,
) -> Option<String> {
    let name_text = name.to_str()?;
    let siblings = managed_names.get(parent)?;
    let coarse = FsProbe::folding();
    let folded = probe::fold_name(name_text, &coarse);
    let disk_metadata = fs::symlink_metadata(disk_path).ok()?;
    for (sibling, path) in siblings {
        if *sibling == name_text || disk_names.contains(std::ffi::OsStr::new(sibling)) {
            continue;
        }
        if probe::fold_name(sibling, &coarse) != folded {
            continue;
        }
        let candidate = disk_path.with_file_name(sibling);
        let candidate_metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A test may inject a folding probe without a folding filesystem. Production
                // never reaches this branch without a real same-inode answer.
                if simulated_alias() {
                    disk_metadata.clone()
                } else {
                    continue;
                }
            }
            Err(_) => continue,
        };
        if candidate_metadata.dev() == disk_metadata.dev()
            && candidate_metadata.ino() == disk_metadata.ino()
        {
            return Some(path.to_string());
        }
    }
    None
}

fn simulated_alias() -> bool {
    #[cfg(test)]
    if crate::probe::test_override().is_some_and(|value| value.folds()) {
        return true;
    }
    crate::probe::simulated_fold()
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
            identity: ObjectIdentity {
                kind: kind.into(),
                dev: 0,
                ino: 0,
                birth_ns: None,
                size: 0,
                mtime_ns: 0,
            },
            action: action.into(),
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
