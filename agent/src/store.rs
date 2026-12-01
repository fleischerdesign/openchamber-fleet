//! Immutable content-addressed store: blobs, published manifests, pins and GC.
//!
//! Layout under `<stateRoot>/<workspaceId>/`:
//!
//! ```text
//! blobs/<sha256>                 immutable blob, published by verified rename
//! manifests/<sha256>.json        published manifest, visible only after all blobs exist
//! pins/<pinId>.json              durable manifest pin with an expiry
//! store.lock                     sync holds LOCK_SH; GC takes LOCK_EX | LOCK_NB
//! ```
//!
//! A blob is never modified. A manifest is never modified. GC deletes only files that nothing
//! references and that are older than the grace age.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{digest_of, is_digest, Manifest};

pub const DEFAULT_GC_MIN_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const DEFAULT_PIN_TTL_MS: u64 = 24 * 60 * 60 * 1000;

pub fn blob_dir(state: &Path) -> PathBuf {
    state.join("blobs")
}

pub fn blob_path(state: &Path, digest: &str) -> PathBuf {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    blob_dir(state).join(hex)
}

pub fn manifest_dir(state: &Path) -> PathBuf {
    state.join("manifests")
}

pub fn manifest_path(state: &Path, digest: &str) -> PathBuf {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    manifest_dir(state).join(format!("{hex}.json"))
}

pub fn pin_dir(state: &Path) -> PathBuf {
    state.join("pins")
}

/// Write a blob through a temporary file in the same directory, fsync, then rename. The digest is
/// verified again on the way in; a blob name can therefore be trusted as its content.
/// Store one blob. Returns `true` when this call created the blob; an already-present immutable
/// blob is a no-op. Callers use the flag for advisory growth accounting.
#[allow(dead_code)]
pub fn put_blob(state: &Path, digest: &str, bytes: &[u8]) -> Result<bool, String> {
    if !is_digest(digest) {
        return Err(format!("BLOB_CORRUPT invalid digest {digest}"));
    }
    let actual = format!("sha256:{}", crate::model::sha256_hex(bytes));
    if actual != digest {
        return Err(format!(
            "BLOB_CORRUPT digest mismatch: expected {digest} got {actual}"
        ));
    }
    let directory = blob_dir(state);
    fs::create_dir_all(&directory).map_err(io_message)?;
    let target = blob_path(state, digest);
    if target.is_file() {
        return Ok(false);
    }
    let temporary = directory.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        monotonic_fragment()
    ));
    let mut file = File::create(&temporary).map_err(io_message)?;
    file.write_all(bytes).map_err(io_message)?;
    file.sync_all().map_err(io_message)?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(io_message)?;
    fs::rename(&temporary, &target).map_err(io_message)?;
    sync_parent(&target);
    Ok(true)
}

/// Publish a manifest. The caller has already ensured that every referenced blob exists; the
/// manifest is immutable once visible under its digest.
pub fn publish_manifest(state: &Path, manifest: &Manifest) -> Result<(), String> {
    if !is_digest(&manifest.digest) || digest_of(&manifest.entries) != manifest.digest {
        return Err(format!(
            "STORE_CORRUPT manifest {} does not match its entries",
            manifest.digest
        ));
    }
    let directory = manifest_dir(state);
    fs::create_dir_all(&directory).map_err(io_message)?;
    let target = manifest_path(state, &manifest.digest);
    if target.is_file() {
        return Ok(());
    }
    let temporary = directory.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        monotonic_fragment()
    ));
    let text = serde_json::to_string_pretty(manifest).map_err(|error| error.to_string())?;
    let mut file = File::create(&temporary).map_err(io_message)?;
    file.write_all(text.as_bytes()).map_err(io_message)?;
    file.sync_all().map_err(io_message)?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(io_message)?;
    fs::rename(&temporary, &target).map_err(io_message)?;
    sync_parent(&target);
    Ok(())
}

