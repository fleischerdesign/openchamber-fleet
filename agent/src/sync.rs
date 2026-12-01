//! Transactional one-way synchronization: begin → entries → plan → blobs → commit.
//!
//! The journal pins intent and identities; the disk supplies the evidence. A free journal is
//! `STALE` (`RECOVERY` for replica 0), a held one is `SYNCING`. A claim settles a journal only
//! where that is safe: replica 0 refuses with `RECOVERY_REQUIRED`, a derived replica discards one
//! that never reached `applying` and resumes an `applying` one forward from the steps the disk
//! shows completed. Resume never wipes the tree. Protocol 1.3 has one managed sync contract:
//! every transaction classifies ownership, enforces the grant and sweeps.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model::{digest_of, Entry, Manifest, Policy};
use crate::ownership::{self, OwnershipEntry, OwnershipScan, RetainedEntry, Transition};
use crate::probe::{self, FsProbe};
use crate::stat;
use crate::store;
use crate::workspace::{
    self, AppliedPolicy, OwnershipGrant, Replica, RootComparison, RootIdentity,
};

/// The journal schema this agent writes. One source of truth lives in `workspace`.
pub const SCHEMA: u64 = crate::workspace::JOURNAL_SCHEMA;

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
            "STATE_TOO_OLD",
            "STATE_TOO_NEW",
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

/// Object identity of a planned path at the moment the commit wrote its `applying` record.
///
/// It is deliberately not a content hash: the flattened [`stat::ObjectIdentity`] is
/// `(type, dev, ino, birthNs, size, mtimeNs)` for a file or symlink and
/// `(type, dev, ino, birthNs)` for a directory. ctime, the link count, the mode and atime are
/// never part of it. A path with no entry was absent at commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreState {
    pub path: String,
    #[serde(flatten)]
    pub identity: stat::ObjectIdentity,
}

impl PreState {
    fn from_metadata(path: &str, metadata: &fs::Metadata) -> Self {
        Self {
            path: path.to_string(),
            identity: stat::ObjectIdentity::of(metadata),
        }
    }

    fn from_ownership(entry: &OwnershipEntry) -> Self {
        Self {
            path: entry.path.clone(),
            identity: entry.identity.clone(),
        }
    }

