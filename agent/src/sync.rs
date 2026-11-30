//! Transactional one-way synchronization: begin → entries → plan → blobs → commit.
//!
//! The journal is the truth across crashes. A workspace with a journal is in `RECOVERY` and
//! refuses leases until the transaction is completed or aborted.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model::{digest_of, Entry, Manifest, Policy};
use crate::ownership::{self, OwnershipEntry, OwnershipScan, RetainedEntry};
use crate::probe::{self, FsProbe};
use crate::stat;
use crate::store;
use crate::workspace::{self, AppliedPolicy, OwnershipGrant, Replica, RootIdentity};

/// A transaction failure that may carry structured protocol data.
///
/// Most sync failures still originate as a `String` whose first token is the stable error code.
/// Converting at the transaction boundary keeps every existing message while letting the new
/// ownership and name-collision failures carry typed details.
#[derive(Debug, Clone)]
pub struct SyncError {
    pub code: String,
    pub message: String,
    pub data: Option<Value>,
    pub retryable: bool,
}

impl SyncError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            data: None,
            retryable: false,
        }
    }

    pub fn with_data(code: &str, message: impl Into<String>, data: Value) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            data: Some(data),
            retryable: false,
        }
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl From<String> for SyncError {
    fn from(value: String) -> Self {
        const CODES: &[&str] = &[
            "WORKSPACE_UNKNOWN",
            "WORKSPACE_BUSY",
            "WORKSPACE_ROOT_CONFLICT",
            "WORKSPACE_UNMANAGED",
            "PLAN_STALE",
            "RECOVERY_REQUIRED",
            "GENERATION_MISMATCH",
            "LEASE_UNKNOWN",
            "LEASE_MISMATCH",
            "LEASE_EXPIRED",
            "PATH_UNSAFE",
            "UNSUPPORTED_METADATA",
            "PLAN_MISMATCH",
            "BLOB_MISSING",
            "BLOB_CORRUPT",
            "DISK_FULL",
            "PERMISSION_DENIED",
            "RESOURCE_EXHAUSTED",
            "OPERATION_UNKNOWN",
            "INVALID_REQUEST",
            "REPLICA_POOL_EXHAUSTED",
            "REPLICA_UNKNOWN",
            "MANIFEST_MISMATCH",
            "STORE_CORRUPT",
            "WORKSPACE_MANAGED",
            "POLICY_MISMATCH",
            "OWNERSHIP_REQUIRED",
            "NAME_COLLISION",
            "ROOT_MISMATCH",
        ];
        let mut parts = value.splitn(2, ' ');
        let candidate = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if CODES.contains(&candidate) {
            Self {
                code: candidate.to_string(),
                message: rest.to_string(),
                data: None,
                retryable: matches!(candidate, "WORKSPACE_BUSY" | "RECOVERY_REQUIRED"),
            }
        } else {
            Self::new("INTERNAL", value)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub action: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxnRecord {
    #[serde(rename = "txnId")]
    pub txn_id: String,
    pub workspace: String,
    #[serde(rename = "baseGeneration")]
    pub base_generation: u64,
    pub phase: String,
    pub policy: Policy,
    /// Digest of the compiled exclude AST supplied by the controller. `None` for legacy
    /// transactions that only carry raw patterns.
    #[serde(default, rename = "matcherDigest")]
    pub matcher_digest: Option<String>,
    /// The `invariant` contract is the only one that classifies, requires a grant for, and sweeps
    /// foreign paths. A default `claim` and the legacy `lease` keep the verify/repair behavior.
    #[serde(default)]
    pub sweep: bool,
    #[serde(default, rename = "leaseId")]
    pub lease_id: String,
    /// The pool claim that owns this transaction. Old journals have an empty value and are owned
    /// through `lease_id` alone.
    #[serde(default, rename = "claimId")]
    pub claim_id: String,
    #[serde(default, rename = "replicaId")]
    pub replica_id: u64,
    /// Set when the transaction was seeded from a published store manifest; GC keeps it alive.
    #[serde(default, rename = "sourceManifest")]
    pub source_manifest: Option<String>,
    #[serde(default)]
    pub entries: Vec<Entry>,
    #[serde(skip)]
    pub seen: HashSet<String>,
    #[serde(default, rename = "planDigest")]
    pub plan_digest: Option<String>,
    #[serde(default)]
    pub changes: Vec<Change>,
    #[serde(default)]
    pub needed: Vec<String>,
    /// Foreign paths this plan would delete or overwrite, sorted by path bytes.
    #[serde(default)]
    pub ownership: Vec<OwnershipEntry>,
    #[serde(default, rename = "ownershipDigest")]
    pub ownership_digest: Option<String>,
    #[serde(default, rename = "ownershipRequired")]
    pub ownership_required: bool,
    /// The grant this transaction will write together with its generation, when one was accepted.
    #[serde(default, rename = "ownershipGrant")]
    pub ownership_grant: Option<OwnershipGrant>,
    /// Mount points and similar paths the scan kept and the commit must report.
    #[serde(default)]
    pub retained: Vec<RetainedEntry>,
    #[serde(rename = "startedAt")]
    pub started_at: u64,
}

/// A controller's request to write a durable ownership grant with a commit.
#[derive(Debug, Clone, Deserialize)]
pub struct GrantRequest {
    #[serde(rename = "matcherDigest")]
    pub matcher_digest: String,
    #[serde(rename = "foreignDigest")]
    pub foreign_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepSkip {
    pub path: String,
    pub reason: String,
}

#[allow(dead_code)]
pub fn begin(
    replica: &Replica,
    policy: Policy,
    base_generation: u64,
    txn_id: &str,
    claim_id: &str,
) -> Result<TxnRecord, String> {
    begin_with_entries(
        replica,
        policy,
        base_generation,
        txn_id,
        claim_id,
        None,
        None,
        Vec::new(),
        false,
    )
}

/// Begin a transaction seeded from a published manifest. This is the `known` mode: the controller
/// skips `sync.entries` and plans/commits against the seeded entries.
#[allow(clippy::too_many_arguments)]
pub fn begin_with_entries(
    replica: &Replica,
    policy: Policy,
    base_generation: u64,
    txn_id: &str,
    claim_id: &str,
    source_manifest: Option<String>,
    matcher_digest: Option<String>,
    entries: Vec<Entry>,
    sweep: bool,
) -> Result<TxnRecord, String> {
    if workspace::read_journal(&replica.state)?.is_some() {
        return Err("RECOVERY_REQUIRED workspace has an unfinished transaction".into());
    }
    if replica.generation != base_generation {
        return Err(format!(
            "GENERATION_MISMATCH expected {base_generation} actual {}",
            replica.generation
        ));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);
    let record = TxnRecord {
        txn_id: txn_id.to_string(),
        workspace: replica.workspace_id.clone(),
        base_generation,
        phase: "entries".into(),
        policy,
        matcher_digest,
        sweep,
        lease_id: claim_id.to_string(),
        claim_id: claim_id.to_string(),
        replica_id: replica.id,
        source_manifest,
        entries,
        seen: HashSet::new(),
        plan_digest: None,
        changes: Vec::new(),
        needed: Vec::new(),
        ownership: Vec::new(),
        ownership_digest: None,
        ownership_required: false,
        ownership_grant: None,
        retained: Vec::new(),
        started_at: now,
    };
    {
        let _lock = workspace::registry_lock()?;
        persist(replica, &record)?;
    }
    Ok(record)
}

pub fn add_entries(
    record: &mut TxnRecord,
    entries: Vec<Entry>,
    replica: &Replica,
) -> Result<(), String> {
    if record.phase != "entries" {
        return Err("INVALID_REQUEST entries are only accepted before plan".into());
    }
    if record.seen.is_empty() && !record.entries.is_empty() {
        record.seen = record
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
    }
    // The invariant path streams a manifest the controller already filtered with the agent's
    // compiled AST. An excluded entry means the controller evaluated a different policy, which is
    // a contract violation and must never be repaired silently. Store-seeded (`known`) entries
    // and legacy transactions (no matcher digest) keep the filtering behavior.
    let streamed_contract = record.matcher_digest.is_some() && record.source_manifest.is_none();
    let compiled = if streamed_contract {
        Some(record.policy.compile()?)
    } else {
        None
    };
    for entry in entries {
        entry.validate()?;
        if let Some(policy) = &compiled {
            if policy.is_excluded(&entry.path, entry.is_dir()) {
                return Err(format!(
                    "INVALID_REQUEST streamed entry {} is excluded by matcher {}",
                    entry.path,
                    record.matcher_digest.as_deref().unwrap_or_default()
                ));
            }
        }
        if !record.seen.insert(entry.path.clone()) {
            return Err(format!("duplicate entry {}", entry.path));
        }
        record.entries.push(entry);
        if record.entries.len() > 500_000 {
            return Err("RESOURCE_EXHAUSTED manifest exceeds 500000 entries".into());
        }
    }
    let _ = replica;
    Ok(())
}

/// Reject an unsafe parent before a journal is written. The leaf itself may be any existing type:
/// a file, directory or symlink transition is resolved by the delete pass, not by a recursive
/// replacement. A parent that the desired manifest turns into a directory is allowed even while it
/// is still a file, because the delete pass removes it before directory creation.
fn validate_actual_target(
    root: &Path,
    entry: &Entry,
    desired_dirs: &HashSet<&str>,
) -> Result<(), String> {
    let segments: Vec<&str> = entry.path.split('/').collect();
    let mut current = root.to_path_buf();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        current.push(segment);
        let relative = current
            .strip_prefix(root)
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("PATH_UNSAFE {} traverses a symlink", entry.path));
            }
            Ok(metadata) if !metadata.is_dir() => {
                if !desired_dirs.contains(relative.as_str()) {
                    return Err(format!(
                        "PATH_UNSAFE {} has a non-directory parent",
                        entry.path
                    ));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_message(error)),
        }
    }
    Ok(())
}

fn validate_actual_targets(record: &TxnRecord, replica: &Replica) -> Result<(), String> {
    let desired_dirs: HashSet<&str> = record
        .entries
        .iter()
        .filter(|entry| entry.is_dir())
        .map(|entry| entry.path.as_str())
        .collect();
    for entry in &record.entries {
        validate_actual_target(&replica.root, entry, &desired_dirs)?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct PlanResult {
    pub plan_digest: String,
    pub changes: Vec<Change>,
    pub needed: Vec<String>,
    pub ownership: Vec<OwnershipEntry>,
    pub ownership_digest: String,
    pub ownership_required: bool,
}

pub fn plan(record: &mut TxnRecord, replica: &Replica) -> Result<PlanResult, SyncError> {
    // Only the invariant contract classifies names and ownership. A claim or lease transaction
    // never probes the filesystem and never rejects a pair the destination folds together.
    let probe = if record.sweep {
        probe::probe_root(&replica.root)
    } else {
        FsProbe::exact()
    };
    let result = compute(record, replica, &probe)?;
    {
        let _lock = workspace::registry_lock()?;
        persist(replica, record)?;
    }
    Ok(result)
}

/// Find two desired entries in one directory whose names the destination filesystem folds together.
///
/// The comparison runs before a journal is written, so a collision is refused while the tree is
/// untouched. A collision is only possible when the probe reports a folding filesystem; an exact
/// filesystem keeps `Foo` and `foo` as two ordinary entries.
fn name_collision(desired: &Manifest, probe: &FsProbe) -> Option<(String, String, &'static str)> {
    if !probe.folds() {
        return None;
    }
    let mut directories: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for entry in &desired.entries {
        let (parent, name) = match entry.path.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", entry.path.as_str()),
        };
        directories.entry(parent).or_default().push(name);
    }
    let mut collisions: Vec<(String, String, &'static str)> = Vec::new();
    for names in directories.values() {
        let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for name in names {
            groups
                .entry(probe::fold_name(name, probe))
                .or_default()
                .push(name);
        }
        for folded in groups.values() {
            if folded.len() < 2 {
                continue;
            }
            let left = folded[0];
            let right = folded[1];
            if let Some(kind) = probe::fold_kind(left, right, probe) {
                let mut pair = [left.to_string(), right.to_string()];
                pair.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
                collisions.push((pair[0].clone(), pair[1].clone(), kind));
            }
        }
    }
    collisions.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    collisions.into_iter().next()
}

/// Compute a plan without writing a journal. Used by the read-only preview.
pub fn compute(
    record: &mut TxnRecord,
    replica: &Replica,
    probe: &FsProbe,
) -> Result<PlanResult, SyncError> {
    if record.phase != "entries" {
        return Err(SyncError::new("INVALID_REQUEST", "plan already computed"));
    }
    let policy = record.policy.compile()?;
    // Excluded entries are unmanaged: remove them before the plan, store completion, residual
    // repair and published manifest. A materialization must never write an excluded local file.
    // Streamed entries under a verified matcher digest were already filtered by the controller;
    // an excluded entry there is rejected in `add_entries`, not filtered here. Store-seeded and
    // legacy transactions keep the filtering step.
    let streamed_contract = record.matcher_digest.is_some() && record.source_manifest.is_none();
    let desired_entries: Vec<Entry> = if streamed_contract {
        record.entries.clone()
    } else {
        record
            .entries
            .iter()
            .filter(|entry| !policy.is_excluded(&entry.path, entry.is_dir()))
            .cloned()
            .collect()
    };
    let desired = Manifest::from_entries(desired_entries)?;

    // A folding destination filesystem cannot hold two names that fold to one entry. Refuse the
    // pair before anything is written; an exact filesystem keeps both. Only the invariant contract
    // checks this: a claim or lease keeps the pre-invariant wire behavior.
    if record.sweep {
        if let Some((left, right, fold)) = name_collision(&desired, probe) {
            return Err(SyncError::with_data(
                "NAME_COLLISION",
                format!(
                    "{left} and {right} fold to one name on the destination filesystem ({fold})"
                ),
                json!({"paths": [left, right], "fold": fold}),
            ));
        }
    }

    let desired_dirs: HashSet<&str> = desired
        .entries
        .iter()
        .filter(|entry| entry.is_dir())
        .map(|entry| entry.path.as_str())
        .collect();
    let old: BTreeMap<&str, &Entry> = replica
        .manifest
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut changes = Vec::new();
    let mut needed: Vec<String> = Vec::new();
    let mut seen = HashSet::new();

    for entry in &desired.entries {
        validate_actual_target(&replica.root, entry, &desired_dirs)?;
        seen.insert(entry.path.as_str());
        // The store must be complete for the whole desired manifest, not only for changed paths.
        // This is what repairs a legacy/adopted workspace whose tree already matches but whose
        // content-addressed store has no blobs yet.
        if let Some(digest) = &entry.digest {
            if !store::blob_path(&replica.store, digest).exists() {
                needed.push(digest.clone());
            }
        }
        match old.get(entry.path.as_str()) {
            None => {
                changes.push(Change {
                    action: "add".into(),
                    path: entry.path.clone(),
                });
            }
            Some(previous) => {
                // A file/directory/symlink transition is an ordinary update: the delete pass
                // removes the old type before the directory pass or the write pass creates the new
                // one.
                if !same_entry(previous, entry) {
                    changes.push(Change {
                        action: "update".into(),
                        path: entry.path.clone(),
                    });
                }
            }
        }
    }

    if policy.delete_managed {
        for previous in &replica.manifest.entries {
            if seen.contains(previous.path.as_str()) {
                continue;
            }
            if policy.is_excluded(&previous.path, previous.is_dir())
                || policy.is_preserved(&previous.path, previous.is_dir())
            {
                continue;
            }
            changes.push(Change {
                action: "delete".into(),
                path: previous.path.clone(),
            });
        }
    }

    changes.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    needed.sort();
    needed.dedup();
    let scan = classify_ownership(
        replica,
        &desired,
        &record.policy,
        &policy,
        probe,
        record.sweep,
    )?;
    let plan_digest = digest_of_changes_and_ownership(&changes, &scan.entries);

    record.phase = "planned".into();
    record.plan_digest = Some(plan_digest.clone());
    record.changes = changes.clone();
    record.needed = needed.clone();
    record.ownership = scan.entries.clone();
    record.ownership_digest = Some(scan.digest.clone());
    record.ownership_required = scan.required;
    record.retained = scan.retained.clone();
    record.entries = desired.entries;
    Ok(PlanResult {
        plan_digest,
        changes,
        needed,
        ownership: scan.entries,
        ownership_digest: scan.digest,
        ownership_required: scan.required,
    })
}

fn empty_scan() -> OwnershipScan {
    OwnershipScan {
        entries: Vec::new(),
        digest: ownership::digest(&[]),
        required: false,
        retained: Vec::new(),
    }
}

fn classify_ownership(
    replica: &Replica,
    desired: &Manifest,
    policy: &Policy,
    compiled: &crate::model::CompiledPolicy,
    probe: &FsProbe,
    sweep: bool,
) -> Result<OwnershipScan, SyncError> {
    if !sweep {
        // A claim or lease never classifies, never requires a grant and never sweeps.
        return Ok(empty_scan());
    }
    if !probe.preserving && !probe.folds() {
        // The filesystem rewrites names arbitrarily, so no manifest path can be trusted and the
        // invariant cannot be established.
        return Err(SyncError::with_data(
            "UNSUPPORTED_METADATA",
            "the destination filesystem does not preserve names; the invariant cannot be established",
            json!({"reason": "non-preserving"}),
        ));
    }
    if !replica.root.exists() {
        // A preview of an absent replica has no disk to classify.
        return Ok(empty_scan());
    }
    let current_policy_digest = policy_digest(policy)?;
    ownership::scan(&ownership::ScanInput {
        root: &replica.root,
        previous: &replica.manifest,
        desired,
        policy: compiled,
        origin: replica.origin,
        previous_policy: replica.policy.as_ref(),
        previous_policy_digest: replica.policy_digest.as_deref(),
        current_policy_digest: &current_policy_digest,
        probe,
    })
    .map_err(|error| match error {
        ownership::ScanError::Io(message) => SyncError::from(message),
        ownership::ScanError::Unsupported { path, reason } => SyncError::with_data(
            "UNSUPPORTED_METADATA",
            format!("{reason} at {path} cannot be represented in a manifest"),
            json!({"path": path, "reason": reason}),
        ),
    })
}

fn same_entry(left: &Entry, right: &Entry) -> bool {
    if left.kind != right.kind {
        return false;
    }
    let same_mode = desired_mode(&left.mode, 0) == desired_mode(&right.mode, 0);
    match left.kind.as_str() {
        // Directory and symlink mtimes are metadata noise, not a managed-content change.
        "dir" => same_mode,
        "symlink" => same_mode && left.link == right.link,
        _ => match (left.digest.as_deref(), right.digest.as_deref()) {
            (Some(a), Some(b)) => a == b && same_mode,
            // Legacy entries without a digest have no content identity. Size is the remaining
            // signal; mtime is metadata noise and the 0o7000 bits are not part of the mode.
            _ => left.size == right.size && same_mode,
        },
    }
}

fn digest_of_changes_and_ownership(changes: &[Change], ownership: &[OwnershipEntry]) -> String {
    let mut hasher = Sha256::new();
    for change in changes {
        hasher.update(change.action.as_bytes());
        hasher.update(b"\0");
        hasher.update(change.path.as_bytes());
        hasher.update(b"\n");
    }
    for entry in ownership {
        hasher.update(entry.action.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.kind.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.path.as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn blob_dir(replica: &Replica) -> PathBuf {
    store::blob_dir(&replica.store)
}

pub fn blob_path(replica: &Replica, digest: &str) -> PathBuf {
    store::blob_path(&replica.store, digest)
}

#[cfg(test)]
pub fn put_blob(replica: &Replica, digest: &str, bytes: &[u8]) -> Result<(), String> {
    store::put_blob(&replica.state, digest, bytes)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn root_mismatch(replica: &Replica, expected: RootIdentity, actual: RootIdentity) -> SyncError {
    SyncError::with_data(
        "ROOT_MISMATCH",
        format!(
            "the root inode at {} changed; expected dev {} ino {}, found dev {} ino {}",
            replica.root.display(),
            expected.dev,
            expected.ino,
            actual.dev,
            actual.ino
        ),
        json!({
            "root": replica.root.to_string_lossy(),
            "expected": expected,
            "actual": actual,
        }),
    )
}

/// A recorded root identity is fatal before apply. A legacy state without one adopts the current
/// identity at its next commit.
fn check_root_identity(replica: &Replica) -> Result<Option<RootIdentity>, SyncError> {
    let current = workspace::current_root_identity(&replica.root);
    if let (Some(expected), Some(actual)) = (replica.root_identity, current) {
        if expected != actual {
            return Err(root_mismatch(replica, expected, actual));
        }
    }
    Ok(current)
}

fn ownership_required(replica: &Replica, matcher_digest: &str, scan: &OwnershipScan) -> SyncError {
    let paths: Vec<Value> = scan
        .entries
        .iter()
        .take(100)
        .map(|entry| json!({"path": entry.path, "type": entry.kind, "action": entry.action}))
        .collect();
    SyncError::with_data(
        "OWNERSHIP_REQUIRED",
        format!(
            "{} foreign path(s) need an ownership grant for matcher {}; inspect them and grant explicitly",
            scan.entries.len(),
            matcher_digest
        ),
        json!({
            "replicaId": replica.id,
            "matcherDigest": matcher_digest,
            "baseManifestDigest": replica.manifest.digest,
            "foreignDigest": scan.digest,
            "count": scan.entries.len(),
            "paths": paths,
            "truncated": scan.entries.len() > 100,
        }),
    )
}

/// Validate or create the durable grant this plan needs.
///
/// A grant is durable per matcher digest: once the state holds one for the current matcher and the
/// current root identity, later foreign paths under that matcher are covered. A supplied grant is
/// accepted only for the recomputed set.
fn resolve_grant(
    replica: &Replica,
    scan: &OwnershipScan,
    request: Option<&GrantRequest>,
    current_matcher: &str,
) -> Result<Option<OwnershipGrant>, SyncError> {
    let current_root = check_root_identity(replica)?;
    let durable = match (&replica.ownership, current_root) {
        (Some(grant), Some(root))
            if grant.matcher_digest == current_matcher && replica.root_identity == Some(root) =>
        {
            Some(grant.clone())
        }
        _ => None,
    };
    if !scan.required {
        return Ok(durable.or_else(|| replica.ownership.clone()));
    }
    if let Some(grant) = durable {
        return Ok(Some(grant));
    }
    let Some(request) = request else {
        return Err(ownership_required(replica, current_matcher, scan));
    };
    if request.matcher_digest != current_matcher || request.foreign_digest != scan.digest {
        return Err(ownership_required(replica, current_matcher, scan));
    }
    Ok(Some(OwnershipGrant {
        matcher_digest: current_matcher.to_string(),
        foreign_digest: scan.digest.clone(),
        granted_at: now_ms(),
    }))
}

pub fn commit(
    record: &mut TxnRecord,
    replica: &mut Replica,
    plan_digest: &str,
    grant: Option<&GrantRequest>,
) -> Result<(u64, String, Vec<SweepSkip>), SyncError> {
    if record.phase != "planned" {
        return Err(SyncError::new(
            "INVALID_REQUEST",
            "commit requires a planned transaction",
        ));
    }
    if record.plan_digest.as_deref() != Some(plan_digest) {
        return Err(SyncError::new("PLAN_MISMATCH", "planDigest does not match"));
    }
    ensure_blobs(record, replica)?;
    validate_actual_targets(record, replica)?;
    let desired = Manifest::from_entries(record.entries.clone())?;
    store::validate_manifest_blobs(&replica.store, &desired)?;
    let policy = record.policy.compile()?;

    // Recompute the ownership set under the claim. The plan digest binds it, so a path that
    // appeared or disappeared since the plan is a stale plan, not a silent delete. A replaced
    // inode keeps the same set and is handled per entry during apply. A claim or lease keeps an
    // empty set and never resolves a grant.
    let probe = if record.sweep {
        probe::probe_root(&replica.root)
    } else {
        FsProbe::exact()
    };
    let scan = classify_ownership(
        replica,
        &desired,
        &record.policy,
        &policy,
        &probe,
        record.sweep,
    )?;
    if record.ownership_digest.as_deref() != Some(scan.digest.as_str()) {
        return Err(SyncError::new(
            "PLAN_MISMATCH",
            "the ownership set changed since the plan; plan again",
        ));
    }
    let accepted = if record.sweep {
        let current_matcher = crate::model::matcher_digest_for(&record.policy.excludes)?;
        resolve_grant(replica, &scan, grant, &current_matcher)?
    } else {
        None
    };
    // A root replaced since the journal was written must not receive an apply under any contract.
    check_root_identity(replica)?;
    // Keep the plan's entries: their recorded identity is the TOCTOU guard for the sweep. The
    // digest covers path/type/action only, so a replaced inode still matches the plan. Without a
    // sweep there is no ownership entry at all.
    if !record.sweep {
        record.ownership = Vec::new();
        record.retained = Vec::new();
    } else {
        record.retained = scan.retained.clone();
    }
    record.ownership_digest = Some(scan.digest.clone());
    record.ownership_required = scan.required;
    record.ownership_grant = accepted;

    // The apply phase is recorded first: a crash from here on is recovered by completion. An empty
    // plan verifies against the desired manifest in `finish`; it must not verify the old manifest,
    // which could repair a path the current policy excludes. A verification failure clears the
    // journal there.
    record.phase = "applying".into();
    {
        let _lock = workspace::registry_lock()?;
        persist(replica, record)?;
    }
    fault_point()?;
    finish(record, replica, desired, policy)
}

/// Complete a transaction whose journal says applying. The apply is idempotent.
pub fn resume(
    record: &mut TxnRecord,
    replica: &mut Replica,
) -> Result<(u64, String, Vec<SweepSkip>), SyncError> {
    if record.phase != "applying" {
        return Err(SyncError::new(
            "INVALID_REQUEST",
            "transaction is not in apply",
        ));
    }
    if record.changes.is_empty() {
        if let Err(error) = ensure_blobs(record, replica) {
            let _lock = workspace::registry_lock()?;
            workspace::clear_journal(&replica.state)?;
            return Err(error.into());
        }
    } else {
        ensure_blobs(record, replica)?;
    }
    // A root replaced since the journal was written must not receive a resume.
    check_root_identity(replica)?;
    // An older `claim` journal may carry an ownership set. Without the invariant flag it must not
    // sweep on recovery either.
    if !record.sweep {
        record.ownership = Vec::new();
        record.retained = Vec::new();
    }
    let desired = Manifest::from_entries(record.entries.clone())?;
    let policy = record.policy.compile()?;
    fault_point()?;
    finish(record, replica, desired, policy)
}

/// Read a replica's journal and complete an interrupted apply. Used when a derived replica heals
/// under a new claim.
pub fn recover_replica(replica: &mut Replica) -> Result<(), SyncError> {
    let _store_guard = store::lock_shared(&replica.store)?;
    let Some(value) = workspace::read_journal(&replica.state)? else {
        return Ok(());
    };
    let mut record: TxnRecord = serde_json::from_value(value)
        .map_err(|error| SyncError::new("STORE_CORRUPT", format!("journal is corrupt: {error}")))?;
    if record.phase != "applying" {
        let _lock = workspace::registry_lock()?;
        workspace::clear_journal(&replica.state)?;
        return Ok(());
    }
    resume(&mut record, replica)?;
    Ok(())
}

fn ensure_blobs(record: &TxnRecord, replica: &Replica) -> Result<(), String> {
    for digest in &record.needed {
        if !store::blob_path(&replica.store, digest).exists() {
            return Err(format!("BLOB_MISSING {digest}"));
        }
    }
    Ok(())
}

/// Test-only fault injection, selected by FLEET_AGENT_FAULT. Never set in production.
fn fault_point() -> Result<(), String> {
    match std::env::var("FLEET_AGENT_FAULT").as_deref() {
        Ok("crash:applying") => std::process::abort(),
        Ok("disk-full:applying") => Err("DISK_FULL simulated for fault injection".into()),
        _ => Ok(()),
    }
}

/// Verify the desired managed tree before a commit writes a new baseline. A trusted cache keeps
/// the cheap stat comparison for unchanged paths. Without one, regular files are hashed against
/// their desired digests. Drift is repaired from the store; capture only happens afterwards.
fn verify_for_commit(
    replica: &Replica,
    manifest: &Manifest,
    changes: &[Change],
    mtime_watermark: &mut i64,
) -> Result<(), String> {
    let cache = stat::read(&replica.stat_file());
    let trusted = cache
        .as_ref()
        .map(|cache| cache.describes(replica.generation, &replica.manifest.digest))
        .unwrap_or(false);
    if trusted {
        let cache = cache.as_ref().expect("trusted cache is present");
        let changed: HashSet<&str> = changes.iter().map(|change| change.path.as_str()).collect();
        let drift = stat::mismatches(&replica.root, manifest, cache)?;
        let repair: Vec<String> = drift
            .into_iter()
            .filter(|path| !changed.contains(path.as_str()))
            .collect();
        repair_drift(replica, manifest, &repair, mtime_watermark)?;
    } else {
        // Missing or corrupt derived cache: fully re-verify, including same-size content.
        let drift = stat::manifest_mismatches(&replica.root, manifest, true)?;
        repair_drift(replica, manifest, &drift, mtime_watermark)?;
    }
    // Apply should have produced every managed path. Repair any residual structural difference
    // before the baseline is captured; a capture must never record a missing or wrong path.
    let residual = stat::manifest_mismatches(&replica.root, manifest, false)?;
    repair_drift(replica, manifest, &residual, mtime_watermark)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvariantMode {
    /// A commit: apply the planned changes and sweep, then verify the whole desired tree.
    Commit,
    /// A point of use without a manifest change: verify/repair, then sweep the planned entries.
    VerifyOnly,
}

pub struct InvariantInput<'a> {
    pub desired: &'a Manifest,
    pub changes: &'a [Change],
    pub policy: &'a crate::model::CompiledPolicy,
    pub ownership: &'a [OwnershipEntry],
    pub retained: &'a [RetainedEntry],
    pub mtime_watermark: &'a mut i64,
    pub mode: InvariantMode,
}

/// The one establish-invariant path: verify, repair and sweep.
///
/// A commit applies its planned changes through the delete/directory/write order and then verifies
/// the whole desired tree. A point of use has no planned change: it verifies and repairs the
/// managed tree first, then removes the planned foreign entries. A verification failure on the
/// commit path clears the journal; exec and no-op callers have none.
pub fn establish_invariant(
    replica: &mut Replica,
    input: InvariantInput<'_>,
) -> Result<Vec<SweepSkip>, SyncError> {
    match input.mode {
        InvariantMode::VerifyOnly => {
            verify_and_repair(replica)?;
            sweep_entries(replica, input.ownership, input.retained)
        }
        InvariantMode::Commit if input.changes.is_empty() => {
            if let Err(error) =
                verify_for_commit(replica, input.desired, &[], input.mtime_watermark)
                    .map_err(SyncError::from)
            {
                let _lock = workspace::registry_lock()?;
                workspace::clear_journal(&replica.state)?;
                return Err(error);
            }
            sweep_entries(replica, input.ownership, input.retained)
        }
        InvariantMode::Commit => {
            let skipped = apply(
                replica,
                input.desired,
                input.changes,
                input.policy,
                input.mtime_watermark,
                input.ownership,
                input.retained,
            )
            .map_err(SyncError::from)?;
            store::validate_manifest_blobs(&replica.store, input.desired)?;
            // A command may have changed unchanged managed paths since the last commit. Verify
            // every desired path (hashing unchanged files when no trusted baseline exists) and
            // repair before publishing or capturing, so a commit never blesses drift.
            verify_for_commit(replica, input.desired, input.changes, input.mtime_watermark)?;
            Ok(skipped)
        }
    }
}

/// Execute the sweep of a pure verification pass (an empty plan). Only planned entries are
/// touched, a missing path is already done, and a per-entry conflict is reported instead of
/// aborting the pass.
fn sweep_entries(
    replica: &Replica,
    ownership: &[OwnershipEntry],
    retained: &[RetainedEntry],
) -> Result<Vec<SweepSkip>, SyncError> {
    use std::os::unix::fs::MetadataExt;
    let root_dev = fs::metadata(&replica.root)
        .map_err(|error| {
            SyncError::new("INTERNAL", format!("cannot stat the replica root: {error}"))
        })?
        .dev();
    let mut skipped: Vec<SweepSkip> = retained
        .iter()
        .filter(|entry| !entry.path.is_empty())
        .map(|entry| SweepSkip {
            path: entry.path.clone(),
            reason: entry.reason.clone(),
        })
        .collect();
    // Deepest first, so a directory is empty when its own turn comes. The ownership list is sorted
    // by path bytes; the stable sort keeps that order within one depth.
    let mut ordered: Vec<&OwnershipEntry> = ownership.iter().collect();
    ordered.sort_by_key(|entry| std::cmp::Reverse(entry.path.matches('/').count()));
    for entry in ordered {
        if entry.action != "delete" {
            continue;
        }
        let target = safe_join(&replica.root, &entry.path).map_err(SyncError::from)?;
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(SyncError::from(io_message(error))),
        };
        if metadata.dev() != root_dev {
            skipped.push(SweepSkip {
                path: entry.path.clone(),
                reason: "mount".into(),
            });
            continue;
        }
        if (entry.dev != 0 || entry.ino != 0)
            && (metadata.dev() != entry.dev || metadata.ino() != entry.ino)
        {
            skipped.push(SweepSkip {
                path: entry.path.clone(),
                reason: "changed".into(),
            });
            continue;
        }
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            match fs::remove_dir(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    let reason = match error.kind() {
                        std::io::ErrorKind::DirectoryNotEmpty => "enotempty",
                        std::io::ErrorKind::PermissionDenied => "eacces",
                        _ => {
                            return Err(SyncError::new(
                                "INTERNAL",
                                format!("cannot remove {}: {error}", entry.path),
                            ))
                        }
                    };
                    skipped.push(SweepSkip {
                        path: entry.path.clone(),
                        reason: reason.into(),
                    });
                }
            }
        } else {
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    let reason = match error.kind() {
                        std::io::ErrorKind::PermissionDenied => "eacces",
                        _ => {
                            return Err(SyncError::new(
                                "INTERNAL",
                                format!("cannot remove {}: {error}", entry.path),
                            ))
                        }
                    };
                    skipped.push(SweepSkip {
                        path: entry.path.clone(),
                        reason: reason.into(),
                    });
                }
            }
        }
    }
    skipped.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    Ok(skipped)
}

fn applied_policy(record: &TxnRecord) -> Result<AppliedPolicy, String> {
    Ok(AppliedPolicy {
        excludes: record.policy.excludes.clone(),
        preserve: record.policy.preserve.clone(),
        delete_managed: record.policy.delete_managed,
        matcher_digest: crate::model::matcher_digest_for(&record.policy.excludes)?,
    })
}

fn finish(
    record: &TxnRecord,
    replica: &mut Replica,
    desired: Manifest,
    policy: crate::model::CompiledPolicy,
) -> Result<(u64, String, Vec<SweepSkip>), SyncError> {
    let generation = if record.changes.is_empty() {
        replica.generation
    } else {
        record.base_generation.saturating_add(1)
    };
    let mut mtime_watermark = mtime_watermark(replica);
    let skipped = establish_invariant(
        replica,
        InvariantInput {
            desired: &desired,
            changes: &record.changes,
            policy: &policy,
            ownership: &record.ownership,
            retained: &record.retained,
            mtime_watermark: &mut mtime_watermark,
            mode: InvariantMode::Commit,
        },
    )?;
    store::publish_manifest(&replica.store, &desired)?;
    let cache = stat::capture(&replica.root, generation, &desired.digest, &desired)?;
    let state = workspace::WorkspaceState {
        root: replica.root.to_string_lossy().to_string(),
        generation,
        manifest_digest: desired.digest.clone(),
        policy_digest: Some(policy_digest(&record.policy)?),
        origin: replica.origin,
        ownership: record
            .ownership_grant
            .clone()
            .or_else(|| replica.ownership.clone()),
        policy: Some(applied_policy(record)?),
        root_identity: workspace::current_root_identity(&replica.root).or(replica.root_identity),
    };
    {
        let _lock = workspace::registry_lock()?;
        workspace::write_json_atomic(&replica.manifest_file(), &desired)?;
        stat::write(&replica.stat_file(), &cache)?;
        workspace::write_json_atomic(&replica.state_file(), &state)?;
        workspace::clear_journal(&replica.state)?;
    }
    replica.generation = generation;
    replica.manifest = desired;
    replica.policy_digest = state.policy_digest;
    replica.ownership = state.ownership;
    replica.policy = state.policy;
    replica.root_identity = state.root_identity;
    Ok((generation, digest_of(&replica.manifest.entries), skipped))
}

/// Highest managed-file mtime the replica has published. A new write must stay above it so a
/// backward system clock cannot make make-style freshness regress.
fn mtime_watermark(replica: &Replica) -> i64 {
    stat::read(&replica.stat_file())
        .map(|cache| {
            cache
                .entries
                .iter()
                .map(|entry| entry.mtime_ns)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Stable digest of the policy that produced a generation, used by the no-op fast path.
///
/// The agent is the compiler: the digest covers the compiled matcher identities, never the raw
/// pattern strings. Field order is declaration order and is part of the canonical encoding.
pub fn policy_digest(policy: &Policy) -> Result<String, String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PolicyIdentity {
        matcher_digest: String,
        preserve_digest: String,
        delete_managed: bool,
    }
    let identity = PolicyIdentity {
        matcher_digest: crate::model::matcher_digest_for(&policy.excludes)
            .map_err(|error| format!("INVALID_REQUEST {error}"))?,
        preserve_digest: crate::model::matcher_digest_for(&policy.preserve)
            .map_err(|error| format!("INVALID_REQUEST {error}"))?,
        delete_managed: policy.delete_managed,
    };
    let bytes = serde_json::to_vec(&identity).map_err(|error| error.to_string())?;
    Ok(format!("sha256:{}", crate::model::sha256_hex(&bytes)))
}

/// Repair drifted paths from the store. All referenced blobs are checked before any path is
/// removed or replaced, so a missing blob aborts the repair without destroying a tree.
fn repair_drift(
    replica: &Replica,
    manifest: &Manifest,
    drift: &[String],
    mtime_watermark: &mut i64,
) -> Result<(), String> {
    let desired: BTreeMap<&str, &Entry> = manifest
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    for path in drift {
        let Some(entry) = desired.get(path.as_str()) else {
            continue;
        };
        if entry.is_dir() {
            apply_directory(replica, entry)?;
            continue;
        }
        if let Some(digest) = &entry.digest {
            if !store::blob_path(&replica.store, digest).exists() {
                return Err(format!("BLOB_MISSING {digest} for {}", entry.path));
            }
        }
        if entry.is_symlink() {
            write_symlink(replica, entry)?;
        } else {
            let digest = entry
                .digest
                .as_deref()
                .ok_or_else(|| format!("BLOB_MISSING entry {} has no digest", entry.path))?;
            write_file_from_blob(
                replica,
                &entry.path,
                digest,
                desired_mode(&entry.mode, 0o644),
                mtime_watermark,
            )?;
        }
    }
    Ok(())
}

/// Verify a replica's managed tree against its stat cache. A mismatch is repaired from the store,
/// never silently accepted. Returns how many paths were repaired.
pub fn verify_and_repair(replica: &mut Replica) -> Result<usize, String> {
    let manifest = replica.manifest.clone();
    let cache_path = replica.stat_file();
    let cache = stat::read(&cache_path);
    let trusted = cache
        .as_ref()
        .map(|cache| cache.describes(replica.generation, &manifest.digest))
        .unwrap_or(false);
    // The stat cache is derived data. Missing, stale and corrupt forms all mean "no trusted
    // baseline": re-verify by content hash, repair, and rebuild. Only authoritative state,
    // manifest and journal corruption is STORE_CORRUPT.
    let drift = if trusted {
        stat::mismatches(
            &replica.root,
            &manifest,
            cache.as_ref().expect("trusted cache is present"),
        )?
    } else {
        stat::manifest_mismatches(&replica.root, &manifest, true)?
    };
    if drift.is_empty() {
        if trusted {
            return Ok(0);
        }
        let fresh = stat::capture(
            &replica.root,
            replica.generation,
            &manifest.digest,
            &manifest,
        )?;
        let _lock = workspace::registry_lock()?;
        stat::write(&cache_path, &fresh)?;
        return Ok(0);
    }
    let mut mtime_watermark = cache
        .as_ref()
        .map(|cache| {
            cache
                .entries
                .iter()
                .map(|entry| entry.mtime_ns)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    repair_drift(replica, &manifest, &drift, &mut mtime_watermark)?;
    let fresh = stat::capture(
        &replica.root,
        replica.generation,
        &manifest.digest,
        &manifest,
    )?;
    {
        let _lock = workspace::registry_lock()?;
        stat::write(&cache_path, &fresh)?;
    }
    Ok(drift.len())
}

/// Verify, repair and sweep at a point of use with no planned manifest change.
pub fn establish_verify_only(
    replica: &mut Replica,
    policy: &Policy,
    ownership: &[OwnershipEntry],
    retained: &[RetainedEntry],
) -> Result<Vec<SweepSkip>, SyncError> {
    let compiled = policy.compile()?;
    let manifest = replica.manifest.clone();
    let mut mtime_watermark = mtime_watermark(replica);
    establish_invariant(
        replica,
        InvariantInput {
            desired: &manifest,
            changes: &[],
            policy: &compiled,
            ownership,
            retained,
            mtime_watermark: &mut mtime_watermark,
            mode: InvariantMode::VerifyOnly,
        },
    )
}

/// The ownership classification of the current manifest under a policy. Used by `sync.begin` to
/// decide whether a no-op is allowed and by `exec.start` before its sweep.
pub fn ownership_scan(replica: &Replica, policy: &Policy) -> Result<OwnershipScan, SyncError> {
    let compiled = policy.compile()?;
    let probe = probe::probe_root(&replica.root);
    classify_ownership(replica, &replica.manifest, policy, &compiled, &probe, true)
}

/// Establish the invariant at a point of use with no planned manifest change: verify, repair and
/// sweep. No new grant can be accepted here; only a durable grant covers foreign paths.
pub fn establish_for_exec(
    replica: &mut Replica,
    policy: &Policy,
) -> Result<Vec<SweepSkip>, SyncError> {
    let compiled = policy.compile()?;
    let manifest = replica.manifest.clone();
    let probe = probe::probe_root(&replica.root);
    let scan = classify_ownership(replica, &manifest, policy, &compiled, &probe, true)?;
    let matcher = crate::model::matcher_digest_for(&policy.excludes)?;
    let current_root = check_root_identity(replica)?;
    let durable = matches!(
        (&replica.ownership, current_root),
        (Some(grant), Some(root))
            if grant.matcher_digest == matcher && replica.root_identity == Some(root)
    );
    if scan.required && !durable {
        return Err(ownership_required(replica, &matcher, &scan));
    }
    establish_verify_only(replica, policy, &scan.entries, &scan.retained)
}

fn apply_directory(replica: &Replica, entry: &Entry) -> Result<(), String> {
    ensure_dir_no_follow(&replica.root, &entry.path)?;
    let target = safe_join(&replica.root, &entry.path)?;
    let desired = desired_mode(&entry.mode, 0o755);
    // Every apply visits every desired directory. `chmod` bumps ctime and invalidates watchers, so
    // correct only a real deviation instead of touching the whole tree on every change.
    let current = fs::symlink_metadata(&target).map_err(io_message)?;
    if current.permissions().mode() & 0o777 != desired {
        set_mode(&target, desired)?;
    }
    Ok(())
}

fn write_symlink(replica: &Replica, entry: &Entry) -> Result<(), String> {
    let target = safe_join(&replica.root, &entry.path)?;
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(format!(
                "UNSUPPORTED_METADATA {} refuses to replace a real directory",
                entry.path
            ));
        }
        fs::remove_file(&target).map_err(io_message)?;
    }
    let link = entry.link.clone().unwrap_or_default();
    std::os::unix::fs::symlink(&link, &target).map_err(io_message)
}

fn disk_type(metadata: &fs::Metadata) -> &'static str {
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

/// One delete pass before directories and writes.
///
/// Managed deletes, sweep deletes and type-changing updates share the pass so they can never race
/// each other: a file that becomes a directory is unlinked before the directory is created, a
/// directory that becomes a file loses its managed children first, and a file/symlink swap unlinks
/// the old inode before the new one is written. Deepest paths run first, so a parent directory is
/// empty when its own turn comes.
fn lenient_join(
    root: &Path,
    relative: &str,
    desired_dirs: &HashSet<&str>,
) -> Result<PathBuf, String> {
    crate::model::validate_path(relative)?;
    let mut path = root.to_path_buf();
    let segments: Vec<&str> = relative.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        path.push(segment);
        if index + 1 == segments.len() {
            break;
        }
        let parent = path
            .strip_prefix(root)
            .map(|value| value.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("PATH_UNSAFE {relative}"));
            }
            Ok(metadata) if !metadata.is_dir() && !desired_dirs.contains(parent.as_str()) => {
                return Err(format!("PATH_UNSAFE {relative}"));
            }
            _ => {}
        }
    }
    Ok(path)
}

#[derive(Default, Clone, Copy)]
struct DeleteTarget {
    type_transition: bool,
    identity: Option<(u64, u64)>,
    ownership: bool,
    /// An ownership overwrite. Its identity guard is fatal: the planned write must not replace a
    /// path that a later process put there.
    overwrite: bool,
}

fn apply(
    replica: &Replica,
    desired: &Manifest,
    changes: &[Change],
    policy: &crate::model::CompiledPolicy,
    mtime_watermark: &mut i64,
    ownership: &[OwnershipEntry],
    retained: &[RetainedEntry],
) -> Result<Vec<SweepSkip>, String> {
    let desired_map: BTreeMap<&str, &Entry> = desired
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let desired_dirs: HashSet<&str> = desired
        .entries
        .iter()
        .filter(|entry| entry.is_dir())
        .map(|entry| entry.path.as_str())
        .collect();

    let mut deletes: BTreeMap<&str, DeleteTarget> = BTreeMap::new();
    for change in changes.iter().filter(|change| change.action == "delete") {
        deletes.insert(change.path.as_str(), DeleteTarget::default());
    }
    // A type-changing update unlinks the old type in the same pass. Comparing against the live
    // filesystem (not only the previous manifest) also repairs a tree a command changed.
    for change in changes.iter().filter(|change| change.action != "delete") {
        let Some(entry) = desired_map.get(change.path.as_str()) else {
            continue;
        };
        let target = lenient_join(&replica.root, &entry.path, &desired_dirs)?;
        if let Ok(metadata) = fs::symlink_metadata(&target) {
            if disk_type(&metadata) != entry.kind {
                deletes
                    .entry(entry.path.as_str())
                    .or_default()
                    .type_transition = true;
            }
        }
    }
    for entry in ownership {
        let target = deletes.entry(entry.path.as_str()).or_default();
        target.ownership = true;
        if entry.action == "overwrite" {
            target.type_transition = true;
            if entry.dev != 0 || entry.ino != 0 {
                target.identity = Some((entry.dev, entry.ino));
                target.overwrite = true;
            }
        } else if entry.dev != 0 || entry.ino != 0 {
            target.identity = Some((entry.dev, entry.ino));
        }
    }
    let mut ordered: Vec<(&str, DeleteTarget)> = deletes.into_iter().collect();
    ordered.sort_by_key(|(path, _)| std::cmp::Reverse(path.matches('/').count()));
    let mut skipped: Vec<SweepSkip> = retained
        .iter()
        .map(|entry| SweepSkip {
            path: entry.path.clone(),
            reason: entry.reason.clone(),
        })
        .collect();
    let root_metadata = fs::metadata(&replica.root).map_err(io_message)?;
    let root_dev = {
        use std::os::unix::fs::MetadataExt;
        root_metadata.dev()
    };
    for (path, target) in ordered {
        let absolute = safe_join(&replica.root, path)?;
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_message(error)),
        };
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != root_dev {
            skipped.push(SweepSkip {
                path: path.to_string(),
                reason: "mount".into(),
            });
            continue;
        }
        if let Some((dev, ino)) = target.identity {
            if metadata.dev() != dev || metadata.ino() != ino {
                if target.overwrite {
                    return Err(format!(
                        "PLAN_MISMATCH {path} was replaced after the plan; plan again"
                    ));
                }
                if target.ownership {
                    skipped.push(SweepSkip {
                        path: path.to_string(),
                        reason: "changed".into(),
                    });
                    continue;
                }
            }
        }
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            match fs::remove_dir(&absolute) {
                Ok(()) => {}
                Err(error) => {
                    let skipped_reason = match error.kind() {
                        std::io::ErrorKind::DirectoryNotEmpty => Some("enotempty"),
                        std::io::ErrorKind::PermissionDenied => Some("eacces"),
                        _ => None,
                    };
                    if target.ownership {
                        skipped.push(SweepSkip {
                            path: path.to_string(),
                            reason: skipped_reason.unwrap_or("changed").into(),
                        });
                    } else if target.type_transition && skipped_reason.is_none() {
                        return Err(format!(
                            "UNSUPPORTED_METADATA {path} refuses to replace a non-empty real directory: {error}"
                        ));
                    } else if target.type_transition && skipped_reason == Some("enotempty") {
                        return Err(format!(
                            "UNSUPPORTED_METADATA {path} refuses to replace a non-empty real directory: {error}"
                        ));
                    }
                    // A preserved or excluded child keeps a plain managed directory alive. The
                    // path is not a content change; a later sync retries after the child leaves.
                }
            }
        } else {
            match fs::remove_file(&absolute) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if target.ownership => {
                    let reason = match error.kind() {
                        std::io::ErrorKind::PermissionDenied => "eacces",
                        _ => "changed",
                    };
                    skipped.push(SweepSkip {
                        path: path.to_string(),
                        reason: reason.into(),
                    });
                }
                Err(error) => return Err(io_message(error)),
            }
        }
    }

    // Directories next, parents before children.
    let mut directories: Vec<&Entry> = desired
        .entries
        .iter()
        .filter(|entry| entry.is_dir())
        .collect();
    directories.sort_by_key(|entry| entry.path.matches('/').count());
    for entry in directories {
        if policy.is_excluded(&entry.path, true) {
            continue;
        }
        apply_directory(replica, entry)?;
    }

    for change in changes.iter().filter(|change| change.action != "delete") {
        match change.action.as_str() {
            "add" | "update" => {
                let Some(entry) = desired_map.get(change.path.as_str()) else {
                    continue;
                };
                if entry.is_dir() {
                    continue;
                }
                if entry.is_symlink() {
                    write_symlink(replica, entry)?;
                    continue;
                }
                let digest = entry
                    .digest
                    .clone()
                    .ok_or_else(|| format!("BLOB_MISSING entry {} has no digest", entry.path))?;
                write_file_from_blob(
                    replica,
                    &entry.path,
                    &digest,
                    desired_mode(&entry.mode, 0o644),
                    mtime_watermark,
                )?;
            }
            _ => {}
        }
    }
    Ok(skipped)
}