/// Load a published manifest and verify its digest. A missing, malformed or mismatched file is
/// treated as unknown (`None`); callers fall back to streaming entries. A corrupt file is never
/// trusted.
pub fn load_manifest(state: &Path, digest: &str) -> Option<Manifest> {
    if !is_digest(digest) {
        return None;
    }
    let text = fs::read_to_string(manifest_path(state, digest)).ok()?;
    let manifest: Manifest = serde_json::from_str(&text).ok()?;
    if manifest.digest != digest || digest_of(&manifest.entries) != digest {
        return None;
    }
    Some(manifest)
}

pub fn manifest_exists(state: &Path, digest: &str) -> bool {
    is_digest(digest) && manifest_path(state, digest).exists()
}

/// Replica 0 carries a legacy manifest file. Publish it into the store when every referenced blob
/// already exists; a missing blob means backfill is skipped, never an error.
pub fn backfill(state: &Path, manifest: &Manifest) -> Result<bool, String> {
    if manifest_exists(state, &manifest.digest) {
        return Ok(false);
    }
    validate_manifest_blobs(state, manifest)?;
    publish_manifest(state, manifest)?;
    Ok(true)
}

pub fn validate_manifest_blobs(state: &Path, manifest: &Manifest) -> Result<(), String> {
    for entry in &manifest.entries {
        if let Some(digest) = &entry.digest {
            if !is_digest(digest) {
                return Err(format!(
                    "STORE_CORRUPT invalid blob digest {digest:?} for {}",
                    entry.path
                ));
            }
            if !blob_path(state, digest).exists() {
                return Err(format!("BLOB_MISSING {digest} for {}", entry.path));
            }
        }
    }
    Ok(())
}