    /// Whether the object on disk is still the one the journal recorded.
    fn matches(&self, metadata: &fs::Metadata) -> bool {
        self.identity.matches(&stat::ObjectIdentity::of(metadata))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxnRecord {
    /// Journal schema marker. A journal from another schema is refused before any operation.
    #[serde(default = "old_schema")]
    pub schema: u64,
    /// The root identity at the `applying` record. A schema-3 `applying` journal must carry it.
    #[serde(default, rename = "rootIdentity")]
    pub root_identity: Option<RootIdentity>,
    #[serde(rename = "txnId")]
    pub txn_id: String,
    pub workspace: String,
    #[serde(rename = "baseGeneration")]
    pub base_generation: u64,
    pub phase: String,
    pub policy: Policy,
    /// Digest of the compiled exclude AST supplied by the controller. Required for schema 3.
    #[serde(default, rename = "matcherDigest")]
    pub matcher_digest: String,
    /// The pool claim that owns this transaction.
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
    /// Desired paths whose disk type differs. Part of the delete set, never a content change.
    #[serde(default)]
    pub transitions: Vec<Transition>,
    /// Identity at commit of every path a change, transition or ownership entry names, sorted by
    /// path bytes. Written once with the `applying` record; resume never rescans to build it.
    #[serde(default)]
    pub pre: Vec<PreState>,
    /// Response-only plan metrics. Never journaled and never part of `planDigest`.
    #[serde(skip)]
    pub metrics: Option<PlanMetrics>,
    /// Desired paths the previous policy excluded and the current policy exposes. Response-only:
    /// paged through `kind:"exposed"` and never part of `planDigest` or the journal.
    #[serde(skip)]
    pub exposed: Vec<ExposedEntry>,
    /// Actual bytes this transaction's `blob.put` added to the store, and how many new blobs.
    /// Advisory growth accounting; `#[serde(skip)]` keeps it out of the journal.
    #[serde(skip)]
    pub store_bytes_added: u64,
    #[serde(skip)]
    pub blobs_added: u64,
    #[serde(rename = "startedAt")]
    pub started_at: u64,
}

fn old_schema() -> u64 {
    1
}

impl TxnRecord {
    /// Whether this journal may be resumed by this agent. A pre-0.13 journal is `STATE_TOO_OLD`;
    /// a journal from a newer agent is `STATE_TOO_NEW`. Neither is ever resumed, wiped or deleted.
    pub fn ensure_current(&self) -> Result<(), String> {
        if self.schema < SCHEMA || (self.schema == SCHEMA && self.matcher_digest.is_empty()) {
            return Err(format!(
                "STATE_TOO_OLD this journal uses schema {}, older than this agent's schema {SCHEMA}; finish it with the agent that wrote it or move it aside deliberately per SPEC 7.7",
                self.schema
            ));
        }
        if self.schema > SCHEMA {
            return Err(format!(
                "STATE_TOO_NEW this journal uses schema {}, newer than this agent's schema {SCHEMA}; finish it with the newer agent or move it aside deliberately per SPEC 7.7",
                self.schema
            ));
        }
        if self.phase == "applying" && self.root_identity.is_none() {
            return Err("STORE_CORRUPT the applying journal has no rootIdentity; move it aside deliberately per SPEC 7.7".into());
        }
        Ok(())
    }

    /// Derived from the journal, never from the possibly-torn committed manifest: a desired path
    /// was in the previous manifest exactly when the journal has no `add` change for it.
    #[allow(dead_code)]
    pub fn was_managed(&self, path: &str) -> bool {
        !self
            .changes
            .iter()
            .any(|change| change.action == "add" && change.path == path)
    }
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

/// Begin a transaction seeded from a published manifest or from streamed entries.
#[allow(clippy::too_many_arguments)]
pub fn begin_with_entries(
    replica: &Replica,
    policy: Policy,
    base_generation: u64,
    txn_id: &str,
    claim_id: &str,
    source_manifest: Option<String>,
    matcher_digest: String,
    entries: Vec<Entry>,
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
        schema: SCHEMA,
        root_identity: workspace::current_root_identity(&replica.root),
        txn_id: txn_id.to_string(),
        workspace: replica.workspace_id.clone(),
        base_generation,
        phase: "entries".into(),
        policy,
        matcher_digest,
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
        transitions: Vec::new(),
        pre: Vec::new(),
        metrics: None,
        exposed: Vec::new(),
        store_bytes_added: 0,
        blobs_added: 0,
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
    // Streamed and seeded entries are held to the same compiled matcher. An excluded entry means
    // the controller evaluated a different policy; that is a contract violation, never a silent
    // filter.
    let compiled = record.policy.compile()?;
    for entry in entries {
        entry.validate()?;
        if compiled.is_excluded(&entry.path, entry.is_dir()) {
            return Err(format!(
                "INVALID_REQUEST entry {} is excluded by matcher {}",
                entry.path, record.matcher_digest
            ));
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

#[derive(Debug, Clone, Serialize)]
pub struct PlanByteMetrics {
    pub desired: u64,
    pub changed: u64,
    pub needed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanPrefixMetric {
    pub prefix: String,
    pub entries: u64,
    pub bytes: u64,
    #[serde(rename = "neededBytes")]
    pub needed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanMetrics {
    pub bytes: PlanByteMetrics,
    #[serde(rename = "topPrefixes")]
    pub top_prefixes: Vec<PlanPrefixMetric>,
    /// `None` when the replica has no committed policy to compare against.
    pub exposed: Option<usize>,
}

/// One desired path the previous policy excluded and the current policy exposes. It is reported
/// whether or not the path exists on disk: the desired manifest is the authority.
#[derive(Debug, Clone, Serialize)]
pub struct ExposedEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug)]
pub struct PlanResult {
    pub plan_digest: String,
    pub changes: Vec<Change>,
    pub needed: Vec<String>,
    pub ownership: Vec<OwnershipEntry>,
    pub ownership_digest: String,
    pub ownership_required: bool,
    /// Desired paths whose disk type differs. They are planned work applied by the delete pass, not
    /// a refusal; reporting them makes a managed path that became a user file visible.
    pub transitions: Vec<Transition>,
    /// Response-only sizes and top-prefix metrics.
    pub metrics: PlanMetrics,
}

pub fn plan(record: &mut TxnRecord, replica: &Replica) -> Result<PlanResult, SyncError> {
    let probe = probe::probe_root(&replica.root);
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
            Some((parent, _name)) => (parent, entry.path.as_str()),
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

/// Response-only plan metrics: file-byte sums, the top ten first-segment prefixes and the desired
/// paths a policy change exposes. None of it enters `planDigest` or the journal.
fn plan_metrics(
    replica: &Replica,
    desired: &Manifest,
    changes: &[Change],
    needed: &[String],
    policy: &crate::model::CompiledPolicy,
) -> Result<(PlanMetrics, Vec<ExposedEntry>), SyncError> {
    let changed: HashSet<&str> = changes
        .iter()
        .filter(|change| change.action == "add" || change.action == "update")
        .map(|change| change.path.as_str())
        .collect();
    let needed_set: HashSet<&str> = needed.iter().map(String::as_str).collect();
    let mut desired_bytes = 0u64;
    let mut changed_bytes = 0u64;
    let mut digest_sizes: BTreeMap<&str, u64> = BTreeMap::new();
    let mut prefixes: BTreeMap<&str, PlanPrefixMetric> = BTreeMap::new();
    for entry in &desired.entries {
        let prefix = entry.path.split('/').next().unwrap_or(entry.path.as_str());
        let metric = prefixes.entry(prefix).or_insert_with(|| PlanPrefixMetric {
            prefix: prefix.to_string(),
            entries: 0,
            bytes: 0,
            needed_bytes: 0,
        });
        metric.entries += 1;
        if entry.kind != "file" {
            continue;
        }
        desired_bytes += entry.size;
        metric.bytes += entry.size;
        if changed.contains(entry.path.as_str()) {
            changed_bytes += entry.size;
        }
        let Some(digest) = entry.digest.as_deref() else {
            continue;
        };
        digest_sizes.insert(digest, entry.size);
        if needed_set.contains(digest) {
            metric.needed_bytes += entry.size;
        }
    }
    let needed_bytes = needed_set
        .iter()
        .map(|digest| digest_sizes.get(digest).copied().unwrap_or(0))
        .sum();
    let mut top_prefixes: Vec<PlanPrefixMetric> = prefixes.into_values().collect();
    top_prefixes.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.prefix.as_bytes().cmp(right.prefix.as_bytes()))
    });
    top_prefixes.truncate(10);

    let exposed_list = match &replica.policy {
        Some(applied) => {
            let previous = Policy {
                excludes: applied.excludes.clone(),
            }
            .compile()
            .map_err(|error| {
                SyncError::new(
                    "STORE_CORRUPT",
                    format!("the committed policy does not compile: {error}"),
                )
            })?;
            let mut list: Vec<ExposedEntry> = desired
                .entries
                .iter()
                .filter(|entry| {
                    previous.is_excluded(&entry.path, entry.is_dir())
                        && !policy.is_excluded(&entry.path, entry.is_dir())
                })
                .map(|entry| ExposedEntry {
                    path: entry.path.clone(),
                    kind: entry.kind.clone(),
                })
                .collect();
            list.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
            Some(list)
        }
        None => None,
    };
    let exposed_count = exposed_list.as_ref().map(Vec::len);
    Ok((
        PlanMetrics {
            bytes: PlanByteMetrics {
                desired: desired_bytes,
                changed: changed_bytes,
                needed: needed_bytes,
            },
            top_prefixes,
            exposed: exposed_count,
        },
        exposed_list.unwrap_or_default(),
    ))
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
    // One matcher check for streamed and seeded entries. A controller streams entries it already
    // filtered under the claim matcher; an excluded streamed entry is a contract violation. A
    // store-seeded manifest is a published tree snapshot and is filtered by the current policy,
    // which is how a materialization under new excludes removes an excluded path from its manifest.
    let streamed = record.source_manifest.is_none();
    let mut desired_entries = Vec::with_capacity(record.entries.len());
    for entry in &record.entries {
        if policy.is_excluded(&entry.path, entry.is_dir()) {
            if streamed {
                return Err(SyncError::new(
                    "INVALID_REQUEST",
                    format!(
                        "entry {} is excluded by matcher {}",
                        entry.path, record.matcher_digest
                    ),
                ));
            }
            continue;
        }
        desired_entries.push(entry.clone());
    }
    let desired = Manifest::from_entries(desired_entries)?;

    // A folding destination filesystem cannot hold two names that fold to one entry. Refuse the
    // pair before anything is written; an exact filesystem keeps both.
    if let Some((left, right, fold)) = name_collision(&desired, probe) {
        return Err(SyncError::with_data(
            "NAME_COLLISION",
            format!("{left} and {right} fold to one name on the destination filesystem ({fold})"),
            json!({"paths": [left, right], "fold": fold}),
        ));
    }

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

    for previous in &replica.manifest.entries {
        if seen.contains(previous.path.as_str()) {
            continue;
        }
        if policy.is_excluded(&previous.path, previous.is_dir()) {
            continue;
        }
        changes.push(Change {
            action: "delete".into(),
            path: previous.path.clone(),
        });
    }

    changes.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    needed.sort();
    needed.dedup();
    let scan = classify_ownership(replica, &desired, &record.policy, &policy, probe)?;
    let (metrics, exposed) = plan_metrics(replica, &desired, &changes, &needed, &policy)?;
    let plan_digest = digest_of_changes_and_ownership(&changes, &scan.entries);

    record.phase = "planned".into();
    record.plan_digest = Some(plan_digest.clone());
    record.changes = changes.clone();
    record.needed = needed.clone();
    record.ownership = scan.entries.clone();
    record.ownership_digest = Some(scan.digest.clone());
    record.ownership_required = scan.required;
    record.retained = scan.retained.clone();
    record.transitions = scan.transitions.clone();
    record.entries = desired.entries;
    record.metrics = Some(metrics.clone());
    record.exposed = exposed.clone();
    Ok(PlanResult {
        plan_digest,
        changes,
        needed,
        ownership: scan.entries,
        ownership_digest: scan.digest,
        ownership_required: scan.required,
        transitions: scan.transitions,
        metrics,
    })
}

fn empty_scan() -> OwnershipScan {
    OwnershipScan {
        entries: Vec::new(),
        digest: ownership::digest(&[]),
        required: false,
        retained: Vec::new(),
        transitions: Vec::new(),
    }
}

fn classify_ownership(
    replica: &Replica,
    desired: &Manifest,
    policy: &Policy,
    compiled: &crate::model::CompiledPolicy,
    probe: &FsProbe,
) -> Result<OwnershipScan, SyncError> {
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
    check_root_identity(replica)?;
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
    })
    .map_err(|error| match error {
        ownership::ScanError::Io(message) => SyncError::from(message),
        ownership::ScanError::Unsupported {
            path,
            reason,
            retained,
        } => SyncError::with_data(
            "UNSUPPORTED_METADATA",
            format!("{reason} at {path} cannot be represented in a manifest"),
            json!({"path": path, "reason": reason, "retained": retained}),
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
        hasher.update(entry.identity.kind.as_bytes());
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
    store::put_blob(&replica.state, digest, bytes).map(|_| ())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn root_mismatch(
    replica: &Replica,
    expected: Option<RootIdentity>,
    actual: Option<RootIdentity>,
    class: &str,
    consent_digest: Option<String>,
) -> SyncError {
    let reaccept = consent_digest.is_some();
    let mut data = json!({
        "root": replica.root.to_string_lossy(),
        "replicaId": replica.id,
        "reaccept": reaccept,
    });
    if let Some(expected) = expected {
        data["expected"] = json!(expected);
    }
    if let Some(actual) = actual {
        data["actual"] = json!(actual);
    }
    if let Some(digest) = &consent_digest {
        data["consentDigest"] = json!(digest);
    }
    let mut message = format!(
        "the root identity at {} is {class}; re-accept is {}",
        replica.root.display(),
        if reaccept { "possible" } else { "not possible" }
    );
    if let Some(digest) = consent_digest {
        message = format!("{message} with consent digest {digest}");
    }
    SyncError::with_data("ROOT_MISMATCH", message, data)
}

/// A recorded root identity is fatal before apply unless it is the same object, possibly after a
/// device renumbering. `Unverifiable` offers an explicit consent digest; `Replaced` and `Missing`
/// are never re-accepted. A legacy state without one adopts the current identity at its next
/// commit. `exec.start` calls this on every start, including a claim whose sync already established
/// the invariant.
pub(crate) fn check_root_identity(replica: &Replica) -> Result<Option<RootIdentity>, SyncError> {
    let current = workspace::current_root_identity(&replica.root);
    let Some(actual) = current else {
        return Err(root_mismatch(
            replica,
            replica.root_identity,
            None,
            "missing or not a readable directory",
            None,
        ));
    };
    if let Some(expected) = replica.root_identity {
        match expected.compare(&actual) {
            RootComparison::Same | RootComparison::Renumbered => {}
            RootComparison::Unverifiable => {
                let digest = workspace::root_consent_digest(
                    &replica.state,
                    &replica.root,
                    Some(&expected),
                    &actual,
                );
                return Err(root_mismatch(
                    replica,
                    Some(expected),
                    Some(actual),
                    "unverifiable",
                    Some(digest),
                ));
            }
            RootComparison::Replaced => {
                return Err(root_mismatch(
                    replica,
                    Some(expected),
                    Some(actual),
                    "replaced",
                    None,
                ));
            }
        }
    }
    Ok(current)
}

fn ownership_required(replica: &Replica, matcher_digest: &str, scan: &OwnershipScan) -> SyncError {
    let paths: Vec<Value> = scan
        .entries
        .iter()
        .take(100)
        .map(|entry| json!({"path": entry.path, "type": entry.identity.kind, "action": entry.action}))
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
            if grant.matcher_digest == current_matcher
                && replica.root_identity.is_some_and(|recorded| {
                    matches!(
                        recorded.compare(&root),
                        RootComparison::Same | RootComparison::Renumbered
                    )
                }) =>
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

/// Whether two ownership entries describe the same object. A zero identity is a test/legacy
/// placeholder and accepts the current entry.
fn same_object_identity(left: &OwnershipEntry, right: &OwnershipEntry) -> bool {
    if (left.identity.dev, left.identity.ino) == (0, 0) {
        return true;
    }
    left.identity.matches(&right.identity)
}

/// Capture the identity of every path the committed change set names.
///
/// Ownership paths copy the plan entry, which is the identity the grant reviewed. Everything else
/// is a commit-time `lstat`, O(changes). A path that is absent contributes no entry: the resume
/// table reads that as "absent at commit", which is what makes an add's third-party appearance a
/// block instead of an overwrite.
fn capture_pre(
    replica: &Replica,
    changes: &[Change],
    transitions: &[Transition],
    ownership: &[OwnershipEntry],
) -> Vec<PreState> {
    let mut paths: BTreeMap<String, PreState> = BTreeMap::new();
    let mut insert = |path: &str| {
        if paths.contains_key(path) {
            return;
        }
        let Ok(target) = safe_join(&replica.root, path) else {
            return;
        };
        if let Ok(metadata) = fs::symlink_metadata(&target) {
            paths.insert(path.to_string(), PreState::from_metadata(path, &metadata));
        }
    };
    for change in changes {
        insert(&change.path);
    }
    for transition in transitions {
        insert(&transition.path);
    }
    for entry in ownership {
        paths.insert(entry.path.clone(), PreState::from_ownership(entry));
    }
    paths.into_values().collect()
}

pub fn commit(
    record: &mut TxnRecord,
    replica: &mut Replica,
    plan_digest: &str,
    grant: Option<&GrantRequest>,
) -> Result<(u64, String, Vec<SweepSkip>), SyncError> {
    record.ensure_current()?;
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
    let desired = Manifest::from_entries(record.entries.clone())?;
    store::validate_manifest_blobs(&replica.store, &desired)?;
    let policy = record.policy.compile()?;

    // Recompute the ownership set and the transitions under the claim. The plan digest binds the
    // ownership set; a changed transition set is also a stale plan. Both are checked while the
    // journal is still `planned` and abortable.
    let probe = probe::probe_root(&replica.root);
    let scan = classify_ownership(replica, &desired, &record.policy, &policy, &probe)?;
    if record.ownership_digest.as_deref() != Some(scan.digest.as_str()) {
        return Err(SyncError::new(
            "PLAN_MISMATCH",
            "the ownership set changed since the plan; plan again",
        ));
    }
    if record.transitions != scan.transitions {
        return Err(SyncError::with_data(
            "PLAN_MISMATCH",
            "the type-transition set changed since the plan; plan again",
            json!({"reason": "transitions"}),
        ));
    }
    // An ownership overwrite is consent for the object the plan saw, not merely for its path. A
    // replacement between plan and commit is refused while the journal is still `planned`.
    for planned in record
        .ownership
        .iter()
        .filter(|entry| entry.action == "overwrite")
    {
        let current = scan
            .entries
            .iter()
            .find(|entry| entry.path == planned.path && entry.action == "overwrite");
        let Some(current) = current else {
            return Err(SyncError::with_data(
                "PLAN_MISMATCH",
                "the ownership set changed since the plan; plan again",
                json!({"path": planned.path}),
            ));
        };
        if !same_object_identity(planned, current) {
            return Err(SyncError::with_data(
                "PLAN_MISMATCH",
                format!("{} was replaced after the plan; plan again", planned.path),
                json!({"path": planned.path, "reason": "replaced"}),
            ));
        }
    }
    let current_matcher = crate::model::matcher_digest_for(&record.policy.excludes)?;
    let accepted = resolve_grant(replica, &scan, grant, &current_matcher)?;
    // A root replaced since the journal was written must not receive an apply. The same check
    // returns the identity written into the applying record.
    let current_root = check_root_identity(replica)?;
    // Keep the plan's entries: their recorded identity is the TOCTOU guard for the sweep. The
    // digest covers path/type/action only, so a replaced inode still matches the plan.
    record.retained = scan.retained.clone();
    record.ownership_digest = Some(scan.digest.clone());
    record.ownership_required = scan.required;
    record.ownership_grant = accepted;
    // The pre-apply identity is data, not policy: it is written once with `applying` and read by
    // every resume. Recomputing it from disk later would launder a third party's replacement.
    record.pre = capture_pre(
        replica,
        &record.changes,
        &record.transitions,
        &record.ownership,
    );
    record.root_identity = current_root;

    // The apply phase is recorded first: a crash from here on is recovered by completion.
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
    record.ensure_current()?;
    if record.phase != "applying" {
        return Err(SyncError::new(
            "INVALID_REQUEST",
            "transaction is not in apply",
        ));
    }
    ensure_blobs(record, replica)?;
    // The state gate runs first: consent has already rewritten the state, so this is Same or
    // Renumbered. A replaced/missing state root never reaches the journal comparison.
    check_root_identity(replica)?;
    let Some(current) = workspace::current_root_identity(&replica.root) else {
        return Err(root_mismatch(
            replica,
            record.root_identity,
            None,
            "missing or not a readable directory",
            None,
        ));
    };
    let Some(journal_root) = record.root_identity else {
        return Err(SyncError::new(
            "STORE_CORRUPT",
            "the applying journal has no rootIdentity; move it aside deliberately per SPEC 7.7",
        ));
    };
    match journal_root.compare(&current) {
        RootComparison::Same => {}
        RootComparison::Renumbered => {
            // A reboot/remount renumbered the device. Every recorded pre entry on the old device
            // follows the root to the new one; objects on other devices are untouched.
            for pre in &mut record.pre {
                if pre.identity.dev == journal_root.dev {
                    pre.identity.dev = current.dev;
                }
            }
            record.root_identity = Some(current);
        }
        RootComparison::Unverifiable | RootComparison::Replaced => {
            return Err(root_mismatch(
                replica,
                Some(journal_root),
                Some(current),
                "journal and state disagree",
                None,
            ));
        }
    }
    // Resume never recomputes the foreign set, never resolves a grant and never raises
    // OWNERSHIP_REQUIRED: the journal's grant is the consent that was already accepted.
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
    workspace::ensure_journal_schema(&value).map_err(SyncError::from)?;
    let mut record: TxnRecord = serde_json::from_value(value)
        .map_err(|error| SyncError::new("STORE_CORRUPT", format!("journal is corrupt: {error}")))?;
    record.ensure_current()?;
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
    fault("applying")
}

fn fault(name: &str) -> Result<(), String> {
    match std::env::var("FLEET_AGENT_FAULT").as_deref() {
        Ok(value) if value == format!("crash:{name}") => std::process::abort(),
        Ok(value) if value == format!("disk-full:{name}") => {
            Err("DISK_FULL simulated for fault injection".into())
        }
        Ok(value) if value == format!("blocked:{name}") => {
            Err("PLAN_MISMATCH simulated blocked mandatory removal".into())
        }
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
    transitions: &[Transition],
    mtime_watermark: &mut i64,
) -> Result<(), String> {
    let cache = stat::read(&replica.stat_file());
    let trusted = cache
        .as_ref()
        .map(|cache| cache.describes(replica.generation, &replica.manifest.digest))
        .unwrap_or(false);
    if trusted {
        let cache = cache.as_ref().expect("trusted cache is present");
        let changed: HashSet<&str> = changes
            .iter()
            .map(|change| change.path.as_str())
            .chain(
                transitions
                    .iter()
                    .map(|transition| transition.path.as_str()),
            )
            .collect();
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
    /// A point of use without a manifest change: derive transitions, verify/repair, then sweep.
    VerifyOnly,
}

pub struct InvariantInput<'a> {
    pub desired: &'a Manifest,
    pub changes: &'a [Change],
    pub transitions: &'a [Transition],
    pub policy: &'a crate::model::CompiledPolicy,
    pub ownership: &'a [OwnershipEntry],
    pub retained: &'a [RetainedEntry],
    /// Frozen journal identity for a commit/resume. Verify-only ignores it and builds a fresh
    /// snapshot from the lstat it is about to decide on.
    pub pre: &'a [PreState],
    pub mtime_watermark: &'a mut i64,
    pub mode: InvariantMode,
}

/// What one establish pass did. `repaired` counts drifted managed paths the engine restored plus
/// the drift verification repaired; `skipped` reports retained or blocked sweep paths. A commit
/// ignores the count; `exec.start` returns both to the controller.
#[derive(Debug, Default)]
pub struct InvariantOutcome {
    pub repaired: usize,
    pub skipped: Vec<SweepSkip>,
}

/// The one establish-invariant path: sweep, transitions, directories, writes, then verify.
pub fn establish_invariant(
    replica: &mut Replica,
    input: InvariantInput<'_>,
) -> Result<InvariantOutcome, SyncError> {
    match input.mode {
        InvariantMode::VerifyOnly => {
            let pre = capture_pre(replica, &[], input.transitions, input.ownership);
            let engine = run_engine(
                replica,
                input.desired,
                &[],
                input.transitions,
                input.policy,
                input.ownership,
                input.retained,
                &pre,
                input.mtime_watermark,
            )?;
            // A transition or a missing desired directory is applied by the engine before the
            // drift pass sees it, and the trusted baseline can report the same path again after
            // the engine rewrote it. Count restored paths, not engine events plus repairs.
            let mut repaired = engine.applied;
            repaired.extend(verify_and_repair_manifest(replica, input.desired)?);
            Ok(InvariantOutcome {
                repaired: repaired.len(),
                skipped: engine.skipped,
            })
        }
        InvariantMode::Commit => {
            let engine = run_engine(
                replica,
                input.desired,
                input.changes,
                input.transitions,
                input.policy,
                input.ownership,
                input.retained,
                input.pre,
                input.mtime_watermark,
            )?;
            if !input.changes.is_empty() || !input.transitions.is_empty() {
                store::validate_manifest_blobs(&replica.store, input.desired)?;
            }
            // A command may have changed unchanged managed paths since the last commit. Verify
            // every desired path (hashing unchanged files when no trusted baseline exists) and
            // repair before publishing or capturing, so a commit never blesses drift.
            verify_for_commit(
                replica,
                input.desired,
                input.changes,
                input.transitions,
                input.mtime_watermark,
            )
            .map_err(SyncError::from)?;
            Ok(InvariantOutcome {
                repaired: 0,
                skipped: engine.skipped,
            })
        }
    }
}

fn applied_policy(record: &TxnRecord) -> Result<AppliedPolicy, String> {
    Ok(AppliedPolicy {
        excludes: record.policy.excludes.clone(),
        matcher_digest: crate::model::matcher_digest_for(&record.policy.excludes)?,
    })
}

fn finish(
    record: &TxnRecord,
    replica: &mut Replica,
    desired: Manifest,
    policy: crate::model::CompiledPolicy,
) -> Result<(u64, String, Vec<SweepSkip>), SyncError> {
    record.ensure_current()?;
    let generation = if record.changes.is_empty() {
        replica.generation
    } else {
        record.base_generation.saturating_add(1)
    };
    let mut mtime_watermark = mtime_watermark(replica);
    let outcome = establish_invariant(
        replica,
        InvariantInput {
            desired: &desired,
            changes: &record.changes,
            transitions: &record.transitions,
            policy: &policy,
            ownership: &record.ownership,
            retained: &record.retained,
            pre: &record.pre,
            mtime_watermark: &mut mtime_watermark,
            mode: InvariantMode::Commit,
        },
    )?;
    store::publish_manifest(&replica.store, &desired)?;
    fault("after-publish")?;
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
        fault("after-manifest")?;
        stat::write(&replica.stat_file(), &cache)?;
        workspace::write_json_atomic(&replica.state_file(), &state)?;
        fault("after-state")?;
        workspace::clear_journal(&replica.state)?;
    }
    replica.generation = generation;
    replica.manifest = desired;
    replica.policy_digest = state.policy_digest;
    replica.ownership = state.ownership;
    replica.policy = state.policy;
    replica.root_identity = state.root_identity;
    Ok((
        generation,
        digest_of(&replica.manifest.entries),
        outcome.skipped,
    ))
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
/// The agent is the compiler: the digest covers the compiled matcher identity, never the raw
/// pattern strings. Protocol 1.3 has excludes only; `preserve` and `deleteManaged` are gone.
pub fn policy_digest(policy: &Policy) -> Result<String, String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PolicyIdentity {
        matcher_digest: String,
    }
    let identity = PolicyIdentity {
        matcher_digest: crate::model::matcher_digest_for(&policy.excludes)
            .map_err(|error| format!("INVALID_REQUEST {error}"))?,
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
            apply_directory(replica, entry).map_err(WriteFailure::into_message)?;
            continue;
        }
        if let Some(digest) = &entry.digest {
            if !store::blob_path(&replica.store, digest).exists() {
                return Err(format!("BLOB_MISSING {digest} for {}", entry.path));
            }
        }
        if entry.is_symlink() {
            write_symlink(replica, entry).map_err(WriteFailure::into_message)?;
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
            )
            .map_err(WriteFailure::into_message)?;
        }
    }
    Ok(())
}

/// Verify a replica's managed tree against its stat cache. A mismatch is repaired from the store,
/// never silently accepted. Returns how many paths were repaired. The root identity is checked
/// first: a replaced root must fail before a point of use writes or repairs.
#[allow(dead_code)]
pub fn verify_and_repair(replica: &mut Replica) -> Result<usize, SyncError> {
    let manifest = replica.manifest.clone();
    Ok(verify_and_repair_manifest(replica, &manifest)?.len())
}

/// Verify and repair a policy-filtered manifest. `exec.start` uses this so an excluded local file
/// is never repaired or captured.
pub fn verify_and_repair_filtered(
    replica: &mut Replica,
    manifest: &Manifest,
) -> Result<usize, SyncError> {
    Ok(verify_and_repair_manifest(replica, manifest)?.len())
}

fn verify_and_repair_manifest(
    replica: &mut Replica,
    manifest: &Manifest,
) -> Result<BTreeSet<String>, SyncError> {
    check_root_identity(replica)?;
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
            manifest,
            cache.as_ref().expect("trusted cache is present"),
        )?
    } else {
        stat::manifest_mismatches(&replica.root, manifest, true)?
    };
    if drift.is_empty() {
        if trusted {
            return Ok(BTreeSet::new());
        }
        let fresh = stat::capture(
            &replica.root,
            replica.generation,
            &manifest.digest,
            manifest,
        )?;
        let _lock = workspace::registry_lock()?;
        stat::write(&cache_path, &fresh)?;
        return Ok(BTreeSet::new());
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
    repair_drift(replica, manifest, &drift, &mut mtime_watermark)?;
    let fresh = stat::capture(
        &replica.root,
        replica.generation,
        &manifest.digest,
        manifest,
    )?;
    {
        let _lock = workspace::registry_lock()?;
        stat::write(&cache_path, &fresh)?;
    }
    Ok(drift.into_iter().collect())
}

/// Verify, repair and sweep at a point of use with no planned manifest change.
pub fn establish_verify_only(
    replica: &mut Replica,
    policy: &Policy,
    ownership: &[OwnershipEntry],
    retained: &[RetainedEntry],
    desired: &Manifest,
) -> Result<InvariantOutcome, SyncError> {
    let compiled = policy.compile()?;
    let transitions = derive_transitions(&replica.root, desired)?;
    let mut mtime_watermark = mtime_watermark(replica);
    establish_invariant(
        replica,
        InvariantInput {
            desired,
            changes: &[],
            transitions: &transitions,
            policy: &compiled,
            ownership,
            retained,
            pre: &[],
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
    classify_ownership(replica, &replica.manifest, policy, &compiled, &probe)
}

/// A committed manifest filtered by a claim's excludes. Verify, repair and capture must never
/// touch a path the claim excludes.
pub fn filtered_manifest(replica: &Replica, policy: &Policy) -> Result<Manifest, String> {
    let compiled = policy.compile()?;
    let entries = replica
        .manifest
        .entries
        .iter()
        .filter(|entry| !compiled.is_excluded(&entry.path, entry.is_dir()))
        .cloned()
        .collect();
    Manifest::from_entries(entries)
}

/// Establish the invariant at a point of use with no planned manifest change: apply derived
/// transitions, verify, repair and sweep. No new grant can be accepted here; only a durable grant
/// covers foreign paths.
pub fn establish_for_exec(
    replica: &mut Replica,
    policy: &Policy,
) -> Result<InvariantOutcome, SyncError> {
    let manifest = filtered_manifest(replica, policy)?;
    let compiled = policy.compile()?;
    let probe = probe::probe_root(&replica.root);
    let scan = classify_ownership(replica, &manifest, policy, &compiled, &probe)?;
    let matcher = crate::model::matcher_digest_for(&policy.excludes)?;
    let current_root = check_root_identity(replica)?;
    let durable = match (&replica.ownership, current_root) {
        (Some(grant), Some(root)) => {
            grant.matcher_digest == matcher
                && replica.root_identity.is_some_and(|recorded| {
                    matches!(
                        recorded.compare(&root),
                        RootComparison::Same | RootComparison::Renumbered
                    )
                })
        }
        _ => false,
    };
    if scan.required && !durable {
        return Err(ownership_required(replica, &matcher, &scan));
    }
    establish_verify_only(replica, policy, &scan.entries, &scan.retained, &manifest)
}

fn apply_directory(replica: &Replica, entry: &Entry) -> Result<(), WriteFailure> {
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

fn write_symlink(replica: &Replica, entry: &Entry) -> Result<(), WriteFailure> {
    let target = safe_join(&replica.root, &entry.path)?;
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(WriteFailure::blocked(&entry.path, "replaced"));
        }
        fs::remove_file(&target).map_err(io_message)?;
    }
    let link = entry.link.clone().unwrap_or_default();
    std::os::unix::fs::symlink(&link, &target).map_err(io_message)?;
    Ok(())
}

fn disk_type(metadata: &fs::Metadata) -> &'static str {
    stat::object_type(metadata)
}

/// What the disk holds at one relative path, never following a symlink component.
enum LeafState {
    Absent,
    Present(fs::Metadata),
}

fn inspect_path(root: &Path, relative: &str) -> Result<LeafState, String> {
    let segments: Vec<&str> = relative.split('/').collect();
    let mut current = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if index + 1 == segments.len() {
                    return Ok(LeafState::Present(metadata));
                }
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    // The leaf cannot be reached: a delete is already done and a write must go
                    // through the ancestor's own transition first.
                    return Ok(LeafState::Absent);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LeafState::Absent)
            }
            Err(error) => {
                return Err(format!(
                    "cannot stat {}: {error}",
                    current.to_string_lossy()
                ))
            }
        }
    }
    Ok(LeafState::Absent)
}