fn clone_or_copy(blob: &Path, destination: &mut File) -> Result<(), String> {
    let mut source = File::open(blob).map_err(|_| "BLOB_MISSING".to_string())?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // FICLONE shares extents copy-on-write; it never hardlinks the inode. A filesystem
        // without reflink support returns an error and the copy below is the fallback.
        let cloned =
            unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
        if cloned == 0 {
            return Ok(());
        }
    }
    io::copy(&mut source, destination).map_err(io_message)?;
    Ok(())
}

fn write_file_from_blob(
    replica: &Replica,
    relative: &str,
    digest: &str,
    mode: u32,
    mtime_watermark: &mut i64,
) -> Result<(), String> {
    ensure_parent(&replica.root, relative)?;
    let target = safe_join(&replica.root, relative)?;
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(format!(
                "UNSUPPORTED_METADATA {relative} refuses to replace a real directory"
            ));
        }
    }
    let previous_mtime = fs::symlink_metadata(&target)
        .ok()
        .filter(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        .map(|metadata| stat::mtime_ns(&metadata));
    let temporary = target.with_file_name(format!(
        ".fleet-tmp-{}-{}",
        std::process::id(),
        relative.rsplit('/').next().unwrap_or("file")
    ));
    let blob = store::blob_path(&replica.store, digest);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)
        .map_err(io_message)?;
    clone_or_copy(&blob, &mut file).map_err(|error| {
        if error.starts_with("BLOB_MISSING") {
            format!("BLOB_MISSING {digest}")
        } else {
            error
        }
    })?;
    file.sync_all().map_err(io_message)?;
    // The freshly created temp file usually already has the desired mode (0666 & ~umask). Only
    // chmod on a real deviation: the mode is part of the rename target, so it must be right before
    // the rename and never costs a second metadata write.
    let desired = identity_mode(mode);
    let temporary_mode = fs::symlink_metadata(&temporary)
        .map(|metadata| metadata.permissions().mode() & 0o777)
        .unwrap_or(0);
    if temporary_mode != desired {
        set_mode(&temporary, desired)?;
    }
    // S8: never copy the controller's mtime. A replacement must move forward, even if the system
    // clock stepped backwards, so make-style freshness cannot go stale.
    let floor = previous_mtime.unwrap_or(0).max(*mtime_watermark);
    let mut current = fs::symlink_metadata(&temporary)
        .map(|metadata| stat::mtime_ns(&metadata))
        .unwrap_or(0);
    if current <= floor {
        current = floor.saturating_add(1_000_000);
        set_mtime_ns(&temporary, current)?;
    }
    *mtime_watermark = (*mtime_watermark).max(current);
    fs::rename(&temporary, &target).map_err(io_message)?;
    if let Some(parent) = target.parent() {
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

/// Set a file's mtime without touching its atime. `utimensat` is in libc; no new dependency is
/// needed for the monotonic-mtime rule.
fn set_mtime_ns(path: &Path, nanos: i64) -> Result<(), String> {
    let text = path.to_string_lossy().to_string();
    let c_path = std::ffi::CString::new(text.as_bytes())
        .map_err(|_| "path contains a NUL byte".to_string())?;
    let seconds = nanos.div_euclid(1_000_000_000);
    let remainder = nanos.rem_euclid(1_000_000_000);
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: seconds as libc::time_t,
            tv_nsec: remainder as libc::c_long,
        },
    ];
    let result = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    if result != 0 {
        return Err(format!(
            "could not set mtime on {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn ensure_parent(root: &Path, relative: &str) -> Result<(), String> {
    let parent = match relative.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => return Ok(()),
    };
    ensure_dir_no_follow(root, parent)
}

fn ensure_dir_no_follow(root: &Path, relative: &str) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for segment in relative.split('/') {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!("PATH_UNSAFE {relative} traverses a non-directory"));
                }
            }
            Err(_) => {
                fs::create_dir(&current).map_err(io_message)?;
                set_mode(&current, 0o755)?;
            }
        }
    }
    Ok(())
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, String> {
    crate::model::validate_path(relative)?;
    let mut path = root.to_path_buf();
    let segments: Vec<&str> = relative.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        path.push(segment);
        if index + 1 == segments.len() {
            break;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("PATH_UNSAFE {relative}"));
            }
            _ => {}
        }
    }
    Ok(path)
}