/// A held `store.lock` descriptor. Releasing it explicitly matters because a forked child may
/// inherit the same open file description: `flock` belongs to the description, so closing only
/// the parent's descriptor leaves the lock held until the child execs or exits.
#[derive(Debug)]
pub struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Shared store lock held for the whole lifetime of a sync transaction: GC cannot delete blobs
/// that a live transaction references while it is still publishing.
pub fn lock_shared(state: &Path) -> Result<StoreLock, String> {
    if !state.is_dir() {
        // Never recreate a state directory that a workspace.remove has staged. Opening the lock
        // file below would otherwise create the parent path.
        return Err("WORKSPACE_UNMANAGED workspace state is gone".into());
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(state.join("store.lock"))
        .map_err(io_message)?;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
    if result != 0 {
        return Err(format!(
            "could not lock the store: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(StoreLock(file))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pin {
    #[serde(rename = "pinId")]
    pub pin_id: String,
    #[serde(rename = "manifestDigest")]
    pub manifest_digest: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
}

pub fn pin(state: &Path, manifest_digest: &str, ttl_ms: u64) -> Result<Pin, String> {
    if !is_digest(manifest_digest) {
        return Err(format!(
            "MANIFEST_MISMATCH invalid digest {manifest_digest}"
        ));
    }
    let _shared = lock_shared(state)?;
    if load_manifest(state, manifest_digest).is_none() {
        return Err(format!(
            "MANIFEST_MISMATCH manifest {manifest_digest} is not in the store"
        ));
    }
    let _registry = crate::workspace::registry_lock()?;
    if !state.join("state.json").exists() {
        // The workspace was removed after the store lock was taken. Do not write its state
        // directory back into existence.
        return Err("WORKSPACE_UNMANAGED workspace state is gone".into());
    }
    let directory = pin_dir(state);
    fs::create_dir_all(&directory).map_err(io_message)?;
    let now = now_ms();
    let pin = Pin {
        pin_id: format!("pin-{}", monotonic_fragment()),
        manifest_digest: manifest_digest.to_string(),
        expires_at: now.saturating_add(ttl_ms),
        created_at: now,
    };
    crate::workspace::write_json_atomic(&directory.join(format!("{}.json", pin.pin_id)), &pin)?;
    Ok(pin)
}

pub fn unpin(state: &Path, pin_id: &str) -> Result<bool, String> {
    let valid_pin = pin_id
        .strip_prefix("pin-")
        .map(|rest| !rest.is_empty() && rest.chars().all(|character| character.is_ascii_hexdigit()))
        .unwrap_or(false);
    if !valid_pin {
        return Err(format!("INVALID_REQUEST invalid pinId {pin_id:?}"));
    }
    // Same lock order as pin/GC: store lock first, then the registry lock.
    let _shared = lock_shared(state)?;
    let _registry = crate::workspace::registry_lock()?;
    let file = pin_dir(state).join(format!("{pin_id}.json"));
    if !file.exists() {
        return Ok(false);
    }
    fs::remove_file(&file).map_err(io_message)?;
    Ok(true)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StoreStats {
    pub blobs: u64,
    pub bytes: u64,
    pub manifests: u64,
}

pub fn stats(state: &Path) -> StoreStats {
    let mut result = StoreStats::default();
    if let Ok(entries) = fs::read_dir(blob_dir(state)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() {
                    result.blobs += 1;
                    result.bytes += metadata.len();
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(manifest_dir(state)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') && name.ends_with(".json") {
                if entry.metadata().map(|meta| meta.is_file()).unwrap_or(false) {
                    result.manifests += 1;
                }
            }
        }
    }
    result
}

#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    #[serde(rename = "deletedBlobs")]
    pub deleted_blobs: u64,
    #[serde(rename = "deletedBytes")]
    pub deleted_bytes: u64,
    #[serde(rename = "deletedManifests")]
    pub deleted_manifests: u64,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Default)]
struct References {
    manifests: HashSet<String>,
    blobs: HashSet<String>,
}

/// Collect every manifest and blob digest that is still reachable. Called under the registry lock
/// so state cannot change between the replica scans and the subsequent deletions; syncs and pins
/// are excluded by the exclusive store lock.
fn collect(state: &Path) -> References {
    let mut references = References::default();
    let mut manifest_files: Vec<PathBuf> = Vec::new();
    let mut journal_files: Vec<PathBuf> = Vec::new();
    let mut state_files: Vec<PathBuf> = Vec::new();

    let c0_state = state.join("state.json");
    if c0_state.exists() {
        state_files.push(c0_state);
    }
    let c0_manifest = state.join("manifest.json");
    if c0_manifest.exists() {
        manifest_files.push(c0_manifest);
    }
    let c0_journal = state.join("journal.json");
    if c0_journal.exists() {
        journal_files.push(c0_journal);
    }

    if let Ok(entries) = fs::read_dir(state.join("replicas")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.chars().all(|character| character.is_ascii_digit()) {
                continue;
            }
            for (file, target) in [
                ("state.json", &mut state_files),
                ("manifest.json", &mut manifest_files),
                ("journal.json", &mut journal_files),
            ] {
                let path = entry.path().join(file);
                if path.exists() {
                    target.push(path);
                }
            }
        }
    }

    for file in &state_files {
        if let Ok(text) = fs::read_to_string(file) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                if let Some(digest) = value.get("manifestDigest").and_then(Value::as_str) {
                    references.manifests.insert(digest.to_string());
                }
            }
        }
    }
    for file in &manifest_files {
        add_manifest(&mut references, file);
    }
    for file in &journal_files {
        add_journal(&mut references, file);
    }

    // Pins are durable references. Expired pins are ignored and removed by `collect_pins`.
    if let Ok(entries) = fs::read_dir(pin_dir(state)) {
        for entry in entries.flatten() {
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if let Ok(pin) = serde_json::from_str::<Pin>(&text) {
                    if pin.expires_at > now_ms() {
                        references.manifests.insert(pin.manifest_digest);
                    }
                }
            }
        }
    }

    // Load every referenced store manifest so its blobs count as references too.
    for digest in references.manifests.clone() {
        if let Some(manifest) = load_manifest(state, &digest) {
            for entry in &manifest.entries {
                if let Some(digest) = &entry.digest {
                    references.blobs.insert(digest.clone());
                }
            }
        }
    }
    references
}