fn derive_transitions(root: &Path, desired: &Manifest) -> Result<Vec<Transition>, SyncError> {
    let mut transitions = Vec::new();
    for entry in &desired.entries {
        if let LeafState::Present(metadata) = inspect_path(root, &entry.path)? {
            if disk_type(&metadata) != entry.kind {
                transitions.push(Transition {
                    path: entry.path.clone(),
                    kind: entry.kind.clone(),
                });
            }
        }
    }
    Ok(transitions)
}

/// How resume must treat one planned path. The class comes from the journal's change, transition
/// and ownership sets, never from the current disk type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathClass {
    /// A change `add` whose path had no object at commit.
    Add,
    /// A plain content/mode update of a path that existed at commit.
    Update,
    /// A planned type change of a path that existed at commit.
    Transition,
    /// A granted overwrite of a foreign file or symlink.
    OverwriteFile,
    /// A granted overwrite of a foreign directory by a directory.
    OverwriteDir,
    /// A directory this transaction creates (a new path, or a mode update).
    CreateDir,
    /// A managed path removed because it left the manifest.
    ManagedDelete,
    /// A foreign path deleted by the sweep.
    SweepDelete,
}

impl PathClass {
    fn deletes(self) -> bool {
        matches!(self, Self::ManagedDelete | Self::SweepDelete)
    }

    fn must_hold(self) -> bool {
        !self.deletes()
    }
}

fn blocked(path: &str, reason: &str) -> SyncError {
    SyncError::with_data(
        "PLAN_MISMATCH",
        format!("{path} is blocked by a third party after the plan; move it away and recover"),
        json!({"path": path, "reason": reason, "recoverable": true}),
    )
}

/// A failure from the small write helpers. `Blocked` is a path-level refusal that keeps the
/// journal; `Message` is any other typed failure (`BLOB_MISSING`, I/O).
#[derive(Debug)]
enum WriteFailure {
    Blocked { path: String, reason: &'static str },
    Message(String),
}

impl WriteFailure {
    fn blocked(path: impl Into<String>, reason: &'static str) -> Self {
        Self::Blocked {
            path: path.into(),
            reason,
        }
    }