fn parse_mode(mode: &str, default: u32) -> u32 {
    u32::from_str_radix(mode, 8).unwrap_or(default) & 0o7777
}

/// Identity mode: permission bits only. Setuid, setgid and sticky (`0o7000`) are outside a file's
/// identity, so a `4755` entry is written as `0755` and compares equal to `0755`.
fn identity_mode(mode: u32) -> u32 {
    mode & 0o777
}

fn desired_mode(mode: &str, default: u32) -> u32 {
    identity_mode(parse_mode(mode, default))
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_message)
}

fn persist(replica: &Replica, record: &TxnRecord) -> Result<(), String> {
    let value = serde_json::to_value(record).map_err(|error| error.to_string())?;
    workspace::write_journal(&replica.state, &value)
}

pub fn abort(state: &Path) -> Result<(), String> {
    match workspace::read_journal(state)? {
        None => Err("OPERATION_UNKNOWN no transaction".into()),
        Some(value) => {
            let record: TxnRecord =
                serde_json::from_value(value).map_err(|error| error.to_string())?;
            if record.phase == "applying" {
                return Err("RECOVERY_REQUIRED commit already started; complete it".into());
            }
            let _lock = workspace::registry_lock()?;
            workspace::clear_journal(state)
        }
    }
}

pub fn inspect(state: &Path) -> Result<Option<TxnRecord>, String> {
    match workspace::read_journal(state)? {
        None => Ok(None),
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| format!("STORE_CORRUPT journal is corrupt: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sha256_hex;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    fn temp_workspace(name: &str) -> (PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-test-{}-{}", name, std::process::id()));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(state.join("test")).unwrap();
        std::env::set_var("FLEET_AGENT_STATE_DIR", &state);
        (root, state)
    }

    fn replica(root: &Path, state: &Path) -> Replica {
        Replica {
            workspace_id: "test".into(),
            id: 0,
            root: root.to_path_buf(),
            state: state.join("test"),
            store: state.join("test"),
            generation: 0,
            manifest: Manifest::empty(),
            policy_digest: None,
            // A fresh root that `open_workspace` creates without `adopt` is Fleet-created.
            origin: workspace::Origin::Created,
            ownership: None,
            policy: None,
            root_identity: None,
        }
    }

    fn begin_sweep(
        replica: &Replica,
        policy: Policy,
        base_generation: u64,
        txn_id: &str,
        claim_id: &str,
    ) -> Result<TxnRecord, String> {
        begin_with_entries(
            replica,
            policy,
            base_generation,
            txn_id,
            claim_id,
            None,
            None,
            Vec::new(),
            true,
        )
    }

    fn file_entry(path: &str, content: &str) -> (Entry, String) {
        let digest = format!("sha256:{}", sha256_hex(content.as_bytes()));
        (
            Entry {
                path: path.into(),
                kind: "file".into(),
                mode: "0644".into(),
                size: content.len() as u64,
                mtime_ms: 0,
                digest: Some(digest.clone()),
                link: None,
            },
            digest,
        )
    }

    fn dir_entry(path: &str, mode: &str) -> Entry {
        Entry {
            path: path.into(),
            kind: "dir".into(),
            mode: mode.into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: None,
        }
    }

    #[test]
    fn plan_commit_and_idempotent_replan() {
        let (root, state) = temp_workspace("commit");
        let mut replica = replica(&root, &state);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "txn1", "lease").unwrap();
        let (entry, digest) = file_entry("src/app.txt", "hello\n");
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let result = plan(&mut txn, &replica).unwrap();
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.needed, vec![digest.clone()]);
        put_blob(&replica, &digest, b"hello\n").unwrap();
        let (generation, _, _) = commit(&mut txn, &mut replica, &result.plan_digest, None).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(
            fs::read_to_string(root.join("src/app.txt")).unwrap(),
            "hello\n"
        );
        assert!(replica.state.join("stat.json").exists());

        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "txn2", "lease").unwrap();
        let (entry2, _) = file_entry("src/app.txt", "hello\n");
        add_entries(&mut txn2, vec![entry2], &replica).unwrap();
        let result2 = plan(&mut txn2, &replica).unwrap();
        assert!(result2.changes.is_empty());
        abort(&replica.state).unwrap();
    }

    #[test]
    fn type_transitions_use_the_delete_pass_without_unsupported_metadata() {
        let (root, state) = temp_workspace("type-transitions");
        let mut replica = replica(&root, &state);
        let mut first_entries = vec![
            file_entry("file-to-dir", "one").0,
            dir_entry("dir-to-file", "0755"),
            file_entry("dir-to-file/child", "gone next").0,
            Entry {
                path: "link-to-file".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                size: 0,
                mtime_ms: 0,
                digest: None,
                link: Some("target".into()),
            },
            file_entry("file-to-link", "one").0,
        ];
        for (entry, digest) in [
            file_entry("file-to-dir", "one"),
            file_entry("dir-to-file/child", "gone next"),
            file_entry("file-to-link", "one"),
        ] {
            put_blob(&replica, &digest, entry_content(&entry.path)).unwrap();
        }
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, first_entries.split_off(0), &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let mut second = vec![
            dir_entry("file-to-dir", "0755"),
            file_entry("file-to-dir/child", "created after").0,
            file_entry("dir-to-file", "now a file").0,
            file_entry("link-to-file", "now a file").0,
            Entry {
                path: "file-to-link".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                size: 0,
                mtime_ms: 0,
                digest: None,
                link: Some("elsewhere".into()),
            },
        ];
        for (entry, digest) in [
            file_entry("file-to-dir/child", "created after"),
            file_entry("dir-to-file", "now a file"),
            file_entry("link-to-file", "now a file"),
        ] {
            put_blob(&replica, &digest, entry_content(&entry.path)).unwrap();
        }
        let mut txn2 = begin(
            &replica,
            Policy {
                delete_managed: true,
                ..Policy::default()
            },
            1,
            "t2",
            "lease",
        )
        .unwrap();
        add_entries(&mut txn2, second.split_off(0), &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        let (generation, _, _) =
            commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(generation, 2);
        assert!(root.join("file-to-dir").is_dir());
        assert_eq!(
            fs::read(root.join("file-to-dir/child")).unwrap(),
            b"created after"
        );
        assert!(root.join("dir-to-file").is_file());
        assert!(root.join("link-to-file").is_file());
        assert!(fs::symlink_metadata(root.join("file-to-link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(
            inspect(&replica.state).unwrap().is_none(),
            "a completed type transition must clear the journal"
        );
    }

    #[test]
    fn a_case_collision_is_refused_before_a_journal_exists() {
        let (root, state) = temp_workspace("name-collision-case");
        let replica = replica(&root, &state);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        });
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        let (upper, _) = file_entry("Foo.txt", "same");
        let (lower, _) = file_entry("foo.txt", "same");
        add_entries(&mut txn, vec![upper, lower], &replica).unwrap();
        let error = plan(&mut txn, &replica).unwrap_err();
        assert_eq!(error.code, "NAME_COLLISION");
        let data = error.data.unwrap();
        assert_eq!(data["fold"], "case");
        assert_eq!(data["paths"][0], "Foo.txt");
        assert_eq!(data["paths"][1], "foo.txt");
        assert_eq!(
            inspect(&replica.state).unwrap().unwrap().phase,
            "entries",
            "a collision must not advance the journal to planned"
        );
    }

    #[test]
    fn a_normalization_collision_is_refused_before_a_journal_exists() {
        let (root, state) = temp_workspace("name-collision-normalization");
        let replica = replica(&root, &state);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: false,
            normalization_insensitive: true,
            preserving: true,
        });
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        let (nfc, _) = file_entry("caf\u{e9}.txt", "same");
        let (nfd, _) = file_entry("cafe\u{301}.txt", "same");
        add_entries(&mut txn, vec![nfc, nfd], &replica).unwrap();
        let error = plan(&mut txn, &replica).unwrap_err();
        assert_eq!(error.code, "NAME_COLLISION");
        assert_eq!(error.data.unwrap()["fold"], "normalization");
    }

    #[test]
    fn an_exact_filesystem_keeps_case_distinct_names_before_apply() {
        let (root, state) = temp_workspace("name-distinct");
        let mut replica = replica(&root, &state);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe::exact());
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        let (upper, upper_digest) = file_entry("Foo.txt", "upper");
        let (lower, lower_digest) = file_entry("foo.txt", "lower");
        put_blob(&replica, &upper_digest, b"upper").unwrap();
        put_blob(&replica, &lower_digest, b"lower").unwrap();
        add_entries(&mut txn, vec![upper, lower], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert_eq!(planned.changes.len(), 2);
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(fs::read_to_string(root.join("Foo.txt")).unwrap(), "upper");
        assert_eq!(fs::read_to_string(root.join("foo.txt")).unwrap(), "lower");
    }

    fn entry_content(path: &str) -> &'static [u8] {
        match path {
            "file-to-dir" => b"one",
            "dir-to-file/child" => b"gone next",
            "file-to-link" => b"one",
            "file-to-dir/child" => b"created after",
            "dir-to-file" => b"now a file",
            "link-to-file" => b"now a file",
            _ => b"",
        }
    }

    #[test]
    fn a_managed_directory_to_symlink_is_a_type_transition() {
        let (root, state) = temp_workspace("dir-symlink");
        fs::create_dir(root.join("link")).unwrap();
        let mut replica = replica(&root, &state);
        replica.manifest = Manifest::from_entries(vec![Entry {
            path: "link".into(),
            kind: "dir".into(),
            mode: "0755".into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: None,
        }])
        .unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        add_entries(
            &mut txn,
            vec![Entry {
                path: "link".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                size: 0,
                mtime_ms: 0,
                digest: None,
                link: Some("target".into()),
            }],
            &replica,
        )
        .unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(fs::symlink_metadata(root.join("link"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn an_unmanaged_real_directory_is_never_replaced_recursively() {
        let (root, state) = temp_workspace("real-dir");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/keep.txt"), "keep").unwrap();
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Adopted;
        replica.root_identity = workspace::current_root_identity(&root);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        add_entries(
            &mut txn,
            vec![Entry {
                path: "real".into(),
                kind: "symlink".into(),
                mode: "0777".into(),
                size: 0,
                mtime_ms: 0,
                digest: None,
                link: Some("target".into()),
            }],
            &replica,
        )
        .unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED", "{error}");
        assert!(
            root.join("real/keep.txt").exists(),
            "nothing may be deleted before the grant"
        );
    }

    #[test]
    fn generation_mismatch_is_refused() {
        let (root, state) = temp_workspace("generation");
        let replica = replica(&root, &state);
        let error = begin_sweep(&replica, Policy::default(), 5, "txn", "lease").unwrap_err();
        assert!(error.contains("GENERATION_MISMATCH"));
    }

    #[test]
    fn deleted_entries_are_removed_but_preserved_paths_survive() {
        let (root, state) = temp_workspace("delete");
        let mut replica = replica(&root, &state);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        let (a, da) = file_entry("a.txt", "a\n");
        let (b, db) = file_entry("target/keep.bin", "keep\n");
        add_entries(&mut txn, vec![a, b], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        put_blob(&replica, &da, b"a\n").unwrap();
        put_blob(&replica, &db, b"keep\n").unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let policy = Policy {
            excludes: vec![],
            preserve: vec!["target/".into()],
            delete_managed: true,
        };
        let mut txn2 = begin_sweep(&replica, policy, 1, "t2", "lease").unwrap();
        add_entries(&mut txn2, vec![], &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        let deleted: Vec<_> = planned2
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect();
        assert_eq!(deleted, vec!["a.txt"]);
        commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();
        assert!(!root.join("a.txt").exists());
        assert!(root.join("target/keep.bin").exists());
    }

    #[test]
    fn unsafe_entry_paths_are_rejected_before_apply() {
        let (root, state) = temp_workspace("unsafe");
        let replica = replica(&root, &state);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        let mut entry = file_entry("ok.txt", "x").0;
        entry.path = "../escape".into();
        assert!(add_entries(&mut txn, vec![entry], &replica).is_err());
    }

    #[test]
    fn symlinks_are_created_not_followed() {
        let (root, state) = temp_workspace("symlink");
        let mut replica = replica(&root, &state);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        let entry = Entry {
            path: "link".into(),
            kind: "symlink".into(),
            mode: "0777".into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: Some("target".into()),
        };
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(
            fs::read_link(root.join("link")).unwrap().to_string_lossy(),
            "target"
        );

        // A file below a symlinked directory must be refused, never followed.
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        let digest = format!("sha256:{}", sha256_hex(b"x"));
        let file = Entry {
            path: "linkdir/file".into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: 1,
            mtime_ms: 0,
            digest: Some(digest.clone()),
            link: None,
        };
        add_entries(&mut txn2, vec![file], &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        put_blob(&replica, &digest, b"x").unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("linkdir")).unwrap();
        let error = commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "PATH_UNSAFE", "{error}");
    }

    #[test]
    fn commit_repairs_drift_on_unchanged_paths() {
        let (root, state) = temp_workspace("repair-unchanged");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "canonical");
        put_blob(&replica, &da, b"canonical").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![a.clone()], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        fs::write(root.join("a.txt"), b"tampered").unwrap();
        let (b, db) = file_entry("b.txt", "new");
        put_blob(&replica, &db, b"new").unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![a, b], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert_eq!(second_plan.changes.len(), 1, "only b is a planned change");
        commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"canonical");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"new");
    }

    #[test]
    fn noop_commit_repairs_drift_instead_of_blessing_it() {
        let (root, state) = temp_workspace("repair-noop");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "canonical");
        put_blob(&replica, &da, b"canonical").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![a.clone()], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        fs::write(root.join("a.txt"), b"tampered").unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![a], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert!(second_plan.changes.is_empty());
        let (generation, _, _) =
            commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"canonical");
    }

    #[test]
    fn noop_commit_keeps_generation_and_records_stat_baseline() {
        let (root, state) = temp_workspace("noop");
        let mut replica = replica(&root, &state);
        let (entry, digest) = file_entry("a.txt", "x");
        put_blob(&replica, &digest, b"x").unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let (entry2, _) = file_entry("a.txt", "x");
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut txn2, vec![entry2], &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        assert!(planned2.changes.is_empty());
        let (generation, digest, _) =
            commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(digest, replica.manifest.digest);
        assert!(replica.state.join("stat.json").exists());
    }

    #[test]
    fn a_changed_commit_hashes_an_unchanged_file_without_a_baseline() {
        let (root, state) = temp_workspace("commit-hash-no-baseline");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "good");
        let (b, db) = file_entry("b.txt", "one");
        put_blob(&replica, &da, b"good").unwrap();
        put_blob(&replica, &db, b"one").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![a.clone(), b], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        fs::remove_file(replica.stat_file()).unwrap();
        fs::write(root.join("a.txt"), b"BAD!").unwrap();
        let (b_two, db_two) = file_entry("b.txt", "two");
        put_blob(&replica, &db_two, b"two").unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![a.clone(), b_two], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert_eq!(second_plan.changes.len(), 1);
        assert_eq!(second_plan.changes[0].path, "b.txt");
        commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"good");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"two");
        assert!(replica.stat_file().exists());
        let desired = Manifest::from_entries(vec![a, file_entry("b.txt", "two").0]).unwrap();
        assert_eq!(replica.manifest.digest, desired.digest);
    }

    #[test]
    fn a_corrupt_stat_cache_is_rebuilt_by_noop_verification() {
        let (root, state) = temp_workspace("corrupt-stat-noop");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "good");
        put_blob(&replica, &da, b"good").unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![a], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        fs::write(replica.stat_file(), b"not json").unwrap();
        fs::write(root.join("a.txt"), b"BAD!").unwrap();
        let repaired = verify_and_repair(&mut replica).unwrap();
        assert_eq!(repaired, 1);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"good");
        assert!(stat::read(&replica.stat_file()).is_some());
    }

    #[test]
    fn a_corrupt_stat_cache_is_rebuilt_by_a_changed_commit() {
        let (root, state) = temp_workspace("corrupt-stat-commit");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "good");
        let (b, db) = file_entry("b.txt", "one");
        put_blob(&replica, &da, b"good").unwrap();
        put_blob(&replica, &db, b"one").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![a.clone(), b], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        fs::write(replica.stat_file(), b"garbage").unwrap();
        fs::write(root.join("a.txt"), b"BAD!").unwrap();
        let (b_two, db_two) = file_entry("b.txt", "two");
        put_blob(&replica, &db_two, b"two").unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![a, b_two], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"good");
        assert!(stat::read(&replica.stat_file()).is_some());
    }

    #[test]
    fn a_corrupt_manifest_still_reports_store_corrupt() {
        let (root, state) = temp_workspace("corrupt-manifest");
        let mut replica = replica(&root, &state);
        let (a, da) = file_entry("a.txt", "good");
        put_blob(&replica, &da, b"good").unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![a], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        fs::write(replica.manifest_file(), b"not json").unwrap();
        let error = match Replica::load(
            &replica.workspace_id,
            0,
            replica.root.clone(),
            replica.state.clone(),
        ) {
            Ok(_) => panic!("a corrupt manifest must not load"),
            Err(error) => error,
        };
        assert!(error.starts_with("STORE_CORRUPT"), "{error}");
    }

    #[test]
    fn equal_content_with_different_mtimes_adopts_the_desired_manifest() {
        let (root, state) = temp_workspace("metadata-adopt");
        let mut replica = replica(&root, &state);
        let (entry, digest) = file_entry("a.txt", "same");
        put_blob(&replica, &digest, b"same").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![entry.clone()], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();
        let before = fs::metadata(root.join("a.txt")).unwrap();
        let before_ino = before.ino();
        let before_mtime = stat::mtime_ns(&before);

        let mut desired_entry = entry;
        desired_entry.mtime_ms = 9_999;
        let desired = Manifest::from_entries(vec![desired_entry.clone()]).unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![desired_entry], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert!(second_plan.changes.is_empty());
        let (generation, manifest_digest, _) =
            commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(manifest_digest, desired.digest);
        assert_eq!(replica.manifest.digest, desired.digest);
        let after = fs::metadata(root.join("a.txt")).unwrap();
        assert_eq!(after.ino(), before_ino);
        assert_eq!(stat::mtime_ns(&after), before_mtime);
    }

    #[test]
    fn symlink_target_changes_are_updates_and_directory_mtimes_are_not() {
        let (root, state) = temp_workspace("metadata-symlink-dir");
        let mut replica = replica(&root, &state);
        let dir = Entry {
            path: "d".into(),
            kind: "dir".into(),
            mode: "0755".into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: None,
        };
        let link = Entry {
            path: "d/link".into(),
            kind: "symlink".into(),
            mode: "0777".into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: Some("one".into()),
        };
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![dir.clone(), link.clone()], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        let mut dir_desired = dir;
        dir_desired.mtime_ms = 5_000;
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![dir_desired, link.clone()], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert!(second_plan.changes.is_empty());
        commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap();

        let mut link_desired = link;
        link_desired.link = Some("two".into());
        let mut third = begin_sweep(&replica, Policy::default(), 1, "t3", "lease").unwrap();
        add_entries(&mut third, vec![link_desired], &replica).unwrap();
        let third_plan = plan(&mut third, &replica).unwrap();
        assert_eq!(third_plan.changes.len(), 1);
        assert_eq!(third_plan.changes[0].action, "update");
        commit(&mut third, &mut replica, &third_plan.plan_digest, None).unwrap();
        assert_eq!(
            fs::read_link(root.join("d/link"))
                .unwrap()
                .to_string_lossy(),
            "two"
        );
    }

    #[test]
    fn identity_mode_keeps_permission_bits_and_drops_0o7000() {
        assert_eq!(identity_mode(0o600), 0o600);
        assert_eq!(identity_mode(0o4755), 0o755);
        assert_eq!(identity_mode(0o644), 0o644);
        assert_eq!(identity_mode(0o700), 0o700);
        assert_eq!(desired_mode("2750", 0o755), 0o750);
        assert_eq!(desired_mode("not-octal", 0o640), 0o640);
    }

    #[test]
    fn apply_writes_identity_modes_and_preserves_private_modes() {
        let (root, state) = temp_workspace("mode-write");
        let mut replica = replica(&root, &state);
        let mut entries = vec![dir_entry("private-dir", "0700")];
        for (path, mode, content) in [
            ("private.txt", "0600", "private"),
            ("setuid.txt", "4755", "setuid"),
            ("plain.txt", "0644", "plain"),
        ] {
            let (mut entry, digest) = file_entry(path, content);
            entry.mode = mode.into();
            put_blob(&replica, &digest, content.as_bytes()).unwrap();
            entries.push(entry);
        }
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, entries, &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        for (path, expected) in [
            ("private.txt", 0o600),
            ("setuid.txt", 0o755),
            ("plain.txt", 0o644),
            ("private-dir", 0o700),
        ] {
            let mode = fs::symlink_metadata(root.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, expected, "{path}");
        }
    }

    #[test]
    fn same_entry_ignores_mtime_and_compares_the_masked_mode() {
        let (mut plain, _) = file_entry("a.txt", "x");
        plain.mode = "0755".into();
        let mut later = plain.clone();
        later.mtime_ms = 9_999;
        assert!(same_entry(&plain, &later));

        let mut private = plain.clone();
        private.mode = "0600".into();
        assert!(
            !same_entry(&plain, &private),
            "a masked mode deviation is an update"
        );

        let mut setuid = plain.clone();
        setuid.mode = "4755".into();
        assert!(
            same_entry(&plain, &setuid),
            "0o7000 bits are outside the identity"
        );

        let dir = dir_entry("d", "0700");
        let mut dir_later = dir.clone();
        dir_later.mtime_ms = 4_242;
        assert!(same_entry(&dir, &dir_later));
        let mut dir_wrong_mode = dir.clone();
        dir_wrong_mode.mode = "0755".into();
        assert!(!same_entry(&dir, &dir_wrong_mode));

        let link = Entry {
            path: "l".into(),
            kind: "symlink".into(),
            mode: "0777".into(),
            size: 0,
            mtime_ms: 0,
            digest: None,
            link: Some("one".into()),
        };
        let mut link_later = link.clone();
        link_later.mtime_ms = 7;
        assert!(same_entry(&link, &link_later));
        let mut link_retargeted = link.clone();
        link_retargeted.link = Some("two".into());
        assert!(!same_entry(&link, &link_retargeted));
    }

    #[test]
    fn a_changed_file_does_not_chmod_unchanged_directories() {
        let (root, state) = temp_workspace("dir-ctime");
        let mut replica = replica(&root, &state);
        let mut directories = Vec::new();
        for index in 0..16 {
            directories.push(dir_entry(&format!("d{index}"), "0755"));
            directories.push(dir_entry(&format!("d{index}/nested"), "0755"));
        }
        let names: Vec<String> = directories.iter().map(|entry| entry.path.clone()).collect();
        let paths: Vec<PathBuf> = names.iter().map(|name| root.join(name)).collect();

        // The changed file lives at the root so no recorded directory is its parent. A rename into
        // a directory necessarily bumps that parent's ctime; this test measures the chmod cost.
        let (first, first_digest) = file_entry("changed.txt", "one\n");
        put_blob(&replica, &first_digest, b"one\n").unwrap();
        let mut entries = directories.clone();
        entries.push(first);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, entries, &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let before: Vec<i64> = paths
            .iter()
            .map(|path| stat::ctime_ns(&fs::symlink_metadata(path).unwrap()))
            .collect();

        let (second, second_digest) = file_entry("changed.txt", "two\n");
        put_blob(&replica, &second_digest, b"two\n").unwrap();
        let mut entries = directories;
        entries.push(second);
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut txn2, entries, &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        assert_eq!(planned2.changes.len(), 1);
        commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();

        let after: Vec<i64> = paths
            .iter()
            .map(|path| stat::ctime_ns(&fs::symlink_metadata(path).unwrap()))
            .collect();
        let touched: Vec<&str> = names
            .iter()
            .zip(before.iter().zip(after.iter()))
            .filter(|(_, (before, after))| before != after)
            .map(|(name, _)| name.as_str())
            .collect();
        assert!(
            touched.is_empty(),
            "a one-file change chmoded directories: {touched:?}"
        );
    }

    #[test]
    fn a_directory_with_the_wrong_mode_is_corrected() {
        let (root, state) = temp_workspace("dir-mode");
        let mut replica = replica(&root, &state);
        let dir = dir_entry("d", "0750");
        let (first, first_digest) = file_entry("d/a.txt", "one");
        put_blob(&replica, &first_digest, b"one").unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![dir.clone(), first], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        let target = root.join("d");
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );

        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let (second, second_digest) = file_entry("d/a.txt", "two");
        put_blob(&replica, &second_digest, b"two").unwrap();
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut txn2, vec![dir, second], &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn legacy_entries_without_digests_compare_size_not_mtime_or_special_bits() {
        let base = Entry {
            path: "legacy".into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: 4,
            mtime_ms: 1,
            digest: None,
            link: None,
        };
        let mut later = base.clone();
        later.mtime_ms = 2;
        assert!(same_entry(&base, &later), "mtime is not identity");
        let mut resized = base.clone();
        resized.size = 5;
        assert!(!same_entry(&base, &resized));
        let mut setuid = base.clone();
        setuid.mode = "4644".into();
        assert!(same_entry(&base, &setuid));
    }

    #[test]
    fn a_missing_blob_for_an_unchanged_entry_is_needed_and_commit_is_typed() {
        let (root, state) = temp_workspace("store-repair-needed");
        let mut replica = replica(&root, &state);
        let (entry, digest) = file_entry("a.txt", "store repair");
        put_blob(&replica, &digest, b"store repair").unwrap();
        let mut first = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut first, vec![entry.clone()], &replica).unwrap();
        let first_plan = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &first_plan.plan_digest, None).unwrap();

        fs::remove_file(store::blob_path(&replica.store, &digest)).unwrap();
        let mut second = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut second, vec![entry], &replica).unwrap();
        let second_plan = plan(&mut second, &replica).unwrap();
        assert!(second_plan.changes.is_empty());
        assert_eq!(second_plan.needed, vec![digest.clone()]);
        let error = commit(&mut second, &mut replica, &second_plan.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "BLOB_MISSING", "{error}");
        assert_eq!(inspect(&replica.state).unwrap().unwrap().phase, "planned");
        abort(&replica.state).unwrap();
    }

    #[test]
    fn apply_clones_or_copies_without_sharing_a_blob_inode() {
        use std::os::unix::fs::MetadataExt;

        let (root, state) = temp_workspace("reflink");
        let mut replica = replica(&root, &state);
        let content = b"reflink payload\n";
        let (entry, digest) = file_entry("a.txt", "reflink payload\n");
        put_blob(&replica, &digest, content).unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let blob_path = store::blob_path(&replica.store, &digest);
        let target_path = root.join("a.txt");
        let blob = fs::metadata(&blob_path).unwrap();
        let target = fs::metadata(&target_path).unwrap();
        assert_ne!(
            blob.ino(),
            target.ino(),
            "a replica file must never share the store blob inode"
        );
        assert_eq!(target.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read(&target_path).unwrap(), content);

        fs::write(&target_path, b"changed in the replica").unwrap();
        assert_eq!(
            fs::read(&blob_path).unwrap(),
            content,
            "writing the replica must not alter the store blob"
        );
    }

    fn adopted_replica(root: &Path, state: &Path, files: &[(&str, &str)]) -> Replica {
        let mut replica = replica(root, state);
        replica.origin = workspace::Origin::Adopted;
        replica.root_identity = workspace::current_root_identity(root);
        let mut entries = Vec::new();
        for (path, content) in files {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), content).unwrap();
            entries.push(file_entry(path, content).0);
        }
        replica.manifest = Manifest::from_entries(entries).unwrap();
        replica
    }

    fn set_replica_policy(replica: &mut Replica, policy: &Policy) {
        replica.policy = Some(AppliedPolicy {
            excludes: policy.excludes.clone(),
            preserve: policy.preserve.clone(),
            delete_managed: policy.delete_managed,
            matcher_digest: crate::model::matcher_digest_for(&policy.excludes).unwrap(),
        });
        replica.policy_digest = Some(policy_digest(policy).unwrap());
    }

    fn grant_for(scan: &OwnershipScan, policy: &Policy) -> GrantRequest {
        GrantRequest {
            matcher_digest: crate::model::matcher_digest_for(&policy.excludes).unwrap(),
            foreign_digest: scan.digest.clone(),
        }
    }

    fn scan_now(replica: &Replica, desired: &Manifest, policy: &Policy) -> OwnershipScan {
        let compiled = policy.compile().unwrap();
        let probe = probe::probe_root(&replica.root);
        classify_ownership(replica, desired, policy, &compiled, &probe, true).unwrap()
    }

    fn managed_policy() -> Policy {
        Policy {
            delete_managed: true,
            ..Policy::default()
        }
    }

    #[test]
    fn adopt_consents_to_the_full_scan_but_later_foreign_paths_need_a_grant() {
        let (root, state) = temp_workspace("adopt-consent");
        let mut replica = adopted_replica(
            &root,
            &state,
            &[("keep.txt", "keep"), ("extra.txt", "extra")],
        );
        let policy = managed_policy();
        let (keep, keep_digest) = file_entry("keep.txt", "keep");
        put_blob(&replica, &keep_digest, b"keep").unwrap();

        // M0 minus M_new: the pre-existing file not in the source is an owned managed delete.
        let mut first = begin_sweep(&replica, policy.clone(), 0, "adopt-1", "lease").unwrap();
        add_entries(&mut first, vec![keep.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        assert!(planned.ownership.is_empty());
        assert!(!planned.ownership_required);
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(!root.join("extra.txt").exists());
        assert!(root.join("keep.txt").exists());

        // A path that appeared after M0 is foreign and needs a grant.
        fs::write(root.join("late.txt"), b"late").unwrap();
        let mut second = begin_sweep(&replica, policy.clone(), 1, "adopt-2", "lease").unwrap();
        add_entries(&mut second, vec![keep.clone()], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        assert_eq!(planned2.ownership.len(), 1);
        assert!(planned2.ownership_required);
        let error = commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED", "{error}");
        let data = error.data.unwrap();
        assert_eq!(data["count"], 1);
        assert_eq!(data["paths"][0]["path"], "late.txt");
        assert_eq!(data["paths"][0]["action"], "delete");
        assert!(
            root.join("late.txt").exists(),
            "the grant gate must not mutate"
        );

        // The same scan with the grant digest deletes it and records a durable grant.
        let scan = scan_now(
            &replica,
            &Manifest::from_entries(vec![keep.clone()]).unwrap(),
            &policy,
        );
        let grant = grant_for(&scan, &policy);
        assert_eq!(grant.foreign_digest, data["foreignDigest"]);
        commit(
            &mut second,
            &mut replica,
            &planned2.plan_digest,
            Some(&grant),
        )
        .unwrap();
        assert!(!root.join("late.txt").exists());
        let loaded = Replica::load("test", 0, root.clone(), state.join("test")).unwrap();
        assert_eq!(loaded.origin, workspace::Origin::Adopted);
        assert_eq!(
            loaded.ownership.as_ref().unwrap().matcher_digest,
            grant.matcher_digest
        );

        // The grant is durable per matcher: a later foreign path needs no new grant.
        fs::write(root.join("later.txt"), b"later").unwrap();
        let loaded = Replica::load("test", 0, root.clone(), state.join("test")).unwrap();
        let mut replica = loaded;
        let mut later = begin_sweep(&replica, policy.clone(), 1, "adopt-3", "lease").unwrap();
        add_entries(&mut later, vec![keep], &replica).unwrap();
        let planned4 = plan(&mut later, &replica).unwrap();
        assert_eq!(planned4.ownership.len(), 1);
        commit(&mut later, &mut replica, &planned4.plan_digest, None).unwrap();
        assert!(!root.join("later.txt").exists());
    }

    #[test]
    fn a_legacy_state_without_ownership_fields_is_adopted() {
        let (root, state) = temp_workspace("legacy-state");
        let state_dir = state.join("test");
        fs::create_dir_all(&state_dir).unwrap();
        let manifest = Manifest::from_entries(vec![file_entry("a.txt", "a").0]).unwrap();
        workspace::write_json_atomic(&state_dir.join("manifest.json"), &manifest).unwrap();
        fs::write(
            state_dir.join("state.json"),
            serde_json::json!({
                "root": root.to_string_lossy(),
                "generation": 1,
                "manifestDigest": manifest.digest,
                "policyDigest": null
            })
            .to_string(),
        )
        .unwrap();
        let loaded = Replica::load("test", 0, root, state_dir).unwrap();
        assert_eq!(loaded.origin, workspace::Origin::Adopted);
        assert!(loaded.ownership.is_none());
        assert!(loaded.policy.is_none());
        assert!(loaded.root_identity.is_none());
    }

    #[test]
    fn a_root_identity_mismatch_is_fatal_and_keeps_the_state() {
        let (root, state) = temp_workspace("root-mismatch");
        let mut replica = replica(&root, &state);
        let (entry, digest) = file_entry("a.txt", "one");
        put_blob(&replica, &digest, b"one").unwrap();
        let mut first = begin_sweep(&replica, managed_policy(), 0, "root-1", "lease").unwrap();
        add_entries(&mut first, vec![entry.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        let loaded = Replica::load("test", 0, root.clone(), state.join("test")).unwrap();
        assert!(loaded.root_identity.is_some());
        let replacement = state.join("replacement-root");
        fs::create_dir(&replacement).unwrap();
        fs::remove_dir_all(&root).unwrap();
        fs::rename(&replacement, &root).unwrap();
        let mut replica = loaded;
        let mut second = begin_sweep(&replica, managed_policy(), 1, "root-2", "lease").unwrap();
        add_entries(&mut second, vec![entry], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        let error = commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH", "{error}");
        assert!(
            state.join("test/state.json").exists(),
            "state must not be wiped"
        );
    }

    #[test]
    fn removing_an_exclusion_that_overwrites_an_existing_path_needs_a_grant() {
        let (root, state) = temp_workspace("policy-removal");
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Created;
        replica.root_identity = workspace::current_root_identity(&root);
        let old_policy = Policy {
            excludes: vec!["secret.txt".into()],
            ..managed_policy()
        };
        set_replica_policy(&mut replica, &old_policy);
        fs::write(root.join("secret.txt"), b"secret").unwrap();
        let policy = managed_policy();
        let (entry, digest) = file_entry("secret.txt", "secret");
        put_blob(&replica, &digest, b"secret").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "policy-1", "lease").unwrap();
        add_entries(&mut txn, vec![entry.clone()], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership_required);
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED", "{error}");
        let scan = scan_now(
            &replica,
            &Manifest::from_entries(vec![entry]).unwrap(),
            &policy,
        );
        let grant = grant_for(&scan, &policy);
        commit(&mut txn, &mut replica, &planned.plan_digest, Some(&grant)).unwrap();
        assert_eq!(fs::read(root.join("secret.txt")).unwrap(), b"secret");
        let loaded = Replica::load("test", 0, root, state.join("test")).unwrap();
        assert_eq!(
            loaded.policy.as_ref().unwrap().excludes,
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_empty_ownership_set_needs_no_grant_on_adopted_or_created() {
        let (root, state) = temp_workspace("empty-ownership");
        let mut replica = adopted_replica(&root, &state, &[]);
        let policy = managed_policy();
        let (entry, digest) = file_entry("a.txt", "a");
        put_blob(&replica, &digest, b"a").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "empty-1", "lease").unwrap();
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership.is_empty());
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(root.join("a.txt").exists());
    }

    #[test]
    fn a_changed_policy_digest_without_a_stored_policy_is_conservative() {
        let (root, state) = temp_workspace("conservative-policy");
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Created;
        replica.root_identity = workspace::current_root_identity(&root);
        // No stored policy, and the recorded digest belongs to another policy.
        replica.policy = None;
        replica.policy_digest =
            Some("sha256:0000000000000000000000000000000000000000000000000000000000000000".into());
        fs::write(root.join("x.txt"), b"x").unwrap();
        let policy = managed_policy();
        let (entry, digest) = file_entry("x.txt", "x");
        put_blob(&replica, &digest, b"x").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "conservative-1", "lease").unwrap();
        add_entries(&mut txn, vec![entry.clone()], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership_required);
        workspace::clear_journal(&replica.state).unwrap();
        // The current digest is not conservative: a created replica owns the path.
        let mut replica2 = replica.clone();
        replica2.policy_digest = Some(policy_digest(&policy).unwrap());
        let mut txn2 =
            begin_sweep(&replica2, policy.clone(), 0, "conservative-2", "lease").unwrap();
        add_entries(&mut txn2, vec![entry], &replica2).unwrap();
        let planned2 = plan(&mut txn2, &replica2).unwrap();
        assert!(!planned2.ownership_required);
    }

    #[test]
    fn a_foreign_hardlink_is_only_unlinked_and_a_renamed_managed_file_is_repaired() {
        use std::os::unix::fs::MetadataExt;
        let (root, state) = temp_workspace("hardlink-rename");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (keep, keep_digest) = file_entry("keep.txt", "keep");
        put_blob(&replica, &keep_digest, b"keep").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "link-1", "lease").unwrap();
        add_entries(&mut first, vec![keep.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(
            fs::metadata(root.join("keep.txt")).unwrap().nlink(),
            1,
            "the fixture starts with one link"
        );
        fs::hard_link(root.join("keep.txt"), root.join("foreign-link.txt")).unwrap();
        assert_eq!(fs::metadata(root.join("keep.txt")).unwrap().nlink(), 2);

        let mut second = begin_sweep(&replica, policy.clone(), 1, "link-2", "lease").unwrap();
        add_entries(&mut second, vec![keep.clone()], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        assert_eq!(planned2.ownership.len(), 1);
        assert_eq!(planned2.ownership[0].path, "foreign-link.txt");
        commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap();
        assert!(!root.join("foreign-link.txt").exists());
        assert_eq!(fs::read(root.join("keep.txt")).unwrap(), b"keep");

        // Rename a managed file: the old name is repaired, the new name is foreign.
        fs::rename(root.join("keep.txt"), root.join("moved.txt")).unwrap();
        let mut third = begin_sweep(&replica, policy.clone(), 1, "link-3", "lease").unwrap();
        add_entries(&mut third, vec![keep], &replica).unwrap();
        let planned3 = plan(&mut third, &replica).unwrap();
        assert_eq!(
            planned3
                .ownership
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["moved.txt"]
        );
        commit(&mut third, &mut replica, &planned3.plan_digest, None).unwrap();
        assert!(!root.join("moved.txt").exists());
        assert_eq!(fs::read(root.join("keep.txt")).unwrap(), b"keep");
    }

    #[test]
    fn classification_does_not_depend_on_the_stat_cache() {
        let (root, state) = temp_workspace("stat-independent");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (keep, keep_digest) = file_entry("keep.txt", "keep");
        put_blob(&replica, &keep_digest, b"keep").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "stat-1", "lease").unwrap();
        add_entries(&mut first, vec![keep.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();

        let desired = Manifest::from_entries(vec![keep]).unwrap();
        let with_cache = scan_now(&replica, &desired, &policy);
        fs::write(replica.stat_file(), b"not json").unwrap();
        let with_corrupt = scan_now(&replica, &desired, &policy);
        fs::write(
            replica.stat_file(),
            serde_json::json!({"generation": 0, "manifestDigest": "sha256:stale", "entries": []})
                .to_string(),
        )
        .unwrap();
        let with_stale = scan_now(&replica, &desired, &policy);
        assert_eq!(with_cache.digest, with_corrupt.digest);
        assert_eq!(with_cache.digest, with_stale.digest);
        assert_eq!(with_cache.entries.len(), 1);
    }

    #[test]
    fn a_folded_disk_name_is_an_alias_and_is_never_deleted() {
        let (root, state) = temp_workspace("alias");
        let mut replica = adopted_replica(&root, &state, &[]);
        replica.manifest = Manifest::from_entries(vec![file_entry("Foo", "foo").0]).unwrap();
        fs::write(root.join("foo"), b"foo").unwrap();
        let policy = managed_policy();
        let (entry, digest) = file_entry("Foo", "foo");
        put_blob(&replica, &digest, b"foo").unwrap();
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        });
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "alias-1", "lease").unwrap();
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership.is_empty(), "an alias is not foreign");
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(root.join("foo").exists(), "the alias must survive");
        assert!(
            root.join("Foo").exists(),
            "the managed spelling is repaired"
        );
    }

    #[test]
    fn a_pure_sweep_keeps_the_generation_and_resume_is_idempotent() {
        let (root, state) = temp_workspace("pure-sweep");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (entry, digest) = file_entry("a.txt", "a");
        put_blob(&replica, &digest, b"a").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "sweep-1", "lease").unwrap();
        add_entries(&mut first, vec![entry.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(replica.generation, 1);

        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let mut second = begin_sweep(&replica, policy.clone(), 1, "sweep-2", "lease").unwrap();
        add_entries(&mut second, vec![entry.clone()], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        assert!(planned2.changes.is_empty());
        assert_eq!(planned2.ownership.len(), 1);
        let (generation, _, skipped) =
            commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(generation, 1, "a pure sweep does not bump the generation");
        assert!(skipped.is_empty());
        assert!(!root.join("foreign.txt").exists());

        // Simulate an interrupted applying journal whose sweep already ran, then run it twice.
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let mut second = begin_sweep(&replica, policy.clone(), 1, "sweep-3", "lease").unwrap();
        add_entries(&mut second, vec![file_entry("a.txt", "a").0], &replica).unwrap();
        let planned4 = plan(&mut second, &replica).unwrap();
        let mut record = second.clone();
        record.phase = "applying".into();
        record.ownership = planned4.ownership.clone();
        record.ownership_digest = Some(planned4.ownership_digest.clone());
        record.ownership_grant = None;
        workspace::write_journal(&replica.state, &serde_json::to_value(&record).unwrap()).unwrap();
        // The first foreign file has the identity of the plan; delete it manually to simulate a
        // crash after the sweep.
        fs::remove_file(root.join("foreign.txt")).unwrap();
        let mut in_memory = record.clone();
        let (first_generation, _, _) = resume(&mut in_memory, &mut replica).unwrap();
        assert_eq!(first_generation, 1);
        workspace::write_journal(&replica.state, &serde_json::to_value(&in_memory).unwrap())
            .unwrap();
        let (second_generation, _, _) = resume(&mut in_memory, &mut replica).unwrap();
        assert_eq!(second_generation, first_generation);
        assert!(!root.join("foreign.txt").exists());
    }

    #[test]
    fn a_sweep_target_replaced_after_the_plan_is_skipped_and_reported() {
        let (root, state) = temp_workspace("sweep-changed");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (entry, digest) = file_entry("a.txt", "a");
        put_blob(&replica, &digest, b"a").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "changed-1", "lease").unwrap();
        add_entries(&mut first, vec![entry.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        fs::write(root.join("target.txt"), b"old").unwrap();
        let mut second = begin_sweep(&replica, policy.clone(), 1, "changed-2", "lease").unwrap();
        add_entries(&mut second, vec![entry.clone()], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        assert_eq!(planned2.ownership.len(), 1);
        // Replace the path with a new inode but the same path, type and content shape.
        fs::write(root.join("replacement.txt"), b"new").unwrap();
        fs::rename(root.join("replacement.txt"), root.join("target.txt")).unwrap();
        let (_, _, skipped) =
            commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, "target.txt");
        assert_eq!(skipped[0].reason, "changed");
        assert!(
            root.join("target.txt").exists(),
            "a replaced path is retained"
        );
    }

    #[test]
    fn a_managed_directory_with_a_granted_foreign_child_removes_both() {
        let (root, state) = temp_workspace("dir-foreign-child");
        let mut replica = adopted_replica(&root, &state, &[]);
        let dir = dir_entry("d", "0755");
        let (keep, _keep_digest) = file_entry("d/keep.txt", "keep");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/keep.txt"), b"keep").unwrap();
        fs::write(root.join("d/extra.txt"), b"extra").unwrap();
        replica.manifest = Manifest::from_entries(vec![dir.clone(), keep.clone()]).unwrap();
        replica.generation = 1;
        let policy = managed_policy();
        let mut txn = begin_sweep(&replica, policy.clone(), 1, "dir-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership_required);
        assert_eq!(
            planned
                .ownership
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["d/extra.txt"]
        );
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED");
        let scan = scan_now(&replica, &Manifest::empty(), &policy);
        let grant = grant_for(&scan, &policy);
        commit(&mut txn, &mut replica, &planned.plan_digest, Some(&grant)).unwrap();
        assert!(!root.join("d").exists());
    }

    #[test]
    fn the_sweep_does_not_enter_an_excluded_directory() {
        let (root, state) = temp_workspace("excluded-sweep");
        fs::create_dir_all(root.join("excluded")).unwrap();
        fs::write(root.join("excluded/secret.txt"), b"secret").unwrap();
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Adopted;
        replica.root_identity = workspace::current_root_identity(&root);
        let policy = Policy {
            excludes: vec!["excluded/".into()],
            ..managed_policy()
        };
        crate::ownership::reset_sweep_reads();
        let scan = scan_now(&replica, &Manifest::empty(), &policy);
        assert_eq!(scan.entries.len(), 0);
        assert_eq!(
            crate::ownership::sweep_reads(),
            1,
            "only the root is read; the excluded directory is not entered"
        );
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "excluded-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(root.join("excluded/secret.txt").exists());
    }

    #[test]
    fn a_mount_point_is_retained_and_reported() {
        let (root, state) = temp_workspace("mount-point");
        fs::create_dir_all(root.join("mnt")).unwrap();
        fs::write(root.join("mnt/inside.txt"), b"inside").unwrap();
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let _mount = crate::ownership::set_test_mount(root.join("mnt"));
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "mount-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership.is_empty());
        let (_, _, skipped) = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(
            skipped,
            vec![SweepSkip {
                path: "mnt".into(),
                reason: "mount".into(),
            }]
        );
        assert!(root.join("mnt/inside.txt").exists());
    }

    #[test]
    fn an_ownership_error_truncates_the_path_list_at_one_hundred() {
        let (root, state) = temp_workspace("truncated");
        let mut replica = adopted_replica(&root, &state, &[]);
        for index in 0..150 {
            fs::write(root.join(format!("foreign-{index:03}.txt")), b"x").unwrap();
        }
        let policy = managed_policy();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "truncated-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED");
        let data = error.data.unwrap();
        assert_eq!(data["count"], 150);
        assert_eq!(data["paths"].as_array().unwrap().len(), 100);
        assert_eq!(data["truncated"], true);
    }

    #[test]
    fn a_preview_with_foreign_paths_writes_nothing() {
        let (root, state) = temp_workspace("preview-readonly");
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Adopted;
        replica.root_identity = workspace::current_root_identity(&root);
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let policy = managed_policy();
        let mut record = TxnRecord {
            txn_id: "preview".into(),
            workspace: "test".into(),
            base_generation: 0,
            phase: "entries".into(),
            policy: policy.clone(),
            matcher_digest: None,
            sweep: true,
            lease_id: String::new(),
            claim_id: String::new(),
            replica_id: 0,
            source_manifest: None,
            entries: Vec::new(),
            seen: std::collections::HashSet::new(),
            plan_digest: None,
            changes: Vec::new(),
            needed: Vec::new(),
            ownership: Vec::new(),
            ownership_digest: None,
            ownership_required: false,
            ownership_grant: None,
            retained: Vec::new(),
            started_at: 0,
        };
        record.entries = Vec::new();
        let result = compute(&mut record, &replica, &crate::probe::FsProbe::exact()).unwrap();
        assert_eq!(result.ownership.len(), 1);
        assert!(root.join("foreign.txt").exists());
        assert!(!replica.state.join("journal.json").exists());
        assert!(!replica.state.join("state.json").exists());
    }

    #[test]
    fn replacement_mtime_never_moves_backwards() {
        let (root, state) = temp_workspace("mtime-monotonic");
        let mut replica = replica(&root, &state);
        let (first, first_digest) = file_entry("a.txt", "one");
        put_blob(&replica, &first_digest, b"one").unwrap();
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t1", "lease").unwrap();
        add_entries(&mut txn, vec![first], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let target = root.join("a.txt");
        let current = stat::mtime_ns(&fs::symlink_metadata(&target).unwrap());
        let future = current.saturating_add(3_600_000_000_000);
        set_mtime_ns(&target, future).unwrap();

        let (second, second_digest) = file_entry("a.txt", "two");
        put_blob(&replica, &second_digest, b"two").unwrap();
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
        add_entries(&mut txn2, vec![second], &replica).unwrap();
        let planned2 = plan(&mut txn2, &replica).unwrap();
        commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();

        let after = stat::mtime_ns(&fs::symlink_metadata(&target).unwrap());
        assert!(
            after > future,
            "replacement mtime {after} must exceed the previous {future}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"two");
    }

    #[test]
    fn a_claim_transaction_never_sweeps_and_never_requires_a_grant() {
        let (root, state) = temp_workspace("claim-no-sweep");
        let mut replica = adopted_replica(&root, &state, &[("kept.txt", "keep")]);
        let policy = managed_policy();
        let (keep, keep_digest) = file_entry("kept.txt", "keep");
        put_blob(&replica, &keep_digest, b"keep").unwrap();
        let mut first = begin(&replica, policy.clone(), 0, "claim-1", "lease").unwrap();
        add_entries(&mut first, vec![keep.clone()], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        assert!(planned.ownership.is_empty());
        let (generation, _, _) =
            commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let mut second = begin(&replica, policy.clone(), generation, "claim-2", "lease").unwrap();
        add_entries(&mut second, vec![keep], &replica).unwrap();
        let planned2 = plan(&mut second, &replica).unwrap();
        assert!(planned2.changes.is_empty());
        assert!(planned2.ownership.is_empty());
        assert!(!planned2.ownership_required);
        let (generation2, _, skipped) =
            commit(&mut second, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(
            generation2, generation,
            "a claim sync has no changes to commit"
        );
        assert!(skipped.is_empty());
        assert!(
            root.join("foreign.txt").exists(),
            "a claim transaction never sweeps a foreign path"
        );
    }

    #[test]
    fn a_claim_commit_still_checks_the_root_identity() {
        let (root, state) = temp_workspace("claim-root-mismatch");
        let mut replica = adopted_replica(&root, &state, &[]);
        let (entry, digest) = file_entry("a.txt", "one");
        put_blob(&replica, &digest, b"one").unwrap();
        let mut txn = begin(&replica, managed_policy(), 0, "claim-root", "lease").unwrap();
        add_entries(&mut txn, vec![entry], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let replacement = state.join("replacement-root");
        fs::create_dir(&replacement).unwrap();
        fs::remove_dir_all(&root).unwrap();
        fs::rename(&replacement, &root).unwrap();
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH", "{error}");
    }

    #[test]
    fn a_foreign_directory_with_retained_content_is_not_planned_as_a_delete() {
        let (root, state) = temp_workspace("retained-content");
        let mut replica = replica(&root, &state);
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/x.log"), b"x").unwrap();
        let policy = Policy {
            excludes: vec!["*.log".into()],
            ..managed_policy()
        };
        let mut txn = begin_sweep(&replica, policy, 0, "retained-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.changes.is_empty());
        assert!(
            planned.ownership.is_empty(),
            "an undeletable parent is not foreign"
        );
        assert_eq!(
            txn.retained,
            vec![RetainedEntry {
                path: "a".into(),
                reason: "content".into(),
            }]
        );
        let (_, _, skipped) = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(
            skipped,
            vec![SweepSkip {
                path: "a".into(),
                reason: "content".into(),
            }]
        );
        assert!(root.join("a").is_dir(), "the retained directory survives");
        assert!(root.join("a/x.log").exists());
    }

    #[test]
    fn a_fully_foreign_directory_is_deleted_with_its_children() {
        let (root, state) = temp_workspace("foreign-dir-delete");
        let mut replica = replica(&root, &state);
        fs::create_dir_all(root.join("a/nested")).unwrap();
        fs::write(root.join("a/one"), b"1").unwrap();
        fs::write(root.join("a/nested/two"), b"2").unwrap();
        let mut txn = begin_sweep(&replica, managed_policy(), 0, "foreign-dir-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert_eq!(
            planned
                .ownership
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "a/nested", "a/nested/two", "a/one"]
        );
        assert!(
            !planned.ownership_required,
            "a created replica owns the paths"
        );
        let (_, _, skipped) = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        assert!(!root.join("a").exists(), "the whole foreign tree is swept");
    }

    #[test]
    fn a_normalization_alias_is_kept() {
        let (root, state) = temp_workspace("normalization-alias");
        let mut replica = adopted_replica(&root, &state, &[]);
        replica.manifest =
            Manifest::from_entries(vec![file_entry("caf\u{e9}.txt", "x").0]).unwrap();
        fs::write(root.join("cafe\u{301}.txt"), b"x").unwrap();
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: false,
            normalization_insensitive: true,
            preserving: true,
        });
        let mut txn = begin_sweep(
            &replica,
            managed_policy(),
            0,
            "normalization-alias-1",
            "lease",
        )
        .unwrap();
        add_entries(&mut txn, vec![file_entry("caf\u{e9}.txt", "x").0], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(
            planned.ownership.is_empty(),
            "an NFD spelling of a managed NFC name is an alias"
        );
        abort(&replica.state).unwrap();
    }

    #[test]
    fn an_alias_directory_matches_its_children_against_the_managed_names() {
        let (root, state) = temp_workspace("alias-children");
        let mut replica = adopted_replica(&root, &state, &[]);
        // The manifest names the file but omits the parent directory entry; the parent is still
        // managed by implication for alias detection.
        replica.manifest =
            Manifest::from_entries(vec![file_entry("Dir/app.txt", "app").0]).unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/app.txt"), b"app").unwrap();
        fs::write(root.join("dir/foreign.txt"), b"foreign").unwrap();
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        });
        let mut txn =
            begin_sweep(&replica, managed_policy(), 0, "alias-children-1", "lease").unwrap();
        add_entries(&mut txn, vec![file_entry("Dir/app.txt", "app").0], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert_eq!(
            planned
                .ownership
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["Dir/foreign.txt"],
            "children of an alias are matched under the managed spelling"
        );
        assert!(planned.changes.is_empty());
        abort(&replica.state).unwrap();
    }

    #[test]
    fn a_special_file_is_refused_loudly() {
        let (root, state) = temp_workspace("special-file");
        let fifo = root.join("pipe");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let replica = adopted_replica(&root, &state, &[]);
        let mut txn = begin_sweep(&replica, managed_policy(), 0, "special-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let error = plan(&mut txn, &replica).unwrap_err();
        assert_eq!(error.code, "UNSUPPORTED_METADATA");
        let data = error.data.unwrap();
        assert_eq!(data["reason"], "special-file");
        assert_eq!(data["path"], "pipe");
        assert_eq!(
            inspect(&replica.state).unwrap().unwrap().phase,
            "entries",
            "the transaction does not advance to planned"
        );
        abort(&replica.state).unwrap();
    }

    #[test]
    fn a_special_file_inside_an_excluded_directory_is_not_entered() {
        let (root, state) = temp_workspace("special-file-excluded");
        fs::create_dir_all(root.join("excluded")).unwrap();
        let fifo = root.join("excluded/pipe");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let replica = adopted_replica(&root, &state, &[]);
        let policy = Policy {
            excludes: vec!["excluded/".into()],
            ..managed_policy()
        };
        let mut txn = begin_sweep(&replica, policy, 0, "special-2", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership.is_empty());
        assert!(planned.changes.is_empty());
        abort(&replica.state).unwrap();
    }

    #[test]
    fn a_non_utf8_name_is_refused_loudly() {
        use std::os::unix::ffi::OsStringExt;
        let (root, state) = temp_workspace("non-utf8");
        let name = std::ffi::OsString::from_vec(vec![b'f', 0xFF]);
        fs::write(root.join(&name), b"x").unwrap();
        let replica = adopted_replica(&root, &state, &[]);
        let mut txn = begin_sweep(&replica, managed_policy(), 0, "non-utf8-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let error = plan(&mut txn, &replica).unwrap_err();
        assert_eq!(error.code, "UNSUPPORTED_METADATA");
        let data = error.data.unwrap();
        assert_eq!(data["reason"], "non-utf8");
        assert_eq!(data["path"], "f\u{fffd}");
        abort(&replica.state).unwrap();
    }

    #[test]
    fn a_non_preserving_exact_filesystem_is_refused_before_the_plan() {
        let (root, state) = temp_workspace("non-preserving");
        let replica = adopted_replica(&root, &state, &[]);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: false,
            normalization_insensitive: false,
            preserving: false,
        });
        let mut txn =
            begin_sweep(&replica, managed_policy(), 0, "non-preserving-1", "lease").unwrap();
        add_entries(&mut txn, vec![], &replica).unwrap();
        let error = plan(&mut txn, &replica).unwrap_err();
        assert_eq!(error.code, "UNSUPPORTED_METADATA");
        assert_eq!(error.data.unwrap()["reason"], "non-preserving");
        assert_eq!(
            inspect(&replica.state).unwrap().unwrap().phase,
            "entries",
            "the plan was refused before it was computed"
        );
        abort(&replica.state).unwrap();
    }

    #[test]
    fn a_replaced_ownership_overwrite_is_a_plan_mismatch() {
        let (root, state) = temp_workspace("overwrite-toctou");
        let mut replica = replica(&root, &state);
        let (first, first_digest) = file_entry("a.txt", "a");
        put_blob(&replica, &first_digest, b"a").unwrap();
        let mut initial =
            begin_sweep(&replica, managed_policy(), 0, "overwrite-1", "lease").unwrap();
        add_entries(&mut initial, vec![first.clone()], &replica).unwrap();
        let planned = plan(&mut initial, &replica).unwrap();
        commit(&mut initial, &mut replica, &planned.plan_digest, None).unwrap();

        // b.txt exists on disk but not in the previous manifest, so writing it is a foreign
        // overwrite with a recorded identity.
        fs::write(root.join("b.txt"), b"old").unwrap();
        let (second, second_digest) = file_entry("b.txt", "new");
        put_blob(&replica, &second_digest, b"new").unwrap();
        let mut txn = begin_sweep(&replica, managed_policy(), 1, "overwrite-2", "lease").unwrap();
        add_entries(&mut txn, vec![first, second], &replica).unwrap();
        let planned2 = plan(&mut txn, &replica).unwrap();
        assert_eq!(
            planned2
                .ownership
                .iter()
                .map(|entry| (entry.path.as_str(), entry.action.as_str()))
                .collect::<Vec<_>>(),
            vec![("b.txt", "overwrite")]
        );
        // Replace the target after the plan but before the delete pass.
        fs::write(root.join("replacement.txt"), b"someone else").unwrap();
        fs::rename(root.join("replacement.txt"), root.join("b.txt")).unwrap();
        let error = commit(&mut txn, &mut replica, &planned2.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "PLAN_MISMATCH", "{error}");
        assert_eq!(
            fs::read(root.join("b.txt")).unwrap(),
            b"someone else",
            "a replaced target is never overwritten"
        );
    }
}

fn io_message(error: std::io::Error) -> String {
    error.to_string()
}