fn add_manifest(references: &mut References, file: &Path) {
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    let Ok(manifest) = serde_json::from_str::<Manifest>(&text) else {
        return;
    };
    references.manifests.insert(manifest.digest.clone());
    for entry in &manifest.entries {
        if let Some(digest) = &entry.digest {
            references.blobs.insert(digest.clone());
        }
    }
}

fn add_journal(references: &mut References, file: &Path) {
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    if let Some(source) = value.get("sourceManifest").and_then(Value::as_str) {
        references.manifests.insert(source.to_string());
    }
    if let Some(entries) = value.get("entries").and_then(Value::as_array) {
        for entry in entries {
            if let Some(digest) = entry.get("digest").and_then(Value::as_str) {
                references.blobs.insert(digest.to_string());
            }
        }
    }
    if let Some(needed) = value.get("needed").and_then(Value::as_array) {
        for digest in needed {
            if let Some(digest) = digest.as_str() {
                references.blobs.insert(digest.to_string());
            }
        }
    }
}

fn collect_pins(state: &Path, dry_run: bool) {
    let Ok(entries) = fs::read_dir(pin_dir(state)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(pin) = serde_json::from_str::<Pin>(&text) else {
            continue;
        };
        if pin.expires_at <= now_ms() && !dry_run {
            let _ = fs::remove_file(&path);
        }
    }
}

fn is_old_enough(metadata: &fs::Metadata, now: u64, min_age_ms: u64) -> bool {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_sub(modified) >= min_age_ms
}