    fn into_sync_error(self) -> SyncError {
        match self {
            Self::Blocked { path, reason } => blocked(&path, reason),
            Self::Message(message) => SyncError::from(message),
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Blocked { path, reason } => {
                format!("PATH_UNSAFE {path} cannot be used ({reason})")
            }
            Self::Message(message) => message,
        }
    }
}

impl From<String> for WriteFailure {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

fn file_digest(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(io_message)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(io_message)?;
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Whether the disk already equals the desired entry. Used to finish an interrupted overwrite
/// without writing over it again.
fn disk_equals_desired(entry: &Entry, metadata: &fs::Metadata, path: &Path) -> bool {
    match entry.kind.as_str() {
        "dir" => metadata.is_dir() && !metadata.file_type().is_symlink(),
        "symlink" => {
            metadata.file_type().is_symlink()
                && fs::read_link(path)
                    .ok()
                    .map(|target| target.to_string_lossy().to_string())
                    == entry.link
        }
        "file" => {
            metadata.is_file()
                && entry
                    .digest
                    .as_deref()
                    .is_some_and(|digest| file_digest(path).is_ok_and(|actual| actual == digest))
                && metadata.permissions().mode() & 0o777 == desired_mode(&entry.mode, 0o644)
        }
        _ => false,
    }
}

/// The directory check from the resume table.
///
/// A directory is acceptable only when it is a real directory on the root's device and every child
/// is planned work: a desired path (or an implied parent of one), a delete change, an ownership
/// path, a retained path, excluded by the journal's policy, or one of Fleet's own
/// temporary/probe names. The recorded `pre` identity is checked only when `require_pre` is true:
/// a granted directory/directory overwrite was shown for the recorded foreign object. A desired
/// directory Fleet creates or recreates is adopted on the remaining rules; adoption never deletes
/// the directory or a child and only applies the manifest mode.
#[allow(clippy::too_many_arguments)]
fn directory_check(
    replica: &Replica,
    path: &str,
    pre: Option<&PreState>,
    require_pre: bool,
    desired: &BTreeMap<&str, &Entry>,
    changes: &BTreeMap<&str, &Change>,
    ownership: &BTreeMap<&str, &OwnershipEntry>,
    retained: &BTreeMap<&str, &RetainedEntry>,
    policy: &crate::model::CompiledPolicy,
    reason: &'static str,
) -> Result<(), SyncError> {
    let absolute = safe_join(&replica.root, path)?;
    let metadata = fs::symlink_metadata(&absolute).map_err(io_message)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(blocked(path, reason));
    }
    let root_metadata = fs::metadata(&replica.root).map_err(io_message)?;
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != root_metadata.dev() {
            return Err(blocked(path, "mount"));
        }
        // A granted dir/dir overwrite keeps the recorded foreign identity the grant was shown
        // for. A CreateDir or a transition to a directory has no directory identity of its own:
        // Fleet may have created it after the delete pass, and a crash may have recreated it.
        if require_pre {
            if let Some(pre) = pre {
                if pre.identity.kind == "dir" && !pre.matches(&metadata) {
                    return Err(blocked(path, "replaced"));
                }
            }
        }
    }
    let allowed_prefix = |candidate: &str| {
        desired.keys().any(|planned| {
            *planned == candidate
                || planned
                    .strip_prefix(candidate)
                    .is_some_and(|rest| rest.starts_with('/'))
        }) || changes.keys().any(|planned| {
            *planned == candidate
                || planned
                    .strip_prefix(candidate)
                    .is_some_and(|rest| rest.starts_with('/'))
        }) || ownership.keys().any(|planned| {
            *planned == candidate
                || planned
                    .strip_prefix(candidate)
                    .is_some_and(|rest| rest.starts_with('/'))
        }) || retained.keys().any(|planned| {
            *planned == candidate
                || planned
                    .strip_prefix(candidate)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    };
    for child in fs::read_dir(&absolute).map_err(io_message)? {
        let child = child.map_err(io_message)?;
        let name = child.file_name();
        let Some(name) = name.to_str() else {
            return Err(blocked(path, reason));
        };
        if name.starts_with(".fleet-tmp-") || name.starts_with(".fleet-probe-") {
            continue;
        }
        let relative = if path.is_empty() {
            name.to_string()
        } else {
            format!("{path}/{name}")
        };
        let is_dir = child.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if policy.is_excluded(&relative, is_dir) || allowed_prefix(&relative) {
            continue;
        }
        return Err(blocked(&relative, reason));
    }
    Ok(())
}

/// What the apply engine changed. `applied` holds the desired directories it created and the
/// transition paths it wrote, each path once; a commit ignores it, and verify-only unions it with
/// the drift repair paths.
#[derive(Debug, Default)]
struct EngineOutcome {
    applied: BTreeSet<String>,
    skipped: Vec<SweepSkip>,
}

/// One engine for a commit apply, a verify-only repair and a finish repair.
///
/// Order: the delete set (deepest first, children before parents), directories parents-first,
/// writes. Every decision comes from the journal's `pre` identity and class table; the disk is
/// only lstat'ed, never rescanned for a new plan. `pre` is tested before the desired content, so
/// old content is hashed only for a path the journal did not record.
#[allow(clippy::too_many_arguments)]
fn run_engine(
    replica: &Replica,
    desired: &Manifest,
    changes: &[Change],
    transitions: &[Transition],
    policy: &crate::model::CompiledPolicy,
    ownership: &[OwnershipEntry],
    retained: &[RetainedEntry],
    pre: &[PreState],
    mtime_watermark: &mut i64,
) -> Result<EngineOutcome, SyncError> {
    let desired_map: BTreeMap<&str, &Entry> = desired
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let change_map: BTreeMap<&str, &Change> = changes
        .iter()
        .map(|change| (change.path.as_str(), change))
        .collect();
    let ownership_map: BTreeMap<&str, &OwnershipEntry> = ownership
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let retained_map: BTreeMap<&str, &RetainedEntry> = retained
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let pre_map: BTreeMap<&str, &PreState> = pre
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    // Classes come from the journal. Ownership and transitions override a plain change; a
    // transition overrides an ownership overwrite because it describes the old type.
    let mut classes: BTreeMap<&str, PathClass> = BTreeMap::new();
    for change in changes {
        let desired_dir = desired_map
            .get(change.path.as_str())
            .is_some_and(|entry| entry.is_dir());
        let class = match change.action.as_str() {
            "delete" => PathClass::ManagedDelete,
            "add" => {
                if desired_dir {
                    PathClass::CreateDir
                } else {
                    PathClass::Add
                }
            }
            _ => {
                if desired_dir {
                    PathClass::CreateDir
                } else {
                    PathClass::Update
                }
            }
        };
        classes.insert(change.path.as_str(), class);
    }
    for entry in ownership {
        let desired_dir = desired_map
            .get(entry.path.as_str())
            .is_some_and(|entry| entry.is_dir());
        let class = match entry.action.as_str() {
            "delete" => PathClass::SweepDelete,
            _ if desired_dir => PathClass::OverwriteDir,
            _ => PathClass::OverwriteFile,
        };
        classes.insert(entry.path.as_str(), class);
    }
    for transition in transitions {
        classes.insert(transition.path.as_str(), PathClass::Transition);
    }
    fault("before-delete")?;

    let mut skipped: Vec<SweepSkip> = retained
        .iter()
        .map(|entry| SweepSkip {
            path: entry.path.clone(),
            reason: entry.reason.clone(),
        })
        .collect();
    let transition_paths: HashSet<&str> = transitions
        .iter()
        .map(|transition| transition.path.as_str())
        .collect();
    let mut applied: BTreeSet<String> = BTreeSet::new();
    let root_dev = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&replica.root).map_err(io_message)?.dev()
    };
    let mut ordered: Vec<(&str, PathClass)> = classes.iter().map(|(p, c)| (*p, *c)).collect();
    ordered.sort_by_key(|(path, _)| std::cmp::Reverse(path.matches('/').count()));
    let mut done: HashSet<String> = HashSet::new();
    for (path, class) in ordered {
        let pre = pre_map.get(path).copied();
        let metadata = match inspect_path(&replica.root, path) {
            Ok(LeafState::Absent) => continue,
            Ok(LeafState::Present(metadata)) => metadata,
            Err(_) if class.deletes() => {
                skipped.push(SweepSkip {
                    path: path.to_string(),
                    reason: "changed".into(),
                });
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let absolute = safe_join(&replica.root, path)?;
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.dev() != root_dev {
                if class.must_hold() {
                    return Err(blocked(path, "mount"));
                }
                skipped.push(SweepSkip {
                    path: path.to_string(),
                    reason: "mount".into(),
                });
                continue;
            }
        }
        let is_dir = metadata.is_dir() && !metadata.file_type().is_symlink();
        match class {
            PathClass::ManagedDelete | PathClass::SweepDelete => {
                // A delete pass removes only the object the journal recorded. Anything else is a
                // third party's path now; a mandatory path never becomes skipped, and a path that
                // must end absent is safely skipped as changed. A directory found where `pre` did
                // not record one is likewise a third party's and is skipped, not removed.
                let Some(pre) = pre else {
                    skipped.push(SweepSkip {
                        path: path.to_string(),
                        reason: "changed".into(),
                    });
                    continue;
                };
                if !pre.matches(&metadata) {
                    skipped.push(SweepSkip {
                        path: path.to_string(),
                        reason: "changed".into(),
                    });
                    continue;
                }
                if is_dir {
                    match fs::remove_dir(&absolute) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            let reason = match error.kind() {
                                std::io::ErrorKind::DirectoryNotEmpty => "enotempty",
                                std::io::ErrorKind::PermissionDenied => "eacces",
                                _ => "changed",
                            };
                            skipped.push(SweepSkip {
                                path: path.to_string(),
                                reason: reason.into(),
                            });
                        }
                    }
                } else {
                    match fs::remove_file(&absolute) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            let reason = match error.kind() {
                                std::io::ErrorKind::PermissionDenied => "eacces",
                                _ => "changed",
                            };
                            skipped.push(SweepSkip {
                                path: path.to_string(),
                                reason: reason.into(),
                            });
                        }
                    }
                }
            }
            PathClass::Transition => {
                let desired_entry = desired_map.get(path).copied();
                let to_directory = desired_entry.is_some_and(Entry::is_dir);
                if is_dir && to_directory {
                    // A transition to a directory is finished by the directory pass: Fleet may
                    // already have created the directory before a crash. Its identity is checked
                    // there; the old object is deleted here.
                    continue;
                }
                // `pre` is tested before the desired content: hashing the old file is only
                // needed for a path that is not the object the journal recorded.
                if pre.is_some_and(|pre| pre.matches(&metadata)) {
                    if is_dir {
                        fs::remove_dir(&absolute).map_err(|error| {
                            blocked(
                                path,
                                match error.kind() {
                                    std::io::ErrorKind::DirectoryNotEmpty => "enotempty",
                                    std::io::ErrorKind::PermissionDenied => "eacces",
                                    _ => "changed",
                                },
                            )
                        })?;
                    } else {
                        fs::remove_file(&absolute).map_err(|_| blocked(path, "changed"))?;
                    }
                    continue;
                }
                if !to_directory
                    && desired_entry
                        .is_some_and(|entry| disk_equals_desired(entry, &metadata, &absolute))
                {
                    // Fleet's own write is a new object with the desired content.
                    done.insert(path.to_string());
                    continue;
                }
                return Err(blocked(path, "replaced"));
            }
            PathClass::OverwriteFile => {
                let desired_entry = desired_map.get(path).copied();
                // A directory is never unlinked for a file or symlink overwrite.
                if is_dir {
                    return Err(blocked(path, "replaced"));
                }
                // `pre` is tested before the desired content: hashing the old file is only
                // needed for a path that is not the object the journal recorded.
                if pre.is_some_and(|pre| pre.matches(&metadata)) {
                    fs::remove_file(&absolute).map_err(|_| blocked(path, "changed"))?;
                    continue;
                }
                if desired_entry
                    .is_some_and(|entry| disk_equals_desired(entry, &metadata, &absolute))
                {
                    done.insert(path.to_string());
                    continue;
                }
                return Err(blocked(path, "replaced"));
            }
            PathClass::OverwriteDir | PathClass::CreateDir | PathClass::Add | PathClass::Update => {
            }
        }
    }

    fault("after-delete")?;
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
        let class = classes.get(entry.path.as_str()).copied();
        let pre = pre_map.get(entry.path.as_str()).copied();
        let absolute = safe_join(&replica.root, &entry.path)?;
        match fs::symlink_metadata(&absolute) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                apply_directory(replica, entry).map_err(WriteFailure::into_sync_error)?;
                applied.insert(entry.path.clone());
                continue;
            }
            Err(error) => return Err(SyncError::from(io_message(error))),
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    let reason = if class == Some(PathClass::CreateDir) && pre.is_none() {
                        "appeared"
                    } else {
                        "replaced"
                    };
                    return Err(blocked(&entry.path, reason));
                }
                // A planned path that must hold an entry and has no recorded identity cannot be
                // proven to be Fleet's own object. Block instead of adopting a third party's
                // directory on a journal from an earlier build.
                if pre.is_none()
                    && matches!(
                        class,
                        Some(PathClass::Update)
                            | Some(PathClass::OverwriteDir)
                            | Some(PathClass::Transition)
                    )
                {
                    return Err(blocked(&entry.path, "replaced"));
                }
                if let Some(pre) = pre {
                    // A directory pre identity is required only for a granted dir/dir overwrite;
                    // the directory check enforces it there. A pre non-directory can only
                    // legitimately become this directory through a planned transition; anything
                    // else is a replacement.
                    if pre.identity.kind != "dir" && class != Some(PathClass::Transition) {
                        return Err(blocked(&entry.path, "replaced"));
                    }
                }
                // A desired directory Fleet creates or recreates (an add classified as CreateDir,
                // a mode update, a transition to a directory, or an absent directory/directory
                // overwrite) is adopted only when the directory check holds. Adoption never
                // deletes it or a child and only receives the manifest mode. A granted dir/dir
                // overwrite additionally requires the recorded foreign identity.
                let check = matches!(
                    class,
                    Some(PathClass::OverwriteDir) | Some(PathClass::CreateDir)
                ) || (class == Some(PathClass::Transition)
                    && pre.is_some_and(|p| p.identity.kind != "dir"));
                if check {
                    let reason = if class == Some(PathClass::CreateDir) && pre.is_none() {
                        "appeared"
                    } else {
                        "replaced"
                    };
                    directory_check(
                        replica,
                        &entry.path,
                        pre,
                        class == Some(PathClass::OverwriteDir),
                        &desired_map,
                        &change_map,
                        &ownership_map,
                        &retained_map,
                        policy,
                        reason,
                    )?;
                }
                apply_directory(replica, entry).map_err(WriteFailure::into_sync_error)?;
            }
        }
    }

    fault("after-directories")?;
    // Writes: planned adds/updates, type transitions and ownership overwrites. A path already known
    // to equal the desired entry is not rewritten.
    let mut writes: BTreeMap<&str, ()> = BTreeMap::new();
    for change in changes.iter().filter(|change| change.action != "delete") {
        writes.insert(change.path.as_str(), ());
    }
    for transition in transitions {
        writes.insert(transition.path.as_str(), ());
    }
    for entry in ownership {
        if entry.action == "overwrite" {
            writes.insert(entry.path.as_str(), ());
        }
    }
    let mut wrote = false;
    for path in writes.keys() {
        if done.contains(*path) {
            continue;
        }
        let Some(entry) = desired_map.get(path).copied() else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let absolute = safe_join(&replica.root, path)?;
        let metadata = fs::symlink_metadata(&absolute);
        match metadata {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(SyncError::from(io_message(error))),
            Ok(metadata) => {
                let class = classes.get(path).copied().unwrap_or(PathClass::Update);
                // `pre` is tested before the desired content everywhere: content is hashed only
                // for a path that is not the object the journal recorded.
                match class {
                    PathClass::Add => {
                        if disk_equals_desired(entry, &metadata, &absolute) {
                            continue;
                        }
                        return Err(blocked(path, "appeared"));
                    }
                    PathClass::Update => match pre_map.get(path).copied() {
                        Some(pre) if pre.matches(&metadata) => {}
                        _ => {
                            if disk_equals_desired(entry, &metadata, &absolute) {
                                continue;
                            }
                            return Err(blocked(path, "replaced"));
                        }
                    },
                    // A transition or overwrite deletes its planned old object in the delete pass.
                    // Anything still present is not Fleet's new object.
                    _ => {
                        if pre_map
                            .get(path)
                            .copied()
                            .is_some_and(|pre| pre.matches(&metadata))
                        {
                            return Err(blocked(path, "replaced"));
                        }
                        if disk_equals_desired(entry, &metadata, &absolute) {
                            continue;
                        }
                        return Err(blocked(path, "replaced"));
                    }
                }
            }
        }
        if entry.is_symlink() {
            write_symlink(replica, entry).map_err(WriteFailure::into_sync_error)?;
            if transition_paths.contains(path) {
                applied.insert(path.to_string());
            }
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
        )
        .map_err(WriteFailure::into_sync_error)?;
        if transition_paths.contains(path) {
            applied.insert(path.to_string());
        }
        if !wrote {
            wrote = true;
            fault("mid-writes")?;
        }
    }
    skipped.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    Ok(EngineOutcome { applied, skipped })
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
) -> Result<(), WriteFailure> {
    ensure_parent(&replica.root, relative)?;
    let target = safe_join(&replica.root, relative)?;
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(WriteFailure::blocked(relative, "replaced"));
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

fn ensure_parent(root: &Path, relative: &str) -> Result<(), WriteFailure> {
    let parent = match relative.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => return Ok(()),
    };
    ensure_dir_no_follow(root, parent)
}

