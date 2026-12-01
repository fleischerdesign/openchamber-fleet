//! Replica pool and claims.
//!
//! A claim is an exclusive `flock` on one replica's claim file, bound to the connection. A
//! contended replica is never waited for: the selector moves to another free replica, creates one
//! below the pool policy, or fails with `REPLICA_POOL_EXHAUSTED` and the current holders.
//!
//! Replica 0 is the configured/adopted root and uses `lease.lock`, the admin/recovery lock; a
//! recovery lock and a replica claim contend on the same primitive. Replicas 1..N-1 are roots below
//! `<root>.fleet/replicas/<id>` and state below `<state>/<ws>/replicas/<id>`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::Manifest;
use crate::sync;
use crate::workspace::{self, Replica, RootComparison, RootIdentity, Workspace};

pub const DEFAULT_MAX_REPLICAS: u64 = 4;
pub const HARD_MAX_REPLICAS: u64 = 16;
pub const DEFAULT_REPLICA_IDLE_HOURS: u64 = 168;
pub const DEFAULT_IDLE_MS: u64 = DEFAULT_REPLICA_IDLE_HOURS * 60 * 60 * 1000;

#[cfg(test)]
thread_local! {
    static CLAIM_ENTRY_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_CLAIM_META_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_REACCEPT_WRITE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn claim_entry_hook() {
    let hook = CLAIM_ENTRY_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_claim_entry_hook(hook: impl FnOnce() + 'static) {
    CLAIM_ENTRY_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn before_claim_meta_hook() {
    let hook = BEFORE_CLAIM_META_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_before_claim_meta_hook(hook: impl FnOnce() + 'static) {
    BEFORE_CLAIM_META_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn before_reaccept_write_hook() {
    let hook = BEFORE_REACCEPT_WRITE_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_before_reaccept_write_hook(hook: impl FnOnce() + 'static) {
    BEFORE_REACCEPT_WRITE_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

/// Why a replica may not be wiped, evicted or silently replaced. The code is the protocol code a
/// claim returns in `RECOVERY_REQUIRED.cause.code`; nothing here is derived from the managed tree.
#[derive(Debug, Clone, Serialize)]
pub struct Retention {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl Retention {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn with_data(code: &'static str, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }

    fn json(&self) -> Value {
        json!({"code": self.code, "message": self.message, "data": self.data})
    }
}

fn entry_exists(path: &Path) -> bool {
    // `Path::exists` follows a symlink; a dangling journal or state symlink is still an entry that
    // must be retained rather than treated as absent.
    fs::symlink_metadata(path).is_ok()
}

/// Why a replica root must not be wiped even if its authoritative state looks disposable: the
/// recorded `(dev, ino)` no longer matches the object at the root path, or the root cannot be read.
/// A mismatch is never a wipe decision; the state and the journal belong to the object Fleet last
/// committed, not to whatever now sits at the path.
fn root_identity_retention(state: &Path, root: &Path) -> Option<Retention> {
    let state_file = state.join("state.json");
    if !entry_exists(&state_file) {
        return None;
    }
    let Ok(text) = fs::read_to_string(&state_file) else {
        // `retained` reports the unreadable state file itself as STORE_CORRUPT.
        return None;
    };
    let Ok(value) = serde_json::from_str::<workspace::WorkspaceState>(&text) else {
        return None;
    };
    // Compare the object at the path without following a symlink: a symlinked root is a different
    // object even when it resolves to the recorded directory, and wiping would replace it.
    let current = workspace::current_root_identity(root);
    let Some(expected) = value.root_identity else {
        // A legacy state without an identity cannot be compared. A root that is not a readable
        // directory is still not a safe wipe target: the committed state outlives it.
        return current.is_none().then(|| {
            Retention::with_data(
                "ROOT_MISMATCH",
                format!(
                    "the replica root {} is missing or not a readable directory",
                    root.display()
                ),
                json!({"root": root.to_string_lossy(), "reaccept": false}),
            )
        });
    };
    let Some(actual) = current else {
        return Some(Retention::with_data(
            "ROOT_MISMATCH",
            format!(
                "the replica root {} is missing or not a readable directory; re-accept is not possible",
                root.display()
            ),
            json!({"root": root.to_string_lossy(), "expected": expected, "reaccept": false}),
        ));
    };
    match expected.compare(&actual) {
        RootComparison::Same | RootComparison::Renumbered => None,
        RootComparison::Unverifiable => {
            let digest = workspace::root_consent_digest(state, root, Some(&expected), &actual);
            Some(Retention::with_data(
                "ROOT_MISMATCH",
                format!(
                    "the root identity at {} is unverifiable; re-accept with consent digest {digest}",
                    root.display()
                ),
                json!({
                    "root": root.to_string_lossy(),
                    "expected": expected,
                    "actual": actual,
                    "reaccept": true,
                    "consentDigest": digest,
                }),
            ))
        }
        RootComparison::Replaced => Some(Retention::with_data(
            "ROOT_MISMATCH",
            format!(
                "the root identity at {} is replaced; re-accept is not possible",
                root.display()
            ),
            json!({
                "root": root.to_string_lossy(),
                "expected": expected,
                "actual": actual,
                "reaccept": false,
            }),
        )),
    }
}

/// A root with no journal and no committed state. An absent root, or a real directory whose only
/// top-level names are Fleet temporary/probe names, is a never-committed materialization and may
/// be wiped. Anything else is an unrecorded root: a non-empty directory, a file, a symlink (even a
/// dangling one) or an unreadable directory may hold a third party's data and is retained.
fn unrecorded_root(root: &Path) -> Option<Retention> {
    let unrecorded = || {
        Some(Retention::with_data(
            "ROOT_MISMATCH",
            format!(
                "the replica root {} has no journal or committed state and is not a Fleet temporary directory",
                root.display()
            ),
            json!({"root": root.to_string_lossy(), "reason": "unrecorded"}),
        ))
    };
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return unrecorded(),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return unrecorded();
    }
    let Ok(entries) = fs::read_dir(root) else {
        return unrecorded();
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return unrecorded();
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return unrecorded();
        };
        if !name.starts_with(".fleet-tmp-") && !name.starts_with(".fleet-probe-") {
            return unrecorded();
        }
    }
    None
}

/// The authoritative state a wipe or an idle sweep must not destroy.
///
/// Any journal is retained, whatever its schema and whether or not it parses: it is the only record
/// of an interrupted transaction and a human may need it. `state.json`/`manifest.json` that exist
/// but do not load are retained for the same reason. A state file that loads but records another
/// root path, or records a root identity the object at `root` no longer has, is retained too: a
/// wipe or eviction must never delete third-party content that replaced the root. A
/// never-committed materialization (no journal, no state) is retained unless the root is absent or
/// holds only Fleet temporary names; see [`unrecorded_root`].
pub fn retained(state: &Path, root: &Path) -> Option<Retention> {
    let journal = state.join("journal.json");
    if entry_exists(&journal) {
        let Ok(text) = fs::read_to_string(&journal) else {
            return Some(Retention::new(
                "STORE_CORRUPT",
                "the replica journal cannot be read",
            ));
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return Some(Retention::new(
                "STORE_CORRUPT",
                "the replica journal is not valid JSON",
            ));
        };
        if let Some(cause) = journal_schema_retention(&value) {
            return Some(cause);
        }
        return Some(Retention::new(
            "RECOVERY_REQUIRED",
            "the replica has an unfinished transaction",
        ));
    }
    let state_file = state.join("state.json");
    let manifest_file = state.join("manifest.json");
    let state_exists = entry_exists(&state_file);
    let manifest_exists = entry_exists(&manifest_file);
    if !state_exists && !manifest_exists {
        // A replica with no journal and no committed state may still be a never-committed
        // materialization (wiped and recreated) or an unrecorded root a human must resolve. Only
        // an absent root or a root that holds nothing but Fleet's own temporary names is safe.
        return unrecorded_root(root);
    }
    if state_exists {
        let parsed = fs::read_to_string(&state_file)
            .ok()
            .and_then(|text| serde_json::from_str::<workspace::WorkspaceState>(&text).ok());
        let Some(parsed) = parsed else {
            return Some(Retention::new(
                "STORE_CORRUPT",
                "the replica state file does not load",
            ));
        };
        if !workspace::root_path_matches(&parsed.root, root) {
            return Some(Retention::with_data(
                "ROOT_MISMATCH",
                format!(
                    "the replica state is registered at {} not {}",
                    parsed.root,
                    root.display()
                ),
                json!({"registeredRoot": parsed.root, "root": root.to_string_lossy()}),
            ));
        }
    }
    if let Some(cause) = root_identity_retention(state, root) {
        return Some(cause);
    }
    if manifest_exists {
        let parsed = fs::read_to_string(&manifest_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Manifest>(&text).ok());
        if parsed.is_none() {
            return Some(Retention::new(
                "STORE_CORRUPT",
                "the replica manifest does not load",
            ));
        }
    }
    if state_exists != manifest_exists {
        return Some(Retention::new(
            "STORE_CORRUPT",
            "the replica state and manifest are not both present",
        ));
    }
    None
}

/// A journal this agent cannot resume, from its schema marker alone. A current-schema journal is
/// left to `heal_derived`, which may still discard one that never reached `applying`.
fn journal_schema_retention(value: &Value) -> Option<Retention> {
    let schema = value.get("schema").and_then(Value::as_u64).unwrap_or(1);
    if schema < sync::SCHEMA {
        return Some(Retention::new(
            "STATE_TOO_OLD",
            format!(
                "the replica journal uses schema {schema}, older than this agent's schema {}; finish it with the agent that wrote it or move it aside deliberately per SPEC 7.7",
                sync::SCHEMA
            ),
        ));
    }
    if schema > sync::SCHEMA {
        return Some(Retention::new(
            "STATE_TOO_NEW",
            format!(
                "the replica journal uses schema {schema}, newer than this agent's schema {}; finish it with the newer agent or move it aside deliberately per SPEC 7.7",
                sync::SCHEMA
            ),
        ));
    }
    let has_matcher = value
        .get("matcherDigest")
        .and_then(Value::as_str)
        .is_some_and(|digest| !digest.is_empty());
    if !has_matcher {
        return Some(Retention::new(
            "STATE_TOO_OLD",
            format!(
                "the replica journal uses schema {schema} without a matcherDigest; it predates this agent's contract and must be moved aside deliberately per SPEC 7.7"
            ),
        ));
    }
    if value.get("phase").and_then(Value::as_str) == Some("applying")
        && value
            .get("rootIdentity")
            .is_none_or(|identity| identity.is_null())
    {
        return Some(Retention::new(
            "STORE_CORRUPT",
            "the applying replica journal has no rootIdentity; move it aside deliberately per SPEC 7.7",
        ));
    }
    None
}

/// The cheap candidate filter: a journal this agent cannot resume at all. A current-schema journal
/// is left to `heal_derived`, which may still discard one that never reached `applying`.
fn candidate_retention(state: &Path) -> Option<Retention> {
    let journal = state.join("journal.json");
    if !entry_exists(&journal) {
        return None;
    }
    let Ok(text) = fs::read_to_string(&journal) else {
        return Some(Retention::new(
            "STORE_CORRUPT",
            "the replica journal cannot be read",
        ));
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Some(Retention::new(
            "STORE_CORRUPT",
            "the replica journal is not valid JSON",
        ));
    };
    journal_schema_retention(&value)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplicaUsage {
    #[serde(default, rename = "lastOwner")]
    pub last_owner: Option<String>,
    #[serde(default, rename = "lastUsedAt")]
    pub last_used_at: Option<u64>,
}

impl Default for ReplicaUsage {
    fn default() -> Self {
        Self {
            last_owner: None,
            last_used_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolPolicy {
    #[serde(rename = "maxReplicas")]
    pub max_replicas: u64,
    #[serde(default, rename = "replicaIdleHours")]
    pub replica_idle_hours: u64,
    #[serde(default, rename = "idleMs")]
    pub idle_ms: Option<u64>,
    #[serde(default, rename = "replica0")]
    pub replica0: ReplicaUsage,
}

impl Default for PoolPolicy {
    fn default() -> Self {
        Self {
            max_replicas: DEFAULT_MAX_REPLICAS,
            replica_idle_hours: DEFAULT_REPLICA_IDLE_HOURS,
            idle_ms: None,
            replica0: ReplicaUsage::default(),
        }
    }
}

impl PoolPolicy {
    pub fn effective_idle_ms(&self) -> u64 {
        self.idle_ms.unwrap_or_else(|| {
            if self.replica_idle_hours == 0 {
                DEFAULT_IDLE_MS
            } else {
                self.replica_idle_hours.saturating_mul(60 * 60 * 1000)
            }
        })
    }
}

fn policy_path(workspace: &Workspace) -> PathBuf {
    workspace.state.join("pool.json")
}

pub fn load_policy(workspace: &Workspace) -> PoolPolicy {
    load_policy_at(&workspace.state)
}

pub(crate) fn load_policy_at(state: &Path) -> PoolPolicy {
    let Ok(text) = fs::read_to_string(state.join("pool.json")) else {
        return PoolPolicy::default();
    };
    serde_json::from_str::<PoolPolicy>(&text).unwrap_or_default()
}

fn save_policy_unlocked(workspace: &Workspace, policy: &PoolPolicy) -> Result<(), String> {
    workspace::write_json_atomic(&policy_path(workspace), policy)
}

/// Persist the caller-owned policy fields (`maxReplicas`, `replicaIdleHours`, `idleMs`) as a
/// read-modify-write under the registry lock. `replica0` is advisory idleness state owned by
/// release; a caller that loaded a policy before a concurrent release must not write its stale
/// copy back. Loading inside the lock is what makes that safe.
pub fn save_policy(workspace: &Workspace, policy: &PoolPolicy) -> Result<(), String> {
    let _lock = workspace::registry_lock()?;
    workspace::assert_registered(workspace)?;
    let mut current = load_policy(workspace);
    current.max_replicas = policy.max_replicas;
    current.replica_idle_hours = policy.replica_idle_hours;
    current.idle_ms = policy.idle_ms;
    save_policy_unlocked(workspace, &current)
}

fn clamp_max(value: u64) -> u64 {
    value.max(1).min(HARD_MAX_REPLICAS)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReplicaMeta {
    #[serde(default, rename = "replicaId")]
    pub replica_id: u64,
    #[serde(default)]
    pub root: String,
    #[serde(default, rename = "createdAt")]
    pub created_at: u64,
    #[serde(default, rename = "lastOwner")]
    pub last_owner: Option<String>,
    #[serde(default, rename = "lastUsedAt")]
    pub last_used_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimMeta {
    #[serde(rename = "claimId")]
    pub claim_id: String,
    #[serde(rename = "workspaceId")]
    pub workspace_id: String,
    #[serde(rename = "replicaId")]
    pub replica_id: u64,
    #[serde(rename = "operationId")]
    pub operation_id: String,
    #[serde(default)]
    pub owner: String,
    #[serde(rename = "connectionId")]
    pub connection_id: String,
    #[serde(rename = "acquiredAt")]
    pub acquired_at: u64,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
}

#[derive(Debug, Clone)]
pub struct PoolError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub data: Option<Value>,
}

impl PoolError {
    pub fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new("INTERNAL", message, false)
    }

    /// Preserve a typed sync failure, including its structured data.
    pub fn from_sync(error: &sync::SyncError) -> Self {
        let code = match error.code.as_str() {
            "WORKSPACE_UNKNOWN" => "WORKSPACE_UNKNOWN",
            "WORKSPACE_BUSY" => "WORKSPACE_BUSY",
            "WORKSPACE_ROOT_CONFLICT" => "WORKSPACE_ROOT_CONFLICT",
            "WORKSPACE_UNMANAGED" => "WORKSPACE_UNMANAGED",
            "PLAN_STALE" => "PLAN_STALE",
            "RECOVERY_REQUIRED" => "RECOVERY_REQUIRED",
            "GENERATION_MISMATCH" => "GENERATION_MISMATCH",
            "LEASE_UNKNOWN" => "LEASE_UNKNOWN",
            "LEASE_MISMATCH" => "LEASE_MISMATCH",
            "LEASE_EXPIRED" => "LEASE_EXPIRED",
            "PATH_UNSAFE" => "PATH_UNSAFE",
            "UNSUPPORTED_METADATA" => "UNSUPPORTED_METADATA",
            "PLAN_MISMATCH" => "PLAN_MISMATCH",
            "BLOB_MISSING" => "BLOB_MISSING",
            "BLOB_CORRUPT" => "BLOB_CORRUPT",
            "DISK_FULL" => "DISK_FULL",
            "PERMISSION_DENIED" => "PERMISSION_DENIED",
            "RESOURCE_EXHAUSTED" => "RESOURCE_EXHAUSTED",
            "OPERATION_UNKNOWN" => "OPERATION_UNKNOWN",
            "INVALID_REQUEST" => "INVALID_REQUEST",
            "REPLICA_POOL_EXHAUSTED" => "REPLICA_POOL_EXHAUSTED",
            "REPLICA_UNKNOWN" => "REPLICA_UNKNOWN",
            "MANIFEST_MISMATCH" => "MANIFEST_MISMATCH",
            "STORE_CORRUPT" => "STORE_CORRUPT",
            "WORKSPACE_MANAGED" => "WORKSPACE_MANAGED",
            "POLICY_MISMATCH" => "POLICY_MISMATCH",
            "OWNERSHIP_REQUIRED" => "OWNERSHIP_REQUIRED",
            "NAME_COLLISION" => "NAME_COLLISION",
            "ROOT_MISMATCH" => "ROOT_MISMATCH",
            "STATE_TOO_OLD" => "STATE_TOO_OLD",
            "STATE_TOO_NEW" => "STATE_TOO_NEW",
            _ => "INTERNAL",
        };
        Self {
            code,
            message: error.message.clone(),
            retryable: error.retryable,
            data: error.data.clone(),
        }
    }

    /// Preserve a known `CODE message` prefix from the sync/store layer instead of flattening it
    /// to INTERNAL. The code moves into `code`; the message carries only the cause once.
    pub fn from_message(message: impl Into<String>) -> Self {
        let message = message.into();
        // `SyncError::to_string` is `CODE: message`; the colon is not part of the code.
        let (candidate, cause) = message
            .split_once(' ')
            .map(|(code, rest)| (code.trim_end_matches(':'), rest))
            .unwrap_or_else(|| (message.trim_end_matches(':'), ""));
        let candidate = candidate.to_string();
        let known = matches!(
            candidate.as_str(),
            "BLOB_MISSING"
                | "BLOB_CORRUPT"
                | "STORE_CORRUPT"
                | "PATH_UNSAFE"
                | "UNSUPPORTED_METADATA"
                | "DISK_FULL"
                | "WORKSPACE_ROOT_CONFLICT"
                | "WORKSPACE_UNMANAGED"
                | "RECOVERY_REQUIRED"
                | "INVALID_REQUEST"
                | "PERMISSION_DENIED"
                | "RESOURCE_EXHAUSTED"
                | "GENERATION_MISMATCH"
                | "MANIFEST_MISMATCH"
                | "PLAN_MISMATCH"
                | "ROOT_MISMATCH"
                | "STATE_TOO_OLD"
                | "STATE_TOO_NEW"
        );
        if known {
            Self::new(
                match candidate.as_str() {
                    "BLOB_MISSING" => "BLOB_MISSING",
                    "BLOB_CORRUPT" => "BLOB_CORRUPT",
                    "STORE_CORRUPT" => "STORE_CORRUPT",
                    "PATH_UNSAFE" => "PATH_UNSAFE",
                    "UNSUPPORTED_METADATA" => "UNSUPPORTED_METADATA",
                    "DISK_FULL" => "DISK_FULL",
                    "WORKSPACE_ROOT_CONFLICT" => "WORKSPACE_ROOT_CONFLICT",
                    "WORKSPACE_UNMANAGED" => "WORKSPACE_UNMANAGED",
                    "RECOVERY_REQUIRED" => "RECOVERY_REQUIRED",
                    "INVALID_REQUEST" => "INVALID_REQUEST",
                    "PERMISSION_DENIED" => "PERMISSION_DENIED",
                    "RESOURCE_EXHAUSTED" => "RESOURCE_EXHAUSTED",
                    "GENERATION_MISMATCH" => "GENERATION_MISMATCH",
                    "PLAN_MISMATCH" => "PLAN_MISMATCH",
                    "ROOT_MISMATCH" => "ROOT_MISMATCH",
                    "STATE_TOO_OLD" => "STATE_TOO_OLD",
                    "STATE_TOO_NEW" => "STATE_TOO_NEW",
                    _ => "MANIFEST_MISMATCH",
                },
                cause,
                false,
            )
        } else {
            Self::new("INTERNAL", message, false)
        }
    }
}

type PoolResult<T> = Result<T, PoolError>;

/// Release a claim `flock` explicitly before its file description is closed. A forked child can
/// inherit the same open file description, and `flock` locks belong to that description: closing
/// only the parent's descriptor leaves the lock held until the child execs or exits.
fn unlock_claim_lock(lock: &File) {
    let _ = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(lock), libc::LOCK_UN) };
}

fn release_claim_lock(lock: File) {
    unlock_claim_lock(&lock);
}

/// Release an optional claim with an explicit `LOCK_UN`, matching `release_claim_lock`. A forked
/// child can inherit the file description, so closing a copied descriptor alone does not release
/// the lock.
fn release_optional_claim(claim: Option<File>) {
    if let Some(lock) = claim {
        release_claim_lock(lock);
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct ClaimHandle {
    pub claim_id: String,
    pub workspace_id: String,
    pub replica_id: u64,
    pub root: PathBuf,
    pub state: PathBuf,
    pub generation: u64,
    pub manifest_digest: String,
    pub created: bool,
    pub verified: bool,
    pub expires_at: u64,
    lock: File,
    meta_paths: Vec<PathBuf>,
}

impl Drop for ClaimHandle {
    fn drop(&mut self) {
        // The release path refreshes idleness while the claim lock is still held. Do the same on
        // connection loss; a failure here is advisory metadata only.
        let _ = mark_released(&self.state, self.replica_id, &self.root);
        for path in &self.meta_paths {
            let _ = fs::remove_file(path);
        }
        // The lock is still held while metadata is removed, so the next owner cannot have its
        // metadata deleted by us. Release it explicitly: a forked child may hold the same open
        // file description, and closing only our descriptor would not release the `flock`.
        unlock_claim_lock(&self.lock);
    }
}

/// An explicit acceptance of an unverifiable root identity, bound to one replica.
#[derive(Debug, Clone, Deserialize)]
pub struct AcceptRoot {
    #[serde(rename = "replicaId")]
    pub replica_id: u64,
    #[serde(rename = "consentDigest")]
    pub consent_digest: String,
}

pub struct ClaimRequest {
    pub operation_id: String,
    pub owner: String,
    pub connection_id: String,
    pub prefer: Option<u64>,
    pub accept_root: Option<AcceptRoot>,
    pub desired_manifest_digest: Option<String>,
    pub max_replicas: Option<u64>,
    pub idle_ms: Option<u64>,
    pub verify: bool,
    /// The claim policy. `verify:true` verifies and repairs the committed manifest filtered by it,
    /// never the unfiltered manifest: an excluded local file is not a drift.
    pub policy: crate::model::Policy,
    /// When false, only replicas that already exist are candidates. Replica 0 may still be
    /// created by a managed workspace open; a derived replica is never created.
    pub create_derived: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn unique(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}-{nanos:x}{:x}{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn meta_path(workspace: &Workspace, id: u64) -> PathBuf {
    workspace::replica_state(&workspace.state, id).join(if id == 0 {
        "pool-meta.json"
    } else {
        "meta.json"
    })
}

pub fn read_meta(workspace: &Workspace, id: u64) -> ReplicaMeta {
    read_meta_at(&workspace.state, &workspace.root, id)
}

fn read_meta_at(state_root: &Path, workspace_root: &Path, id: u64) -> ReplicaMeta {
    let path = if id == 0 {
        state_root.join("pool-meta.json")
    } else {
        workspace::replica_state(state_root, id).join("meta.json")
    };
    if let Ok(text) = fs::read_to_string(&path) {
        if let Ok(meta) = serde_json::from_str::<ReplicaMeta>(&text) {
            return meta;
        }
    }
    if id == 0 {
        let policy = load_policy_at(state_root);
        return ReplicaMeta {
            replica_id: 0,
            root: workspace_root.to_string_lossy().to_string(),
            created_at: 0,
            last_owner: policy.replica0.last_owner,
            last_used_at: policy.replica0.last_used_at,
        };
    }
    let root = workspace::replica_root(workspace_root, id);
    let created_at = fs::metadata(workspace::replica_state(state_root, id))
        .ok()
        .filter(|_| root.exists())
        .map(|metadata| metadata.modified().ok())
        .flatten()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);
    ReplicaMeta {
        replica_id: id,
        root: root.to_string_lossy().to_string(),
        created_at,
        last_owner: None,
        last_used_at: None,
    }
}

fn write_meta_unlocked(workspace: &Workspace, id: u64, meta: &ReplicaMeta) -> Result<(), String> {
    if id == 0 {
        let mut policy = load_policy(workspace);
        policy.replica0 = ReplicaUsage {
            last_owner: meta.last_owner.clone(),
            last_used_at: meta.last_used_at,
        };
        save_policy_unlocked(workspace, &policy)
    } else {
        workspace::write_json_atomic(&meta_path(workspace, id), meta)
    }
}

/// Refresh advisory idleness while the caller still holds the replica claim lock. This runs on
/// explicit release and connection loss, so a long job does not look idle immediately after it ends.
fn mark_released(state: &Path, id: u64, root: &Path) -> Result<(), String> {
    let _lock = workspace::registry_lock()?;
    // Advisory idleness only: if the workspace was removed while the claim was open, never write
    // its state directory back into existence.
    if !workspace::workspace_state_dir(state)
        .join("state.json")
        .exists()
    {
        return Ok(());
    }
    let now = now_ms();
    if id == 0 {
        let path = state.join("pool.json");
        let mut policy = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<PoolPolicy>(&text).ok())
            .unwrap_or_default();
        policy.replica0.last_used_at = Some(now);
        workspace::write_json_atomic(&path, &policy)
    } else {
        let path = state.join("meta.json");
        let mut meta = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<ReplicaMeta>(&text).ok())
            .unwrap_or_else(|| ReplicaMeta {
                replica_id: id,
                root: root.to_string_lossy().to_string(),
                created_at: 0,
                last_owner: None,
                last_used_at: None,
            });
        meta.replica_id = id;
        if meta.root.is_empty() {
            meta.root = root.to_string_lossy().to_string();
        }
        meta.last_used_at = Some(now);
        workspace::write_json_atomic(&path, &meta)
    }
}

fn claim_meta_paths(workspace: &Workspace, id: u64) -> Vec<PathBuf> {
    let state = workspace::replica_state(&workspace.state, id);
    vec![state.join("claim.json")]
}

fn read_claim_meta(workspace: &Workspace, id: u64) -> Option<ClaimMeta> {
    read_claim_meta_at(&workspace::replica_state(&workspace.state, id))
}

fn read_claim_meta_at(state: &Path) -> Option<ClaimMeta> {
    if let Ok(text) = fs::read_to_string(state.join("claim.json")) {
        if let Ok(meta) = serde_json::from_str::<ClaimMeta>(&text) {
            return Some(meta);
        }
    }
    None
}

fn write_claim_meta(
    workspace: &Workspace,
    replica: &Replica,
    claim_id: &str,
    request: &ClaimRequest,
    ttl_ms: u64,
    now: u64,
) -> PoolResult<()> {
    let meta = ClaimMeta {
        claim_id: claim_id.to_string(),
        workspace_id: workspace.id.clone(),
        replica_id: replica.id,
        operation_id: request.operation_id.clone(),
        owner: request.owner.clone(),
        connection_id: request.connection_id.clone(),
        acquired_at: now,
        expires_at: now.saturating_add(ttl_ms),
    };
    #[cfg(test)]
    before_claim_meta_hook();
    let _lock = workspace::registry_lock().map_err(PoolError::other)?;
    workspace::assert_registered(workspace).map_err(PoolError::from_message)?;
    let state = replica.state.clone();
    workspace::write_json_atomic(&state.join("claim.json"), &meta).map_err(PoolError::other)?;
    let mut replica_meta = read_meta(workspace, replica.id);
    replica_meta.replica_id = replica.id;
    replica_meta.root = replica.root.to_string_lossy().to_string();
    replica_meta.last_owner = Some(request.owner.clone());
    replica_meta.last_used_at = Some(now);
    write_meta_unlocked(workspace, replica.id, &replica_meta).map_err(PoolError::other)
}

fn mkdir_private(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| error.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(workspace::STATE_DIR_MODE))
        .map_err(|error| error.to_string())
}

/// Check whether a replica is currently held by any process. The probe does not create the lock
/// file: a missing lock is free.
pub fn is_held(workspace: &Workspace, id: u64) -> bool {
    let lock = workspace::replica_state(&workspace.state, id).join(if id == 0 {
        "lease.lock"
    } else {
        "claim.lock"
    });
    !workspace::claim_is_free(&lock)
}

fn journal_phase(state: &Path) -> Option<String> {
    let text = fs::read_to_string(state.join("journal.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("phase")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn exists(workspace: &Workspace, id: u64) -> bool {
    if id == 0 {
        return workspace.state.join("state.json").exists();
    }
    // A derived slot exists when either its state directory or its root path remains. A state
    // directory removed on its own must not hide the root, its content and its slot.
    entry_exists(&workspace::replica_state(&workspace.state, id))
        || entry_exists(&workspace::replica_root(&workspace.root, id))
}

/// Read the committed generation and digest from `state.json` only. A derived replica without a
/// state file is a fresh empty replica; a corrupt or unreadable state file yields `None`.
fn state_content(workspace: &Workspace, id: u64) -> Option<(u64, String)> {
    let state_file = workspace::replica_state(&workspace.state, id).join("state.json");
    if !state_file.exists() {
        return if id == 0 {
            None
        } else {
            Some((0, Manifest::empty().digest))
        };
    }
    let text = fs::read_to_string(state_file).ok()?;
    let state: workspace::WorkspaceState = serde_json::from_str(&text).ok()?;
    Some((state.generation, state.manifest_digest))
}

fn snapshot(workspace: &Workspace, id: u64) -> (String, Option<u64>, Option<String>) {
    let state = workspace::replica_state(&workspace.state, id);
    let digest = workspace::Replica::load(
        &workspace.id,
        id,
        workspace::replica_root(&workspace.root, id),
        state.clone(),
    )
    .map(|replica| replica.manifest.digest)
    .unwrap_or_else(|_| Manifest::empty().digest);
    let meta = read_meta(workspace, id);
    (digest, meta.last_used_at, meta.last_owner)
}

/// Identity captured while candidates are enumerated. A slot is a candidate when it exists, not
/// when it loads cleanly: a damaged derived replica must still be selectable so the claim can wipe
/// and heal it. The claim rechecks this identity under the registry lock before and after taking
/// the claim lock, so a sweep that renamed a replica to trash between enumeration and lock cannot
/// be mistaken for a freshly recreated empty replica.
#[derive(Clone)]
struct Candidate {
    id: u64,
    state_dev: u64,
    state_ino: u64,
    root: Option<(u64, u64)>,
    content: Option<(u64, String)>,
    /// A journal this agent can never resume. Such a candidate is skipped without locking, never
    /// wiped or evicted.
    retained: Option<Retention>,
}

fn file_identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

fn candidate_identity(workspace: &Workspace, id: u64) -> Option<Candidate> {
    let state = workspace::replica_state(&workspace.state, id);
    if id == 0 && !state.join("state.json").exists() {
        return None;
    }
    let state_meta = fs::metadata(&state).ok()?;
    if !state_meta.is_dir() {
        return None;
    }
    Some(Candidate {
        id,
        state_dev: state_meta.dev(),
        state_ino: state_meta.ino(),
        root: file_identity(&workspace::replica_root(&workspace.root, id)),
        content: state_content(workspace, id),
        retained: candidate_retention(&state),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateStatus {
    Match,
    Skipped,
    Changed,
}

fn candidate_status(workspace: &Workspace, candidate: &Candidate) -> CandidateStatus {
    let state = workspace::replica_state(&workspace.state, candidate.id);
    let Ok(state_meta) = fs::metadata(&state) else {
        return CandidateStatus::Skipped;
    };
    if !state_meta.is_dir()
        || state_meta.dev() != candidate.state_dev
        || state_meta.ino() != candidate.state_ino
    {
        return CandidateStatus::Skipped;
    }
    if file_identity(&workspace::replica_root(&workspace.root, candidate.id)) != candidate.root {
        return CandidateStatus::Skipped;
    }
    match &candidate.content {
        Some((generation, digest)) => match state_content(workspace, candidate.id) {
            Some((current_generation, current_digest))
                if current_generation == *generation && current_digest == *digest =>
            {
                CandidateStatus::Match
            }
            _ => CandidateStatus::Changed,
        },
        None => CandidateStatus::Match,
    }
}

fn candidate_identity_matches(workspace: &Workspace, candidate: &Candidate) -> bool {
    let state = workspace::replica_state(&workspace.state, candidate.id);
    let Ok(state_meta) = fs::metadata(&state) else {
        return false;
    };
    state_meta.is_dir()
        && state_meta.dev() == candidate.state_dev
        && state_meta.ino() == candidate.state_ino
        && file_identity(&workspace::replica_root(&workspace.root, candidate.id)) == candidate.root
}

fn enumerate_candidates(workspace: &Workspace, request: &ClaimRequest, max: u64) -> Vec<Candidate> {
    ordered_candidates(workspace, request, max)
        .into_iter()
        .filter_map(|id| candidate_identity(workspace, id))
        .collect()
}

enum CandidateLock {
    /// Claim lock, loaded replica, and whether `Replica::load` succeeded. A load failure on a
    /// derived candidate yields an empty placeholder that the claim wipes without journal recovery.
    Locked(File, Replica, bool),
    Skipped,
    Changed,
    /// The candidate holds state this agent must not touch; selection moves on.
    Retained(Retention),
}

/// Lock only an existing candidate. This never creates the replica's state directory or root, so a
/// sweep that removed it makes the lock attempt fail rather than recreating an empty replica.
fn acquire_existing(lock_path: &Path) -> Result<Option<File>, String> {
    let Some(parent) = lock_path.parent() else {
        return Ok(None);
    };
    if !parent.is_dir() {
        return Ok(None);
    }
    for attempt in 0..5 {
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(lock_path)
        {
            Ok(file) => file,
            Err(_) => return Ok(None),
        };
        let _ = fs::set_permissions(lock_path, fs::Permissions::from_mode(0o600));
        let result = unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        if result == 0 {
            return Ok(Some(file));
        }
        if attempt == 4 || !workspace::claim_is_free(lock_path) {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    Ok(None)
}

/// Take a candidate's claim lock only after rechecking its enumerated identity under the registry
/// lock. Identity checks read `stat` and `state.json` only; the one full `Replica::load` happens
/// after the registry lock is released and the claim lock is held.
fn lock_candidate(workspace: &Workspace, candidate: &Candidate) -> PoolResult<CandidateLock> {
    let registry = workspace::registry_lock().map_err(PoolError::other)?;
    match candidate_status(workspace, candidate) {
        CandidateStatus::Skipped => return Ok(CandidateLock::Skipped),
        CandidateStatus::Changed => return Ok(CandidateLock::Changed),
        CandidateStatus::Match => {}
    }
    if let Some(cause) = candidate.retained.clone() {
        return Ok(CandidateLock::Retained(cause));
    }
    let state = workspace::replica_state(&workspace.state, candidate.id);
    let root = workspace::replica_root(&workspace.root, candidate.id);
    let Some(file) = acquire_existing(&state.join(if candidate.id == 0 {
        "lease.lock"
    } else {
        "claim.lock"
    }))
    .map_err(PoolError::other)?
    else {
        return Ok(CandidateLock::Skipped);
    };
    if !candidate_identity_matches(workspace, candidate) {
        release_claim_lock(file);
        return Ok(CandidateLock::Skipped);
    }
    drop(registry);
    match Replica::load(&workspace.id, candidate.id, root.clone(), state.clone()) {
        Ok(replica) => Ok(CandidateLock::Locked(file, replica, true)),
        Err(_) if candidate.id != 0 => Ok(CandidateLock::Locked(
            file,
            Replica {
                workspace_id: workspace.id.clone(),
                id: candidate.id,
                root,
                state: state.clone(),
                store: workspace::store_root_for(candidate.id, &state),
                generation: 0,
                manifest: Manifest::empty(),
                policy_digest: None,
                origin: workspace::Origin::Created,
                ownership: None,
                policy: None,
                root_identity: None,
            },
            false,
        )),
        Err(error) => {
            release_claim_lock(file);
            Err(PoolError::from_message(error))
        }
    }
}

fn ordered_candidates(workspace: &Workspace, request: &ClaimRequest, max: u64) -> Vec<u64> {
    let mut all: Vec<u64> = Vec::new();
    for id in 0..max {
        if exists(workspace, id) {
            all.push(id);
        }
    }
    // Selection reads each candidate once; the manifest load happens outside the registry lock.
    let snapshots: HashMap<u64, (String, Option<u64>, Option<String>)> = all
        .iter()
        .map(|id| (*id, snapshot(workspace, *id)))
        .collect();
    let digest_matches: HashSet<u64> = match request.desired_manifest_digest.as_deref() {
        Some(desired) => all
            .iter()
            .copied()
            .filter(|id| snapshots[id].0 == desired)
            .collect(),
        None => HashSet::new(),
    };
    let affinity: HashSet<u64> = all
        .iter()
        .copied()
        .filter(|id| snapshots[id].2.as_deref() == Some(request.owner.as_str()))
        .collect();
    let mut mru = all.clone();
    mru.sort_by_key(|id| std::cmp::Reverse(snapshots[id].1.unwrap_or(0)));

    let mut ordered = Vec::new();
    let push = |id: u64, ordered: &mut Vec<u64>| {
        if !ordered.contains(&id) {
            ordered.push(id);
        }
    };
    if let Some(prefer) = request.prefer {
        if all.contains(&prefer) {
            push(prefer, &mut ordered);
        }
    }
    for id in all.iter().copied().filter(|id| affinity.contains(id)) {
        push(id, &mut ordered);
    }
    for id in all.iter().copied().filter(|id| digest_matches.contains(id)) {
        push(id, &mut ordered);
    }
    for id in mru {
        push(id, &mut ordered);
    }
    ordered
}

/// Why a root-only slot (state directory removed) must keep its id. Only a root that `retained`
/// refuses to touch is protected; an empty/temp-only root-only slot has no protected content but
/// is still not a creation target, so a full pool keeps bare exhaustion and a human removes it.
fn root_only_retention(workspace: &Workspace, id: u64) -> Option<Retention> {
    if id == 0 {
        return None;
    }
    let state = workspace::replica_state(&workspace.state, id);
    let root = workspace::replica_root(&workspace.root, id);
    if entry_exists(&state) || !entry_exists(&root) {
        return None;
    }
    retained(&state, &root)
}

fn first_root_only_retention(workspace: &Workspace, max: u64) -> Option<(u64, Retention)> {
    (1..max).find_map(|id| root_only_retention(workspace, id).map(|cause| (id, cause)))
}

fn lowest_free_id(workspace: &Workspace, max: u64) -> Option<u64> {
    (1..max).find(|id| !exists(workspace, *id))
}

fn count_replicas(workspace: &Workspace, max: u64) -> u64 {
    (0..max).filter(|id| exists(workspace, *id)).count() as u64
}

/// Wipe a derived replica's tree and committed state, keeping its claim lock and metadata. Used
/// when materialization never committed or when healing found only derived damage. Any journal or
/// unloadable authoritative state is retained: this function refuses rather than destroying it.
pub fn wipe_replica(workspace: &Workspace, replica: &mut Replica) -> Result<(), String> {
    if replica.id == 0 {
        return Err("refusing to wipe replica 0".into());
    }
    if let Some(cause) = retained(&replica.state, &replica.root) {
        return Err(format!("{} {}", cause.code, cause.message));
    }
    match fs::symlink_metadata(&replica.root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            for entry in fs::read_dir(&replica.root).map_err(|error| error.to_string())? {
                let entry = entry.map_err(|error| error.to_string())?;
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    fs::remove_dir_all(&path).map_err(|error| error.to_string())?;
                } else {
                    fs::remove_file(&path).map_err(|error| error.to_string())?;
                }
            }
        }
        Ok(_) => {
            fs::remove_file(&replica.root).map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    mkdir_private(&replica.root)?;
    for file in [
        replica.state.join("state.json"),
        replica.state.join("manifest.json"),
        replica.state.join("journal.json"),
        replica.state.join("stat.json"),
    ] {
        match fs::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                fs::remove_dir_all(&file).map_err(|error| error.to_string())?;
            }
            Ok(_) => {
                fs::remove_file(&file).map_err(|error| error.to_string())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    *replica = Replica::load(
        &workspace.id,
        replica.id,
        replica.root.clone(),
        replica.state.clone(),
    )?;
    Ok(())
}

/// A heal that must not proceed. `Retained` is human-needed replica state: the claim releases the
/// lock and tries the next candidate; `Fatal` is an I/O or membership failure.
#[derive(Debug)]
pub enum HealFailure {
    Retained(Retention),
    Fatal(PoolError),
}

impl From<String> for HealFailure {
    fn from(value: String) -> Self {
        Self::Fatal(PoolError::from_message(value))
    }
}

fn retention_from_sync(error: &sync::SyncError) -> Retention {
    Retention {
        code: match error.code.as_str() {
            "STATE_TOO_OLD" => "STATE_TOO_OLD",
            "STATE_TOO_NEW" => "STATE_TOO_NEW",
            "ROOT_MISMATCH" => "ROOT_MISMATCH",
            "PLAN_MISMATCH" => "PLAN_MISMATCH",
            "STORE_CORRUPT" => "STORE_CORRUPT",
            _ => "RECOVERY_REQUIRED",
        },
        message: error.message.clone(),
        data: error.data.clone(),
    }
}

/// Heal a derived replica under a fresh claim.
///
/// The journal is read first: any journal this agent cannot resume retains the replica (a current
/// schema journal before `applying` may be discarded). Only after the journal is settled are the
/// missing-root and missing-state checks allowed to treat the replica as a never-committed
/// materialization and wipe it. A successful heal either resumes forward or keeps the committed
/// state; unloadable authoritative state is retained, never wiped.
pub fn heal_derived(workspace: &Workspace, replica: &mut Replica) -> Result<(), HealFailure> {
    if !replica.state.exists() {
        mkdir_private(&replica.state).map_err(HealFailure::from)?;
    }
    // The root identity guards the whole heal, including discarding a journal that never reached
    // `applying`: a replaced root means the journal may describe an object that no longer exists.
    if let Some(cause) = root_identity_retention(&replica.state, &replica.root) {
        return Err(HealFailure::Retained(cause));
    }
    let journal = replica.state.join("journal.json");
    if entry_exists(&journal) {
        let text = fs::read_to_string(&journal).map_err(|_| {
            HealFailure::Retained(Retention::new(
                "STORE_CORRUPT",
                "the replica journal cannot be read",
            ))
        })?;
        let value = serde_json::from_str::<Value>(&text).map_err(|_| {
            HealFailure::Retained(Retention::new(
                "STORE_CORRUPT",
                "the replica journal is not valid JSON",
            ))
        })?;
        workspace::ensure_journal_schema(&value).map_err(|error| {
            HealFailure::Retained(Retention::new(
                if error.starts_with("STATE_TOO_NEW") {
                    "STATE_TOO_NEW"
                } else {
                    "STATE_TOO_OLD"
                },
                error,
            ))
        })?;
        if value.get("phase").and_then(Value::as_str) == Some("applying") {
            let mut current = replica.clone();
            match sync::recover_replica(&mut current) {
                Ok(()) => {
                    *replica = current;
                    return Ok(());
                }
                Err(error) => {
                    // A mandatory removal blocked by a third party, a replaced root, a missing
                    // blob and every other resume failure keep the journal and tree. Wiping here
                    // would destroy the evidence and might delete a third party's file.
                    return Err(HealFailure::Retained(retention_from_sync(&error)));
                }
            }
        }
        // A current-schema journal that never reached `applying` is discarded; nothing was
        // applied, and the committed generation remains authoritative.
        let _lock = workspace::registry_lock().map_err(HealFailure::from)?;
        workspace::clear_journal(&replica.state).map_err(HealFailure::from)?;
    }
    if let Some(cause) = retained(&replica.state, &replica.root) {
        return Err(HealFailure::Retained(cause));
    }
    match fs::symlink_metadata(&replica.root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        // A missing, non-directory or symlinked root is damaged. Wiping removes a file or symlink
        // without following it and recreates a real directory; claiming the path as-is would give
        // exec a root the agent itself refuses to create.
        _ => return wipe_replica(workspace, replica).map_err(HealFailure::from),
    }
    let state_file = replica.state.join("state.json");
    let manifest_file = replica.state.join("manifest.json");
    if !state_file.exists() || !manifest_file.exists() {
        return wipe_replica(workspace, replica).map_err(HealFailure::from);
    }
    let mut current = replica.clone();
    match Replica::load(
        &workspace.id,
        current.id,
        current.root.clone(),
        current.state.clone(),
    ) {
        Ok(loaded) => {
            current = loaded;
            *replica = current;
            Ok(())
        }
        Err(error) => Err(HealFailure::Retained(Retention::new(
            "STORE_CORRUPT",
            format!("replica state does not load: {error}"),
        ))),
    }
}

fn acquire(_workspace: &Workspace, replica: &Replica) -> Result<Option<File>, String> {
    acquire_existing(&replica.claim_lock())
}

fn create_replica_locked(workspace: &Workspace, id: u64) -> Result<(Replica, File), PoolError> {
    workspace::assert_registered(workspace).map_err(PoolError::from_message)?;
    let root = workspace::replica_root(&workspace.root, id);
    workspace::assert_fleet_dir_safe(&workspace.root).map_err(PoolError::from_message)?;
    workspace::assert_replica_root_available(&workspace.id, &workspace.root, &root)
        .map_err(PoolError::from_message)?;
    mkdir_private(&workspace::fleet_dir(&workspace.root)).map_err(PoolError::other)?;
    mkdir_private(&workspace::fleet_dir(&workspace.root).join("replicas"))
        .map_err(PoolError::other)?;
    mkdir_private(&workspace::replica_state(&workspace.state, id)).map_err(PoolError::other)?;
    let state_dir = workspace::replica_state(&workspace.state, id);
    if fs::symlink_metadata(&state_dir)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(PoolError::other(format!(
            "WORKSPACE_ROOT_CONFLICT replica state {} is a symlink",
            state_dir.display()
        )));
    }
    mkdir_private(&root).map_err(PoolError::other)?;
    if fs::symlink_metadata(&root)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(PoolError::other(format!(
            "WORKSPACE_ROOT_CONFLICT replica root {} is a symlink",
            root.display()
        )));
    }
    let mut replica = Replica::load(
        &workspace.id,
        id,
        root,
        workspace::replica_state(&workspace.state, id),
    )
    .map_err(PoolError::other)?;
    let file = acquire(workspace, &replica)
        .map_err(PoolError::other)?
        .ok_or_else(|| PoolError::other("a new replica is unexpectedly claimed"))?;
    wipe_replica(workspace, &mut replica).map_err(PoolError::other)?;
    let mut meta = read_meta(workspace, id);
    meta.replica_id = id;
    meta.root = replica.root.to_string_lossy().to_string();
    meta.created_at = now_ms();
    write_meta_unlocked(workspace, id, &meta).map_err(PoolError::other)?;
    Ok((replica, file))
}

fn holders(workspace: &Workspace, max: u64) -> Vec<Value> {
    let mut result = Vec::new();
    for id in 0..max {
        if !exists(workspace, id) || !is_held(workspace, id) {
            continue;
        }
        let meta = read_claim_meta(workspace, id);
        result.push(json!({
            "replicaId": id,
            "owner": meta.as_ref().map(|value| value.owner.clone()).unwrap_or_default(),
            "operationId": meta.as_ref().map(|value| value.operation_id.clone()).unwrap_or_default(),
            "since": meta.as_ref().map(|value| value.acquired_at).unwrap_or(0),
        }));
    }
    result
}

fn replica_zero_is_stale(workspace: &Workspace) -> bool {
    exists(workspace, 0)
        && workspace::journal_exists(&workspace.state)
        && workspace::claim_is_free(&workspace.state.join("lease.lock"))
}

fn recovery_required_zero() -> PoolError {
    PoolError::new(
        "RECOVERY_REQUIRED",
        "replica 0 has a stale journal; run fleet recover",
        true,
    )
    .with_data(json!({"replicaId": 0}))
}

/// A derived replica whose state must not be touched. It keeps its slot (and counts against
/// `maxReplicas`); selection only proceeds past it, or reports why it cannot.
fn recovery_required_retained(workspace: &Workspace, id: u64, cause: &Retention) -> PoolError {
    let state = workspace::replica_state(&workspace.state, id);
    let root = workspace::replica_root(&workspace.root, id);
    PoolError::new(
        "RECOVERY_REQUIRED",
        format!("replica {id} needs recovery: {}", cause.message),
        true,
    )
    .with_data(json!({
        "replicaId": id,
        "cause": cause.json(),
        "statePath": state.to_string_lossy(),
        "rootPath": root.to_string_lossy(),
    }))
}

fn reaccept_mismatch(
    root: &Path,
    expected: Option<RootIdentity>,
    actual: Option<RootIdentity>,
    class: &str,
) -> PoolError {
    let mut data = json!({"root": root.to_string_lossy(), "reaccept": false});
    if let Some(expected) = expected {
        data["expected"] = json!(expected);
    }
    if let Some(actual) = actual {
        data["actual"] = json!(actual);
    }
    PoolError::new(
        "ROOT_MISMATCH",
        format!(
            "the root identity at {} is {class}; re-accept is not possible",
            root.display()
        ),
        false,
    )
    .with_data(data)
}

/// Accept an unverifiable root identity under a held claim/lease lock. The state is written only
/// after the journal, so a crash between them retries with the same digest and finishes both.
pub fn reaccept_root(
    workspace: &Workspace,
    replica: &mut Replica,
    consent_digest: &str,
) -> PoolResult<()> {
    if !crate::model::is_digest(consent_digest) {
        return Err(PoolError::new(
            "INVALID_REQUEST",
            "consentDigest must be sha256:<hex>",
            false,
        ));
    }
    let state_file = replica.state.join("state.json");
    let text = fs::read_to_string(&state_file).map_err(|_| {
        PoolError::new(
            "STORE_CORRUPT",
            format!("replica state {} does not load", state_file.display()),
            false,
        )
    })?;
    let mut state: workspace::WorkspaceState = serde_json::from_str(&text).map_err(|error| {
        PoolError::new(
            "STORE_CORRUPT",
            format!("replica state {} is corrupt: {error}", state_file.display()),
            false,
        )
    })?;
    let Some(current) = workspace::current_root_identity(&replica.root) else {
        return Err(reaccept_mismatch(
            &replica.root,
            state.root_identity,
            None,
            "missing or not a readable directory",
        ));
    };
    let Some(recorded) = state.root_identity else {
        return Err(PoolError::new(
            "PLAN_STALE",
            "the replica has no recorded root identity; re-accept is not needed",
            false,
        ));
    };
    match recorded.compare(&current) {
        RootComparison::Same | RootComparison::Renumbered => {
            return Err(PoolError::new(
                "PLAN_STALE",
                "the root already matches; the preview is stale",
                false,
            ))
        }
        RootComparison::Replaced => {
            return Err(reaccept_mismatch(
                &replica.root,
                Some(recorded),
                Some(current),
                "replaced",
            ))
        }
        RootComparison::Unverifiable => {
            let expected = workspace::root_consent_digest(
                &replica.state,
                &replica.root,
                Some(&recorded),
                &current,
            );
            if expected != consent_digest {
                return Err(PoolError::new(
                    "PLAN_STALE",
                    "the consent digest does not match this root; the preview is stale",
                    false,
                ));
            }
        }
    }

    let journal_file = replica.state.join("journal.json");
    let mut rewritten_journal = None;
    if entry_exists(&journal_file) {
        let text = fs::read_to_string(&journal_file).map_err(|_| {
            PoolError::new("STORE_CORRUPT", "the replica journal cannot be read", false)
        })?;
        let mut value: Value = serde_json::from_str(&text).map_err(|_| {
            PoolError::new(
                "STORE_CORRUPT",
                "the replica journal is not valid JSON",
                false,
            )
        })?;
        workspace::ensure_journal_schema(&value).map_err(PoolError::from_message)?;
        let journal_root = value
            .get("rootIdentity")
            .cloned()
            .and_then(|identity| serde_json::from_value::<RootIdentity>(identity).ok());
        let Some(journal_root) = journal_root else {
            return Err(reaccept_mismatch(
                &replica.root,
                None,
                Some(current),
                "journal has no rootIdentity",
            ));
        };
        match journal_root.compare(&current) {
            RootComparison::Replaced => {
                return Err(reaccept_mismatch(
                    &replica.root,
                    Some(journal_root),
                    Some(current),
                    "replaced",
                ))
            }
            RootComparison::Same | RootComparison::Renumbered | RootComparison::Unverifiable => {
                value["rootIdentity"] = serde_json::to_value(current)
                    .map_err(|error| PoolError::other(error.to_string()))?;
                // The grant was shown for the previous root. A resumed transaction must not
                // restore it into the new state; ownership starts from null.
                value["ownershipGrant"] = Value::Null;
                if let Some(pre) = value.get_mut("pre").and_then(Value::as_array_mut) {
                    for entry in pre {
                        if entry.get("dev").and_then(Value::as_u64) == Some(journal_root.dev) {
                            entry["dev"] = json!(current.dev);
                        }
                    }
                }
                rewritten_journal = Some(value);
            }
        }
    }

    #[cfg(test)]
    before_reaccept_write_hook();
    {
        let _lock = workspace::registry_lock().map_err(PoolError::other)?;
        workspace::assert_registered(workspace).map_err(PoolError::from_message)?;
        if let Some(value) = rewritten_journal {
            workspace::write_journal(&replica.state, &value).map_err(PoolError::other)?;
        }
        state.root_identity = Some(current);
        state.origin = workspace::Origin::Adopted;
        state.ownership = None;
        workspace::write_json_atomic(&state_file, &state).map_err(PoolError::other)?;
    }
    replica.root_identity = Some(current);
    replica.origin = workspace::Origin::Adopted;
    replica.ownership = None;
    Ok(())
}

fn lock_for_consent(workspace: &Workspace, id: u64) -> PoolResult<(File, Replica)> {
    let registry = workspace::registry_lock().map_err(PoolError::other)?;
    let state = workspace::replica_state(&workspace.state, id);
    let root = workspace::replica_root(&workspace.root, id);
    if !exists(workspace, id) || !state.join("state.json").exists() {
        return Err(PoolError::new(
            "REPLICA_UNKNOWN",
            format!("replica {id} does not exist"),
            false,
        )
        .with_data(json!({"replicaId": id})));
    }
    let lock_path = state.join(if id == 0 { "lease.lock" } else { "claim.lock" });
    let Some(file) = acquire_existing(&lock_path).map_err(PoolError::other)? else {
        drop(registry);
        return Err(if id == 0 {
            busy_error(workspace)
        } else {
            PoolError::new("WORKSPACE_BUSY", format!("replica {id} is held"), true).with_data(
                json!({"replicaId": id, "holders": holders(workspace, HARD_MAX_REPLICAS)}),
            )
        });
    };
    drop(registry);
    let replica = Replica::load(&workspace.id, id, root, state).map_err(PoolError::from_message)?;
    Ok((file, replica))
}

fn consent_target_busy(workspace: &Workspace, target: u64) -> PoolError {
    PoolError::new(
        "WORKSPACE_BUSY",
        format!("replica {target} was taken after consent"),
        true,
    )
    .with_data(json!({
        "replicaId": target,
        "holders": holders(workspace, HARD_MAX_REPLICAS),
    }))
}

/// Select, claim, heal and optionally verify one replica. Never waits for a held replica.
///
/// A stale replica 0 is a recovery obligation for replica 0 only: pool selection skips it and
/// continues with derived replicas. An explicit `prefer: 0`, a pool whose only possible replica is
/// 0, or a selection that leaves no usable replica reports `RECOVERY_REQUIRED` instead.
pub fn claim(
    workspace: &Workspace,
    request: &ClaimRequest,
    policy: PoolPolicy,
) -> PoolResult<ClaimHandle> {
    {
        // A cached workspace object may outlive its registration. Refuse under the registry lock
        // before any selection, sweep or creation can touch a state directory.
        let _lock = workspace::registry_lock().map_err(PoolError::other)?;
        workspace::assert_registered(workspace).map_err(PoolError::from_message)?;
    }
    #[cfg(test)]
    claim_entry_hook();
    let max = clamp_max(request.max_replicas.unwrap_or(policy.max_replicas));
    let ttl_ms = workspace::DEFAULT_LEASE_MS;
    let now = now_ms();
    let explicit_zero = request.prefer == Some(0);
    let mut c0_stale = replica_zero_is_stale(workspace);
    if let Some(accept) = &request.accept_root {
        if request.prefer != Some(accept.replica_id) {
            return Err(PoolError::new(
                "INVALID_REQUEST",
                "acceptRoot requires prefer to name the same replica",
                false,
            ));
        }
        if !crate::model::is_digest(&accept.consent_digest) {
            return Err(PoolError::new(
                "INVALID_REQUEST",
                "acceptRoot.consentDigest must be sha256:<hex>",
                false,
            ));
        }
        if accept.replica_id == 0 && workspace::journal_exists(&workspace.state) {
            return Err(PoolError::new(
                "RECOVERY_REQUIRED",
                "replica 0 has a pending journal; recover it with workspace.lease",
                true,
            )
            .with_data(json!({"replicaId": 0})));
        }
        let (file, mut replica) = lock_for_consent(workspace, accept.replica_id)?;
        let result = reaccept_root(workspace, &mut replica, &accept.consent_digest);
        release_claim_lock(file);
        result?;
    }
    if c0_stale && explicit_zero {
        return Err(recovery_required_zero());
    }
    // A preferred root-only slot is not a candidate, so its cause is reported here rather than
    // falling through to another replica or bare exhaustion.
    if let Some(prefer) = request.prefer.filter(|id| *id >= 1 && *id < max) {
        if let Some(cause) = root_only_retention(workspace, prefer) {
            return Err(recovery_required_retained(workspace, prefer, &cause));
        }
    }
    // Opportunistic, bounded idle sweep before selection. It never waits for a held replica and a
    // sweep failure must not fail the claim.
    let sweep_policy = if request.idle_ms.is_some() {
        let mut policy = policy.clone();
        policy.idle_ms = request.idle_ms;
        policy
    } else {
        policy.clone()
    };
    if let Err(error) = sweep_idle(workspace, &sweep_policy) {
        eprintln!("fleet-agent: idle replica sweep failed: {error}");
    }

    let mut candidates = enumerate_candidates(workspace, request, max);
    if c0_stale {
        candidates.retain(|candidate| candidate.id != 0);
    }
    if explicit_zero && !candidates.iter().any(|candidate| candidate.id == 0) {
        return Err(recovery_required_zero());
    }
    let mut reenumerated = false;
    let mut index = 0;
    // The first replica that selection had to pass because its state is human-needed. It is only
    // reported when nothing usable or creatable remains (or `prefer` named it).
    let mut retained_candidate: Option<(u64, Retention)> = None;
    while index < candidates.len() {
        let candidate = candidates[index].clone();
        let id = candidate.id;
        let (file, mut replica, loaded) = match lock_candidate(workspace, &candidate)? {
            CandidateLock::Skipped => {
                index += 1;
                continue;
            }
            CandidateLock::Changed => {
                if reenumerated {
                    index += 1;
                    continue;
                }
                reenumerated = true;
                candidates = enumerate_candidates(workspace, request, max);
                if c0_stale {
                    candidates.retain(|candidate| candidate.id != 0);
                }
                index = 0;
                continue;
            }
            CandidateLock::Retained(cause) => {
                if request.prefer == Some(id) {
                    return Err(recovery_required_retained(workspace, id, &cause));
                }
                if retained_candidate.is_none() {
                    retained_candidate = Some((id, cause));
                }
                index += 1;
                continue;
            }
            CandidateLock::Locked(file, replica, loaded) => (file, replica, loaded),
        };
        if id == 0 {
            if workspace::journal_exists(&replica.state) {
                release_claim_lock(file);
                if explicit_zero {
                    return Err(recovery_required_zero());
                }
                // c0 became stale after the candidate scan; skip it and keep looking.
                c0_stale = true;
                index += 1;
                continue;
            }
        } else if !loaded {
            // A candidate that failed to load may still hold a journal or unloadable authoritative
            // state. Retain it; only a never-committed materialization is wiped.
            if let Some(cause) = retained(&replica.state, &replica.root) {
                release_claim_lock(file);
                if request.prefer == Some(id) {
                    return Err(recovery_required_retained(workspace, id, &cause));
                }
                if retained_candidate.is_none() {
                    retained_candidate = Some((id, cause));
                }
                index += 1;
                continue;
            }
            if let Err(error) = wipe_replica(workspace, &mut replica) {
                release_claim_lock(file);
                return Err(PoolError::from_message(error));
            }
        } else if let Err(error) = heal_derived(workspace, &mut replica) {
            release_claim_lock(file);
            match error {
                HealFailure::Retained(cause) => {
                    if request.prefer == Some(id) {
                        return Err(recovery_required_retained(workspace, id, &cause));
                    }
                    if retained_candidate.is_none() {
                        retained_candidate = Some((id, cause));
                    }
                    index += 1;
                    continue;
                }
                HealFailure::Fatal(error) => return Err(error),
            }
        }
        let mut verified = false;
        if request.verify {
            let filtered = sync::filtered_manifest(&replica, &request.policy)
                .map_err(PoolError::from_message)?;
            sync::verify_and_repair_filtered(&mut replica, &filtered)
                .map_err(|error| PoolError::from_sync(&error))?;
            verified = true;
        }
        if let Some(target) = request.accept_root.as_ref().map(|accept| accept.replica_id) {
            if id != target {
                release_claim_lock(file);
                return Err(consent_target_busy(workspace, target));
            }
        }
        let claim_id = unique("claim");
        write_claim_meta(workspace, &replica, &claim_id, request, ttl_ms, now)?;
        return Ok(ClaimHandle {
            claim_id,
            workspace_id: workspace.id.clone(),
            replica_id: id,
            root: replica.root,
            state: replica.state,
            generation: replica.generation,
            manifest_digest: replica.manifest.digest,
            created: false,
            verified,
            expires_at: now.saturating_add(ttl_ms),
            lock: file,
            meta_paths: claim_meta_paths(workspace, id),
        });
    }

    // No existing replica was free. A caller that forbids derived creation (foreground exec or
    // sync=never) must never land in a fresh empty tree.
    if !request.create_derived {
        if c0_stale {
            return Err(recovery_required_zero());
        }
        if let Some((id, cause)) = retained_candidate {
            return Err(recovery_required_retained(workspace, id, &cause));
        }
        if let Some((id, cause)) = first_root_only_retention(workspace, max) {
            return Err(recovery_required_retained(workspace, id, &cause));
        }
        let current_holders = holders(workspace, max);
        return Err(PoolError::new(
            "REPLICA_POOL_EXHAUSTED",
            format!(
                "all {} existing replicas are claimed by other operations",
                count_replicas(workspace, max)
            ),
            true,
        )
        .with_data(json!({"holders": current_holders, "maxReplicas": max})));
    }

    // No existing replica was free. Create below the cap. The claim-start sweep already evicted
    // any idle derived replica; a held replica is never touched.
    loop {
        let create_id = {
            let _lock = workspace::registry_lock().map_err(PoolError::other)?;
            lowest_free_id(workspace, max)
        };
        let Some(id) = create_id else {
            break;
        };
        let created = {
            let _lock = workspace::registry_lock().map_err(PoolError::other)?;
            // Recheck the same predicate `lowest_free_id` uses: neither a state directory nor a
            // root path may be created over.
            if exists(workspace, id) {
                None
            } else {
                Some(create_replica_locked(workspace, id)?)
            }
        };
        let Some((mut replica, file)) = created else {
            continue;
        };
        let mut verified = false;
        if request.verify {
            let filtered = sync::filtered_manifest(&replica, &request.policy)
                .map_err(PoolError::from_message)?;
            sync::verify_and_repair_filtered(&mut replica, &filtered)
                .map_err(|error| PoolError::from_sync(&error))?;
            verified = true;
        }
        if let Some(target) = request.accept_root.as_ref().map(|accept| accept.replica_id) {
            if id != target {
                release_claim_lock(file);
                return Err(consent_target_busy(workspace, target));
            }
        }
        let claim_id = unique("claim");
        write_claim_meta(workspace, &replica, &claim_id, request, ttl_ms, now)?;
        return Ok(ClaimHandle {
            claim_id,
            workspace_id: workspace.id.clone(),
            replica_id: id,
            root: replica.root,
            state: replica.state,
            generation: replica.generation,
            manifest_digest: replica.manifest.digest,
            created: true,
            verified,
            expires_at: now.saturating_add(ttl_ms),
            lock: file,
            meta_paths: claim_meta_paths(workspace, id),
        });
    }

    if c0_stale {
        // No derived replica was available or creatable. Recovery is the actionable cause.
        return Err(recovery_required_zero());
    }
    if let Some((id, cause)) = retained_candidate {
        // Retained replicas keep their slots, so a full pool with a human-needed replica reports
        // why it cannot serve instead of claiming exhaustion.
        return Err(recovery_required_retained(workspace, id, &cause));
    }
    if let Some((id, cause)) = first_root_only_retention(workspace, max) {
        // A root-only slot is not lockable or claimable, but its content is still protected and
        // occupies the id. A full pool reports the cause instead of bare exhaustion.
        return Err(recovery_required_retained(workspace, id, &cause));
    }
    let current_holders = holders(workspace, max);
    Err(PoolError::new(
        "REPLICA_POOL_EXHAUSTED",
        format!("all {max} replicas are claimed by other operations"),
        true,
    )
    .with_data(json!({"holders": current_holders, "maxReplicas": max})))
}

/// A `WORKSPACE_BUSY` error carrying replica 0's current holder when it is known.
pub fn busy_error(workspace: &Workspace) -> PoolError {
    let holder = read_claim_meta(workspace, 0);
    let text = holder
        .as_ref()
        .map(|meta| serde_json::to_string(meta).unwrap_or_default())
        .unwrap_or_default();
    PoolError::new("WORKSPACE_BUSY", text, true).with_data(json!({
        "replicaId": 0,
        "owner": holder.as_ref().map(|meta| meta.owner.clone()).unwrap_or_default(),
        "operationId": holder.as_ref().map(|meta| meta.operation_id.clone()).unwrap_or_default(),
    }))
}

/// The admin/recovery lock: replica 0 on `lease.lock`, with `WORKSPACE_BUSY` on contention.
pub fn claim_replica_zero(
    workspace: &Workspace,
    operation_id: &str,
    owner: &str,
    connection_id: &str,
    ttl_ms: u64,
    allow_journal: bool,
) -> PoolResult<ClaimHandle> {
    let state = &workspace.state;
    let lock_path = state.join("lease.lock");
    // Check the registration and take the claim lock under the registry lock: a concurrent
    // `workspace.remove` must not stage the state directory between the check and the flock.
    let file = {
        let _lock = workspace::registry_lock().map_err(PoolError::other)?;
        workspace::assert_registered(workspace).map_err(PoolError::from_message)?;
        mkdir_private(state).map_err(PoolError::other)?;
        workspace::acquire_claim_lock(&lock_path).map_err(|_| busy_error(workspace))?
    };
    let journal = workspace::journal_exists(state);
    if journal && !allow_journal {
        release_claim_lock(file);
        return Err(PoolError::new(
            "RECOVERY_REQUIRED",
            "workspace has an unfinished transaction",
            true,
        ));
    }
    if allow_journal && !journal {
        release_claim_lock(file);
        return Err(PoolError::new(
            "RECOVERY_REQUIRED",
            "workspace is not in recovery",
            true,
        ));
    }
    let replica = Replica::load(&workspace.id, 0, workspace.root.clone(), state.clone())
        .map_err(PoolError::other)?;
    let now = now_ms();
    let claim_id = unique("claim");
    let request = ClaimRequest {
        operation_id: operation_id.to_string(),
        owner: owner.to_string(),
        connection_id: connection_id.to_string(),
        prefer: Some(0),
        accept_root: None,
        desired_manifest_digest: None,
        max_replicas: None,
        idle_ms: None,
        verify: false,
        policy: crate::model::Policy::default(),
        create_derived: true,
    };
    write_claim_meta(workspace, &replica, &claim_id, &request, ttl_ms, now)?;
    Ok(ClaimHandle {
        claim_id,
        workspace_id: workspace.id.clone(),
        replica_id: 0,
        root: replica.root,
        state: replica.state,
        generation: replica.generation,
        manifest_digest: replica.manifest.digest,
        created: false,
        verified: false,
        expires_at: now.saturating_add(ttl_ms),
        lock: file,
        meta_paths: claim_meta_paths(workspace, 0),
    })
}

fn dir_mtime_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as u64)
}

fn tree_size(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return metadata.len();
    }
    fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| tree_size(&entry.path()))
                .sum()
        })
        .unwrap_or(0)
}

fn holder_json(state: &Path, id: u64) -> Value {
    let mut value = json!({
        "replicaId": id,
        "lock": state.join(if id == 0 { "lease.lock" } else { "claim.lock" }),
    });
    if let Some(claim) = read_claim_meta_at(state) {
        if let Ok(claim) = serde_json::to_value(claim) {
            value["claim"] = claim;
        }
    }
    value
}

/// How an eviction treats age and a held claim. `Idle` is the opportunistic claim-time sweep:
/// silent skips, age required. `Explicit` is the `replica.evict` request: age ignored, and a held
/// claim or a retained replica is reported instead of skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictMode {
    Idle,
    Explicit,
}

/// One derived replica addressed by the workspace it belongs to. The state directory may be
/// missing (root-only slot), which is why the workspace root is carried rather than a loaded
/// replica object.
#[derive(Debug, Clone)]
pub struct EvictTarget {
    pub id: u64,
    pub workspace_root: PathBuf,
    pub state_root: PathBuf,
}

#[derive(Debug)]
pub enum EvictOutcome {
    /// The replica was staged to `<root>.fleet/trash`. `deleted_bytes` and `remains` are filled by
    /// the public wrapper after the registry lock is released; an idle sweep deletes its own
    /// collected trash and only counts the variant.
    Evicted {
        deleted_bytes: u64,
        remains: Vec<Value>,
    },
    /// The claim lock is held by a job or sync.
    Busy { holders: Vec<Value> },
    /// Authoritative state this agent must not destroy (a journal, unloadable state, a root
    /// identity mismatch). The replica keeps its slot.
    Retained(Retention),
    /// Free, but not safe to delete: not Fleet-owned or a weak root identity.
    Hold(EvictionHold),
    /// The state directory is gone while the root still exists. Fleet cannot prove the root.
    RootOnly,
    /// The replica is gone (staged by a concurrent sweep) or never existed.
    Unknown,
    /// Idle-only: the replica is younger than the policy.
    NotIdle,
}

/// Stage one derived replica under the registry lock. The caller must hold the registry lock and
/// must have checked the `.fleet` and replica-state containers. `trash` receives the staged paths
/// for deletion after the lock is released.
fn evict_one_locked(
    target: &EvictTarget,
    policy: &PoolPolicy,
    mode: EvictMode,
    now: u64,
    trash: &mut Vec<PathBuf>,
    stage: bool,
) -> Result<EvictOutcome, String> {
    let id = target.id;
    if id == 0 {
        return Ok(EvictOutcome::Unknown);
    }
    let state = workspace::replica_state(&target.state_root, id);
    let root = workspace::replica_root(&target.workspace_root, id);
    if !entry_exists(&state) {
        return Ok(if entry_exists(&root) {
            EvictOutcome::RootOnly
        } else {
            EvictOutcome::Unknown
        });
    }
    // Explicit eviction reports a held claim before any state judgement. Idle skips it silently
    // and only acquires the non-blocking lock after the cheap age/hold filters.
    let mut claim = None;
    if mode == EvictMode::Explicit {
        if stage {
            match workspace::acquire_claim_lock(&state.join("claim.lock")) {
                Ok(lock) => claim = Some(lock),
                Err(_) => {
                    return Ok(EvictOutcome::Busy {
                        holders: vec![holder_json(&state, id)],
                    })
                }
            }
        } else if !workspace::claim_is_free(&state.join("claim.lock")) {
            return Ok(EvictOutcome::Busy {
                holders: vec![holder_json(&state, id)],
            });
        }
    }
    if let Some(cause) = retained(&state, &root) {
        release_optional_claim(claim);
        return Ok(EvictOutcome::Retained(cause));
    }
    if mode == EvictMode::Idle {
        if let Some(hold) = eviction_hold(&state, &root) {
            return Ok(EvictOutcome::Hold(hold));
        }
        let meta = read_meta_at(&target.state_root, &target.workspace_root, id);
        let last_used = meta
            .last_used_at
            .or_else(|| dir_mtime_ms(&state))
            .unwrap_or(0);
        if now.saturating_sub(last_used) < policy.effective_idle_ms() {
            return Ok(EvictOutcome::NotIdle);
        }
    } else if let Some(hold) = eviction_hold(&state, &root) {
        release_optional_claim(claim);
        return Ok(EvictOutcome::Hold(hold));
    }
    if claim.is_none() && stage {
        match workspace::acquire_claim_lock(&state.join("claim.lock")) {
            Ok(lock) => claim = Some(lock),
            Err(_) => {
                return Ok(EvictOutcome::Busy {
                    holders: vec![holder_json(&state, id)],
                })
            }
        }
    }
    // Recheck everything under the claim lock: a release may have refreshed idleness, a claim may
    // have written a journal, and the root or its state may have been replaced while the lock was
    // being taken.
    if let Some(cause) = retained(&state, &root) {
        release_optional_claim(claim);
        return Ok(EvictOutcome::Retained(cause));
    }
    if let Some(hold) = eviction_hold(&state, &root) {
        release_optional_claim(claim);
        return Ok(EvictOutcome::Hold(hold));
    }
    if mode == EvictMode::Idle {
        let meta = read_meta_at(&target.state_root, &target.workspace_root, id);
        let last_used = meta
            .last_used_at
            .or_else(|| dir_mtime_ms(&state))
            .unwrap_or(0);
        if now.saturating_sub(last_used) < policy.effective_idle_ms() {
            release_optional_claim(claim);
            return Ok(EvictOutcome::NotIdle);
        }
    }
    let trash_dir = workspace::fleet_dir(&target.workspace_root).join("trash");
    if !stage {
        release_optional_claim(claim);
        return Ok(EvictOutcome::Evicted {
            deleted_bytes: 0,
            remains: Vec::new(),
        });
    }
    if let Err(error) = mkdir_private(&trash_dir) {
        release_optional_claim(claim);
        return Err(error);
    }
    let stamp = unique("trash");
    let root_trash = entry_exists(&root).then(|| trash_dir.join(format!("{id}-{stamp}")));
    let state_trash = target
        .state_root
        .join(workspace::REPLICA_STATE_DIR)
        .join(format!(".trash-{id}-{stamp}"));
    let mut moves = Vec::new();
    if let Some(destination) = &root_trash {
        moves.push((root, destination.clone()));
    }
    moves.push((state, state_trash.clone()));
    if let Err(error) = workspace::rename_all_or_rollback(&moves) {
        release_optional_claim(claim);
        return Err(error);
    }
    if let Some(path) = root_trash {
        trash.push(path);
    }
    trash.push(state_trash);
    release_optional_claim(claim);
    Ok(EvictOutcome::Evicted {
        deleted_bytes: 0,
        remains: Vec::new(),
    })
}

/// Evict one derived replica (`replica.evict`). Takes the registry lock, stages the root and its
/// state directory to trash, then measures and deletes them outside the lock. Age is ignored; a
/// held claim is reported. Replica 0 is never a target.
pub fn evict_one(
    target: &EvictTarget,
    policy: &PoolPolicy,
    mode: EvictMode,
) -> Result<EvictOutcome, String> {
    let mut trash = Vec::new();
    let outcome = {
        let _lock = workspace::registry_lock()?;
        workspace::assert_fleet_dir_safe(&target.workspace_root)?;
        workspace::assert_replica_state_dir_safe(&target.state_root)?;
        evict_one_locked(target, policy, mode, now_ms(), &mut trash, true)?
    };
    if matches!(outcome, EvictOutcome::Evicted { .. }) {
        let deleted_bytes = trash.iter().map(|path| tree_size(path)).sum();
        let remains = delete_staged(trash);
        return Ok(EvictOutcome::Evicted {
            deleted_bytes,
            remains,
        });
    }
    Ok(outcome)
}

fn delete_staged(paths: Vec<PathBuf>) -> Vec<Value> {
    let mut remains = Vec::new();
    for path in paths {
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => remains.push(json!({"path": path, "error": error.to_string()})),
        }
    }
    remains
}

/// Plan one explicit eviction without moving anything. The checks and the claim probe are the
/// apply path's; a free, owned, unretained replica reports `Evicted` with no bytes. The shared
/// claim probe creates no lock file, so a dry run mutates nothing.
pub fn inspect_evict(target: &EvictTarget, policy: &PoolPolicy) -> Result<EvictOutcome, String> {
    let _lock = workspace::registry_lock()?;
    workspace::assert_fleet_dir_safe(&target.workspace_root)?;
    workspace::assert_replica_state_dir_safe(&target.state_root)?;
    evict_one_locked(
        target,
        policy,
        EvictMode::Explicit,
        now_ms(),
        &mut Vec::new(),
        false,
    )
}

/// Opportunistically evict free derived replicas idle longer than the policy. The caller invokes
/// this at the start of a claim; each candidate's claim lock is taken non-blocking, held replicas
/// are skipped, and `lastUsedAt` is re-read under that lock to close the release/evict race.
/// Replica 0 is never a candidate. Trash trees are deleted after the registry lock is released.
pub fn sweep_idle(workspace: &Workspace, policy: &PoolPolicy) -> Result<u64, String> {
    let now = now_ms();
    let mut trash: Vec<PathBuf> = Vec::new();
    let replicas_dir = workspace.state.join("replicas");
    let trash_dir = workspace::fleet_dir(&workspace.root).join("trash");
    let mut evicted = 0;
    {
        let _lock = workspace::registry_lock()?;
        workspace::assert_fleet_dir_safe(&workspace.root)?;
        let Ok(entries) = fs::read_dir(&replicas_dir) else {
            return Ok(0);
        };
        mkdir_private(&trash_dir)?;
        // Collect leftovers from earlier interrupted sweeps while the registry lock is held and
        // before this sweep renames anything. A root renamed by another sweep that still has to be
        // renamed back is never in this list. A new eviction's unique stamp cannot collide.
        if let Ok(leftovers) = fs::read_dir(&trash_dir) {
            for entry in leftovers.flatten() {
                trash.push(entry.path());
            }
        }
        if let Ok(leftovers) = fs::read_dir(&replicas_dir) {
            for entry in leftovers.flatten() {
                if entry.file_name().to_string_lossy().starts_with(".trash-") {
                    trash.push(entry.path());
                }
            }
        }
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.chars().all(|character| character.is_ascii_digit()) {
                continue;
            }
            let Ok(id) = name.parse::<u64>() else {
                continue;
            };
            let target = EvictTarget {
                id,
                workspace_root: workspace.root.clone(),
                state_root: workspace.state.clone(),
            };
            match evict_one_locked(&target, policy, EvictMode::Idle, now, &mut trash, true) {
                Ok(EvictOutcome::Evicted { .. }) => evicted += 1,
                Ok(_) => {}
                Err(error) => eprintln!("fleet-agent: could not evict replica {id}: {error}"),
            }
        }
    }
    // Deletion stays outside the registry lock. The list was collected under the lock, so a
    // leftover root that another sweep renamed back cannot be deleted here. A concurrent sweep may
    // have won a path; `NotFound` is success.
    for path in trash {
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "fleet-agent: could not delete eviction trash {}: {error}",
                path.display()
            ),
        }
    }
    Ok(evicted)
}

/// Why a free derived replica must not be evicted even though `retained` is empty. The idle sweep
/// and the replica list share one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvictionHold {
    /// The committed state records an adopted root; Fleet does not own the whole tree.
    NotOwned,
    /// No loadable state/manifest, no recorded birth time, or the recorded identity no longer
    /// matches the real root. A root is never deleted on a weak identity.
    WeakRootIdentity,
}

/// The additional eviction gate for a free derived replica: committed state and manifest load,
/// the root is Fleet-created, and its recorded birth time matches the real directory. Returns
/// `None` only when eviction may proceed.
pub(crate) fn eviction_hold(state: &Path, root: &Path) -> Option<EvictionHold> {
    let Ok(text) = fs::read_to_string(state.join("state.json")) else {
        return Some(EvictionHold::WeakRootIdentity);
    };
    let Ok(recorded) = serde_json::from_str::<workspace::WorkspaceState>(&text) else {
        return Some(EvictionHold::WeakRootIdentity);
    };
    let Ok(manifest) = fs::read_to_string(state.join("manifest.json")) else {
        return Some(EvictionHold::WeakRootIdentity);
    };
    if serde_json::from_str::<Manifest>(&manifest).is_err() {
        return Some(EvictionHold::WeakRootIdentity);
    }
    if recorded.origin != workspace::Origin::Created {
        return Some(EvictionHold::NotOwned);
    }
    let Some(identity) = recorded.root_identity else {
        return Some(EvictionHold::WeakRootIdentity);
    };
    if identity.birth_ns.is_none() {
        return Some(EvictionHold::WeakRootIdentity);
    }
    let Some(current) = workspace::current_root_identity(root) else {
        return Some(EvictionHold::WeakRootIdentity);
    };
    if !matches!(
        identity.compare(&current),
        RootComparison::Same | RootComparison::Renumbered
    ) {
        return Some(EvictionHold::WeakRootIdentity);
    }
    None
}

/// One successful commit's store growth, advisory history only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrowthRun {
    pub at: u64,
    #[serde(rename = "replicaId")]
    pub replica_id: u64,
    pub generation: u64,
    #[serde(rename = "storeBytesAdded")]
    pub store_bytes_added: u64,
    #[serde(rename = "blobsAdded")]
    pub blobs_added: u64,
    #[serde(rename = "desiredBytes")]
    pub desired_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GrowthFile {
    #[serde(default)]
    pub runs: Vec<GrowthRun>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrowthSummary {
    pub runs: usize,
    #[serde(rename = "medianStoreBytes")]
    pub median_store_bytes: u64,
    #[serde(rename = "maxStoreBytes")]
    pub max_store_bytes: u64,
    #[serde(rename = "lastDesiredBytes")]
    pub last_desired_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CapacitySummary {
    #[serde(rename = "storeFreeBytes")]
    pub store_free_bytes: u64,
    #[serde(rename = "rootFreeBytes")]
    pub root_free_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none", rename = "estimatedRuns")]
    pub estimated_runs: Option<u64>,
}

pub fn growth_path(state: &Path) -> PathBuf {
    state.join("growth.json")
}

pub fn read_growth(state: &Path) -> GrowthFile {
    fs::read_to_string(growth_path(state))
        .ok()
        .and_then(|text| serde_json::from_str::<GrowthFile>(&text).ok())
        .unwrap_or_default()
}

/// Append one run to the advisory `growth.json` ring while holding the registry lock. A failure
/// is ignored: growth is derived data, and a removed workspace is never recreated by it.
pub fn record_growth(state: &Path, run: GrowthRun) {
    let Ok(_lock) = workspace::registry_lock() else {
        return;
    };
    if !state.join("state.json").exists() {
        return;
    }
    let mut growth = read_growth(state);
    growth.runs.push(run);
    if growth.runs.len() > 20 {
        let excess = growth.runs.len() - 20;
        growth.runs.drain(0..excess);
    }
    let _ = workspace::write_json_atomic(&growth_path(state), &growth);
}

fn growth_summary(growth: &GrowthFile, id: u64) -> GrowthSummary {
    let runs: Vec<&GrowthRun> = growth
        .runs
        .iter()
        .filter(|run| run.replica_id == id)
        .collect();
    let mut sizes: Vec<u64> = runs.iter().map(|run| run.store_bytes_added).collect();
    sizes.sort_unstable();
    let median = if sizes.is_empty() {
        0
    } else if sizes.len() % 2 == 1 {
        sizes[sizes.len() / 2]
    } else {
        let middle = sizes.len() / 2;
        sizes[middle - 1].saturating_add(sizes[middle]) / 2
    };
    GrowthSummary {
        runs: runs.len(),
        median_store_bytes: median,
        max_store_bytes: sizes.last().copied().unwrap_or(0),
        last_desired_bytes: runs.last().map(|run| run.desired_bytes).unwrap_or(0),
    }
}

/// Estimate how many further commits fit when the store and the replica root may be on different
/// filesystems: the smaller free space bounds both.
fn estimated_runs(store_free: u64, root_free: u64, median_store_bytes: u64) -> Option<u64> {
    (median_store_bytes > 0).then(|| store_free.min(root_free) / median_store_bytes)
}

fn capacity_summary(replica: &Replica, median_store_bytes: u64) -> CapacitySummary {
    let store_root = workspace::store_root_for(replica.id, &replica.state);
    let store_free = workspace::free_space(&store_root)
        .map(|(free, _)| free)
        .unwrap_or(0);
    let root_free = workspace::free_space(&replica.root)
        .map(|(free, _)| free)
        .unwrap_or(0);
    CapacitySummary {
        store_free_bytes: store_free,
        root_free_bytes: root_free,
        estimated_runs: estimated_runs(store_free, root_free, median_store_bytes),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplicaInfo {
    #[serde(rename = "replicaId")]
    pub replica_id: u64,
    pub root: String,
    pub state: String,
    pub generation: u64,
    #[serde(rename = "manifestDigest")]
    pub manifest_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "lastOwner")]
    pub last_owner: Option<String>,
    #[serde(rename = "lastUsedAt")]
    pub last_used_at: u64,
    #[serde(skip_serializing_if = "Option::is_none", rename = "journalPhase")]
    pub journal_phase: Option<String>,
    /// Why a human must resolve this replica before it can be claimed or read: another journal
    /// schema, unreadable authoritative state, a stored-root mismatch or a root-identity mismatch.
    /// A readable current-schema journal is described by `state` (`SYNCING`/`STALE`), not here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Retention>,
    /// Why idle eviction would refuse this derived replica. Absent when eviction may proceed, for
    /// replica 0, or when a `recovery` cause already explains a blocked replica.
    #[serde(skip_serializing_if = "Option::is_none", rename = "evictionHold")]
    pub eviction_hold: Option<EvictionHold>,
    pub entries: usize,
    /// Advisory store-growth history for this replica (last 20 workspace commits).
    pub growth: GrowthSummary,
    /// Advisory free-space capacity; never a second replica counter.
    pub capacity: CapacitySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplicaList {
    pub replicas: Vec<ReplicaInfo>,
    pub store: crate::store::StoreStats,
    #[serde(rename = "maxReplicas")]
    pub max_replicas: u64,
    #[serde(rename = "idleMs")]
    pub idle_ms: u64,
}

/// A first materialization (journal, no state.json) whose journal root identity cannot be
/// accepted automatically. It is never wiped and has no consent path; the root and its state
/// directory are moved aside deliberately.
fn no_state_journal_root_retention(state: &Path, root: &Path, id: u64) -> Option<Retention> {
    if entry_exists(&state.join("state.json")) {
        return None;
    }
    let journal = state.join("journal.json");
    if !entry_exists(&journal) {
        return None;
    }
    let value: Value = fs::read_to_string(&journal)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())?;
    if journal_schema_retention(&value).is_some()
        || value.get("phase").and_then(Value::as_str) != Some("applying")
    {
        return None;
    }
    let journal_root: RootIdentity = value
        .get("rootIdentity")
        .cloned()
        .and_then(|identity| serde_json::from_value(identity).ok())?;
    let current = workspace::current_root_identity(root);
    let class = match current {
        Some(current) => match journal_root.compare(&current) {
            RootComparison::Same | RootComparison::Renumbered => return None,
            RootComparison::Unverifiable => "unverifiable",
            RootComparison::Replaced => "replaced",
        },
        None => "missing",
    };
    let mut data = json!({
        "root": root.to_string_lossy(),
        "replicaId": id,
        "expected": journal_root,
        "reaccept": false,
    });
    if let Some(current) = current {
        data["actual"] = json!(current);
    }
    Some(Retention::with_data(
        "ROOT_MISMATCH",
        format!(
            "the first materialization's journal root identity at {} is {class}; move the root and state directory aside deliberately per SPEC 7.7",
            root.display()
        ),
        data,
    ))
}

fn replica_info(workspace: &Workspace, id: u64) -> Option<ReplicaInfo> {
    if !exists(workspace, id) {
        return None;
    }
    let state = workspace::replica_state(&workspace.state, id);
    let root = workspace::replica_root(&workspace.root, id);
    let replica = Replica::load(&workspace.id, id, root.clone(), state.clone()).ok();
    let meta = read_meta(workspace, id);
    let held = is_held(workspace, id);
    let has_journal = state.join("journal.json").exists();
    let phase = journal_phase(&state);
    let label = if held {
        if has_journal {
            "SYNCING"
        } else {
            "HELD"
        }
    } else if has_journal {
        "STALE"
    } else {
        "FREE"
    };
    let owner = if held {
        read_claim_meta(workspace, id).map(|meta| meta.owner)
    } else {
        None
    };
    // An unresumable journal is more actionable than a root identity, so the candidate filter
    // wins. Then consent is the first action for an unverifiable root, ahead of a journal's
    // generic RECOVERY_REQUIRED. `retained` keeps its own wipe-guard order.
    let retained_cause = candidate_retention(&state)
        .or_else(|| root_identity_retention(&state, &root))
        .or_else(|| no_state_journal_root_retention(&state, &root, id))
        .or_else(|| retained(&state, &root));
    let recovery = retained_cause
        .clone()
        .filter(|cause| cause.code != "RECOVERY_REQUIRED");
    let hold = if id != 0 && retained_cause.is_none() {
        eviction_hold(&state, &root)
    } else {
        None
    };
    let growth = growth_summary(&read_growth(&workspace.state), id);
    let capacity = match &replica {
        Some(replica) => capacity_summary(replica, growth.median_store_bytes),
        None => {
            let store_free = workspace::free_space(&workspace::store_root_for(id, &state))
                .map(|(free, _)| free)
                .unwrap_or(0);
            let root_free = workspace::free_space(&root)
                .map(|(free, _)| free)
                .unwrap_or(0);
            CapacitySummary {
                store_free_bytes: store_free,
                root_free_bytes: root_free,
                estimated_runs: estimated_runs(store_free, root_free, growth.median_store_bytes),
            }
        }
    };
    Some(ReplicaInfo {
        replica_id: id,
        root: root.to_string_lossy().to_string(),
        state: label.into(),
        generation: replica.as_ref().map(|value| value.generation).unwrap_or(0),
        manifest_digest: replica
            .map(|value| value.manifest.digest)
            .unwrap_or_else(|| Manifest::empty().digest),
        owner,
        last_owner: meta.last_owner,
        last_used_at: meta.last_used_at.unwrap_or(0),
        journal_phase: phase,
        // `retained` is the wipe/eviction guard: it retains any unfinished transaction. The list
        // only reports causes a human must resolve. A readable current-schema journal is a live or
        // self-healing transaction, described by `state`, and is not a blocked replica.
        recovery,
        eviction_hold: hold,
        entries: 0,
        growth,
        capacity,
    })
    .map(|mut info| {
        if let Ok(replica) = Replica::load(
            &workspace.id,
            id,
            workspace::replica_root(&workspace.root, id),
            workspace::replica_state(&workspace.state, id),
        ) {
            info.entries = replica.manifest.entries.len();
        }
        info
    })
}

pub fn list(workspace: &Workspace, max: u64, idle_ms: u64) -> Result<ReplicaList, String> {
    let mut replicas = Vec::new();
    // maxReplicas is a creation/eviction policy, not a visibility filter. A host cap lowered
    // after replicas exist must still list them so reads can address them and ambiguity is visible.
    for id in 0..HARD_MAX_REPLICAS {
        if let Some(info) = replica_info(workspace, id) {
            replicas.push(info);
        }
    }
    Ok(ReplicaList {
        replicas,
        store: crate::store::stats(&workspace.state),
        max_replicas: max,
        idle_ms,
    })
}

/// Replica ids that exist, for read-only path resolution.
pub fn replica_exists(workspace: &Workspace, id: u64) -> bool {
    exists(workspace, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{sha256_hex, Entry};
    use std::io::Write;

    fn temp(name: &str) -> (PathBuf, workspace::TestStateRootGuard) {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-pool-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("ws")).unwrap();
        fs::create_dir_all(base.join("state").join("test")).unwrap();
        let guard = workspace::set_test_state_root(base.join("state"));
        (base, guard)
    }

    fn workspace(base: &Path) -> Workspace {
        Workspace {
            id: "test".into(),
            root: base.join("ws"),
            state: base.join("state").join("test"),
            generation: 0,
            manifest: Manifest::empty(),
            recovery: None,
            state_label: "READY",
            policy_digest: None,
            origin: workspace::Origin::Adopted,
            ownership: None,
            policy: None,
            root_identity: None,
        }
    }

    fn seed_state_with_origin(
        ws: &Workspace,
        generation: u64,
        manifest: &Manifest,
        origin: workspace::Origin,
    ) {
        let value = workspace::WorkspaceState {
            root: ws.root.to_string_lossy().to_string(),
            generation,
            manifest_digest: manifest.digest.clone(),
            policy_digest: None,
            origin,
            ownership: None,
            policy: None,
            root_identity: workspace::current_root_identity(&ws.root),
        };
        workspace::write_json_atomic(&ws.state.join("state.json"), &value).unwrap();
        workspace::write_json_atomic(&ws.state.join("manifest.json"), manifest).unwrap();
    }

    fn seed_state(ws: &Workspace, generation: u64, manifest: &Manifest) {
        seed_state_with_origin(ws, generation, manifest, workspace::Origin::Adopted);
    }

    fn listed(ws: &Workspace, id: u64) -> ReplicaInfo {
        list(ws, 4, DEFAULT_IDLE_MS)
            .unwrap()
            .replicas
            .into_iter()
            .find(|replica| replica.replica_id == id)
            .unwrap()
    }

    /// Replace a root with a directory that reuses the same inode and has a new birth time. A
    /// freed inode can be taken by another test thread, so a failed attempt starts from a fresh
    /// original; the returned identity is the one the state must record. Fail clearly only when
    /// even fresh originals cannot be reused.
    fn replace_root_with_a_reused_inode(root: &Path) -> workspace::RootIdentity {
        use std::os::unix::fs::MetadataExt;
        let _guard = crate::stat::inode_reuse_guard();
        for _ in 0..64 {
            if !root.exists() {
                fs::create_dir(root).unwrap();
            }
            let original = fs::symlink_metadata(root).unwrap();
            let original_birth = original.created().expect(
                "the inode-reuse test needs a filesystem that reports a directory birth time",
            );
            let original_identity = workspace::RootIdentity {
                dev: original.dev(),
                ino: original.ino(),
                birth_ns: crate::stat::birth_ns(&original),
            };
            fs::remove_dir(root).unwrap();
            for _ in 0..64 {
                fs::create_dir(root).unwrap();
                let metadata = fs::symlink_metadata(root).unwrap();
                if metadata.ino() == original.ino() {
                    let birth = metadata
                        .created()
                        .expect("the replacement root must report a birth time");
                    assert_ne!(
                        birth, original_birth,
                        "the replacement root must have a new birth"
                    );
                    assert!(
                        !matches!(
                            original_identity.compare(&workspace::RootIdentity {
                                dev: metadata.dev(),
                                ino: metadata.ino(),
                                birth_ns: crate::stat::birth_ns(&metadata),
                            }),
                            workspace::RootComparison::Same
                        ),
                        "the replacement root must not match the replaced identity"
                    );
                    return original_identity;
                }
                fs::remove_dir(root).unwrap();
            }
        }
        panic!(
            "the filesystem did not reuse a fresh root inode at {}; the inode-reuse test cannot run here",
            root.display()
        );
    }

    fn set_root_identity(state: &Path, identity: workspace::RootIdentity) {
        let text = fs::read_to_string(state.join("state.json")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["rootIdentity"] = json!({
            "dev": identity.dev,
            "ino": identity.ino,
            "birthNs": identity.birth_ns,
        });
        fs::write(state.join("state.json"), value.to_string()).unwrap();
    }

    fn seed_derived(
        ws: &Workspace,
        id: u64,
        generation: u64,
        manifest: &Manifest,
    ) -> (PathBuf, PathBuf) {
        let state = workspace::replica_state(&ws.state, id);
        let root = workspace::replica_root(&ws.root, id);
        mkdir_private(&state).unwrap();
        mkdir_private(&root).unwrap();
        let derived = Workspace {
            state: state.clone(),
            root: root.clone(),
            ..ws.clone()
        };
        // Production creates a derived replica; a fresh derived load is `Origin::Created`.
        seed_state_with_origin(&derived, generation, manifest, workspace::Origin::Created);
        let mut meta = read_meta(ws, id);
        meta.replica_id = id;
        meta.root = root.to_string_lossy().to_string();
        meta.created_at = 1;
        meta.last_used_at = Some(now_ms().saturating_sub(60_000));
        workspace::write_json_atomic(&meta_path(ws, id), &meta).unwrap();
        (state, root)
    }

    fn request(owner: &str) -> ClaimRequest {
        ClaimRequest {
            operation_id: "op".into(),
            owner: owner.into(),
            connection_id: "conn".into(),
            prefer: None,
            accept_root: None,
            desired_manifest_digest: None,
            max_replicas: None,
            idle_ms: None,
            verify: false,
            policy: crate::model::Policy::default(),
            create_derived: true,
        }
    }

    #[test]
    fn contention_moves_to_another_replica_and_affinity_reuses_it() {
        let (base, _guard) = temp("contention");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let first = claim(&ws, &request("owner-a"), load_policy(&ws)).unwrap();
        assert_eq!(first.replica_id, 0);
        let second = claim(&ws, &request("owner-b"), load_policy(&ws)).unwrap();
        assert_eq!(second.replica_id, 1);
        assert!(second.created);
        assert_ne!(first.root, second.root);
        drop(second);

        // With replica 0 still held, owner-b is reused through affinity.
        let third = claim(&ws, &request("owner-b"), load_policy(&ws)).unwrap();
        assert_eq!(third.replica_id, 1);
        assert!(!third.created);
    }

    #[test]
    fn exhaustion_reports_holders() {
        let (base, _guard) = temp("exhaustion");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let mut policy = load_policy(&ws);
        policy.max_replicas = 1;
        let held = claim(&ws, &request("owner-a"), policy.clone()).unwrap();
        let error = claim(&ws, &request("owner-b"), policy).unwrap_err();
        assert_eq!(error.code, "REPLICA_POOL_EXHAUSTED");
        let data = error.data.unwrap();
        assert_eq!(data["maxReplicas"], 1);
        assert_eq!(data["holders"][0]["replicaId"], held.replica_id);
    }

    #[test]
    fn stale_replica_zero_requires_recovery_but_derived_replica_heals() {
        let (base, _guard) = temp("stale");
        let ws = workspace(&base);
        let manifest = Manifest::empty();
        seed_state(&ws, 0, &manifest);
        fs::write(
            ws.state.join("journal.json"),
            json!({"schema":3,"matcherDigest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","txnId": "t", "phase": "planned"}).to_string(),
        )
        .unwrap();

        // Pool claims skip stale replica 0 and create a derived replica.
        let created = claim(&ws, &request("owner-pool"), load_policy(&ws)).unwrap();
        assert_eq!(created.replica_id, 1);
        assert!(created.created);
        assert_ne!(created.root, ws.root);
        drop(created);

        // A free derived replica is reused while c0 remains stale.
        let reused = claim(&ws, &request("owner-reuse"), load_policy(&ws)).unwrap();
        assert_eq!(reused.replica_id, 1);
        assert!(!reused.created);
        drop(reused);

        // An explicit preference for stale c0 is not silently substituted.
        let mut prefer_zero = request("owner-explicit");
        prefer_zero.prefer = Some(0);
        let error = claim(&ws, &prefer_zero, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(error.data.as_ref().unwrap()["replicaId"], 0);

        // With no derived replica in the pool, c0 is the only possible answer.
        let mut only_zero = request("owner-only");
        only_zero.max_replicas = Some(1);
        let error = claim(&ws, &only_zero, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(error.data.as_ref().unwrap()["replicaId"], 0);

        // With c0 stale and the only derived replica held, the cause is recovery, not exhaustion.
        let busy = claim(&ws, &request("owner-busy"), load_policy(&ws)).unwrap();
        assert_eq!(busy.replica_id, 1);
        let mut full = request("owner-full");
        full.max_replicas = Some(2);
        let error = claim(&ws, &full, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(error.data.as_ref().unwrap()["replicaId"], 0);
        drop(busy);

        // The admin/recovery lock is the only lease path: it needs a journal and a txnId.
        let error =
            claim_replica_zero(&ws, "op", "owner-legacy", "conn", 60_000, false).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");

        // Clear c0's stale journal, then hold c0 while a derived replica heals its own journal.
        fs::remove_file(ws.state.join("journal.json")).unwrap();
        let mut hold_zero = request("owner-zero");
        hold_zero.prefer = Some(0);
        let held = claim(&ws, &hold_zero, load_policy(&ws)).unwrap();
        assert_eq!(held.replica_id, 0);

        let root1 = workspace::replica_root(&ws.root, 1);
        let state1 = workspace::replica_state(&ws.state, 1);
        seed_state(
            &Workspace {
                state: state1.clone(),
                root: root1.clone(),
                ..ws.clone()
            },
            2,
            &manifest,
        );
        fs::write(
            state1.join("journal.json"),
            json!({"schema":3,"matcherDigest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","txnId": "t", "phase": "planned"}).to_string(),
        )
        .unwrap();
        let healed = claim(&ws, &request("owner-heal"), load_policy(&ws)).unwrap();
        assert_eq!(healed.replica_id, 1);
        assert!(!state1.join("journal.json").exists());
    }

    fn idle_policy(max: u64, idle_ms: u64) -> PoolPolicy {
        let mut policy = PoolPolicy::default();
        policy.max_replicas = max;
        policy.idle_ms = Some(idle_ms);
        policy
    }

    #[test]
    fn claim_start_sweep_evicts_an_idle_derived_replica() {
        let (base, _guard) = temp("evict-claim");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let derived = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(derived.replica_id, 1);
        drop(derived);
        drop(zero);
        let root1 = workspace::replica_root(&ws.root, 1);
        let state1 = workspace::replica_state(&ws.state, 1);
        // Eviction requires a committed, Fleet-created root with a strong identity.
        seed_state_with_origin(
            &Workspace {
                state: state1,
                root: root1.clone(),
                ..ws.clone()
            },
            0,
            &Manifest::empty(),
            workspace::Origin::Created,
        );
        fs::write(root1.join("untracked.tmp"), b"local").unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        let selected = claim(&ws, &request("owner-3"), idle_policy(3, 1)).unwrap();
        assert_eq!(selected.replica_id, 0);
        assert!(!exists(&ws, 1));
        assert!(
            !root1.exists(),
            "eviction removes the replica tree including untracked files"
        );
        assert!(exists(&ws, 0), "replica 0 is never evicted");
    }

    #[test]
    fn an_idle_replica_with_a_replaced_root_is_not_evicted() {
        let (base, _guard) = temp("evict-replaced-root");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 3_600_000)).unwrap();
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let aside = base.join("replaced-root-aside");
        fs::rename(&root1, &aside).unwrap();
        mkdir_private(&root1).unwrap();
        fs::write(root1.join("THIRD"), b"third party").unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert_eq!(
            fs::read(root1.join("THIRD")).unwrap(),
            b"third party",
            "a replaced root is never evicted"
        );
        assert!(state1.join("state.json").exists());
        let info = replica_info(&ws, 1).unwrap();
        assert_eq!(
            info.recovery.as_ref().map(|cause| cause.code),
            Some("ROOT_MISMATCH")
        );
        drop(zero);
    }

    #[test]
    fn an_idle_replica_with_a_journal_is_not_evicted() {
        let (base, _guard) = temp("evict-journal");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let derived = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(derived.replica_id, 1);
        let root1 = workspace::replica_root(&ws.root, 1);
        let state1 = workspace::replica_state(&ws.state, 1);
        drop(derived);
        drop(zero);
        fs::write(root1.join("precious"), b"half-applied").unwrap();
        fs::write(
            state1.join("journal.json"),
            json!({"txnId":"t","phase":"applying","workspace":ws.id}).to_string(),
        )
        .unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert!(state1.exists(), "a journal retains the state slot");
        assert!(root1.join("precious").exists(), "the tree is untouched");
        assert!(state1.join("journal.json").exists());
    }

    #[test]
    fn a_removed_state_directory_does_not_wipe_a_derived_root() {
        let (base, _guard) = temp("root-only-claim");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 4, &Manifest::empty());
        fs::write(root1.join("third-party.txt"), b"third party\n").unwrap();
        fs::remove_dir_all(&state1).unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "creation moves past the root-only slot"
        );
        assert_eq!(
            fs::read(root1.join("third-party.txt")).unwrap(),
            b"third party\n",
            "a root-only slot is never wiped"
        );
        assert!(!state1.exists());
        assert!(replica_exists(&ws, 1), "the root-only slot still exists");
        assert_eq!(count_replicas(&ws, 4), 3, "it counts against maxReplicas");

        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().expect("the slot is reported");
        assert_eq!(cause.code, "ROOT_MISMATCH");
        assert_eq!(
            cause.data.as_ref().unwrap()["reason"],
            "unrecorded",
            "the cause names the unrecorded root"
        );
        assert_eq!(
            cause.data.as_ref().unwrap()["root"],
            root1.to_string_lossy().as_ref(),
            "the cause names the root path"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_full_pool_with_an_unrecorded_root_reports_recovery() {
        let (base, _guard) = temp("root-only-full");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(root1.join("third-party.txt"), b"third party\n").unwrap();
        fs::remove_dir_all(&state1).unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let mut full = request("victim");
        full.max_replicas = Some(2);
        let error = claim(&ws, &full, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        let data = error.data.unwrap();
        assert_eq!(data["replicaId"], 1);
        assert_eq!(data["cause"]["code"], "ROOT_MISMATCH");
        assert_eq!(data["cause"]["data"]["reason"], "unrecorded");
        assert_eq!(data["statePath"], state1.to_string_lossy().as_ref());
        assert_eq!(data["rootPath"], root1.to_string_lossy().as_ref());

        // `prefer` reports the same cause instead of falling through or exhausting.
        let mut prefer = request("victim-prefer");
        prefer.max_replicas = Some(2);
        prefer.prefer = Some(1);
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(error.data.unwrap()["replicaId"], 1);
        assert!(root1.join("third-party.txt").exists());
        drop(zero);
    }

    #[test]
    fn a_state_directory_without_committed_state_retains_a_nonempty_root() {
        let (base, _guard) = temp("unrecorded-heal");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::remove_file(state1.join("state.json")).unwrap();
        fs::remove_file(state1.join("manifest.json")).unwrap();
        fs::write(root1.join("third-party.txt"), b"third party\n").unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "healing returns the cause, not a wipe"
        );
        assert_eq!(
            fs::read(root1.join("third-party.txt")).unwrap(),
            b"third party\n"
        );
        assert_eq!(
            listed(&ws, 1).recovery.as_ref().map(|cause| cause.code),
            Some("ROOT_MISMATCH")
        );
        assert_eq!(
            listed(&ws, 1)
                .recovery
                .as_ref()
                .unwrap()
                .data
                .as_ref()
                .unwrap()["reason"],
            "unrecorded"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn removing_only_state_json_is_retained() {
        let (base, _guard) = temp("root-only-manifest");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(root1.join("keep"), b"keep\n").unwrap();
        fs::remove_file(state1.join("state.json")).unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 2);
        assert_eq!(fs::read(root1.join("keep")).unwrap(), b"keep\n");
        assert!(!state1.join("state.json").exists());
        assert_eq!(
            listed(&ws, 1).recovery.as_ref().map(|cause| cause.code),
            Some("STORE_CORRUPT")
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn an_empty_or_temp_only_root_without_state_is_wiped() {
        for (label, temporary) in [("empty", None), ("temp", Some(".fleet-tmp-old"))] {
            let (base, _guard) = temp(&format!("root-only-reuse-{label}"));
            let ws = workspace(&base);
            seed_state(&ws, 0, &Manifest::empty());
            let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
            fs::remove_file(state1.join("state.json")).unwrap();
            fs::remove_file(state1.join("manifest.json")).unwrap();
            if let Some(name) = temporary {
                fs::write(root1.join(name), b"temporary\n").unwrap();
            }

            let mut hold = request("holder");
            hold.prefer = Some(0);
            let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
            let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
            assert_eq!(claimed.replica_id, 1, "{label}: the empty slot is claimed");
            assert!(root1.is_dir(), "{label}: the root is recreated");
            if let Some(name) = temporary {
                assert!(
                    !root1.join(name).exists(),
                    "{label}: Fleet's temporary name is wiped"
                );
            }
            drop(claimed);
            drop(zero);
        }
    }

    #[test]
    fn an_empty_root_only_slot_is_not_a_creation_target() {
        let (base, _guard) = temp("root-only-empty");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::remove_dir_all(&state1).unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let mut full = request("victim");
        full.max_replicas = Some(2);
        let error = claim(&ws, &full, load_policy(&ws)).unwrap_err();
        assert_eq!(
            error.code, "REPLICA_POOL_EXHAUSTED",
            "an empty root-only slot has no protected content but keeps bare exhaustion"
        );
        assert!(root1.is_dir(), "the empty root-only slot is not removed");
        assert!(
            !state1.exists(),
            "creation did not land on the root-only slot"
        );
        drop(zero);
    }

    #[test]
    fn a_symlinked_root_is_not_the_recorded_root() {
        let (base, _guard) = temp("root-symlink");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let aside = base.join("root-aside");
        fs::rename(&root1, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, &root1).unwrap();

        assert!(workspace::current_root_identity(&root1).is_none());
        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().expect("the symlink is missing");
        assert_eq!(cause.code, "ROOT_MISMATCH");
        assert_eq!(
            cause.data.as_ref().unwrap()["reaccept"],
            false,
            "a missing root cannot be re-accepted"
        );

        let mut prefer = request("symlink-victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(
            error.data.unwrap()["cause"]["data"]["reaccept"],
            false,
            "a symlinked root is missing, not unverifiable"
        );
        assert!(state1.join("state.json").exists());
        assert!(aside.exists(), "the recorded object is untouched");
    }

    #[test]
    fn a_renumbered_root_is_accepted_without_consent() {
        let (base, _guard) = temp("root-renumbered");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ..current
            },
        );

        let mut prefer = request("renumbered-victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let claimed = claim(&ws, &prefer, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 1);
        drop(claimed);

        let info = listed(&ws, 1);
        assert!(
            info.recovery.is_none(),
            "a renumbered root is the same object"
        );
        assert_eq!(info.eviction_hold, None);
    }

    #[test]
    fn an_unverifiable_root_is_retained_with_a_consent_digest() {
        let (base, _guard) = temp("root-unverifiable");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(root1.join("third-party.txt"), b"third party\n").unwrap();
        let current = workspace::current_root_identity(&root1).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        set_root_identity(&state1, recorded);
        let digest = workspace::root_consent_digest(&state1, &root1, Some(&recorded), &current);

        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().expect("the root needs consent");
        assert_eq!(cause.code, "ROOT_MISMATCH");
        assert_eq!(cause.data.as_ref().unwrap()["reaccept"], true);
        assert_eq!(
            cause.data.as_ref().unwrap()["consentDigest"],
            digest,
            "the reported digest is recomputable"
        );

        let mut prefer = request("unverifiable-victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(
            error.data.unwrap()["cause"]["data"]["consentDigest"],
            digest
        );

        let mut accept = request("unverifiable-consent");
        accept.prefer = Some(1);
        accept.create_derived = false;
        accept.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: digest,
        });
        let claimed = claim(&ws, &accept, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 1);
        drop(claimed);

        let state: workspace::WorkspaceState =
            serde_json::from_str(&fs::read_to_string(state1.join("state.json")).unwrap()).unwrap();
        assert_eq!(state.root_identity, Some(current));
        assert_eq!(state.origin, workspace::Origin::Adopted);
        assert!(
            state.ownership.is_none(),
            "consent clears the ownership grant"
        );
        assert_eq!(
            fs::read(root1.join("third-party.txt")).unwrap(),
            b"third party\n"
        );
        assert!(listed(&ws, 1).recovery.is_none());
    }

    #[test]
    fn replica_list_prefers_root_consent_over_a_journal() {
        let (base, _guard) = temp("root-consent-journal-list");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        set_root_identity(&state1, recorded);
        fs::write(
            state1.join("journal.json"),
            json!({
                "schema": 3,
                "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "txnId": "t",
                "phase": "planned"
            })
            .to_string(),
        )
        .unwrap();

        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().expect("consent is the first action");
        assert_eq!(cause.code, "ROOT_MISMATCH");
        assert_eq!(cause.data.as_ref().unwrap()["reaccept"], true);
        assert!(cause.data.as_ref().unwrap()["consentDigest"].is_string());
    }

    fn write_grant_journal(state: &Path, replica_id: u64, root_identity: RootIdentity) {
        let matcher = crate::model::matcher_digest_for(&[]).unwrap();
        let grant = json!({
            "matcherDigest": matcher,
            "foreignDigest": "sha256:2222222222222222222222222222222222222222222222222222222222222222",
            "grantedAt": 1,
        });
        let value = json!({
            "schema": 3,
            "rootIdentity": root_identity,
            "txnId": "grant-txn",
            "workspace": "test",
            "baseGeneration": 0,
            "phase": "applying",
            "policy": {"excludes": []},
            "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "claimId": "claim",
            "replicaId": replica_id,
            "entries": [],
            "changes": [],
            "needed": [],
            "ownership": [],
            "ownershipGrant": grant,
            "retained": [],
            "transitions": [],
            "pre": [],
            "startedAt": 0,
        });
        workspace::write_journal(state, &value).unwrap();
    }

    #[test]
    fn reaccept_root_clears_the_journal_grant() {
        let (base, _guard) = temp("consent-clears-grant");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            },
        );
        write_grant_journal(&state1, 1, current);
        let before: Value =
            serde_json::from_str(&fs::read_to_string(state1.join("state.json")).unwrap()).unwrap();
        let digest = workspace::root_consent_digest(
            &state1,
            &root1,
            Some(&workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            }),
            &current,
        );
        let mut replica = Replica::load(&ws.id, 1, root1.clone(), state1.clone()).unwrap();
        reaccept_root(&ws, &mut replica, &digest).unwrap();

        let journal: Value =
            serde_json::from_str(&fs::read_to_string(state1.join("journal.json")).unwrap())
                .unwrap();
        assert_eq!(journal["ownershipGrant"], Value::Null);
        assert_eq!(journal["pre"].as_array().unwrap().len(), 0);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(state1.join("state.json")).unwrap()).unwrap();
        assert_eq!(after["ownership"], Value::Null);
        assert_eq!(after["root"], before["root"]);
        assert_eq!(after["generation"], before["generation"]);
        assert_eq!(after["manifestDigest"], before["manifestDigest"]);
        assert_eq!(after["policyDigest"], before["policyDigest"]);
        assert_eq!(after["policy"], before["policy"]);
        assert_eq!(after["origin"], "adopted");
    }

    #[test]
    fn claim_consent_clears_the_journal_grant_before_resume() {
        let (base, _guard) = temp("consent-claim-grant");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            },
        );
        write_grant_journal(&state1, 1, current);
        let digest = workspace::root_consent_digest(
            &state1,
            &root1,
            Some(&workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            }),
            &current,
        );
        let mut request = request("claim-consent-grant");
        request.prefer = Some(1);
        request.create_derived = false;
        request.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: digest,
        });
        let claimed = claim(&ws, &request, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 1);
        drop(claimed);
        assert!(!state1.join("journal.json").exists());
        let state: workspace::WorkspaceState =
            serde_json::from_str(&fs::read_to_string(state1.join("state.json")).unwrap()).unwrap();
        assert!(
            state.ownership.is_none(),
            "the journal grant is not restored"
        );

        // A following sync must ask for a fresh grant for a foreign path.
        fs::write(root1.join("foreign.txt"), b"foreign\n").unwrap();
        let mut loaded = Replica::load(&ws.id, 1, root1.clone(), state1.clone()).unwrap();
        let base_generation = loaded.generation;
        let mut txn = sync::begin_with_entries(
            &loaded,
            crate::model::Policy::default(),
            base_generation,
            "after-consent",
            "claim",
            None,
            crate::model::matcher_digest_for(&[]).unwrap(),
            Vec::new(),
        )
        .unwrap();
        let plan = sync::plan(&mut txn, &loaded).unwrap();
        let error = sync::commit(&mut txn, &mut loaded, &plan.plan_digest, None).unwrap_err();
        assert_eq!(error.code, "OWNERSHIP_REQUIRED");
    }

    #[test]
    fn an_unresumable_journal_wins_over_root_consent_in_the_list() {
        let (base, _guard) = temp("root-consent-schema2-list");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            },
        );
        fs::write(
            state1.join("journal.json"),
            json!({
                "schema": 2,
                "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "txnId": "old",
                "phase": "applying"
            })
            .to_string(),
        )
        .unwrap();
        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().unwrap();
        assert_eq!(cause.code, "STATE_TOO_OLD");
        assert!(
            cause.data.is_none(),
            "a schema refusal is not a consent offer"
        );
    }

    #[test]
    fn a_first_materialization_with_a_replaced_journal_root_is_reported() {
        let (base, _guard) = temp("first-materialization-root");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::remove_file(state1.join("state.json")).unwrap();
        fs::remove_file(state1.join("manifest.json")).unwrap();
        fs::write(root1.join("keep"), b"keep\n").unwrap();
        let current = workspace::current_root_identity(&root1).unwrap();
        let birth = current
            .birth_ns
            .expect("the first-materialization test needs a filesystem birth time");
        let journal_root = workspace::RootIdentity {
            birth_ns: Some(birth + 1),
            ..current
        };
        workspace::write_journal(
            &state1,
            &json!({
                "schema": 3,
                "rootIdentity": journal_root,
                "txnId": "first",
                "workspace": ws.id,
                "baseGeneration": 0,
                "phase": "applying",
                "policy": {"excludes": []},
                "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "claimId": "claim",
                "replicaId": 1,
                "entries": [],
                "changes": [],
                "needed": [],
                "ownership": [],
                "ownershipGrant": null,
                "retained": [],
                "transitions": [],
                "pre": [],
                "startedAt": 0
            }),
        )
        .unwrap();

        let info = listed(&ws, 1);
        let cause = info
            .recovery
            .as_ref()
            .expect("the materialization is reported");
        assert_eq!(cause.code, "ROOT_MISMATCH");
        assert_eq!(cause.data.as_ref().unwrap()["reaccept"], false);
        assert_eq!(cause.data.as_ref().unwrap()["replicaId"], 1);
        assert_eq!(
            cause.data.as_ref().unwrap()["expected"],
            json!(journal_root)
        );
        assert_eq!(cause.data.as_ref().unwrap()["actual"], json!(current));
        let mut prefer = request("first-materialization-victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(fs::read(root1.join("keep")).unwrap(), b"keep\n");
        assert!(state1.join("journal.json").exists());
    }

    #[test]
    fn no_journal_consent_clears_a_state_grant() {
        let (base, _guard) = temp("consent-state-grant");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        set_root_identity(&state1, recorded);
        let state_file = state1.join("state.json");
        let mut state: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        state["ownership"] = json!({
            "matcherDigest": crate::model::matcher_digest_for(&[]).unwrap(),
            "foreignDigest": "sha256:3333333333333333333333333333333333333333333333333333333333333333",
            "grantedAt": 1,
        });
        fs::write(&state_file, state.to_string()).unwrap();
        let digest = workspace::root_consent_digest(&state1, &root1, Some(&recorded), &current);
        let mut request = request("consent-state-grant");
        request.prefer = Some(1);
        request.create_derived = false;
        request.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: digest,
        });
        let claimed = claim(&ws, &request, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 1);
        drop(claimed);
        let after: workspace::WorkspaceState =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        assert!(after.ownership.is_none(), "state consent clears the grant");
    }

    #[test]
    fn a_replaced_root_is_never_reaccepted() {
        let (base, _guard) = temp("root-replaced");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        let birth = current
            .birth_ns
            .expect("the replaced-root test needs a filesystem birth time");
        let recorded = workspace::RootIdentity {
            dev: current.dev,
            ino: current.ino,
            birth_ns: Some(birth + 1),
        };
        set_root_identity(&state1, recorded);
        let before = fs::read(state1.join("state.json")).unwrap();

        let info = listed(&ws, 1);
        let cause = info.recovery.as_ref().expect("the root is replaced");
        assert_eq!(cause.data.as_ref().unwrap()["reaccept"], false);
        assert!(cause.data.as_ref().unwrap().get("consentDigest").is_none());

        let mut accept = request("replaced-consent");
        accept.prefer = Some(1);
        accept.create_derived = false;
        accept.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: format!("sha256:{}", "0".repeat(64)),
        });
        let error = claim(&ws, &accept, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH");
        assert_eq!(error.data.unwrap()["reaccept"], false);
        assert_eq!(
            fs::read(state1.join("state.json")).unwrap(),
            before,
            "a replaced root writes nothing"
        );
    }

    #[test]
    fn a_wrong_consent_digest_is_plan_stale() {
        let (base, _guard) = temp("root-wrong-digest");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ino: current.ino,
                birth_ns: None,
            },
        );
        let before = fs::read(state1.join("state.json")).unwrap();
        let mut accept = request("wrong-digest");
        accept.prefer = Some(1);
        accept.create_derived = false;
        accept.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: format!("sha256:{}", "1".repeat(64)),
        });
        let error = claim(&ws, &accept, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "PLAN_STALE");
        assert_eq!(fs::read(state1.join("state.json")).unwrap(), before);
    }

    #[test]
    fn consent_requires_prefer_to_name_the_replica() {
        let (base, _guard) = temp("consent-prefer");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (_, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        let digest = workspace::root_consent_digest(
            &workspace::replica_state(&ws.state, 1),
            &root1,
            Some(&current),
            &current,
        );
        let mut no_prefer = request("consent-no-prefer");
        no_prefer.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: digest.clone(),
        });
        assert_eq!(
            claim(&ws, &no_prefer, load_policy(&ws)).unwrap_err().code,
            "INVALID_REQUEST"
        );
        let mut other_prefer = request("consent-other-prefer");
        other_prefer.prefer = Some(2);
        other_prefer.accept_root = Some(AcceptRoot {
            replica_id: 1,
            consent_digest: digest,
        });
        assert_eq!(
            claim(&ws, &other_prefer, load_policy(&ws))
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
    }

    #[test]
    fn an_idle_replica_without_a_birth_time_is_held() {
        let (base, _guard) = temp("evict-no-birth");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let text = fs::read_to_string(state1.join("state.json")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["rootIdentity"]["birthNs"] = serde_json::Value::Null;
        fs::write(state1.join("state.json"), value.to_string()).unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert!(root1.is_dir(), "a weak identity is never deleted");
        assert_eq!(
            listed(&ws, 1).eviction_hold,
            Some(EvictionHold::WeakRootIdentity)
        );
    }

    #[test]
    fn an_idle_replica_without_a_recorded_identity_is_held() {
        let (base, _guard) = temp("evict-no-identity");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let text = fs::read_to_string(state1.join("state.json")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value.as_object_mut().unwrap().remove("rootIdentity");
        fs::write(state1.join("state.json"), value.to_string()).unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert!(
            root1.is_dir(),
            "a missing recorded identity is never deleted"
        );
        assert_eq!(
            listed(&ws, 1).eviction_hold,
            Some(EvictionHold::WeakRootIdentity)
        );
    }

    #[test]
    fn eviction_accepts_a_renumbered_root() {
        let (base, _guard) = temp("evict-renumbered");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                dev: current.dev + 1,
                ..current
            },
        );
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 1);
        assert!(
            !root1.exists(),
            "a renumbered root is still the recorded object"
        );
    }

    #[test]
    fn eviction_holds_a_replaced_root() {
        let (base, _guard) = temp("evict-replaced-birth");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        set_root_identity(
            &state1,
            workspace::RootIdentity {
                birth_ns: Some(
                    current
                        .birth_ns
                        .expect("the replaced-root test needs a filesystem birth time")
                        + 1,
                ),
                ..current
            },
        );
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert!(root1.is_dir(), "a replaced birth time is never deleted");
        let info = listed(&ws, 1);
        assert_eq!(
            info.recovery.as_ref().map(|cause| cause.code),
            Some("ROOT_MISMATCH")
        );
        assert_eq!(
            info.recovery.as_ref().unwrap().data.as_ref().unwrap()["reaccept"],
            false
        );
    }

    #[test]
    fn an_idle_adopted_derived_replica_is_not_evicted() {
        let (base, _guard) = temp("evict-adopted");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let text = fs::read_to_string(state1.join("state.json")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["origin"] = serde_json::Value::String("adopted".into());
        fs::write(state1.join("state.json"), value.to_string()).unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 0);
        assert!(root1.is_dir(), "an adopted derived root is never evicted");
        assert_eq!(listed(&ws, 1).eviction_hold, Some(EvictionHold::NotOwned));
    }

    #[test]
    fn adopting_over_a_journal_without_state_is_refused() {
        let (base, _guard) = temp("adopt-journal");
        let ws = workspace(&base);
        fs::write(ws.root.join("keep"), b"keep\n").unwrap();
        fs::write(ws.state.join("journal.json"), br#"{"txnId":"t"}"#).unwrap();

        let error = match workspace::open_workspace(
            "test",
            ws.root.to_str().unwrap(),
            true,
            None,
            None,
            None,
        ) {
            Ok(_) => panic!("adopting over a journal without state must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.code, "STORE_CORRUPT");
        let data = error.data.unwrap();
        assert_eq!(
            data["statePath"],
            ws.state.join("state.json").to_string_lossy().as_ref()
        );
        assert_eq!(
            data["journalPath"],
            ws.state.join("journal.json").to_string_lossy().as_ref()
        );
        assert!(ws.state.join("journal.json").exists());
        assert_eq!(fs::read(ws.root.join("keep")).unwrap(), b"keep\n");

        fs::remove_file(ws.state.join("journal.json")).unwrap();
        let adopted =
            workspace::open_workspace("test", ws.root.to_str().unwrap(), true, None, None, None)
                .unwrap();
        assert!(adopted.state.join("state.json").exists());
    }

    #[test]
    fn a_missing_state_without_a_journal_is_a_fresh_materialization() {
        let (base, _guard) = temp("claim-missing-state");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 4, &Manifest::empty());
        fs::remove_file(state1.join("state.json")).unwrap();
        fs::remove_file(state1.join("manifest.json")).unwrap();
        fs::write(root1.join(".fleet-tmp-old"), b"old tree").unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 1);
        assert_eq!(claimed.generation, 0);
        assert!(
            !root1.join(".fleet-tmp-old").exists(),
            "a never-committed materialization is wiped and starts empty"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_newer_journal_is_state_too_new_and_retained() {
        let (base, _guard) = temp("claim-too-new");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(root1.join("keep"), b"keep").unwrap();
        fs::write(
            state1.join("journal.json"),
            json!({"schema":4,"txnId":"t","phase":"applying","workspace":ws.id}).to_string(),
        )
        .unwrap();
        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        let data = error.data.unwrap();
        assert_eq!(data["replicaId"], 1);
        assert_eq!(data["cause"]["code"], "STATE_TOO_NEW");
        assert_eq!(data["statePath"], state1.to_string_lossy().to_string());
        assert_eq!(data["rootPath"], root1.to_string_lossy().to_string());
        assert!(state1.join("journal.json").exists());
        assert!(root1.join("keep").exists());
    }

    #[test]
    fn a_claim_skips_a_retained_candidate_and_uses_the_next_one() {
        let (base, _guard) = temp("claim-skip-retained");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(
            state1.join("journal.json"),
            json!({"txnId":"t","phase":"applying","workspace":ws.id}).to_string(),
        )
        .unwrap();
        fs::write(root1.join("keep"), b"keep").unwrap();
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 0,
            "a retained derived replica is skipped without being wiped"
        );
        assert!(state1.join("journal.json").exists());
        assert!(root1.join("keep").exists());
        drop(claimed);
    }

    #[test]
    fn a_full_pool_with_a_retained_replica_reports_recovery_not_exhaustion() {
        let (base, _guard) = temp("claim-retained-full");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, _root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(
            state1.join("journal.json"),
            json!({"txnId":"t","phase":"applying","workspace":ws.id}).to_string(),
        )
        .unwrap();
        let zero = claim(&ws, &request("holder"), load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let mut full = request("victim");
        full.max_replicas = Some(2);
        full.create_derived = false;
        let error = claim(&ws, &full, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(error.data.unwrap()["replicaId"], 1);
        drop(zero);
    }

    #[test]
    fn candidate_acquire_does_not_recreate_a_swept_replica() {
        let (base, _guard) = temp("candidate-acquire");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let derived = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(derived.replica_id, 1);
        drop(derived);
        drop(zero);
        let state1 = workspace::replica_state(&ws.state, 1);
        let root1 = workspace::replica_root(&ws.root, 1);
        seed_state_with_origin(
            &Workspace {
                state: state1.clone(),
                root: root1.clone(),
                ..ws.clone()
            },
            0,
            &Manifest::empty(),
            workspace::Origin::Created,
        );
        let ordered = ordered_candidates(&ws, &request("next"), 3);
        assert!(ordered.contains(&1));
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();
        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 1);
        let placeholder = Replica {
            workspace_id: ws.id.clone(),
            id: 1,
            root: root1.clone(),
            state: state1.clone(),
            store: workspace::store_root_for(1, &state1),
            generation: 0,
            manifest: Manifest::empty(),
            policy_digest: None,
            origin: workspace::Origin::Created,
            ownership: None,
            policy: None,
            root_identity: None,
        };
        assert!(acquire(&ws, &placeholder).unwrap().is_none());
        assert!(
            !state1.exists(),
            "candidate acquire must not recreate a swept state"
        );
        assert!(
            !root1.exists(),
            "candidate acquire must not recreate a swept root"
        );
    }

    #[test]
    fn a_swept_candidate_identity_is_skipped_and_never_recreated() {
        let (base, _guard) = temp("candidate-sweep");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let derived = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(derived.replica_id, 1);
        drop(derived);
        drop(zero);
        let state1 = workspace::replica_state(&ws.state, 1);
        let root1 = workspace::replica_root(&ws.root, 1);
        seed_state_with_origin(
            &Workspace {
                state: state1.clone(),
                root: root1.clone(),
                ..ws.clone()
            },
            0,
            &Manifest::empty(),
            workspace::Origin::Created,
        );
        let identity = candidate_identity(&ws, 1).unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();
        assert_eq!(sweep_idle(&ws, &idle_policy(3, 1)).unwrap(), 1);
        assert!(!state1.exists());
        assert!(!root1.exists());
        assert!(matches!(
            lock_candidate(&ws, &identity).unwrap(),
            CandidateLock::Skipped
        ));
        assert!(
            !state1.exists(),
            "a vanished candidate must not be recreated empty"
        );
        assert!(
            !root1.exists(),
            "a vanished candidate must not be recreated empty"
        );

        // Recreate the same id with different content; the old enumeration must not be locked
        // as-is. Inode reuse can make the recreated state/root indistinguishable, so the
        // observable difference is the content (or, without reuse, the identity).
        mkdir_private(&state1).unwrap();
        mkdir_private(&root1).unwrap();
        let derived_ws = Workspace {
            state: state1.clone(),
            root: root1.clone(),
            ..ws.clone()
        };
        seed_state(&derived_ws, 7, &Manifest::empty());
        let recreated = candidate_identity(&ws, 1).unwrap();
        assert!(matches!(
            lock_candidate(&ws, &identity).unwrap(),
            CandidateLock::Skipped | CandidateLock::Changed
        ));
        assert!(matches!(
            lock_candidate(&ws, &recreated).unwrap(),
            CandidateLock::Locked(_, _, _)
        ));
    }

    #[test]
    fn a_changed_candidate_reports_changed_and_relocks() {
        let (base, _guard) = temp("candidate-changed");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 0, &Manifest::empty());
        let candidate = candidate_identity(&ws, 1).unwrap();
        let content = b"changed";
        let digest = format!("sha256:{}", sha256_hex(content));
        let manifest = Manifest::from_entries(vec![Entry {
            path: "a.txt".into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: content.len() as u64,
            mtime_ms: 0,
            digest: Some(digest),
            link: None,
        }])
        .unwrap();
        let derived = Workspace {
            state: state1,
            root: root1,
            ..ws.clone()
        };
        seed_state(&derived, 1, &manifest);
        assert!(matches!(
            lock_candidate(&ws, &candidate).unwrap(),
            CandidateLock::Changed
        ));
        let fresh = candidate_identity(&ws, 1).unwrap();
        assert!(matches!(
            lock_candidate(&ws, &fresh).unwrap(),
            CandidateLock::Locked(_, _, _)
        ));
    }

    #[test]
    fn a_corrupt_derived_state_is_retained_and_another_replica_is_claimed() {
        let (base, _guard) = temp("claim-corrupt-derived");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, _root1) = seed_derived(&ws, 1, 0, &Manifest::empty());
        fs::write(state1.join("state.json"), b"junk").unwrap();
        fs::write(state1.join("manifest.json"), b"junk").unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "a retained replica keeps its slot and selection creates a fresh one"
        );
        assert_eq!(claimed.generation, 0);
        assert_eq!(claimed.manifest_digest, Manifest::empty().digest);
        assert_eq!(
            fs::read(state1.join("state.json")).unwrap(),
            b"junk",
            "unloadable authoritative state is retained, never wiped"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_derived_replica_with_a_missing_root_is_retained_and_another_is_claimed() {
        let (base, _guard) = temp("claim-missing-root");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 0, &Manifest::empty());
        fs::remove_dir_all(&root1).unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);

        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        let data = error.data.unwrap();
        assert_eq!(data["replicaId"], 1);
        assert_eq!(data["cause"]["code"], "ROOT_MISMATCH");
        assert!(
            state1.join("state.json").exists(),
            "the committed state is retained"
        );

        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "the retained slot keeps the replica out of selection"
        );
        assert_eq!(claimed.generation, 0);
        assert!(
            state1.join("state.json").exists(),
            "the missing root never wipes the state"
        );
        assert!(!root1.exists(), "a retained replica is never recreated");
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_derived_root_with_a_reused_inode_and_a_new_birth_time_is_retained() {
        let (base, _guard) = temp("claim-root-reuse");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 4, &Manifest::empty());
        let recorded = replace_root_with_a_reused_inode(&root1);
        // The fixture may have started from a fresh original; the state must record it.
        set_root_identity(&state1, recorded);
        assert_eq!(
            workspace::current_root_identity(&root1).unwrap().ino,
            recorded.ino,
            "the replacement has the recorded inode number"
        );

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);

        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(
            error.code, "RECOVERY_REQUIRED",
            "a reused inode with a new birth time is a replaced root"
        );
        assert_eq!(
            error.data.as_ref().unwrap()["cause"]["code"],
            "ROOT_MISMATCH",
            "the birth time catches the replacement"
        );
        assert!(
            state1.join("state.json").exists(),
            "the retained state is never wiped"
        );
        assert!(root1.is_dir(), "the retained root is never deleted");
        drop(zero);
    }

    #[test]
    fn a_derived_root_replaced_by_a_file_is_retained_and_another_is_claimed() {
        let (base, _guard) = temp("claim-root-file");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 3, &Manifest::empty());
        fs::remove_dir_all(&root1).unwrap();
        fs::write(&root1, b"not a directory").unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);

        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(
            error.data.as_ref().unwrap()["cause"]["code"],
            "ROOT_MISMATCH"
        );

        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 2);
        assert_eq!(fs::read(&root1).unwrap(), b"not a directory");
        assert!(state1.join("state.json").exists());
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_derived_root_replaced_by_a_symlink_is_retained_and_another_is_claimed() {
        let (base, _guard) = temp("claim-root-symlink");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        // Allocate the target before the replica root so it cannot inherit the root's inode.
        let target = base.join("symlink-target");
        mkdir_private(&target).unwrap();
        let (state1, root1) = seed_derived(&ws, 1, 3, &Manifest::empty());
        fs::remove_dir_all(&root1).unwrap();
        std::os::unix::fs::symlink(&target, &root1).unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);

        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        assert_eq!(
            error.data.as_ref().unwrap()["cause"]["code"],
            "ROOT_MISMATCH"
        );

        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 2);
        let metadata = fs::symlink_metadata(&root1).unwrap();
        assert!(
            metadata.file_type().is_symlink(),
            "a replaced root is neither followed nor deleted"
        );
        assert_eq!(fs::read_link(&root1).unwrap(), target);
        assert!(state1.join("state.json").exists());
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_derived_state_registered_at_another_root_is_retained_never_wiped() {
        let (base, _guard) = temp("claim-root-registered");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        fs::write(root1.join("precious"), b"untracked").unwrap();
        let state_file = state1.join("state.json");
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        value["root"] = json!("/somewhere/else");
        workspace::write_json_atomic(&state_file, &value).unwrap();

        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);

        let mut prefer = request("victim");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let error = claim(&ws, &prefer, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED");
        let data = error.data.unwrap();
        assert_eq!(data["replicaId"], 1);
        assert_eq!(data["cause"]["code"], "ROOT_MISMATCH");
        assert_eq!(fs::read(root1.join("precious")).unwrap(), b"untracked");
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&state_file).unwrap()).unwrap()
                ["root"],
            json!("/somewhere/else"),
            "the unloadable state is never rewritten"
        );

        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 2);
        assert_eq!(fs::read(root1.join("precious")).unwrap(), b"untracked");
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_state_json_directory_is_retained_and_another_replica_is_claimed() {
        let (base, _guard) = temp("claim-state-dir");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, _root1) = seed_derived(&ws, 1, 3, &Manifest::empty());
        fs::remove_file(state1.join("state.json")).unwrap();
        mkdir_private(&state1.join("state.json")).unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "a retained replica keeps its slot and is never wiped"
        );
        assert_eq!(claimed.generation, 0);
        assert_eq!(claimed.manifest_digest, Manifest::empty().digest);
        assert!(
            state1.join("state.json").is_dir(),
            "a state.json directory is unloadable state, not damage to wipe"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn a_corrupt_manifest_with_an_applying_journal_is_retained_not_recovered() {
        let (base, _guard) = temp("claim-applying-journal");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, _root1) = seed_derived(&ws, 1, 3, &Manifest::empty());
        fs::write(state1.join("manifest.json"), b"junk").unwrap();
        fs::write(
            state1.join("journal.json"),
            json!({
                "txnId": "txn-damaged",
                "workspace": ws.id,
                "baseGeneration": 3,
                "phase": "applying",
                "policy": {"excludes": [], "preserve": [], "deleteManaged": true},
                "startedAt": 1,
            })
            .to_string(),
        )
        .unwrap();
        let mut hold = request("holder");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let claimed = claim(&ws, &request("victim"), load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 2,
            "a retained replica keeps its slot and is never wiped"
        );
        assert_eq!(claimed.generation, 0);
        assert_eq!(claimed.manifest_digest, Manifest::empty().digest);
        assert_eq!(
            fs::read(state1.join("manifest.json")).unwrap(),
            b"junk",
            "the corrupted manifest is retained for a human"
        );
        assert!(
            state1.join("journal.json").exists(),
            "the pre-0.13 journal is retained"
        );
        drop(claimed);
        drop(zero);
    }

    #[test]
    fn replica_zero_with_a_missing_root_stays_claimable() {
        let (base, _guard) = temp("claim-zero-missing-root");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("warm"), load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        let derived = claim(&ws, &request("derived"), load_policy(&ws)).unwrap();
        assert_eq!(derived.replica_id, 1);
        drop(derived);
        drop(zero);
        fs::remove_dir_all(&ws.root).unwrap();

        let mut preferred = request("preferred");
        preferred.prefer = Some(0);
        let claimed = claim(&ws, &preferred, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 0);
        assert!(
            !ws.root.exists(),
            "a candidate claim never recreates the root"
        );
        drop(claimed);

        let mut only_zero = request("only-zero");
        only_zero.max_replicas = Some(1);
        let claimed = claim(&ws, &only_zero, load_policy(&ws)).unwrap();
        assert_eq!(claimed.replica_id, 0);
        assert!(!ws.root.exists());
        drop(claimed);

        let mut no_derived = request("no-derived");
        no_derived.create_derived = false;
        let claimed = claim(&ws, &no_derived, load_policy(&ws)).unwrap();
        assert_eq!(
            claimed.replica_id, 0,
            "without derived creation a missing c0 root must not fall through to replica 1"
        );
        assert!(!ws.root.exists());
        assert!(exists(&ws, 1), "replica 1 is left for a later pool claim");
        drop(claimed);
    }

    #[test]
    fn a_corrupt_replica_zero_manifest_is_store_corrupt() {
        let (base, _guard) = temp("claim-corrupt-zero");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("warm"), load_policy(&ws)).unwrap();
        assert_eq!(zero.replica_id, 0);
        drop(zero);
        seed_derived(&ws, 1, 0, &Manifest::empty());
        fs::write(ws.state.join("manifest.json"), b"junk").unwrap();

        let error = claim(&ws, &request("victim"), load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "STORE_CORRUPT");
        assert!(exists(&ws, 1), "replica 1 must not be silently claimed");

        let mut preferred = request("preferred");
        preferred.prefer = Some(0);
        let error = claim(&ws, &preferred, load_policy(&ws)).unwrap_err();
        assert_eq!(
            error.code, "STORE_CORRUPT",
            "prefer:0 must report the corrupt manifest, not a stale journal"
        );
    }

    #[test]
    fn a_failed_state_rename_undoes_the_root_rename_and_keeps_other_candidates() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: permissions do not fail for root");
            return;
        }
        let (base, _guard) = temp("sweep-undo");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 0, &Manifest::empty());
        let (state2, root2) = seed_derived(&ws, 2, 0, &Manifest::empty());
        let replicas = ws.state.join("replicas");
        let mode = fs::metadata(&replicas).unwrap().permissions().mode();
        fs::set_permissions(&replicas, fs::Permissions::from_mode(0o555)).unwrap();
        let result = sweep_idle(&ws, &idle_policy(3, 1));
        fs::set_permissions(&replicas, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(result.unwrap(), 0);
        for (state, root) in [(state1, root1), (state2, root2)] {
            assert!(state.exists(), "the state rename failure keeps the state");
            assert!(root.exists(), "the failed eviction must restore the root");
        }
        let trash = workspace::fleet_dir(&ws.root).join("trash");
        assert_eq!(
            fs::read_dir(&trash)
                .map(|entries| entries.count())
                .unwrap_or(0),
            0,
            "an undone root rename leaves no trash"
        );
    }

    #[test]
    fn a_sweep_reclaims_leftover_trash() {
        let (base, _guard) = temp("trash-leftover");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let trash = workspace::fleet_dir(&ws.root).join("trash");
        mkdir_private(&trash).unwrap();
        let leftover = trash.join("leftover");
        mkdir_private(&leftover).unwrap();
        fs::write(leftover.join("file"), b"old").unwrap();
        let replicas = ws.state.join("replicas");
        mkdir_private(&replicas).unwrap();
        let state_leftover = replicas.join(".trash-9-old");
        mkdir_private(&state_leftover).unwrap();
        assert_eq!(sweep_idle(&ws, &idle_policy(3, 60_000)).unwrap(), 0);
        assert!(!leftover.exists());
        assert!(!state_leftover.exists());
    }

    #[test]
    fn a_held_derived_replica_survives_the_claim_start_sweep() {
        let (base, _guard) = temp("evict-held");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let held = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(held.replica_id, 1);
        drop(zero);
        let root1 = workspace::replica_root(&ws.root, 1);
        fs::write(root1.join("keep.tmp"), b"keep").unwrap();
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();

        let other = claim(&ws, &request("owner-3"), idle_policy(3, 1)).unwrap();
        assert_eq!(other.replica_id, 0);
        assert!(exists(&ws, 1));
        assert!(root1.join("keep.tmp").exists());
        drop(held);
    }

    #[test]
    fn a_just_released_replica_is_not_evicted() {
        let (base, _guard) = temp("evict-released");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let held = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(held.replica_id, 1);
        drop(zero);
        let mut meta = read_meta(&ws, 1);
        meta.last_used_at = Some(0);
        workspace::write_json_atomic(&meta_path(&ws, 1), &meta).unwrap();
        drop(held);
        assert!(read_meta(&ws, 1).last_used_at.unwrap_or(0) > 0);
        // Replica 0 was released first. Force a strictly older last use so the MRU choice is
        // unambiguous even when both releases landed in the same millisecond.
        let mut zero_meta = read_meta(&ws, 0);
        zero_meta.last_used_at = Some(1);
        workspace::write_json_atomic(&meta_path(&ws, 0), &zero_meta).unwrap();

        let selected = claim(&ws, &request("owner-3"), idle_policy(3, 1_000)).unwrap();
        assert!(exists(&ws, 1), "release refreshes idleness before eviction");
        assert_eq!(selected.replica_id, 1);
    }

    #[test]
    fn heal_keeps_an_untracked_file_when_only_the_stat_cache_is_bad() {
        let (base, _guard) = temp("heal-stat");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let created = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(created.replica_id, 1);
        let root1 = workspace::replica_root(&ws.root, 1);
        let state1 = workspace::replica_state(&ws.state, 1);
        drop(created);
        drop(zero);
        let derived_ws = Workspace {
            state: state1.clone(),
            root: root1.clone(),
            ..ws.clone()
        };
        seed_state(&derived_ws, 1, &Manifest::empty());
        fs::write(state1.join("stat.json"), b"junk stat").unwrap();
        fs::write(root1.join("untracked.tmp"), b"keep").unwrap();
        let mut replica = Replica::load(&ws.id, 1, root1.clone(), state1.clone()).unwrap();
        heal_derived(&ws, &mut replica).unwrap();
        assert!(root1.join("untracked.tmp").exists());
        assert!(state1.join("state.json").exists());
        let repaired = sync::verify_and_repair(&mut replica).unwrap();
        assert_eq!(repaired, 0);
        assert!(crate::stat::read(&state1.join("stat.json")).is_some());
    }

    #[test]
    fn heal_retains_corrupt_authoritative_derived_state() {
        let (base, _guard) = temp("heal-corrupt");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let zero = claim(&ws, &request("owner"), idle_policy(3, 60_000)).unwrap();
        let created = claim(&ws, &request("owner-2"), idle_policy(3, 60_000)).unwrap();
        assert_eq!(created.replica_id, 1);
        let root1 = workspace::replica_root(&ws.root, 1);
        let state1 = workspace::replica_state(&ws.state, 1);
        drop(created);
        drop(zero);
        fs::write(root1.join("gone.tmp"), b"gone").unwrap();
        fs::write(state1.join("state.json"), b"not json").unwrap();
        let mut replica = Replica {
            workspace_id: ws.id.clone(),
            id: 1,
            root: root1.clone(),
            state: state1.clone(),
            store: workspace::store_root_for(1, &state1),
            generation: 0,
            manifest: Manifest::empty(),
            policy_digest: None,
            origin: workspace::Origin::Created,
            ownership: None,
            policy: None,
            root_identity: None,
        };
        match heal_derived(&ws, &mut replica) {
            Err(HealFailure::Retained(cause)) => assert_eq!(cause.code, "STORE_CORRUPT"),
            other => panic!("corrupt authoritative state must be retained: {other:?}"),
        }
        assert!(
            root1.join("gone.tmp").exists(),
            "retained authoritative corruption leaves the tree untouched"
        );
        assert!(state1.join("state.json").exists());
    }

    #[test]
    fn admin_lock_maps_to_replica_zero() {
        let (base, _guard) = temp("legacy");
        let ws = workspace(&base);
        seed_state(&ws, 3, &Manifest::empty());
        let handle = claim_replica_zero(&ws, "op", "owner", "conn", 60_000, false).unwrap();
        assert_eq!(handle.replica_id, 0);
        assert_eq!(handle.generation, 3);
        assert_eq!(handle.root, ws.root);
        assert!(ws.state.join("claim.json").exists());
        let error = claim_replica_zero(&ws, "op2", "owner2", "conn", 60_000, false).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_BUSY");
    }

    #[test]
    fn verify_repairs_drifted_file_from_store() {
        let (base, _guard) = temp("verify");
        let mut ws = workspace(&base);
        ws.generation = 1;
        let content = b"payload";
        let digest = format!("sha256:{}", sha256_hex(content));
        crate::store::put_blob(&ws.state, &digest, content).unwrap();
        let entry = Entry {
            path: "a.txt".into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: content.len() as u64,
            mtime_ms: 0,
            digest: Some(digest),
            link: None,
        };
        let manifest = Manifest::from_entries(vec![entry]).unwrap();
        seed_state(&ws, 1, &manifest);
        fs::write(ws.root.join("a.txt"), b"payload").unwrap();
        crate::stat::write(
            &ws.state.join("stat.json"),
            &crate::stat::capture(&ws.root, 1, &manifest.digest, &manifest).unwrap(),
        )
        .unwrap();
        fs::write(ws.root.join("a.txt"), b"tampered").unwrap();
        let mut replica = ws.replica(0).unwrap();
        let result = sync::verify_and_repair(&mut replica).unwrap();
        assert!(result > 0);
        assert_eq!(fs::read(ws.root.join("a.txt")).unwrap(), content);
    }

    #[test]
    fn claim_verify_uses_the_claim_filtered_manifest() {
        let (base, _guard) = temp("verify-filtered");
        let mut ws = workspace(&base);
        ws.generation = 1;
        let local_content = b"SOURCE";
        let keep_content = b"k";
        let local_digest = format!("sha256:{}", sha256_hex(local_content));
        let keep_digest = format!("sha256:{}", sha256_hex(keep_content));
        crate::store::put_blob(&ws.state, &local_digest, local_content).unwrap();
        crate::store::put_blob(&ws.state, &keep_digest, keep_content).unwrap();
        let manifest = Manifest::from_entries(vec![
            Entry {
                path: "local.cfg".into(),
                kind: "file".into(),
                mode: "0644".into(),
                size: local_content.len() as u64,
                mtime_ms: 0,
                digest: Some(local_digest),
                link: None,
            },
            Entry {
                path: "k".into(),
                kind: "file".into(),
                mode: "0644".into(),
                size: keep_content.len() as u64,
                mtime_ms: 0,
                digest: Some(keep_digest),
                link: None,
            },
        ])
        .unwrap();
        seed_state(&ws, 1, &manifest);
        fs::write(ws.root.join("local.cfg"), local_content).unwrap();
        fs::write(ws.root.join("k"), keep_content).unwrap();
        crate::stat::write(
            &ws.state.join("stat.json"),
            &crate::stat::capture(&ws.root, 1, &manifest.digest, &manifest).unwrap(),
        )
        .unwrap();
        // The file is in the committed manifest; an excluded host edit is not drift for the claim.
        fs::write(ws.root.join("local.cfg"), b"HOST-LOCAL EDIT").unwrap();
        let state_before = fs::read(ws.state.join("state.json")).unwrap();
        let manifest_before = fs::read(ws.state.join("manifest.json")).unwrap();

        let mut verify = request("owner");
        verify.prefer = Some(0);
        verify.create_derived = false;
        verify.verify = true;
        verify.policy = crate::model::Policy {
            excludes: vec!["local.cfg".into()],
        };
        let handle = claim(&ws, &verify, load_policy(&ws)).unwrap();
        assert!(handle.verified);
        assert_eq!(
            fs::read(ws.root.join("local.cfg")).unwrap(),
            b"HOST-LOCAL EDIT",
            "an excluded host edit must not be repaired from the store"
        );
        assert_eq!(handle.generation, 1);
        assert_eq!(handle.manifest_digest, manifest.digest);
        assert_eq!(fs::read(ws.state.join("state.json")).unwrap(), state_before);
        assert_eq!(
            fs::read(ws.state.join("manifest.json")).unwrap(),
            manifest_before
        );
    }

    #[test]
    fn repair_keeps_mtime_monotonic() {
        let (base, _guard) = temp("mtime");
        let mut ws = workspace(&base);
        ws.generation = 1;
        let content = b"payload";
        let digest = format!("sha256:{}", sha256_hex(content));
        crate::store::put_blob(&ws.state, &digest, content).unwrap();
        let manifest = Manifest::from_entries(vec![Entry {
            path: "a.txt".into(),
            kind: "file".into(),
            mode: "0644".into(),
            size: content.len() as u64,
            mtime_ms: 0,
            digest: Some(digest),
            link: None,
        }])
        .unwrap();
        seed_state(&ws, 1, &manifest);
        fs::write(ws.root.join("a.txt"), content).unwrap();
        let mut cache = crate::stat::capture(&ws.root, 1, &manifest.digest, &manifest).unwrap();
        let future = crate::stat::mtime_ns(&fs::metadata(ws.root.join("a.txt")).unwrap())
            .saturating_add(10_000_000_000);
        cache.entries[0].mtime_ns = future;
        crate::stat::write(&ws.state.join("stat.json"), &cache).unwrap();
        fs::write(ws.root.join("a.txt"), b"tampered").unwrap();

        let mut replica = ws.replica(0).unwrap();
        assert!(sync::verify_and_repair(&mut replica).unwrap() > 0);
        let repaired = crate::stat::mtime_ns(&fs::metadata(ws.root.join("a.txt")).unwrap());
        assert!(repaired > future, "{repaired} <= {future}");
        assert_eq!(fs::read(ws.root.join("a.txt")).unwrap(), content);
    }

    #[test]
    fn list_is_read_only_and_reports_syncing_stale() {
        let (base, _guard) = temp("list");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let before = fs::read_dir(&ws.state).unwrap().count();
        let listing = list(&ws, 4, DEFAULT_IDLE_MS).unwrap();
        assert_eq!(listing.replicas.len(), 1);
        assert_eq!(listing.replicas[0].state, "FREE");
        assert_eq!(fs::read_dir(&ws.state).unwrap().count(), before);

        let held = claim(&ws, &request("owner"), load_policy(&ws)).unwrap();
        fs::write(
            ws.state.join("journal.json"),
            json!({"schema":3,"matcherDigest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","txnId": "t", "phase": "planned"}).to_string(),
        )
        .unwrap();
        let listing = list(&ws, 4, DEFAULT_IDLE_MS).unwrap();
        assert_eq!(listing.replicas[0].state, "SYNCING");
        drop(held);
        let listing = list(&ws, 4, DEFAULT_IDLE_MS).unwrap();
        assert_eq!(listing.replicas[0].state, "STALE");
        fs::remove_file(ws.state.join("journal.json")).unwrap();
    }

    #[test]
    fn list_reports_a_readable_journal_by_state_not_recovery() {
        let (base, _guard) = temp("list-recovery");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 0, &Manifest::empty());
        let mut hold = request("owner");
        hold.prefer = Some(0);
        let zero = claim(&ws, &hold, load_policy(&ws)).unwrap();
        let mut prefer = request("owner-2");
        prefer.prefer = Some(1);
        prefer.create_derived = false;
        let derived = claim(&ws, &prefer, load_policy(&ws)).unwrap();
        assert_eq!(derived.replica_id, 1);
        let journal = state1.join("journal.json");
        let current = json!({
            "schema": 3,
            "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "txnId": "t",
            "phase": "planned"
        });
        fs::write(&journal, current.to_string()).unwrap();

        let holding = |listing: &ReplicaList| {
            let info = listing
                .replicas
                .iter()
                .find(|replica| replica.replica_id == 1)
                .unwrap();
            (
                info.state.clone(),
                info.recovery.as_ref().map(|cause| cause.code),
            )
        };
        // A held readable journal is a live transaction, not a human-blocked replica.
        assert_eq!(
            holding(&list(&ws, 4, DEFAULT_IDLE_MS).unwrap()),
            ("SYNCING".into(), None)
        );
        drop(derived);
        // A free readable journal heals under the next claim; the list describes it as STALE.
        assert_eq!(
            holding(&list(&ws, 4, DEFAULT_IDLE_MS).unwrap()),
            ("STALE".into(), None)
        );

        // A journal this agent cannot resume is a human-blocked cause and stays one.
        fs::write(&journal, b"not json").unwrap();
        assert_eq!(
            holding(&list(&ws, 4, DEFAULT_IDLE_MS).unwrap()),
            ("STALE".into(), Some("STORE_CORRUPT"))
        );
        fs::write(
            &journal,
            json!({"schema": 1, "txnId": "t", "phase": "applying"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            holding(&list(&ws, 4, DEFAULT_IDLE_MS).unwrap()),
            ("STALE".into(), Some("STATE_TOO_OLD"))
        );
        fs::remove_file(&journal).unwrap();

        // The root identity is a human-blocked cause too.
        fs::rename(&root1, base.join("replaced-root-aside")).unwrap();
        fs::create_dir(&root1).unwrap();
        assert_eq!(
            holding(&list(&ws, 4, DEFAULT_IDLE_MS).unwrap()),
            ("FREE".into(), Some("ROOT_MISMATCH"))
        );
        drop(zero);
    }

    #[test]
    fn claim_entry_requires_a_registration_before_enumeration() {
        let (base, _guard) = temp("claim-entry-guard");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        fs::remove_dir_all(&ws.state).unwrap();
        let mut request = request("entry");
        request.create_derived = false;
        let error = claim(&ws, &request, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(!ws.state.exists());
    }

    #[test]
    fn claim_does_not_create_after_removal_between_entry_and_creation() {
        let (base, _guard) = temp("claim-create-guard");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let hook_state = ws.state.clone();
        set_claim_entry_hook(move || fs::remove_dir_all(&hook_state).unwrap());

        let error = claim(&ws, &request("create"), load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(
            !ws.state.exists(),
            "the claim recreated the state directory"
        );
        assert!(!workspace::replica_root(&ws.root, 1).exists());
    }

    #[test]
    fn claim_metadata_write_requires_a_registration() {
        let (base, _guard) = temp("claim-meta-guard");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        seed_derived(&ws, 1, 1, &Manifest::empty());
        let mut request = request("meta");
        request.prefer = Some(1);
        request.create_derived = false;
        let hook_state = ws.state.clone();
        set_before_claim_meta_hook(move || fs::remove_dir_all(&hook_state).unwrap());

        let error = claim(&ws, &request, load_policy(&ws)).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(
            !ws.state.exists(),
            "claim.json recreated the state directory"
        );
    }

    #[test]
    fn reaccept_write_requires_a_registration() {
        let (base, _guard) = temp("reaccept-write-guard");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let (state1, root1) = seed_derived(&ws, 1, 1, &Manifest::empty());
        let current = workspace::current_root_identity(&root1).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        set_root_identity(&state1, recorded);
        let digest = workspace::root_consent_digest(&state1, &root1, Some(&recorded), &current);
        let mut replica = Replica::load(&ws.id, 1, root1, state1).unwrap();
        let hook_state = ws.state.clone();
        set_before_reaccept_write_hook(move || fs::remove_dir_all(&hook_state).unwrap());

        let error = reaccept_root(&ws, &mut replica, &digest).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(!ws.state.exists(), "consent recreated the state directory");
    }

    #[test]
    fn mark_released_skips_a_removed_registration() {
        let (base, _guard) = temp("mark-released-guard");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        fs::remove_dir_all(&ws.state).unwrap();
        mark_released(&ws.state, 0, &ws.root).unwrap();
        assert!(
            !ws.state.exists(),
            "release metadata recreated the state directory"
        );
    }

    #[test]
    fn a_mapped_pool_error_carries_the_cause_once() {
        let error = PoolError::from_message("ROOT_MISMATCH: the root inode changed");
        assert_eq!(error.code, "ROOT_MISMATCH");
        assert_eq!(error.message, "the root inode changed");
        let unknown = PoolError::from_message("not a protocol code");
        assert_eq!(unknown.code, "INTERNAL");
        assert_eq!(unknown.message, "not a protocol code");
    }

    #[test]
    fn materialized_pool_policy_round_trips() {
        let (base, _guard) = temp("policy");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let mut policy = load_policy(&ws);
        policy.max_replicas = 9;
        policy.idle_ms = Some(1234);
        save_policy(&ws, &policy).unwrap();
        let loaded = load_policy(&ws);
        assert_eq!(loaded.max_replicas, 9);
        assert_eq!(loaded.effective_idle_ms(), 1234);
    }

    #[test]
    fn a_policy_save_does_not_erase_a_concurrent_replica0_release() {
        let (base, _guard) = temp("policy-lost-update");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        // A claim request loads the policy before a release refreshes `replica0.lastUsedAt`.
        let mut stale = load_policy(&ws);
        let released_at = 1_764_000_000_000u64;
        let mut concurrent = load_policy(&ws);
        concurrent.replica0.last_used_at = Some(released_at);
        save_policy_unlocked(&ws, &concurrent).unwrap();
        stale.max_replicas = 2;
        stale.replica0.last_used_at = Some(1);
        save_policy(&ws, &stale).unwrap();
        let loaded = load_policy(&ws);
        assert_eq!(
            loaded.max_replicas, 2,
            "the caller-owned field was not written"
        );
        assert_eq!(
            loaded.replica0.last_used_at,
            Some(released_at),
            "the stale caller copy erased a concurrent release"
        );
    }

    #[test]
    fn estimated_runs_uses_the_smaller_free_space() {
        assert_eq!(estimated_runs(100, 40, 10), Some(4));
        assert_eq!(estimated_runs(40, 100, 10), Some(4));
        assert_eq!(estimated_runs(1, 1, 0), None);
    }

    #[test]
    fn growth_does_not_recreate_a_removed_workspace() {
        let (base, _guard) = temp("growth-removed");
        let ws = workspace(&base);
        fs::remove_dir_all(&ws.state).unwrap();
        record_growth(
            &ws.state,
            GrowthRun {
                at: 1,
                replica_id: 0,
                generation: 1,
                store_bytes_added: 10,
                blobs_added: 1,
                desired_bytes: 10,
            },
        );
        assert!(
            !ws.state.exists(),
            "advisory growth recreated the state directory"
        );
    }

    #[allow(dead_code)]
    fn write_file(path: &Path, bytes: &[u8]) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(bytes).unwrap();
    }
    #[test]
    fn listing_keeps_replicas_above_a_lowered_cap_visible() {
        let (base, _guard) = temp("list-cap");
        let ws = workspace(&base);
        seed_state(&ws, 0, &Manifest::empty());
        let mut policy = load_policy(&ws);
        policy.max_replicas = 3;
        let first = claim(&ws, &request("one"), policy.clone()).unwrap();
        let second = claim(&ws, &request("two"), policy.clone()).unwrap();
        let third = claim(&ws, &request("three"), policy.clone()).unwrap();
        assert_eq!(first.replica_id, 0);
        assert_eq!(second.replica_id, 1);
        assert_eq!(third.replica_id, 2);
        drop(first);
        drop(second);
        drop(third);
        let listed = list(&ws, 1, DEFAULT_IDLE_MS).unwrap();
        assert_eq!(listed.max_replicas, 1);
        let ids: Vec<u64> = listed
            .replicas
            .iter()
            .map(|replica| replica.replica_id)
            .collect();
        assert_eq!(ids, vec![0, 1, 2]);
    }
}