pub fn gc(state: &Path, dry_run: bool, min_age_ms: Option<u64>) -> Result<GcReport, String> {
    let skipped = |reason: &str| GcReport {
        deleted_blobs: 0,
        deleted_bytes: 0,
        deleted_manifests: 0,
        skipped: true,
        reason: Some(reason.into()),
    };
    if !state.is_dir() {
        // Never recreate a removed workspace's state directory just to run GC.
        return Ok(skipped("workspace state is gone"));
    }
    let lock = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(state.join("store.lock"))
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(skipped("workspace state is gone"))
        }
        Err(error) => return Err(io_message(error)),
    };
    let result = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        return Ok(GcReport {
            deleted_blobs: 0,
            deleted_bytes: 0,
            deleted_manifests: 0,
            skipped: true,
            reason: Some("store is busy with a sync transaction".into()),
        });
    }
    let _lock = StoreLock(lock);
    let min_age = min_age_ms.unwrap_or(DEFAULT_GC_MIN_AGE_MS);
    let now = now_ms();
    let references = {
        let _registry = crate::workspace::registry_lock()?;
        if !state.join("state.json").exists() {
            return Ok(skipped("workspace state is gone"));
        }
        collect_pins(state, dry_run);
        collect(state)
    };

    let mut report = GcReport {
        deleted_blobs: 0,
        deleted_bytes: 0,
        deleted_manifests: 0,
        skipped: false,
        reason: None,
    };

    if let Ok(entries) = fs::read_dir(manifest_dir(state)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(hex) = name.strip_suffix(".json") else {
                continue;
            };
            if name.starts_with('.') || hex.len() != 64 {
                continue;
            }
            let digest = format!("sha256:{hex}");
            if references.manifests.contains(&digest) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() || !is_old_enough(&metadata, now, min_age) {
                continue;
            }
            report.deleted_manifests += 1;
            if !dry_run {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    if let Ok(entries) = fs::read_dir(blob_dir(state)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.len() != 64 {
                continue;
            }
            let digest = format!("sha256:{name}");
            if references.blobs.contains(&digest) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() || !is_old_enough(&metadata, now, min_age) {
                continue;
            }
            report.deleted_blobs += 1;
            report.deleted_bytes += metadata.len();
            if !dry_run {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(report)
}

fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn monotonic_fragment() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!(
        "{nanos:x}{:x}{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn io_message(error: std::io::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};

    fn temp(name: &str) -> (PathBuf, crate::workspace::TestStateRootGuard) {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-store-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // `pin` and `gc` take the workspace registry lock and require a registered workspace;
        // keep both the lock and the registration out of the real state root.
        fs::write(
            base.join("state.json"),
            serde_json::to_string(&crate::workspace::WorkspaceState {
                root: "/tmp/store-test-replica".into(),
                generation: 0,
                manifest_digest: crate::model::Manifest::empty().digest,
                policy_digest: None,
                origin: crate::workspace::Origin::Adopted,
                ownership: None,
                policy: None,
                root_identity: None,
            })
            .unwrap(),
        )
        .unwrap();
        let guard = crate::workspace::set_test_state_root(base.clone());
        (base, guard)
    }

    fn content(text: &str) -> (Entry, String) {
        let digest = format!("sha256:{}", sha256_hex(text.as_bytes()));
        (
            Entry {
                path: "a.txt".into(),
                kind: "file".into(),
                mode: "0644".into(),
                size: text.len() as u64,
                mtime_ms: 0,
                digest: Some(digest.clone()),
                link: None,
            },
            digest,
        )
    }

    /// Returns `(blob digest, manifest digest)`.
    fn publish_one(state: &Path, value: &str) -> (String, String) {
        let (entry, digest) = content(value);
        put_blob(state, &digest, value.as_bytes()).unwrap();
        let manifest = Manifest::from_entries(vec![entry]).unwrap();
        publish_manifest(state, &manifest).unwrap();
        (digest, manifest.digest)
    }

    #[test]
    fn published_manifest_loads_and_corrupt_is_ignored() {
        let (state, _guard) = temp("manifest");
        let (_blob, digest) = publish_one(&state, "hello");
        let manifest = Manifest::from_entries(vec![content("hello").0]).unwrap();
        assert_eq!(load_manifest(&state, &digest).unwrap().digest, digest);
        assert!(load_manifest(&state, "sha256:0000").is_none());

        let file = manifest_path(&state, &manifest.digest);
        fs::write(&file, "{\"entries\":[],\"digest\":\"sha256:bad\"}").unwrap();
        assert!(load_manifest(&state, &digest).is_none());
    }

    #[test]
    fn backfill_requires_every_blob() {
        let (state, _guard) = temp("backfill");
        let (entry, digest) = content("backfilled");
        let manifest = Manifest::from_entries(vec![entry]).unwrap();
        assert!(backfill(&state, &manifest).is_err());
        assert!(!manifest_exists(&state, &manifest.digest));
        put_blob(&state, &digest, b"backfilled").unwrap();
        assert!(backfill(&state, &manifest).unwrap());
        assert!(load_manifest(&state, &manifest.digest).is_some());
        assert!(!backfill(&state, &manifest).unwrap());
    }

    #[test]
    fn gc_protects_referenced_blobs_and_manifests() {
        let (state, _guard) = temp("gc-protect");
        // One referenced manifest through replica 0's state + manifest files.
        let (referenced, referenced_digest) = publish_one(&state, "keep");
        let referenced_manifest = Manifest::from_entries(vec![content("keep").0]).unwrap();
        assert_eq!(referenced_digest, referenced_manifest.digest);
        fs::write(
            state.join("state.json"),
            serde_json::to_string(&crate::workspace::WorkspaceState {
                root: "/tmp/replica".into(),
                generation: 1,
                manifest_digest: referenced_manifest.digest.clone(),
                policy_digest: None,
                origin: crate::workspace::Origin::Adopted,
                ownership: None,
                policy: None,
                root_identity: None,
            })
            .unwrap(),
        )
        .unwrap();
        fs::write(
            state.join("manifest.json"),
            serde_json::to_string(&referenced_manifest).unwrap(),
        )
        .unwrap();

        // One orphan manifest + blob with an old mtime.
        let (orphan_digest, orphan_manifest_digest) = publish_one(&state, "orphan");
        let orphan_manifest = Manifest::from_entries(vec![content("orphan").0]).unwrap();
        assert_eq!(orphan_manifest_digest, orphan_manifest.digest);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
        for path in [
            blob_path(&state, &orphan_digest),
            manifest_path(&state, &orphan_manifest.digest),
        ] {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(old).unwrap();
        }

        let report = gc(&state, false, None).unwrap();
        assert!(!report.skipped);
        assert_eq!(report.deleted_blobs, 1);
        assert_eq!(report.deleted_manifests, 1);
        assert!(blob_path(&state, &referenced).exists());
        assert!(manifest_path(&state, &referenced_manifest.digest).exists());
        assert!(!blob_path(&state, &orphan_digest).exists());
    }

    #[test]
    fn gc_protects_journals_and_pins() {
        let (state, _guard) = temp("gc-journal-pin");
        let (journal_digest, _) = publish_one(&state, "journal");
        let journal_manifest = Manifest::from_entries(vec![content("journal").0]).unwrap();
        let (pinned_digest, _) = publish_one(&state, "pinned");
        let pinned_manifest = Manifest::from_entries(vec![content("pinned").0]).unwrap();
        let pin = pin(&state, &pinned_manifest.digest, 60_000).unwrap();
        assert!(pin.expires_at > now_ms());

        let journal = serde_json::json!({
            "txnId": "txn-1", "workspace": "w", "phase": "planned",
            "entries": [content("journal").0],
            "sourceManifest": journal_manifest.digest,
        });
        fs::write(state.join("journal.json"), journal.to_string()).unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
        for digest in [&journal_digest, &pinned_digest] {
            let file = OpenOptions::new()
                .write(true)
                .open(blob_path(&state, digest))
                .unwrap();
            file.set_modified(old).unwrap();
        }
        for manifest in [&journal_manifest, &pinned_manifest] {
            let file = OpenOptions::new()
                .write(true)
                .open(manifest_path(&state, &manifest.digest))
                .unwrap();
            file.set_modified(old).unwrap();
        }

        let report = gc(&state, false, None).unwrap();
        assert_eq!(report.deleted_blobs, 0);
        assert_eq!(report.deleted_manifests, 0);
        assert!(blob_path(&state, &journal_digest).exists());
        assert!(blob_path(&state, &pinned_digest).exists());
        assert!(unpin(&state, &pin.pin_id).unwrap());
    }

    #[test]
    fn pin_requires_a_published_manifest() {
        let (state, _guard) = temp("pin-unpublished");
        let manifest = Manifest::from_entries(vec![content("missing").0]).unwrap();
        let error = pin(&state, &manifest.digest, 60_000).unwrap_err();
        assert!(error.starts_with("MANIFEST_MISMATCH"), "{error}");
    }

    #[test]
    fn gc_skips_while_a_sync_holds_the_shared_lock() {
        let (state, _guard) = temp("gc-lock");
        let shared = lock_shared(&state).unwrap();
        let report = gc(&state, false, Some(0)).unwrap();
        assert!(report.skipped);
        assert!(report.reason.is_some());
        drop(shared);
        assert!(!gc(&state, false, Some(0)).unwrap().skipped);
    }

    #[test]
    fn store_writes_do_not_recreate_a_removed_state_directory() {
        let (state, _guard) = temp("store-removed");
        fs::remove_dir_all(&state).unwrap();
        let error = pin(&state, &format!("sha256:{}", "0".repeat(64)), 60_000).unwrap_err();
        assert!(error.starts_with("WORKSPACE_UNMANAGED"), "{error}");
        assert!(!state.exists());
        let report = gc(&state, false, Some(0)).unwrap();
        assert!(report.skipped);
        assert!(!state.exists());
    }

    #[test]
    fn dry_run_reports_without_deleting() {
        let (state, _guard) = temp("gc-dry");
        let (digest, _) = publish_one(&state, "dry");
        let manifest = Manifest::from_entries(vec![content("dry").0]).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
        for path in [
            blob_path(&state, &digest),
            manifest_path(&state, &manifest.digest),
        ] {
            OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let report = gc(&state, true, None).unwrap();
        assert_eq!(report.deleted_blobs, 1);
        assert!(blob_path(&state, &digest).exists());
        assert!(manifest_path(&state, &manifest.digest).exists());
    }
}
