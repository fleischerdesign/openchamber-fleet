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
use std::os::unix::fs::MetadataExt;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{CompiledPolicy, Entry, Manifest, Policy};
use crate::probe::{self, FsProbe};
use crate::workspace::{AppliedPolicy, Origin};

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
pub fn scan(input: &ScanInput<'_>) -> Result<OwnershipScan, String> {
    let previous_compiled = match input.previous_policy {
        Some(policy) => Some(
            Policy {
                excludes: policy.excludes.clone(),
                preserve: policy.preserve.clone(),
                delete_managed: policy.delete_managed,
            }
            .compile()?,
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

    // Names per directory, for alias detection. A disk name that folds to a managed sibling is
    // the same entry on this filesystem and is never deleted.
    let mut managed_names: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for path in &managed_paths {
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", *path),
        };
        managed_names.entry(parent).or_default().push((name, *path));
    }

    let root_metadata = fs::metadata(input.root)
        .map_err(|error| format!("cannot stat the replica root: {error}"))?;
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

#[allow(clippy::too_many_arguments)]
fn walk(
    input: &ScanInput<'_>,
    root: &Path,
    relative_dir: &str,
    root_dev: u64,
    previous_paths: &HashSet<&str>,
    desired_by_path: &HashMap<&str, &Entry>,
    managed_paths: &HashSet<&str>,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    previous_policy: Option<&CompiledPolicy>,
    entries: &mut Vec<OwnershipEntry>,
    required: &mut bool,
    retained: &mut Vec<RetainedEntry>,
) -> Result<(), String> {
    let directory = if relative_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative_dir)
    };
    #[cfg(test)]
    SWEEP_READ_DIRS.with(|count| count.set(count.get() + 1));
    let mut children: Vec<_> = fs::read_dir(&directory)
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        let name = child.file_name();
        let Some(name) = name.to_str() else {
            // A name outside UTF-8 cannot be represented in a manifest; retain it.
            continue;
        };
        if name.starts_with(".fleet-probe-") {
            continue;
        }
        let relative = if relative_dir.is_empty() {
            name.to_string()
        } else {
            format!("{relative_dir}/{name}")
        };
        let metadata = match fs::symlink_metadata(child.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        let kind = entry_type(&metadata);
        let is_dir = metadata.is_dir() && !metadata.file_type().is_symlink();
        let managed = managed_paths.contains(relative.as_str());
        let desired = desired_by_path.get(relative.as_str()).copied();

        if managed {
            if desired.is_some() {
                if !previous_paths.contains(relative.as_str()) {
                    let escalation = removal_suspicion(
                        &relative,
                        is_dir,
                        previous_policy,
                        input.previous_policy_digest,
                        input.current_policy_digest,
                        input.policy,
                    );
                    entries.push(OwnershipEntry {
                        path: relative.clone(),
                        kind: kind.into(),
                        action: "overwrite".into(),
                        dev: metadata.dev(),
                        ino: metadata.ino(),
                    });
                    if input.origin == Origin::Adopted || escalation {
                        *required = true;
                    }
                }
            }
            if is_dir
                && !input.policy.is_excluded(&relative, true)
                && !input.policy.is_preserved(&relative, true)
            {
                if let Some(mount) = mount_reason(&child.path(), &metadata, root_dev) {
                    retained.push(RetainedEntry {
                        path: relative,
                        reason: mount,
                    });
                    continue;
                }
                walk(
                    input,
                    root,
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
                )?;
            }
            continue;
        }

        if input.policy.is_excluded(&relative, is_dir)
            || input.policy.is_preserved(&relative, is_dir)
        {
            // Never delete and never enter an excluded or preserved subtree.
            continue;
        }
        if is_alias(name, relative_dir, managed_names, input.probe) {
            // A different spelling of a managed sibling. It is the same entry; keep it.
            continue;
        }
        if is_dir {
            if let Some(mount) = mount_reason(&child.path(), &metadata, root_dev) {
                retained.push(RetainedEntry {
                    path: relative,
                    reason: mount,
                });
                continue;
            }
        }
        entries.push(OwnershipEntry {
            path: relative.clone(),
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
        if is_dir {
            walk(
                input,
                root,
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
            )?;
        }
    }
    Ok(())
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

/// True when a disk name is another spelling of a managed sibling.
fn is_alias(
    name: &str,
    parent: &str,
    managed_names: &HashMap<&str, Vec<(&str, &str)>>,
    probe: &FsProbe,
) -> bool {
    if !probe.folds() {
        return false;
    }
    let Some(siblings) = managed_names.get(parent) else {
        return false;
    };
    siblings
        .iter()
        .any(|(sibling, _)| *sibling != name && probe::fold_kind(name, sibling, probe).is_some())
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