fn ensure_dir_no_follow(root: &Path, relative: &str) -> Result<(), WriteFailure> {
    let mut current = root.to_path_buf();
    let mut relative_so_far = String::new();
    for segment in relative.split('/') {
        current.push(segment);
        if relative_so_far.is_empty() {
            relative_so_far.push_str(segment);
        } else {
            relative_so_far.push('/');
            relative_so_far.push_str(segment);
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    // Return the offending ancestor, not the leaf the caller asked for.
                    return Err(WriteFailure::blocked(&relative_so_far, "replaced"));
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
            workspace::ensure_journal_schema(&value)?;
            let record: TxnRecord =
                serde_json::from_value(value).map_err(|error| error.to_string())?;
            record.ensure_current()?;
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
        Some(value) => {
            workspace::ensure_journal_schema(&value)?;
            let record: TxnRecord = serde_json::from_value(value)
                .map_err(|error| format!("STORE_CORRUPT journal is corrupt: {error}"))?;
            record.ensure_current()?;
            Ok(Some(record))
        }
    }
}

fn io_message(error: std::io::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sha256_hex;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn temp_workspace(name: &str) -> (PathBuf, PathBuf, workspace::TestStateRootGuard) {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-test-{}-{}", name, std::process::id()));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(state.join("test")).unwrap();
        let guard = workspace::set_test_state_root(state.clone());
        (root, state, guard)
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
            crate::model::matcher_digest_for(&[]).unwrap(),
            Vec::new(),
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

    fn applying_record(desired: Vec<Entry>, changes: Vec<Change>) -> TxnRecord {
        TxnRecord {
            schema: SCHEMA,
            root_identity: None,
            txn_id: "txn-no-pre".into(),
            workspace: "test".into(),
            base_generation: 0,
            phase: "applying".into(),
            policy: Policy::default(),
            matcher_digest: crate::model::matcher_digest_for(&[]).unwrap(),
            claim_id: "claim".into(),
            replica_id: 0,
            source_manifest: None,
            entries: desired,
            seen: HashSet::new(),
            plan_digest: None,
            changes,
            needed: Vec::new(),
            ownership: Vec::new(),
            ownership_digest: None,
            ownership_required: false,
            ownership_grant: None,
            retained: Vec::new(),
            transitions: Vec::new(),
            pre: Vec::new(),
            metrics: None,
            exposed: Vec::new(),
            store_bytes_added: 0,
            blobs_added: 0,
            started_at: 0,
        }
    }

    #[test]
    fn plan_metrics_report_a_lifted_exclude_without_changing_the_digest() {
        let (root, state, _guard) = temp_workspace("metrics-exposed");
        let mut replica = replica(&root, &state);
        let desired = vec![
            dir_entry("target", "0755"),
            file_entry("target/a.txt", "a").0,
            dir_entry("target/sub", "0755"),
            file_entry("target/sub/b.txt", "b").0,
            file_entry("keep.txt", "kept").0,
        ];
        let manifest = Manifest::from_entries(desired.clone()).unwrap();
        replica.manifest = manifest;
        let policy = Policy { excludes: vec![] };

        let mut record = begin_with_entries(
            &replica,
            policy.clone(),
            replica.generation,
            "txn-a",
            "claim",
            None,
            crate::model::matcher_digest_for(&[]).unwrap(),
            desired.clone(),
        )
        .unwrap();
        let first = compute(&mut record, &replica, &crate::probe::FsProbe::exact()).unwrap();
        assert_eq!(first.metrics.exposed, None, "no committed policy is null");
        assert!(record.exposed.is_empty());
        workspace::clear_journal(&replica.state).unwrap();

        replica.policy = Some(AppliedPolicy {
            excludes: vec!["target/".into()],
            matcher_digest: crate::model::matcher_digest_for(&["target/".into()]).unwrap(),
        });
        let mut record = begin_with_entries(
            &replica,
            policy,
            replica.generation,
            "txn-b",
            "claim",
            None,
            crate::model::matcher_digest_for(&[]).unwrap(),
            desired.clone(),
        )
        .unwrap();
        let second = compute(&mut record, &replica, &crate::probe::FsProbe::exact()).unwrap();
        assert_eq!(
            second.plan_digest, first.plan_digest,
            "metrics are not in the digest"
        );
        assert_eq!(second.metrics.exposed, Some(4));
        let exposed: Vec<&str> = record
            .exposed
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(
            exposed,
            vec!["target", "target/a.txt", "target/sub", "target/sub/b.txt"],
            "every desired path under the lifted exclusion, present or not"
        );
        assert_eq!(record.exposed[0].kind, "dir");
        assert_eq!(record.exposed[1].kind, "file");

        let journal: Value =
            serde_json::from_str(&fs::read_to_string(replica.state.join("journal.json")).unwrap())
                .unwrap();
        assert!(journal.get("metrics").is_none(), "{journal}");
        assert!(journal.get("exposed").is_none(), "{journal}");
        let text = journal.to_string();
        assert!(!text.contains("topPrefixes"), "{journal}");
    }

    #[test]
    fn plan_metrics_report_top_prefixes_with_a_byte_order_tie_break() {
        let (root, state, _guard) = temp_workspace("metrics-prefixes");
        let replica = replica(&root, &state);
        let mut desired = vec![
            dir_entry("dir", "0755"),
            file_entry("dir/large", &"x".repeat(100)).0,
        ];
        for index in 0..12 {
            desired.push(file_entry(&format!("p{index}"), &format!("{index:02}")).0);
        }
        let policy = Policy { excludes: vec![] };
        let mut record = begin_with_entries(
            &replica,
            policy.clone(),
            replica.generation,
            "txn-top",
            "claim",
            None,
            crate::model::matcher_digest_for(&[]).unwrap(),
            desired.clone(),
        )
        .unwrap();
        let result = compute(&mut record, &replica, &crate::probe::FsProbe::exact()).unwrap();
        let prefix_names: Vec<&str> = result
            .metrics
            .top_prefixes
            .iter()
            .map(|metric| metric.prefix.as_str())
            .collect();
        assert_eq!(
            prefix_names,
            vec!["dir", "p0", "p1", "p10", "p11", "p2", "p3", "p4", "p5", "p6"],
            "bytes descending, then prefix bytes ascending"
        );
        assert_eq!(result.metrics.top_prefixes[0].entries, 2);
        assert_eq!(result.metrics.top_prefixes[0].bytes, 100);
        assert_eq!(result.metrics.top_prefixes[0].needed_bytes, 100);
        assert_eq!(result.metrics.bytes.desired, 124);
        assert_eq!(result.metrics.bytes.changed, 124, "all files are additions");
        assert_eq!(
            result.metrics.bytes.needed, 124,
            "one size per distinct digest"
        );

        // A preview computes exactly the same response-only metrics as a claimed plan.
        workspace::clear_journal(&replica.state).unwrap();
        let mut preview = begin_with_entries(
            &replica,
            policy,
            replica.generation,
            "txn-preview",
            "",
            None,
            crate::model::matcher_digest_for(&[]).unwrap(),
            desired,
        )
        .unwrap();
        let preview_result =
            compute(&mut preview, &replica, &crate::probe::FsProbe::exact()).unwrap();
        assert_eq!(
            serde_json::to_value(&result.metrics).unwrap(),
            serde_json::to_value(&preview_result.metrics).unwrap()
        );
    }

    #[test]
    fn a_schema_three_journal_without_pre_skips_deletes_instead_of_deleting() {
        let (root, state, _guard) = temp_workspace("no-pre-delete");
        let mut replica = replica(&root, &state);
        fs::write(root.join("gone"), b"managed").unwrap();
        let mut record = applying_record(
            Vec::new(),
            vec![Change {
                action: "delete".into(),
                path: "gone".into(),
            }],
        );
        record.root_identity = workspace::current_root_identity(&root);
        let (generation, _, skipped) = resume(&mut record, &mut replica).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(
            skipped,
            vec![SweepSkip {
                path: "gone".into(),
                reason: "changed".into()
            }],
            "a skipped delete is reported as changed"
        );
        assert_eq!(
            fs::read(root.join("gone")).unwrap(),
            b"managed",
            "a journal without pre never deletes"
        );
    }

    #[test]
    fn a_schema_three_journal_without_pre_blocks_a_planned_write() {
        let (root, state, _guard) = temp_workspace("no-pre-write");
        let mut replica = replica(&root, &state);
        fs::write(root.join("up"), b"old").unwrap();
        let (entry, _) = file_entry("up", "new");
        let mut record = applying_record(
            vec![entry],
            vec![Change {
                action: "update".into(),
                path: "up".into(),
            }],
        );
        record.root_identity = workspace::current_root_identity(&root);
        let error = resume(&mut record, &mut replica).unwrap_err();
        assert_eq!(error.code, "PLAN_MISMATCH");
        assert_eq!(error.data.as_ref().unwrap()["reason"], "replaced");
        assert_eq!(fs::read(root.join("up")).unwrap(), b"old");
    }

    #[test]
    fn pre_records_plan_identity_and_directories_ignore_size_and_mtime() {
        let (root, state, _guard) = temp_workspace("pre-identity");
        let replica = replica(&root, &state);
        fs::write(root.join("f"), b"old").unwrap();
        fs::create_dir(root.join("d")).unwrap();
        let metadata = fs::symlink_metadata(root.join("f")).unwrap();
        let dir_metadata = fs::symlink_metadata(root.join("d")).unwrap();
        let ownership = vec![
            OwnershipEntry {
                path: "f".into(),
                identity: stat::ObjectIdentity::of(&metadata),
                action: "overwrite".into(),
            },
            OwnershipEntry {
                path: "d".into(),
                identity: stat::ObjectIdentity::of(&dir_metadata),
                action: "overwrite".into(),
            },
        ];
        let changes = vec![
            Change {
                action: "update".into(),
                path: "f".into(),
            },
            Change {
                action: "update".into(),
                path: "absent".into(),
            },
        ];
        let pre = capture_pre(&replica, &changes, &[], &ownership);
        assert_eq!(
            pre.iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["d", "f"],
            "pre is sorted by path and omits a path absent at commit"
        );
        assert_eq!(pre[1].identity, stat::ObjectIdentity::of(&metadata));
        assert_eq!(pre[0].identity, stat::ObjectIdentity::of(&dir_metadata));
        let serialized = serde_json::to_value(&pre[1]).unwrap();
        assert_eq!(serialized["type"], "file");
        assert_eq!(serialized["dev"], metadata.dev());
        assert_eq!(serialized["ino"], metadata.ino());
        assert!(serialized.get("birthNs").is_some());
        assert_eq!(serialized["size"], metadata.len());
        assert!(serialized.get("mtimeNs").is_some());
        assert!(
            serialized.get("ctimeNs").is_none(),
            "the journal never records ctime"
        );

        let mut replacement = ownership[0].clone();
        replacement.identity.mtime_ns += 1;
        assert!(
            !same_object_identity(&ownership[0], &replacement),
            "a file mtime change is a replacement"
        );
        let mut dir_replacement = ownership[1].clone();
        dir_replacement.identity.size += 1;
        dir_replacement.identity.mtime_ns += 1;
        assert!(
            same_object_identity(&ownership[1], &dir_replacement),
            "a directory child write changes size and mtime but not its identity"
        );
    }

    #[test]
    fn plan_commit_and_idempotent_replan() {
        let (root, state, _guard) = temp_workspace("commit");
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
    fn a_created_root_sweeps_a_stray_fleet_temporary_as_foreign() {
        let (root, state, _guard) = temp_workspace("temps-created");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let dir = dir_entry("d", "0755");
        let (app, app_digest) = file_entry("d/app.txt", "hello\n");
        put_blob(&replica, &app_digest, b"hello\n").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "temps-1", "lease").unwrap();
        add_entries(&mut txn, vec![dir.clone(), app.clone()], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        fs::write(root.join("d/.fleet-tmp-stray"), b"stray").unwrap();
        fs::write(root.join(".fleet-tmp-root"), b"stray").unwrap();
        let outcome = establish_for_exec(&mut replica, &policy).unwrap();
        assert_eq!(outcome.repaired, 0);
        assert_eq!(outcome.skipped, Vec::<SweepSkip>::new());
        assert!(!root.join("d/.fleet-tmp-stray").exists());
        assert!(!root.join(".fleet-tmp-root").exists());

        // The next commit with a change sweeps a fresh stray the same ordinary way.
        fs::write(root.join("d/.fleet-tmp-stray"), b"stray").unwrap();
        let (second, second_digest) = file_entry("d/second.txt", "two\n");
        put_blob(&replica, &second_digest, b"two\n").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 1, "temps-2", "lease").unwrap();
        add_entries(&mut txn, vec![dir, app, second], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let (generation, _, skipped) =
            commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(skipped, Vec::<SweepSkip>::new());
        assert!(!root.join("d/.fleet-tmp-stray").exists());
    }

    #[test]
    fn managed_fleet_temporary_names_are_ordinary_manifest_paths() {
        let (root, state, _guard) = temp_workspace("temps-managed");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let dir = dir_entry("d", "0755");
        let (app, app_digest) = file_entry("d/app.txt", "hello\n");
        let (notes, notes_digest) = file_entry(".fleet-tmp-notes", "managed notes\n");
        let temp_dir = dir_entry(".fleet-tmp-dir", "0755");
        let (kept, kept_digest) = file_entry(".fleet-tmp-dir/keep.txt", "keep\n");
        for (digest, content) in [
            (&app_digest, &b"hello\n"[..]),
            (&notes_digest, &b"managed notes\n"[..]),
            (&kept_digest, &b"keep\n"[..]),
        ] {
            put_blob(&replica, digest, content).unwrap();
        }
        let entries = vec![
            dir.clone(),
            app.clone(),
            notes.clone(),
            temp_dir.clone(),
            kept,
        ];
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "temps-managed-1", "lease").unwrap();
        add_entries(&mut txn, entries.clone(), &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        let outcome = establish_for_exec(&mut replica, &policy).unwrap();
        assert_eq!(outcome.repaired, 0);
        assert_eq!(outcome.skipped, Vec::<SweepSkip>::new());
        assert_eq!(
            fs::read(root.join(".fleet-tmp-notes")).unwrap(),
            b"managed notes\n"
        );
        assert_eq!(
            fs::read(root.join(".fleet-tmp-dir/keep.txt")).unwrap(),
            b"keep\n"
        );

        let (second, second_digest) = file_entry("d/second.txt", "two\n");
        put_blob(&replica, &second_digest, b"two\n").unwrap();
        let mut txn = begin_sweep(&replica, policy, 1, "temps-managed-2", "lease").unwrap();
        add_entries(
            &mut txn,
            entries.into_iter().chain(std::iter::once(second)).collect(),
            &replica,
        )
        .unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let (generation, _, skipped) =
            commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(skipped, Vec::<SweepSkip>::new());
        assert_eq!(
            fs::read(root.join(".fleet-tmp-notes")).unwrap(),
            b"managed notes\n"
        );
        assert_eq!(
            fs::read(root.join(".fleet-tmp-dir/keep.txt")).unwrap(),
            b"keep\n"
        );
    }

    #[test]
    fn a_temporary_directory_is_entered_for_a_directory_to_file_transition() {
        let (root, state, _guard) = temp_workspace("temps-transition");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let dir = dir_entry("x", "0755");
        let (app, app_digest) = file_entry("x/app.txt", "old\n");
        put_blob(&replica, &app_digest, b"old\n").unwrap();
        let mut txn =
            begin_sweep(&replica, policy.clone(), 0, "temps-transition-1", "lease").unwrap();
        add_entries(&mut txn, vec![dir, app], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();

        fs::create_dir_all(root.join("x/.fleet-tmp-d")).unwrap();
        fs::write(root.join("x/.fleet-tmp-d/f"), b"foreign\n").unwrap();
        let (replacement, replacement_digest) = file_entry("x", "now a file\n");
        put_blob(&replica, &replacement_digest, b"now a file\n").unwrap();
        let mut txn =
            begin_sweep(&replica, policy.clone(), 1, "temps-transition-2", "lease").unwrap();
        add_entries(&mut txn, vec![replacement], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        let (generation, _, skipped) =
            commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(skipped, Vec::<SweepSkip>::new());
        assert_eq!(
            fs::read(root.join("x")).unwrap(),
            b"now a file\n",
            "the directory-to-file transition did not complete"
        );
        assert!(!root.join("x/.fleet-tmp-d").exists());
    }

    #[test]
    fn an_adopted_root_needs_a_grant_for_a_foreign_fleet_temporary() {
        let (root, state, _guard) = temp_workspace("adopted-tmp");
        let mut replica = adopted_replica(&root, &state, &[("dir/app.txt", "keep\n")]);
        let (_, digest) = file_entry("dir/app.txt", "keep\n");
        put_blob(&replica, &digest, b"keep\n").unwrap();
        let policy = managed_policy();
        let leftover = root.join("dir/.fleet-tmp-user");
        fs::write(&leftover, b"user").unwrap();

        let desired = replica.manifest.clone();
        let scan = scan_now(&replica, &desired, &policy);
        let entry = scan
            .entries
            .iter()
            .find(|entry| entry.path == "dir/.fleet-tmp-user")
            .expect("the temporary is an ordinary foreign delete");
        assert_eq!(entry.action, "delete");
        assert!(scan.required);

        // The point-of-use establish path must not delete a foreign path without a grant.
        let error = establish_for_exec(&mut replica, &policy).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED");
        assert!(leftover.exists(), "the foreign temporary was deleted");

        // A commit without the grant is refused and leaves the file.
        let mut txn = begin_sweep(
            &replica,
            policy.clone(),
            replica.generation,
            "adopted-tmp-1",
            "claim",
        )
        .unwrap();
        add_entries(&mut txn, replica.manifest.entries.clone(), &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership_required);
        let error = commit(&mut txn, &mut replica, &planned.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED");
        assert!(leftover.exists(), "the refused commit deleted the file");
        abort(&replica.state).unwrap();

        // With the grant the delete is applied and does not change the generation or manifest.
        let before_generation = replica.generation;
        let before_digest = replica.manifest.digest.clone();
        let scan = scan_now(&replica, &replica.manifest.clone(), &policy);
        let grant = grant_for(&scan, &policy);
        let mut txn = begin_sweep(
            &replica,
            policy.clone(),
            before_generation,
            "adopted-tmp-2",
            "claim",
        )
        .unwrap();
        add_entries(&mut txn, replica.manifest.entries.clone(), &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        commit(&mut txn, &mut replica, &planned.plan_digest, Some(&grant)).unwrap();
        assert!(!leftover.exists(), "the granted delete was not applied");
        assert_eq!(replica.generation, before_generation);
        assert_eq!(replica.manifest.digest, before_digest);

        // The durable grant also covers the point-of-use establish path.
        fs::write(&leftover, b"again").unwrap();
        let outcome = establish_for_exec(&mut replica, &policy).unwrap();
        assert!(
            !leftover.exists(),
            "a durable grant did not cover the establish sweep"
        );
        assert_eq!(outcome.repaired, 0);
    }

    #[test]
    fn type_transitions_use_the_delete_pass_without_unsupported_metadata() {
        let (root, state, _guard) = temp_workspace("type-transitions");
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
        let mut txn2 = begin_sweep(&replica, Policy::default(), 1, "t2", "lease").unwrap();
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
        let (root, state, _guard) = temp_workspace("name-collision-case");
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
        let (root, state, _guard) = temp_workspace("name-collision-normalization");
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
        let (root, state, _guard) = temp_workspace("name-distinct");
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
        let (root, state, _guard) = temp_workspace("dir-symlink");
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
        let (root, state, _guard) = temp_workspace("real-dir");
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
        let (root, state, _guard) = temp_workspace("generation");
        let replica = replica(&root, &state);
        let error = begin_sweep(&replica, Policy::default(), 5, "txn", "lease").unwrap_err();
        assert!(error.contains("GENERATION_MISMATCH"));
    }

    #[test]
    fn unsafe_entry_paths_are_rejected_before_apply() {
        let (root, state, _guard) = temp_workspace("unsafe");
        let replica = replica(&root, &state);
        let mut txn = begin_sweep(&replica, Policy::default(), 0, "t", "lease").unwrap();
        let mut entry = file_entry("ok.txt", "x").0;
        entry.path = "../escape".into();
        assert!(add_entries(&mut txn, vec![entry], &replica).is_err());
    }

    #[test]
    fn symlinks_are_created_not_followed() {
        let (root, state, _guard) = temp_workspace("symlink");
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
        let outside = state.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("file"), b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
        put_blob(&replica, &digest, b"x").unwrap();
        // The foreign symlink ancestor is scheduled for removal by the ownership scan and is
        // never followed; the desired directory is created in its place.
        let planned2 = plan(&mut txn2, &replica).unwrap();
        assert_eq!(planned2.ownership[0].path, "linkdir");
        assert_eq!(planned2.ownership[0].action, "delete");
        commit(&mut txn2, &mut replica, &planned2.plan_digest, None).unwrap();
        assert_eq!(fs::read(outside.join("file")).unwrap(), b"outside");
        assert!(root.join("linkdir").is_dir());
        assert_eq!(fs::read(root.join("linkdir/file")).unwrap(), b"x");
    }

    #[test]
    fn commit_repairs_drift_on_unchanged_paths() {
        let (root, state, _guard) = temp_workspace("repair-unchanged");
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
        let (root, state, _guard) = temp_workspace("repair-noop");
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
        let (root, state, _guard) = temp_workspace("noop");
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
        let (root, state, _guard) = temp_workspace("commit-hash-no-baseline");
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
        let (root, state, _guard) = temp_workspace("corrupt-stat-noop");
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
        let (root, state, _guard) = temp_workspace("corrupt-stat-commit");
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
        let (root, state, _guard) = temp_workspace("corrupt-manifest");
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
        let (root, state, _guard) = temp_workspace("metadata-adopt");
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
        let (root, state, _guard) = temp_workspace("metadata-symlink-dir");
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
        add_entries(
            &mut third,
            vec![dir_entry("d", "0755"), link_desired],
            &replica,
        )
        .unwrap();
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
        let (root, state, _guard) = temp_workspace("mode-write");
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
        let (root, state, _guard) = temp_workspace("dir-ctime");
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
        let (root, state, _guard) = temp_workspace("dir-mode");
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
        let (root, state, _guard) = temp_workspace("store-repair-needed");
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

        let (root, state, _guard) = temp_workspace("reflink");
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
        classify_ownership(replica, desired, policy, &compiled, &probe).unwrap()
    }

    /// Freeze a planned transaction into an `applying` journal without running the engine. The
    /// caller then simulates a crash or a third party's change and resumes from the journal.
    fn persist_applying(record: &mut TxnRecord, replica: &Replica) {
        record.pre = capture_pre(
            replica,
            &record.changes,
            &record.transitions,
            &record.ownership,
        );
        record.root_identity = workspace::current_root_identity(&replica.root);
        record.phase = "applying".into();
        persist(replica, record).unwrap();
    }

    fn applied_journal(replica: &Replica) -> TxnRecord {
        inspect(&replica.state).unwrap().unwrap()
    }

    fn record_pre(record: &mut TxnRecord, path: &str, identity: stat::ObjectIdentity) {
        let entry = record
            .pre
            .iter_mut()
            .find(|entry| entry.path == path)
            .expect("the journal records the planned path");
        entry.identity = identity;
    }

    /// Remove a directory and recreate it until the filesystem hands back the same inode number,
    /// optionally with a child. The fixture must prove the reuse happened: a replacement with a
    /// new birth time is what makes the identity test meaningful. A freed inode can be taken by
    /// another test thread, so a failed attempt starts again from a fresh original directory; the
    /// returned identity is the one the caller must record in the journal/state. Fail with a clear
    /// message only when even fresh originals cannot be reused.
    fn replace_directory_with_a_reused_inode(
        path: &Path,
        mode: u32,
        child: Option<&str>,
    ) -> stat::ObjectIdentity {
        use std::os::unix::fs::MetadataExt;
        let _guard = crate::stat::inode_reuse_guard();
        for _ in 0..64 {
            if !path.exists() {
                fs::create_dir(path).unwrap();
            }
            let original = fs::symlink_metadata(path).unwrap();
            let original_birth = original.created().expect(
                "the inode-reuse test needs a filesystem that reports a directory birth time",
            );
            let original_identity = stat::ObjectIdentity::of(&original);
            fs::remove_dir(path).unwrap();
            for _ in 0..64 {
                fs::create_dir(path).unwrap();
                let metadata = fs::symlink_metadata(path).unwrap();
                if metadata.ino() == original.ino() {
                    let birth = metadata
                        .created()
                        .expect("the recreated directory must report a birth time");
                    assert_ne!(
                        birth, original_birth,
                        "the recreated directory must have a new birth time"
                    );
                    assert!(
                        !original_identity.matches(&stat::ObjectIdentity::of(&metadata)),
                        "the recreated directory must not match the replaced identity"
                    );
                    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
                    if let Some(child) = child {
                        fs::write(path.join(child), b"third party\n").unwrap();
                    }
                    return original_identity;
                }
                fs::remove_dir(path).unwrap();
            }
        }
        panic!(
            "the filesystem did not reuse a fresh directory inode at {}; the inode-reuse test cannot run here",
            path.display()
        );
    }

    fn set_state_root_identity(state: &Path, identity: RootIdentity) {
        let text = fs::read_to_string(state.join("state.json")).unwrap();
        let mut value: Value = serde_json::from_str(&text).unwrap();
        value["rootIdentity"] = serde_json::to_value(identity).unwrap();
        fs::write(state.join("state.json"), value.to_string()).unwrap();
    }

    fn rewrite_journal_root(
        state: &Path,
        root_identity: RootIdentity,
        pre_dev: Option<u64>,
    ) -> Value {
        let text = fs::read_to_string(state.join("journal.json")).unwrap();
        let mut value: Value = serde_json::from_str(&text).unwrap();
        value["rootIdentity"] = serde_json::to_value(root_identity).unwrap();
        if let Some(dev) = pre_dev {
            if let Some(pre) = value.get_mut("pre").and_then(Value::as_array_mut) {
                for entry in pre {
                    entry["dev"] = json!(dev);
                }
            }
        }
        workspace::write_journal(state, &value).unwrap();
        value
    }

    fn consent_workspace(replica: &Replica) -> workspace::Workspace {
        workspace::Workspace {
            id: replica.workspace_id.clone(),
            root: replica.root.clone(),
            state: replica.state.clone(),
            generation: replica.generation,
            manifest: replica.manifest.clone(),
            recovery: None,
            state_label: "READY",
            policy_digest: replica.policy_digest.clone(),
            origin: replica.origin,
            ownership: replica.ownership.clone(),
            policy: replica.policy.clone(),
            root_identity: replica.root_identity,
        }
    }

    #[test]
    fn consent_rewrites_a_renumbered_journal() {
        let (root, state, _guard) = temp_workspace("consent-journal");
        let policy = managed_policy();
        let mut replica = replica(&root, &state);
        let (old, old_digest) = file_entry("f", "old\n");
        put_blob(&replica, &old_digest, b"old\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "consent-1", "lease").unwrap();
        add_entries(&mut first, vec![old], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        let (new, new_digest) = file_entry("f", "new\n");
        put_blob(&replica, &new_digest, b"new\n").unwrap();
        let mut second = begin_sweep(&replica, policy, 1, "consent-2", "lease").unwrap();
        add_entries(&mut second, vec![new], &replica).unwrap();
        plan(&mut second, &replica).unwrap();
        persist_applying(&mut second, &replica);

        let current = workspace::current_root_identity(&root).unwrap();
        let fake = RootIdentity {
            dev: current.dev + 2,
            ino: current.ino,
            birth_ns: current.birth_ns,
        };
        rewrite_journal_root(&replica.state, fake, Some(fake.dev));
        let recorded = RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        set_state_root_identity(&replica.state, recorded);
        let digest =
            workspace::root_consent_digest(&replica.state, &root, Some(&recorded), &current);
        crate::pool::reaccept_root(&consent_workspace(&replica), &mut replica, &digest).unwrap();

        let journal: Value =
            serde_json::from_str(&fs::read_to_string(replica.state.join("journal.json")).unwrap())
                .unwrap();
        assert_eq!(
            serde_json::from_value::<RootIdentity>(journal["rootIdentity"].clone()).unwrap(),
            current
        );
        assert_eq!(journal["pre"][0]["dev"], json!(current.dev));

        // Without the remap the mandatory pre identity names the old device and blocks.
        let mut broken = journal.clone();
        if let Some(pre) = broken.get_mut("pre").and_then(Value::as_array_mut) {
            for entry in pre {
                entry["dev"] = json!(fake.dev);
            }
        }
        workspace::write_journal(&replica.state, &broken).unwrap();
        let mut guard = replica.clone();
        let error = recover_replica(&mut guard).unwrap_err();
        assert_eq!(error.code, "PLAN_MISMATCH");
        workspace::write_journal(&replica.state, &journal).unwrap();

        let mut recovered = replica.clone();
        recover_replica(&mut recovered).unwrap();
        assert_eq!(fs::read(root.join("f")).unwrap(), b"new\n");
    }

    #[test]
    fn resume_remaps_a_renumbered_device_without_consent() {
        let (root, state, _guard) = temp_workspace("resume-renumbered");
        let policy = managed_policy();
        let mut replica = replica(&root, &state);
        let (old, old_digest) = file_entry("f", "old\n");
        put_blob(&replica, &old_digest, b"old\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "renumber-1", "lease").unwrap();
        add_entries(&mut first, vec![old], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        let (new, new_digest) = file_entry("f", "new\n");
        put_blob(&replica, &new_digest, b"new\n").unwrap();
        let mut second = begin_sweep(&replica, policy, 1, "renumber-2", "lease").unwrap();
        add_entries(&mut second, vec![new], &replica).unwrap();
        plan(&mut second, &replica).unwrap();
        persist_applying(&mut second, &replica);

        let current = workspace::current_root_identity(&root).unwrap();
        let journal_root = RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: current.birth_ns,
        };
        rewrite_journal_root(&replica.state, journal_root, Some(journal_root.dev));
        recover_replica(&mut replica).unwrap();
        assert_eq!(fs::read(root.join("f")).unwrap(), b"new\n");
    }

    #[test]
    fn an_applying_journal_without_root_identity_is_corrupt() {
        let (root, state, _guard) = temp_workspace("applying-no-root");
        let mut replica = replica(&root, &state);
        fs::write(root.join("keep"), b"keep\n").unwrap();
        let mut record = applying_record(Vec::new(), Vec::new());
        record.phase = "applying".into();
        persist(&replica, &record).unwrap();
        let error = resume(&mut record, &mut replica).unwrap_err();
        assert_eq!(error.code, "STORE_CORRUPT");
        assert!(replica.state.join("journal.json").exists());
        assert!(root.join("keep").exists());
    }

    #[test]
    fn a_schema_two_journal_is_state_too_old() {
        let (root, state, _guard) = temp_workspace("schema-two-old");
        let mut replica = replica(&root, &state);
        let mut record = applying_record(Vec::new(), Vec::new());
        record.schema = 2;
        record.root_identity = workspace::current_root_identity(&root);
        persist(&replica, &record).unwrap();
        let error = resume(&mut record, &mut replica).unwrap_err();
        assert_eq!(error.code, "STATE_TOO_OLD");
        assert!(replica.state.join("journal.json").exists());
    }

    fn managed_policy() -> Policy {
        Policy::default()
    }

    #[test]
    fn adopt_consents_to_the_full_scan_but_later_foreign_paths_need_a_grant() {
        let (root, state, _guard) = temp_workspace("adopt-consent");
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
        let (root, state, _guard) = temp_workspace("legacy-state");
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
        let (root, state, _guard) = temp_workspace("root-mismatch");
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
        let replica = loaded;
        let mut second = begin_sweep(&replica, managed_policy(), 1, "root-2", "lease").unwrap();
        add_entries(&mut second, vec![entry], &replica).unwrap();
        // The ownership scan is the earliest writer-adjacent step, so it refuses a replaced root
        // before a plan can be applied.
        let error = plan(&mut second, &replica).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH", "{error}");
        workspace::clear_journal(&replica.state).unwrap();
        assert!(
            state.join("test/state.json").exists(),
            "state must not be wiped"
        );
    }

    #[test]
    fn removing_an_exclusion_that_overwrites_an_existing_path_needs_a_grant() {
        let (root, state, _guard) = temp_workspace("policy-removal");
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
        let (root, state, _guard) = temp_workspace("empty-ownership");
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
        let (root, state, _guard) = temp_workspace("conservative-policy");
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
        let (root, state, _guard) = temp_workspace("hardlink-rename");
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
    fn hardlinked_siblings_update_in_one_sync_without_a_plan_mismatch() {
        use std::os::unix::fs::MetadataExt;
        let (root, state, _guard) = temp_workspace("hardlink-update");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (a, a_digest) = file_entry("a", "one\n");
        let (b, b_digest) = file_entry("b", "one\n");
        put_blob(&replica, &a_digest, b"one\n").unwrap();
        put_blob(&replica, &b_digest, b"one\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "link-update-1", "lease").unwrap();
        add_entries(&mut first, vec![a, b], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        // A package manager's hardlink farm: b is the same inode as a.
        fs::remove_file(root.join("b")).unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        assert_eq!(
            fs::symlink_metadata(root.join("a")).unwrap().ino(),
            fs::symlink_metadata(root.join("b")).unwrap().ino()
        );

        let (a, a_digest) = file_entry("a", "two\n");
        let (b, b_digest) = file_entry("b", "two\n");
        put_blob(&replica, &a_digest, b"two\n").unwrap();
        put_blob(&replica, &b_digest, b"two\n").unwrap();
        let mut second =
            begin_sweep(&replica, policy.clone(), 1, "link-update-2", "lease").unwrap();
        add_entries(&mut second, vec![a, b], &replica).unwrap();
        let planned = plan(&mut second, &replica).unwrap();
        assert_eq!(planned.changes.len(), 2);
        let (generation, _, skipped) =
            commit(&mut second, &mut replica, &planned.plan_digest, None).unwrap();
        assert_eq!(generation, 2);
        assert!(skipped.is_empty(), "both siblings are Fleet's own objects");
        assert_eq!(fs::read(root.join("a")).unwrap(), b"two\n");
        assert_eq!(
            fs::read(root.join("b")).unwrap(),
            b"two\n",
            "unlinking a's old inode must not make b look replaced"
        );
    }

    #[test]
    fn hardlinked_siblings_are_both_deleted_in_one_sync() {
        let (root, state, _guard) = temp_workspace("hardlink-delete");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (a, a_digest) = file_entry("a", "one\n");
        let (b, b_digest) = file_entry("b", "one\n");
        put_blob(&replica, &a_digest, b"one\n").unwrap();
        put_blob(&replica, &b_digest, b"one\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "link-delete-1", "lease").unwrap();
        add_entries(&mut first, vec![a, b], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        fs::remove_file(root.join("b")).unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();

        let mut second = begin_sweep(&replica, policy, 1, "link-delete-2", "lease").unwrap();
        let planned = plan(&mut second, &replica).unwrap();
        assert_eq!(planned.changes.len(), 2);
        let (_, _, skipped) =
            commit(&mut second, &mut replica, &planned.plan_digest, None).unwrap();
        assert!(
            skipped.is_empty(),
            "the second unlink still removes the object the journal recorded: {skipped:?}"
        );
        assert!(!root.join("a").exists(), "the first name is deleted");
        assert!(
            !root.join("b").exists(),
            "the linked name is deleted too, not skipped as changed"
        );
    }

    #[test]
    fn a_granted_overwrite_of_two_linked_foreign_files_writes_both() {
        let (root, state, _guard) = temp_workspace("hardlink-overwrite");
        let mut replica = adopted_replica(&root, &state, &[]);
        fs::write(root.join("a"), b"one\n").unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let policy = managed_policy();
        let (a, a_digest) = file_entry("a", "new\n");
        let (b, b_digest) = file_entry("b", "new\n");
        put_blob(&replica, &a_digest, b"new\n").unwrap();
        put_blob(&replica, &b_digest, b"new\n").unwrap();
        let mut txn = begin_sweep(&replica, policy.clone(), 0, "link-overwrite", "lease").unwrap();
        add_entries(&mut txn, vec![a, b], &replica).unwrap();
        let planned = plan(&mut txn, &replica).unwrap();
        assert!(planned.ownership_required);
        assert_eq!(
            planned
                .ownership
                .iter()
                .map(|entry| (entry.path.as_str(), entry.action.as_str()))
                .collect::<Vec<_>>(),
            vec![("a", "overwrite"), ("b", "overwrite")]
        );
        let desired =
            Manifest::from_entries(vec![file_entry("a", "new\n").0, file_entry("b", "new\n").0])
                .unwrap();
        let scan = scan_now(&replica, &desired, &policy);
        let grant = grant_for(&scan, &policy);
        let (_, _, skipped) =
            commit(&mut txn, &mut replica, &planned.plan_digest, Some(&grant)).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(fs::read(root.join("a")).unwrap(), b"new\n");
        assert_eq!(
            fs::read(root.join("b")).unwrap(),
            b"new\n",
            "the second granted overwrite is not blocked by the first unlink"
        );
    }

    #[test]
    fn a_crash_mid_write_with_hardlinks_recovers() {
        let (root, state, _guard) = temp_workspace("hardlink-crash");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (a, a_digest) = file_entry("a", "one\n");
        let (b, b_digest) = file_entry("b", "one\n");
        put_blob(&replica, &a_digest, b"one\n").unwrap();
        put_blob(&replica, &b_digest, b"one\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "link-crash-1", "lease").unwrap();
        add_entries(&mut first, vec![a, b], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        fs::remove_file(root.join("b")).unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();

        let (a, a_digest) = file_entry("a", "two\n");
        let (b, b_digest) = file_entry("b", "two\n");
        put_blob(&replica, &a_digest, b"two\n").unwrap();
        put_blob(&replica, &b_digest, b"two\n").unwrap();
        let mut second = begin_sweep(&replica, policy.clone(), 1, "link-crash-2", "lease").unwrap();
        add_entries(&mut second, vec![a, b], &replica).unwrap();
        let planned = plan(&mut second, &replica).unwrap();
        assert_eq!(planned.changes.len(), 2);
        persist_applying(&mut second, &replica);

        // The crash lands after the first write: a is a new object, b is still the old inode
        // whose ctime changed when a's old link was replaced.
        write_file_from_blob(&replica, "a", &a_digest, 0o644, &mut 0).unwrap();
        assert_eq!(fs::read(root.join("a")).unwrap(), b"two\n");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"one\n");

        let mut loaded = applied_journal(&replica);
        let (generation, _, skipped) = resume(&mut loaded, &mut replica).unwrap();
        assert_eq!(generation, 2);
        assert!(skipped.is_empty());
        assert_eq!(fs::read(root.join("a")).unwrap(), b"two\n");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"two\n");
    }

    #[test]
    fn a_reused_directory_inode_with_a_new_birth_time_blocks_or_skips() {
        let (root, state, _guard) = temp_workspace("directory-reuse");
        let policy = managed_policy();

        // A granted overwrite: the foreign directory is replaced by an empty third-party
        // directory that reuses its inode number.
        {
            let mut replica = adopted_replica(&root, &state, &[]);
            fs::create_dir(root.join("d")).unwrap();
            fs::set_permissions(root.join("d"), fs::Permissions::from_mode(0o700)).unwrap();
            let mut txn =
                begin_sweep(&replica, policy.clone(), 0, "reuse-overwrite", "lease").unwrap();
            add_entries(&mut txn, vec![dir_entry("d", "0755")], &replica).unwrap();
            let planned = plan(&mut txn, &replica).unwrap();
            assert_eq!(
                planned
                    .ownership
                    .iter()
                    .map(|entry| (entry.path.as_str(), entry.action.as_str()))
                    .collect::<Vec<_>>(),
                vec![("d", "overwrite")]
            );
            persist_applying(&mut txn, &replica);
            let original = replace_directory_with_a_reused_inode(&root.join("d"), 0o700, None);
            // The fixture may have started from a fresh original; the journal must name it.
            record_pre(&mut txn, "d", original);
            persist(&replica, &txn).unwrap();
            let mut loaded = applied_journal(&replica);
            let error = resume(&mut loaded, &mut replica).unwrap_err();
            assert_eq!(
                error.code, "PLAN_MISMATCH",
                "a reused inode with a new birth time is a replacement"
            );
            assert_eq!(error.data.as_ref().unwrap()["reason"], "replaced");
            assert_eq!(
                fs::symlink_metadata(root.join("d"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "the third-party directory is not adopted or chmod'ed"
            );
            workspace::clear_journal(&replica.state).unwrap();
        }

        // A managed delete: a directory with the same inode number and a new birth time is a
        // third party's and stays, reported as changed.
        {
            fs::remove_dir_all(root.join("d")).unwrap();
            let mut replica = replica(&root, &state);
            replica.manifest = Manifest::from_entries(vec![dir_entry("gone", "0755")]).unwrap();
            fs::create_dir(root.join("gone")).unwrap();
            let mut txn =
                begin_sweep(&replica, policy.clone(), 0, "reuse-delete", "lease").unwrap();
            let planned = plan(&mut txn, &replica).unwrap();
            assert_eq!(planned.changes.len(), 1);
            persist_applying(&mut txn, &replica);
            let original = replace_directory_with_a_reused_inode(&root.join("gone"), 0o700, None);
            record_pre(&mut txn, "gone", original);
            persist(&replica, &txn).unwrap();
            let mut loaded = applied_journal(&replica);
            let (_, _, skipped) = resume(&mut loaded, &mut replica).unwrap();
            assert_eq!(
                skipped,
                vec![SweepSkip {
                    path: "gone".into(),
                    reason: "changed".into()
                }],
                "a replaced directory is skipped, never removed"
            );
            assert!(
                root.join("gone").is_dir(),
                "the third-party directory is intact"
            );
        }
    }

    /// Replace a directory with an empty one whose object identity differs from the original. A
    /// new inode or a new birth time is enough; when the allocator reuses the inode, the birth time
    /// still differs. Fail clearly when a bounded retry cannot produce a different identity.
    fn replace_with_a_different_identity(path: &Path) -> fs::Metadata {
        let _guard = crate::stat::inode_reuse_guard();
        let original = fs::symlink_metadata(path).unwrap();
        let identity = stat::ObjectIdentity::of(&original);
        fs::remove_dir(path).unwrap();
        for _ in 0..4096 {
            fs::create_dir(path).unwrap();
            let metadata = fs::symlink_metadata(path).unwrap();
            if !identity.matches(&stat::ObjectIdentity::of(&metadata)) {
                return metadata;
            }
            fs::remove_dir(path).unwrap();
        }
        panic!(
            "the fixture could not create a directory whose identity differs from the original at {}",
            path.display()
        );
    }

    #[test]
    fn a_recreated_mode_updated_directory_is_adopted() {
        let (root, state, _guard) = temp_workspace("directory-recreate");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();

        let mut first = begin_sweep(&replica, policy.clone(), 0, "recreate-1", "lease").unwrap();
        add_entries(&mut first, vec![dir_entry("d", "0755")], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        // A pending mode change is a change with a desired directory, classified CreateDir.
        let mut second = begin_sweep(&replica, policy, 1, "recreate-2", "lease").unwrap();
        add_entries(&mut second, vec![dir_entry("d", "0700")], &replica).unwrap();
        let planned = plan(&mut second, &replica).unwrap();
        assert!(
            planned
                .changes
                .iter()
                .any(|change| change.action == "update" && change.path == "d"),
            "a mode change is an update change"
        );
        persist_applying(&mut second, &replica);

        // Fleet's directory pass created the directory and crashed before the next resume. The
        // new object has a new inode and birth time, but no third-party child.
        let recorded = applied_journal(&replica)
            .pre
            .iter()
            .find(|entry| entry.path == "d")
            .cloned()
            .expect("the journal records the directory pre identity");
        let recreated = replace_with_a_different_identity(&root.join("d"));
        assert!(
            !recorded.matches(&recreated),
            "the recreated directory is not the recorded object"
        );

        let mut loaded = applied_journal(&replica);
        let (generation, _, skipped) = resume(&mut loaded, &mut replica).unwrap();
        assert_eq!(generation, 2);
        assert!(skipped.is_empty());
        assert_eq!(
            fs::symlink_metadata(root.join("d"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "adoption applies the manifest mode"
        );
        assert_eq!(
            fs::symlink_metadata(root.join("d")).unwrap().ino(),
            recreated.ino(),
            "the recreated directory is adopted, not recreated again"
        );
    }

    #[test]
    fn a_recreated_mode_updated_directory_with_a_foreign_child_blocks() {
        let (root, state, _guard) = temp_workspace("directory-recreate-child");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();

        let mut first =
            begin_sweep(&replica, policy.clone(), 0, "recreate-child-1", "lease").unwrap();
        add_entries(&mut first, vec![dir_entry("d", "0755")], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        let mut second = begin_sweep(&replica, policy, 1, "recreate-child-2", "lease").unwrap();
        add_entries(&mut second, vec![dir_entry("d", "0700")], &replica).unwrap();
        plan(&mut second, &replica).unwrap();
        persist_applying(&mut second, &replica);

        replace_with_a_different_identity(&root.join("d"));
        fs::set_permissions(&root.join("d"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("d/third"), b"third party\n").unwrap();

        let mut loaded = applied_journal(&replica);
        let error = resume(&mut loaded, &mut replica).unwrap_err();
        assert_eq!(error.code, "PLAN_MISMATCH");
        assert_eq!(error.data.as_ref().unwrap()["reason"], "replaced");
        assert_eq!(
            fs::read(root.join("d/third")).unwrap(),
            b"third party\n",
            "a foreign child is never touched"
        );
        assert_eq!(
            fs::symlink_metadata(root.join("d"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "a blocked directory is not chmod'ed"
        );
    }

    #[test]
    fn a_transition_to_a_directory_adopts_only_a_directory_whose_check_holds() {
        let (root, state, _guard) = temp_workspace("transition-adopt");
        let mut replica = replica(&root, &state);
        let policy = managed_policy();
        let (empty, empty_digest) = file_entry("empty", "one\n");
        let (full, full_digest) = file_entry("full", "one\n");
        put_blob(&replica, &empty_digest, b"one\n").unwrap();
        put_blob(&replica, &full_digest, b"one\n").unwrap();
        let mut first = begin_sweep(&replica, policy.clone(), 0, "adopt-dir-1", "lease").unwrap();
        add_entries(&mut first, vec![empty, full], &replica).unwrap();
        let planned = plan(&mut first, &replica).unwrap();
        commit(&mut first, &mut replica, &planned.plan_digest, None).unwrap();

        let mut second = begin_sweep(&replica, policy, 1, "adopt-dir-2", "lease").unwrap();
        add_entries(
            &mut second,
            vec![dir_entry("empty", "0700"), dir_entry("full", "0700")],
            &replica,
        )
        .unwrap();
        let planned = plan(&mut second, &replica).unwrap();
        assert_eq!(planned.transitions.len(), 2);
        persist_applying(&mut second, &replica);

        // Fleet's delete pass ran and its directory pass created both directories before the
        // crash. A third party then dropped a child into `full`.
        fs::remove_file(root.join("empty")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::remove_file(root.join("full")).unwrap();
        fs::create_dir(root.join("full")).unwrap();
        fs::write(root.join("full/foreign.txt"), b"keep\n").unwrap();

        let mut loaded = applied_journal(&replica);
        let error = resume(&mut loaded, &mut replica).unwrap_err();
        assert_eq!(error.code, "PLAN_MISMATCH");
        assert_eq!(
            error.data.as_ref().unwrap()["path"],
            "full/foreign.txt",
            "the third-party child blocks the transition"
        );
        assert_eq!(error.data.as_ref().unwrap()["reason"], "replaced");
        assert_eq!(
            fs::symlink_metadata(root.join("empty"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "the empty directory is adopted with the manifest mode"
        );
        assert!(
            root.join("full/foreign.txt").exists(),
            "no third-party child is ever touched"
        );
    }

    #[test]
    fn classification_does_not_depend_on_the_stat_cache() {
        let (root, state, _guard) = temp_workspace("stat-independent");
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
        let (root, state, _guard) = temp_workspace("alias");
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
        let (root, state, _guard) = temp_workspace("pure-sweep");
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
        let (root, state, _guard) = temp_workspace("sweep-changed");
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
        let (root, state, _guard) = temp_workspace("dir-foreign-child");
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
        let (root, state, _guard) = temp_workspace("excluded-sweep");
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
        let (root, state, _guard) = temp_workspace("mount-point");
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
        let (root, state, _guard) = temp_workspace("truncated");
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
        let (root, state, _guard) = temp_workspace("preview-readonly");
        let mut replica = replica(&root, &state);
        replica.origin = workspace::Origin::Adopted;
        replica.root_identity = workspace::current_root_identity(&root);
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let policy = managed_policy();
        let mut record = TxnRecord {
            txn_id: "preview".into(),
            workspace: "test".into(),
            base_generation: 0,
            schema: SCHEMA,
            root_identity: workspace::current_root_identity(&root),
            phase: "entries".into(),
            policy: policy.clone(),
            matcher_digest: crate::model::matcher_digest_for(&[]).unwrap(),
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
            transitions: Vec::new(),
            pre: Vec::new(),
            metrics: None,
            exposed: Vec::new(),
            store_bytes_added: 0,
            blobs_added: 0,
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
        let (root, state, _guard) = temp_workspace("mtime-monotonic");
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
    fn a_foreign_directory_with_retained_content_is_not_planned_as_a_delete() {
        let (root, state, _guard) = temp_workspace("retained-content");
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
        let (root, state, _guard) = temp_workspace("foreign-dir-delete");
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
        let (root, state, _guard) = temp_workspace("normalization-alias");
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
        let (root, state, _guard) = temp_workspace("alias-children");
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
        let (root, state, _guard) = temp_workspace("special-file");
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
        let (root, state, _guard) = temp_workspace("special-file-excluded");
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
        let (root, state, _guard) = temp_workspace("non-utf8");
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
        let (root, state, _guard) = temp_workspace("non-preserving");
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
        let (root, state, _guard) = temp_workspace("overwrite-toctou");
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
