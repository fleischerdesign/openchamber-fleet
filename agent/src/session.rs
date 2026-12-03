//! Session: handshake, dispatch, streams, and the stdio run loop.
//!
//! Capabilities are advertised only when their handlers exist. v1 currently provides
//! `workspace.sync`; execution and artifact capabilities follow and are added to `Capabilities`
//! together with their dispatch arms.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::admin;
use crate::exec::{self, Buffer, Job};
use crate::frame;
use crate::identity;
use crate::model::Policy;
use crate::pool::{self, ClaimHandle, PoolError};
use crate::probe;
use crate::rpc::{self, Request};
use crate::store;
use crate::sync::{self, TxnRecord};
use crate::workspace::{self, Registry, Replica};

pub const PROTOCOL_MAJOR: u64 = 1;
/// Protocol 1.3 is a clean break: agent and controller are upgraded together. Exactly minor 3 is
/// accepted; a 1.2 or earlier controller and a 1.4 or newer controller are both refused instead of
/// being served through a guessed contract.
pub const PROTOCOL_MINOR: u64 = 3;
/// Every protocol 1.3 agent provides these; a controller requires them at handshake.
pub const REQUIRED_CAPABILITIES: [&str; 3] = [
    "workspace.replicas@1",
    "workspace.policy@1",
    "workspace.invariant@1",
];
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
pub struct Capabilities {
    pub workspace_sync: bool,
    pub workspace_probe: bool,
    pub workspace_preview: bool,
    pub workspace_replicas: bool,
    /// The agent compiles exclude patterns and classifies paths with the same AST.
    pub workspace_policy: bool,
    /// The agent implements the invariant claim contract, ownership grants and the sweep.
    pub workspace_invariant: bool,
    pub exec: bool,
    pub artifact: bool,
    pub transfer: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            workspace_sync: true,
            workspace_probe: true,
            workspace_preview: true,
            workspace_replicas: true,
            workspace_policy: true,
            workspace_invariant: true,
            exec: true,
            artifact: true,
            transfer: true,
        }
    }
}

impl Capabilities {
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if self.workspace_sync {
            map.insert("workspace.sync".into(), json!(1));
        }
        if self.workspace_probe {
            map.insert("workspace.probe".into(), json!(1));
        }
        if self.workspace_preview {
            map.insert("workspace.preview".into(), json!(1));
        }
        if self.workspace_replicas {
            map.insert("workspace.replicas".into(), json!(1));
        }
        if self.workspace_policy {
            map.insert("workspace.policy".into(), json!(1));
        }
        if self.workspace_invariant {
            // Versioned spelling; the unversioned name is accepted in a required list.
            map.insert("workspace.invariant@1".into(), json!(1));
        }
        if self.exec {
            map.insert("exec".into(), json!(1));
        }
        if self.artifact {
            map.insert("artifact".into(), json!(1));
        }
        if self.transfer {
            map.insert("transfer".into(), json!(1));
        }
        Value::Object(map)
    }

    pub fn supports(&self, name: &str) -> bool {
        match name {
            "workspace.sync" => self.workspace_sync,
            "workspace.probe" => self.workspace_probe,
            "workspace.preview" => self.workspace_preview,
            "workspace.replicas" => self.workspace_replicas,
            "workspace.policy" => self.workspace_policy,
            "workspace.invariant" => self.workspace_invariant,
            "exec" => self.exec,
            "artifact" => self.artifact,
            "transfer" => self.transfer,
            _ => false,
        }
    }
}

enum UploadKind {
    SyncBlob { txn_id: String },
    Transfer,
}

struct Upload {
    kind: UploadKind,
    digest: String,
    size: u64,
    received: u64,
    next_seq: u64,
    hasher: Sha256,
    temporary: PathBuf,
    target: PathBuf,
    file: File,
    overwrite: bool,
    result_path: String,
    /// Shared scratch lock held for the lifetime of a scratch transfer.
    _scratch_lock: Option<File>,
    /// Shared claim lock held by a managed transfer until `stream.end` or failure. It keeps an
    /// exclusive claim (sync, exec, recovery) out while the stream owns the replica path.
    _claim_lock: Option<File>,
}

/// What a connection-held lock can do. A replica claim is the one sync/exec credential; a
/// recovery lock only authorizes `sync.recover`/`sync.abort` for one journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimKind {
    Replica,
    Recovery,
}

/// The live on-disk registration for a cached workspace object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveRegistration {
    Managed,
    Scratch,
}

#[allow(dead_code)]
struct ClaimBinding {
    workspace_id: String,
    claim_id: String,
    replica: Replica,
    handle: Option<ClaimHandle>,
    kind: ClaimKind,
    /// The compiled matcher and the excludes behind it. Every replica claim has both.
    matcher_digest: String,
    policy: Policy,
    /// For a recovery lock, the journal transaction this lock is bound to.
    recovery_txn: Option<String>,
    /// A sync committed under this claim, so its stat cache is the post-commit one.
    synced: bool,
    /// The invariant was established under this claim at least once (a commit, a no-op sync or an
    /// exec-start establish). A command clears `synced` but never this flag, so a second exec
    /// verifies without sweeping the first command's output.
    ever_synced: bool,
}

struct ActiveTxn {
    record: TxnRecord,
    replica: Replica,
    /// Shared store lock held from begin through commit/abort. GC skips while any transaction
    /// holds it.
    _store_guard: Option<store::StoreLock>,
}

struct PreviewTxn {
    record: TxnRecord,
    replica: Replica,
}

pub struct Session {
    initialized: bool,
    installation: String,
    capabilities: Capabilities,
    registry: Registry,
    claims: HashMap<String, ClaimBinding>,
    transactions: HashMap<String, ActiveTxn>,
    job_claims: HashMap<String, String>,
    previews: HashMap<String, PreviewTxn>,
    uploads: HashMap<u32, Upload>,
    jobs: HashMap<String, Arc<Job>>,
    /// Shared scratch locks held by running claim-less jobs, keyed by job id.
    scratch_locks: HashMap<String, File>,
    out_streams: HashMap<u32, OutStream>,
    next_stream: u32,
}

struct OutStream {
    buffer: Arc<Buffer>,
    credit: u64,
    seq: u64,
}

pub enum Action {
    Reply(String),
    Close(Option<String>),
}

impl Drop for Session {
    fn drop(&mut self) {
        // The agent is a per-connection process. When its stdio session ends, a process
        // group it started must not outlive the connection and leak on the node.
        for job in self.jobs.values() {
            job.terminate_now();
        }
        for upload in self.uploads.values() {
            let _ = fs::remove_file(&upload.temporary);
        }
    }
}

impl Session {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            initialized: false,
            installation: identity::installation_id()?,
            capabilities: Capabilities::default(),
            registry: Registry::default(),
            claims: HashMap::new(),
            transactions: HashMap::new(),
            job_claims: HashMap::new(),
            previews: HashMap::new(),
            uploads: HashMap::new(),
            jobs: HashMap::new(),
            scratch_locks: HashMap::new(),
            out_streams: HashMap::new(),
            next_stream: 1,
        })
    }

    pub fn handle(&mut self, text: &str) -> Action {
        let request = match Request::parse(text) {
            Ok(request) => request,
            Err(error) => {
                return Action::Reply(rpc::error(
                    &Value::Null,
                    "INVALID_REQUEST",
                    &format!("malformed JSON-RPC: {error}"),
                    false,
                ))
            }
        };
        match request.method.as_str() {
            "session.initialize" => self.initialize(&request),
            "session.shutdown" => {
                Action::Close(Some(rpc::response(&request.id, json!({"ok": true}))))
            }
            "doctor" => self.doctor(&request),
            _ if !self.initialized => Action::Reply(rpc::error(
                &request.id,
                "NOT_INITIALIZED",
                "session.initialize must be the first message",
                false,
            )),
            "workspace.open" => self.workspace_open(&request),
            "workspace.status" => self.workspace_status(&request),
            "workspace.list" => self.workspace_list(&request),
            "workspace.remove" => self.workspace_remove(&request),
            "workspace.probe" => self.workspace_probe(&request),
            "workspace.lease" => self.workspace_lease(&request),
            "workspace.release" => self.workspace_release(&request),
            "replica.claim" => self.replica_claim(&request),
            "replica.release" => self.replica_release(&request),
            "replica.list" => self.replica_list(&request),
            "replica.evict" => self.replica_evict(&request),
            "policy.compile" => self.policy_compile(&request),
            "policy.classify" => self.policy_classify(&request),
            "store.pin" => self.store_pin(&request),
            "store.unpin" => self.store_unpin(&request),
            "store.gc" => self.store_gc(&request),
            "sync.begin" => self.sync_begin(&request),
            "sync.entries" => self.sync_entries(&request),
            "sync.plan" => self.sync_plan(&request),
            "sync.planPage" => self.sync_plan_page(&request),
            "sync.previewBegin" => self.sync_preview_begin(&request),
            "sync.previewEntries" => self.sync_preview_entries(&request),
            "sync.previewPlan" => self.sync_preview_plan(&request),
            "sync.previewPage" => self.sync_preview_page(&request),
            "sync.previewEnd" => self.sync_preview_end(&request),
            "sync.commit" => self.sync_commit(&request),
            "sync.abort" => self.sync_abort(&request),
            "sync.recover" => self.sync_recover(&request),
            "sync.inspect" => self.sync_inspect(&request),
            "blob.put" => self.blob_put(&request),
            "transfer.put" => self.transfer_put(&request),
            "transfer.get" => self.transfer_get(&request),
            "stream.end" => self.stream_end(&request),
            "stream.credit" => self.stream_credit(&request),
            "exec.start" => self.exec_start(&request),
            "exec.status" => self.exec_status(&request),
            "exec.cancel" => self.exec_cancel(&request),
            "exec.list" => self.exec_list(&request),
            "artifact.open" => self.artifact_open(&request),
            other => Action::Reply(rpc::error(
                &request.id,
                "INVALID_REQUEST",
                &format!("unknown method {other}"),
                false,
            )),
        }
    }

    fn initialize(&mut self, request: &Request) -> Action {
        let major = request
            .params
            .get("protocol")
            .and_then(|protocol| protocol.get("major"))
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let minor = request
            .params
            .get("protocol")
            .and_then(|protocol| protocol.get("minor"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if major != PROTOCOL_MAJOR || minor != PROTOCOL_MINOR {
            let response = rpc::error(
                &request.id,
                "UNSUPPORTED_PROTOCOL",
                &format!(
                    "protocol {major}.{minor} is not the supported {PROTOCOL_MAJOR}.{PROTOCOL_MINOR}"
                ),
                false,
            );
            return Action::Close(Some(response));
        }
        for required in REQUIRED_CAPABILITIES {
            let name = required.split('@').next().unwrap_or(required);
            if !self.capabilities.supports(name) {
                let response = rpc::error(
                    &request.id,
                    "UNSUPPORTED_CAPABILITY",
                    &format!("agent does not provide {required}"),
                    false,
                );
                return Action::Close(Some(response));
            }
        }
        if let Some(required) = request.params.get("capabilities").and_then(Value::as_array) {
            for entry in required {
                let name = entry
                    .as_str()
                    .unwrap_or_default()
                    .split('@')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if !self.capabilities.supports(&name) {
                    let response = rpc::error(
                        &request.id,
                        "UNSUPPORTED_CAPABILITY",
                        &format!("agent does not provide {name}"),
                        false,
                    );
                    return Action::Close(Some(response));
                }
            }
        }
        self.initialized = true;
        let result = json!({
            "protocol": { "major": PROTOCOL_MAJOR, "minor": PROTOCOL_MINOR },
            "agent": {
                "version": AGENT_VERSION,
                "installationId": self.installation,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "pid": std::process::id(),
            },
            "capabilities": self.capabilities.to_json(),
            "limits": {
                "maxFrame": frame::MAX_FRAME,
                "maxControl": frame::MAX_CONTROL,
                "maxData": frame::MAX_DATA,
                "maxStreams": 32,
                "maxManifestEntries": 500_000,
                "defaultLeaseMs": workspace::DEFAULT_LEASE_MS,
                "defaultMaxReplicas": pool::DEFAULT_MAX_REPLICAS,
                "maxReplicasCap": pool::HARD_MAX_REPLICAS,
                "defaultReplicaIdleHours": pool::DEFAULT_REPLICA_IDLE_HOURS,
            }
        });
        Action::Reply(rpc::response(&request.id, result))
    }

    fn doctor(&mut self, request: &Request) -> Action {
        let result = json!({
            "protocol": { "major": PROTOCOL_MAJOR, "minor": PROTOCOL_MINOR },
            "agent": { "version": AGENT_VERSION, "installationId": self.installation },
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "stateDir": identity::state_root().display().to_string(),
            "workspaceStateDir": workspace::state_root().display().to_string(),
            "capabilities": self.capabilities.to_json(),
        });
        Action::Reply(rpc::response(&request.id, result))
    }

    fn workspace_open(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(root) = request.params.get("root").and_then(Value::as_str) else {
            return usage_error(request, "root is required");
        };
        let adopt = request
            .params
            .get("adopt")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let read_only = request
            .params
            .get("readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let unmanaged = request
            .params
            .get("unmanaged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let unmanaged_idle_ms = request.params.get("idleMs").and_then(Value::as_u64);
        if read_only && unmanaged {
            return usage_error(request, "readOnly and unmanaged are mutually exclusive");
        }
        if unmanaged_idle_ms.is_some() && !unmanaged {
            return usage_error(request, "idleMs is only valid with unmanaged:true");
        }
        let expected_root = request.params.get("expectedRoot").and_then(Value::as_str);
        let expected_manifest = request
            .params
            .get("expectedManifestDigest")
            .and_then(Value::as_str);
        let expected_state = request.params.get("expectedState").and_then(Value::as_str);
        let opened = if read_only {
            // A reader must never create a state directory, a root or a manifest.
            workspace::preview_workspace(id, root, false).map_err(workspace::OpenError::from)
        } else if unmanaged {
            // Scratch has bookkeeping but no managed state, journal or manifest.
            workspace::open_unmanaged(id, root, unmanaged_idle_ms)
                .map_err(workspace::OpenError::from)
        } else {
            workspace::open_workspace(
                id,
                root,
                adopt,
                expected_root,
                expected_manifest,
                expected_state,
            )
        };
        match opened {
            Ok(workspace) => {
                let absent = workspace.state_label == "ABSENT";
                let state = workspace.state_label;
                let space = unmanaged
                    .then(|| workspace::free_space(&workspace.root))
                    .flatten()
                    .map(|(free, total)| json!({"freeBytes": free, "totalBytes": total}));
                let mut result = json!({
                    "workspaceId": workspace.id,
                    "root": workspace.root.to_string_lossy(),
                    "generation": workspace.generation,
                    "manifestDigest": workspace.manifest.digest,
                    "recovery": workspace.recovery.is_some(),
                    "absent": absent,
                    "state": state,
                });
                if let Some(space) = space {
                    result["space"] = space;
                }
                self.registry.insert(workspace);
                Action::Reply(rpc::response(&request.id, result))
            }
            Err(error) => Action::Reply(match error.data {
                Some(data) => rpc::error_data(&request.id, error.code, &error.message, false, data),
                None => error_response(&request.id, &error.to_string()),
            }),
        }
    }

    fn workspace_status(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        if self.registry.get(id).is_none() {
            return Action::Reply(rpc::error(&request.id, "WORKSPACE_UNKNOWN", id, false));
        }
        let mut workspace = self.registry.get(id).cloned().unwrap();
        if workspace.state.join("state.json").exists() {
            let _lock = match workspace::registry_lock() {
                Ok(lock) => lock,
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            };
            if let Err(error) = workspace::reload_workspace_unlocked(&mut workspace) {
                return Action::Reply(error_response(&request.id, &error));
            }
        }
        let recovery =
            workspace::recovery_for(&workspace.state, &workspace.state.join("lease.lock"));
        self.registry.insert(workspace.clone());
        let result = json!({
            "workspaceId": workspace.id,
            "generation": workspace.generation,
            "manifestDigest": workspace.manifest.digest,
            "recovery": recovery,
        });
        Action::Reply(rpc::response(&request.id, result))
    }

    fn workspace_lease(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(operation) = request.params.get("operationId").and_then(Value::as_str) else {
            return usage_error(request, "operationId is required");
        };
        let ttl = request
            .params
            .get("ttlMs")
            .and_then(Value::as_u64)
            .unwrap_or(workspace::DEFAULT_LEASE_MS);
        // `workspace.lease` survives only as the admin/recovery lock used by sync.recover and
        // sync.abort on an orphan journal. It is not a sync path.
        let recovery_lease = request
            .params
            .get("recovery")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !recovery_lease {
            return Action::Reply(rpc::error(
                &request.id,
                "INVALID_REQUEST",
                "workspace.lease requires recovery:true and a txnId; sync uses replica.claim",
                false,
            ));
        }
        let recovery_txn = request
            .params
            .get("txnId")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let accept_root = match request.params.get("acceptRoot") {
            None => None,
            Some(value) => {
                let Some(digest) = value.get("consentDigest").and_then(Value::as_str) else {
                    return usage_error(request, "acceptRoot.consentDigest must be sha256:<hex>");
                };
                if !crate::model::is_digest(digest) {
                    return usage_error(request, "acceptRoot.consentDigest must be sha256:<hex>");
                }
                Some(digest.to_string())
            }
        };
        let Some(workspace) = self.registry.get(id).cloned() else {
            return Action::Reply(rpc::error(&request.id, "WORKSPACE_UNKNOWN", id, false));
        };
        if self
            .claims
            .values()
            .any(|binding| binding.workspace_id == id && binding.replica.id == 0)
        {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_BUSY",
                "workspace already has a lease on this connection",
                true,
            ));
        }
        if !workspace.state.join("state.json").exists() {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNMANAGED",
                "workspace has no managed state",
                false,
            ));
        }
        let journal = workspace::journal_exists(&workspace.state);
        if !journal || recovery_txn.is_none() {
            return Action::Reply(rpc::error(
                &request.id,
                "INVALID_REQUEST",
                "a recovery lease needs a workspace journal and its txnId",
                false,
            ));
        }
        let journal_value = match workspace::read_journal(&workspace.state) {
            Ok(Some(value)) => value,
            Ok(None) => {
                return Action::Reply(rpc::error(
                    &request.id,
                    "INVALID_REQUEST",
                    "the workspace journal disappeared before the lease",
                    false,
                ))
            }
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        if journal_value.get("txnId").and_then(Value::as_str) != recovery_txn.as_deref() {
            return Action::Reply(rpc::error(
                &request.id,
                "INVALID_REQUEST",
                "workspace.lease txnId does not name the workspace journal",
                false,
            ));
        }
        if !workspace::claim_is_free(&workspace.state.join("lease.lock")) {
            return Action::Reply(pool_error_response(
                &request.id,
                pool::busy_error(&workspace),
            ));
        }
        match pool::claim_replica_zero(
            &workspace,
            operation,
            &self.installation,
            &self.installation,
            ttl,
            recovery_lease,
        ) {
            Ok(handle) => {
                let mut replica =
                    match Replica::load(id, 0, workspace.root.clone(), workspace.state.clone()) {
                        Ok(replica) => replica,
                        Err(error) => {
                            drop(handle);
                            return Action::Reply(error_response(&request.id, &error));
                        }
                    };
                if let Some(digest) = accept_root.as_deref() {
                    if let Err(error) = pool::reaccept_root(&workspace, &mut replica, digest) {
                        drop(handle);
                        return Action::Reply(pool_error_response(&request.id, error));
                    }
                }
                let lease_id = handle.claim_id.clone();
                let expires_at = handle.expires_at;
                if let Some(current) = self.registry.get_mut(id) {
                    current.generation = replica.generation;
                    current.manifest = replica.manifest.clone();
                    current.root_identity = replica.root_identity;
                    current.origin = replica.origin;
                    current.ownership = replica.ownership.clone();
                }
                let result = json!({
                    "leaseId": lease_id,
                    "claimId": lease_id,
                    "replicaId": 0,
                    "generation": replica.generation,
                    "expiresAt": expires_at,
                });
                self.claims.insert(
                    lease_id.clone(),
                    ClaimBinding {
                        workspace_id: id.to_string(),
                        claim_id: lease_id,
                        replica,
                        handle: Some(handle),
                        kind: ClaimKind::Recovery,
                        matcher_digest: String::new(),
                        policy: Policy::default(),
                        recovery_txn,
                        synced: false,
                        ever_synced: false,
                    },
                );
                Action::Reply(rpc::response(&request.id, result))
            }
            Err(error) => Action::Reply(pool_error_response(&request.id, error)),
        }
    }

    /// A claim lives as long as its connection and is released explicitly or by the kernel lock
    /// on disconnect. `ttlMs` is advisory metadata; it does not revoke a claim while accepted
    /// work is still using it.
    fn active_claim(&self, claim: &str) -> Option<&ClaimBinding> {
        self.claims.get(claim)
    }

    /// Resolve a read-only path root for a replica id (0 and absent mean replica 0).
    fn replica_root(
        &self,
        workspace: &crate::workspace::Workspace,
        id: u64,
    ) -> Result<PathBuf, String> {
        if id == 0 {
            return Ok(workspace.root.clone());
        }
        if !pool::replica_exists(workspace, id) {
            return Err(format!("REPLICA_UNKNOWN replica {id} does not exist"));
        }
        Ok(workspace::replica_root(&workspace.root, id))
    }

    fn claim_has_active_txn(&self, claim_id: &str) -> bool {
        self.transactions
            .values()
            .any(|txn| txn.record.claim_id == claim_id)
    }

    fn claim_has_active_job(&self, claim_id: &str) -> bool {
        self.job_claims.iter().any(|(job_id, owner)| {
            owner == claim_id
                && self
                    .jobs
                    .get(job_id)
                    .map(|job| !job.status().is_terminal())
                    .unwrap_or(false)
        })
    }

    fn workspace_release(&mut self, request: &Request) -> Action {
        let Some(claim) = request
            .params
            .get("leaseId")
            .or_else(|| request.params.get("claimId"))
            .and_then(Value::as_str)
        else {
            return usage_error(request, "leaseId is required");
        };
        if self.active_claim(claim).is_none() {
            return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
        }
        if self.claim_has_active_txn(claim) || self.claim_has_active_job(claim) {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_BUSY",
                "claim still owns a transaction or job",
                true,
            ));
        }
        self.claims.remove(claim);
        Action::Reply(rpc::response(&request.id, json!({"ok": true})))
    }

    fn workspace_list(&mut self, request: &Request) -> Action {
        let include_retained = request
            .params
            .get("includeRetained")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sizes = request
            .params
            .get("sizes")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match crate::admin::list(include_retained, sizes) {
            Ok(value) => Action::Reply(rpc::response(&request.id, value)),
            Err(error) => Action::Reply(pool_error_response(&request.id, error)),
        }
    }

    fn workspace_remove(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let root = match request.params.get("root") {
            None | Some(Value::Null) => None,
            Some(Value::String(root)) => Some(root.as_str()),
            Some(_) => return usage_error(request, "root must be an absolute path"),
        };
        let dry_run = request
            .params
            .get("dryRun")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let expect_unknown = request
            .params
            .get("expectUnknown")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match crate::admin::remove(id, root, dry_run, expect_unknown) {
            Ok(value) => Action::Reply(rpc::response(&request.id, value)),
            Err(error) => Action::Reply(pool_error_response(&request.id, error)),
        }
    }

    fn workspace_probe(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(root) = request.params.get("root").and_then(Value::as_str) else {
            return usage_error(request, "root is required");
        };
        match workspace::probe_workspace(id, root) {
            Ok(probe) => Action::Reply(rpc::response(
                &request.id,
                serde_json::to_value(probe).unwrap_or_else(|_| json!({"state": "UNKNOWN"})),
            )),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn replica_claim(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(operation) = request.params.get("operationId").and_then(Value::as_str) else {
            return usage_error(request, "operationId is required");
        };
        let Some(workspace) = self.registry.get(id).cloned() else {
            return Action::Reply(rpc::error(&request.id, "WORKSPACE_UNKNOWN", id, false));
        };
        if !workspace.state.join("state.json").exists() {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNMANAGED",
                "workspace has no managed state; open it without readOnly first",
                false,
            ));
        }
        let owner = request
            .params
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or(&self.installation)
            .to_string();
        let prefer = request.params.get("prefer").and_then(Value::as_u64);
        let desired = request
            .params
            .get("desiredManifestDigest")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let max_replicas = request.params.get("maxReplicas").and_then(Value::as_u64);
        let idle_ms = request.params.get("idleMs").and_then(Value::as_u64);
        let verify = request
            .params
            .get("verify")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let create_derived = request
            .params
            .get("createDerived")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let accept_root = match request.params.get("acceptRoot") {
            None => None,
            Some(value) => {
                let Some(replica_id) = value.get("replicaId").and_then(Value::as_u64) else {
                    return usage_error(request, "acceptRoot.replicaId must be a replica id");
                };
                let Some(digest) = value.get("consentDigest").and_then(Value::as_str) else {
                    return usage_error(request, "acceptRoot.consentDigest must be sha256:<hex>");
                };
                if !crate::model::is_digest(digest) {
                    return usage_error(request, "acceptRoot.consentDigest must be sha256:<hex>");
                }
                Some(pool::AcceptRoot {
                    replica_id,
                    consent_digest: digest.to_string(),
                })
            }
        };
        // Protocol 1.3 has one claim contract: it carries the compiled matcher and the raw
        // excludes behind it. Both are required; a mismatch is `POLICY_MISMATCH`.
        if let Err(error) = reject_removed_fields(
            &request.params,
            &["leaseId", "preserve", "deleteManaged", "contract"],
        ) {
            return usage_error(request, &error);
        }
        let Some(provided) = request.params.get("matcherDigest").and_then(Value::as_str) else {
            return usage_error(request, "replica.claim requires matcherDigest");
        };
        if !crate::model::is_digest(provided) {
            return usage_error(request, "matcherDigest must be sha256:<hex>");
        }
        let excludes = match excludes_param(&request.params) {
            Ok(excludes) => excludes,
            Err(error) => return usage_error(request, &error),
        };
        let compiled = match crate::model::matcher_digest_for(&excludes) {
            Ok(digest) => digest,
            Err(error) => return usage_error(request, &error),
        };
        if compiled != provided {
            return Action::Reply(rpc::error(
                &request.id,
                "POLICY_MISMATCH",
                &format!(
                    "matcher digest {provided} does not match the compiled excludes {compiled}"
                ),
                false,
            ));
        }
        let matcher_digest = compiled;
        let claim_policy = Policy { excludes };
        if let Some(digest) = desired.as_deref() {
            if !crate::model::is_digest(digest) {
                return usage_error(request, "desiredManifestDigest must be sha256:<hex>");
            }
        }
        let mut policy = pool::load_policy(&workspace);
        if let Some(max) = max_replicas {
            policy.max_replicas = max.max(1).min(pool::HARD_MAX_REPLICAS);
        }
        if let Some(idle) = idle_ms {
            policy.idle_ms = Some(idle);
        }
        if max_replicas.is_some() || idle_ms.is_some() {
            if let Err(error) = pool::save_policy(&workspace, &policy) {
                return Action::Reply(error_response(&request.id, &error));
            }
        }
        let claim_request = pool::ClaimRequest {
            operation_id: operation.to_string(),
            owner,
            connection_id: self.installation.clone(),
            prefer,
            accept_root: accept_root.clone(),
            desired_manifest_digest: desired,
            max_replicas,
            idle_ms,
            verify,
            policy: claim_policy.clone(),
            create_derived,
        };
        match pool::claim(&workspace, &claim_request, policy) {
            Ok(handle) => {
                let replica = match Replica::load(
                    id,
                    handle.replica_id,
                    handle.root.clone(),
                    workspace::replica_state(&workspace.state, handle.replica_id),
                ) {
                    Ok(replica) => replica,
                    Err(error) => {
                        drop(handle);
                        return Action::Reply(error_response(&request.id, &error));
                    }
                };
                let claim_id = handle.claim_id.clone();
                let result = json!({
                    "claimId": claim_id,
                    "replicaId": handle.replica_id,
                    "root": replica.root.to_string_lossy(),
                    "generation": replica.generation,
                    "manifestDigest": replica.manifest.digest,
                    "created": handle.created,
                    "verified": handle.verified,
                    "matcherDigest": matcher_digest,
                });
                let workspace_id = handle.workspace_id.clone();
                self.claims.insert(
                    claim_id.clone(),
                    ClaimBinding {
                        workspace_id,
                        claim_id,
                        replica,
                        handle: Some(handle),
                        kind: ClaimKind::Replica,
                        matcher_digest: matcher_digest.clone(),
                        policy: claim_policy,
                        recovery_txn: None,
                        synced: false,
                        ever_synced: false,
                    },
                );
                Action::Reply(rpc::response(&request.id, result))
            }
            Err(error) => Action::Reply(pool_error_response(&request.id, error)),
        }
    }

    fn replica_release(&mut self, request: &Request) -> Action {
        let Some(claim) = request.params.get("claimId").and_then(Value::as_str) else {
            return usage_error(request, "claimId is required");
        };
        if self.active_claim(claim).is_none() {
            return Action::Reply(rpc::response(&request.id, json!({"released": false})));
        }
        if self.claim_has_active_txn(claim) || self.claim_has_active_job(claim) {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_BUSY",
                "claim still owns a transaction or job",
                true,
            ));
        }
        self.claims.remove(claim);
        Action::Reply(rpc::response(&request.id, json!({"released": true})))
    }

    /// Evict one derived replica by id and root, without opening the workspace. This is the
    /// deliberate removal path for a replica; the opportunistic idle sweep uses the same staging
    /// machinery. Replica 0 is refused.
    fn replica_evict(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(root) = request.params.get("root").and_then(Value::as_str) else {
            return usage_error(request, "root is required");
        };
        let Some(replica_id) = request.params.get("replicaId").and_then(Value::as_u64) else {
            return usage_error(request, "replicaId is required");
        };
        let dry_run = request
            .params
            .get("dryRun")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        match admin::evict(id, root, replica_id, dry_run) {
            Ok(result) => Action::Reply(rpc::response(&request.id, result)),
            Err(error) => Action::Reply(pool_error_response(&request.id, error)),
        }
    }

    fn replica_list(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let workspace = if let Some(workspace) = self.registry.get(id) {
            workspace.clone()
        } else if let Some(root) = request.params.get("root").and_then(Value::as_str) {
            match workspace::preview_workspace(id, root, false) {
                Ok(workspace) => workspace,
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            return Action::Reply(rpc::error(&request.id, "WORKSPACE_UNKNOWN", id, false));
        };
        let policy = pool::load_policy(&workspace);
        // A read-only absent workspace must not be provisioned by listing it.
        let _lock = if workspace.state.exists() {
            match workspace::registry_lock() {
                Ok(lock) => Some(lock),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            None
        };
        match pool::list(&workspace, policy.max_replicas, policy.effective_idle_ms()) {
            Ok(list) => Action::Reply(rpc::response(
                &request.id,
                serde_json::to_value(list).unwrap_or(Value::Null),
            )),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    /// The live registration for a cached workspace object. A missing entry, an unreadable scratch
    /// entry, or a registration that names another root is `WORKSPACE_UNMANAGED`; a corrupt
    /// managed state is `STORE_CORRUPT`. The cached object is never proof of its own registration.
    fn live_registration(
        &self,
        workspace: &workspace::Workspace,
    ) -> Result<LiveRegistration, String> {
        let state_file = workspace.state.join("state.json");
        if state_file.exists() {
            let text = fs::read_to_string(&state_file).map_err(|error| {
                format!(
                    "STORE_CORRUPT workspace state {} cannot be read: {error}",
                    state_file.display()
                )
            })?;
            let value: workspace::WorkspaceState =
                serde_json::from_str(&text).map_err(|error| {
                    format!(
                        "STORE_CORRUPT workspace state {} is corrupt: {error}",
                        state_file.display()
                    )
                })?;
            if !workspace::root_path_matches(&value.root, &workspace.root) {
                return Err(format!(
                    "WORKSPACE_UNMANAGED workspace {} registration names another root: registered at {} not {}; a cached workspace object is not proof",
                    workspace.id,
                    value.root,
                    workspace.root.display()
                ));
            }
            return Ok(LiveRegistration::Managed);
        }
        let scratch_file = workspace.state.join("scratch.json");
        if !scratch_file.exists() {
            return Err(format!(
                "WORKSPACE_UNMANAGED workspace {} is no longer registered",
                workspace.id
            ));
        }
        let text = fs::read_to_string(&scratch_file).map_err(|error| {
            format!(
                "WORKSPACE_UNMANAGED workspace {} has an unreadable scratch entry: {error}",
                workspace.id
            )
        })?;
        let value: workspace::ScratchState = serde_json::from_str(&text).map_err(|error| {
            format!(
                "WORKSPACE_UNMANAGED workspace {} has an unreadable scratch entry: {error}",
                workspace.id
            )
        })?;
        if !workspace::root_path_matches(&value.root, &workspace.root) {
            return Err(format!(
                "WORKSPACE_UNMANAGED workspace {} registration names another root: registered at {} not {}; a cached workspace object is not proof",
                workspace.id,
                value.root,
                workspace.root.display()
            ));
        }
        Ok(LiveRegistration::Scratch)
    }

    /// Store operations address a workspace by id and do not need `workspace.open` on this
    /// connection. This is what lets a job connection unpin its own manifest while it runs.
    fn store_state(&self, id: &str) -> Result<PathBuf, String> {
        if workspace::validate_workspace_id(id).is_err() {
            return Err(format!("WORKSPACE_UNKNOWN {id}"));
        }
        let state = workspace::state_root().join(id);
        if !state.join("state.json").exists() {
            return Err(format!("WORKSPACE_UNKNOWN {id}"));
        }
        Ok(state)
    }

    fn store_pin(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(digest) = request.params.get("manifestDigest").and_then(Value::as_str) else {
            return usage_error(request, "manifestDigest is required");
        };
        let ttl = request
            .params
            .get("ttlMs")
            .and_then(Value::as_u64)
            .unwrap_or(store::DEFAULT_PIN_TTL_MS);
        let state = match self.store_state(id) {
            Ok(state) => state,
            Err(error) => {
                let (code, message) = error
                    .split_once(' ')
                    .unwrap_or(("WORKSPACE_UNKNOWN", "workspace is unknown"));
                return Action::Reply(rpc::error(&request.id, code, message, false));
            }
        };
        match store::pin(&state, digest, ttl) {
            Ok(pin) => Action::Reply(rpc::response(
                &request.id,
                json!({"pinId": pin.pin_id, "expiresAt": pin.expires_at}),
            )),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn store_unpin(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(pin_id) = request.params.get("pinId").and_then(Value::as_str) else {
            return usage_error(request, "pinId is required");
        };
        let state = match self.store_state(id) {
            Ok(state) => state,
            Err(error) => {
                let (code, message) = error
                    .split_once(' ')
                    .unwrap_or(("WORKSPACE_UNKNOWN", "workspace is unknown"));
                return Action::Reply(rpc::error(&request.id, code, message, false));
            }
        };
        match store::unpin(&state, pin_id) {
            Ok(released) => {
                Action::Reply(rpc::response(&request.id, json!({"released": released})))
            }
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn store_gc(&mut self, request: &Request) -> Action {
        let Some(id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let dry_run = request
            .params
            .get("dryRun")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let min_age = request.params.get("minAgeMs").and_then(Value::as_u64);
        let state = match self.store_state(id) {
            Ok(state) => state,
            Err(error) => {
                let (code, message) = error
                    .split_once(' ')
                    .unwrap_or(("WORKSPACE_UNKNOWN", "workspace is unknown"));
                return Action::Reply(rpc::error(&request.id, code, message, false));
            }
        };
        match store::gc(&state, dry_run, min_age) {
            Ok(report) => Action::Reply(rpc::response(
                &request.id,
                serde_json::to_value(report).unwrap_or(Value::Null),
            )),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    /// Compile excludes into the versioned AST and return its canonical digest.
    fn policy_compile(&mut self, request: &Request) -> Action {
        let excludes = match excludes_param(&request.params) {
            Ok(excludes) => excludes,
            Err(error) => return usage_error(request, &error),
        };
        match crate::model::compile_matcher_digest(&excludes) {
            Ok((ast, matcher_digest)) => Action::Reply(rpc::response(
                &request.id,
                json!({"ast": ast, "matcherDigest": matcher_digest}),
            )),
            Err(error) => Action::Reply(rpc::error(&request.id, "INVALID_REQUEST", &error, false)),
        }
    }

    /// Differential oracle: compile the excludes, check the caller's digest, classify each path.
    fn policy_classify(&mut self, request: &Request) -> Action {
        let excludes = match excludes_param(&request.params) {
            Ok(excludes) => excludes,
            Err(error) => return usage_error(request, &error),
        };
        let Some(provided) = request.params.get("matcherDigest").and_then(Value::as_str) else {
            return usage_error(request, "matcherDigest is required");
        };
        if !crate::model::is_digest(provided) {
            return usage_error(request, "matcherDigest must be sha256:<hex>");
        }
        let ast = match crate::model::compile_matcher(&excludes) {
            Ok(ast) => ast,
            Err(error) => {
                return Action::Reply(rpc::error(&request.id, "INVALID_REQUEST", &error, false))
            }
        };
        let actual = crate::model::matcher_digest(&ast);
        if actual != provided {
            return Action::Reply(rpc::error(
                &request.id,
                "POLICY_MISMATCH",
                &format!("matcher digest {provided} does not match the compiled excludes {actual}"),
                false,
            ));
        }
        let Some(entries) = request.params.get("entries").and_then(Value::as_array) else {
            return usage_error(request, "entries must be an array");
        };
        if entries.len() > crate::model::MAX_MATCHER_ENTRIES {
            return usage_error(
                request,
                &format!(
                    "entries has {} items; the limit is {}",
                    entries.len(),
                    crate::model::MAX_MATCHER_ENTRIES
                ),
            );
        }
        let mut excluded = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                return usage_error(request, &format!("entries[{index}].path must be a string"));
            };
            if path.len() > crate::model::MAX_MATCHER_PATH_BYTES {
                return usage_error(
                    request,
                    &format!(
                        "entries[{index}].path is {} bytes; the limit is {}",
                        path.len(),
                        crate::model::MAX_MATCHER_PATH_BYTES
                    ),
                );
            }
            let Some(is_dir) = entry.get("isDir").and_then(Value::as_bool) else {
                return usage_error(
                    request,
                    &format!("entries[{index}].isDir must be a boolean"),
                );
            };
            excluded.push(crate::model::matches_with_ancestors(
                &ast.patterns,
                path,
                is_dir,
            ));
        }
        Action::Reply(rpc::response(&request.id, json!({"excluded": excluded})))
    }

    fn sync_begin(&mut self, request: &Request) -> Action {
        if let Err(error) = reject_removed_fields(
            &request.params,
            &["leaseId", "preserve", "deleteManaged", "contract"],
        ) {
            return usage_error(request, &error);
        }
        let Some(claim) = request.params.get("claimId").and_then(Value::as_str) else {
            return usage_error(request, "claimId is required");
        };
        let Some((bound_workspace, mut replica, kind, bound_matcher)) =
            self.claims.get(claim).map(|binding| {
                (
                    binding.workspace_id.clone(),
                    binding.replica.clone(),
                    binding.kind,
                    binding.matcher_digest.clone(),
                )
            })
        else {
            return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
        };
        if kind != ClaimKind::Replica {
            return usage_error(
                request,
                "a recovery lock cannot begin a transaction; use sync.recover or sync.abort",
            );
        }
        if let Some(provided) = request.params.get("workspaceId").and_then(Value::as_str) {
            if provided != bound_workspace {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "claim belongs to another workspace",
                    false,
                ));
            }
        }
        let base = request
            .params
            .get("baseGeneration")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let policy: Policy = match request.params.get("policy") {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(policy) => policy,
                Err(error) => return usage_error(request, &format!("invalid policy: {error}")),
            },
            None => Policy::default(),
        };
        let Some(provided) = request.params.get("matcherDigest").and_then(Value::as_str) else {
            return usage_error(request, "sync.begin requires matcherDigest");
        };
        if !crate::model::is_digest(provided) {
            return usage_error(request, "matcherDigest must be sha256:<hex>");
        }
        let compiled = match crate::model::matcher_digest_for(&policy.excludes) {
            Ok(digest) => digest,
            Err(error) => return usage_error(request, &error),
        };
        if compiled != provided || compiled != bound_matcher {
            return Action::Reply(rpc::error(
                &request.id,
                "POLICY_MISMATCH",
                &format!("sync.begin matcher {provided} is not the claim matcher {bound_matcher}"),
                false,
            ));
        }
        let policy_digest = match sync::policy_digest(&policy) {
            Ok(digest) => digest,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let desired = request
            .params
            .get("desiredManifestDigest")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let verify_only = request
            .params
            .get("verifyOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(digest) = desired.as_deref() {
            if !crate::model::is_digest(digest) {
                return usage_error(request, "desiredManifestDigest must be sha256:<hex>");
            }
        }
        if let Some(expected) = request
            .params
            .get("baseManifestDigest")
            .and_then(Value::as_str)
        {
            if expected != replica.manifest.digest {
                return Action::Reply(rpc::error_data(
                    &request.id,
                    "MANIFEST_MISMATCH",
                    &format!(
                        "base manifest {expected} is not replica {} manifest {}",
                        replica.id, replica.manifest.digest
                    ),
                    false,
                    json!({
                        "replicaId": replica.id,
                        "expected": expected,
                        "actual": replica.manifest.digest,
                    }),
                ));
            }
        }
        if self.claim_has_active_txn(claim) || self.claim_has_active_job(claim) {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_BUSY",
                "claim still has an active job or transaction",
                true,
            ));
        }
        if base != u64::MAX && base != replica.generation {
            return Action::Reply(rpc::error(
                &request.id,
                "GENERATION_MISMATCH",
                &format!("expected {base} actual {}", replica.generation),
                false,
            ));
        }

        let store_complete = replica.manifest.entries.iter().all(|entry| {
            entry
                .digest
                .as_ref()
                .map(|digest| store::blob_path(&replica.store, digest).exists())
                .unwrap_or(true)
        });
        let compiled_policy = match policy.compile() {
            Ok(policy) => policy,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        // A manifest that still contains a path excluded by the current policy must go through
        // plan/commit so the managed set is filtered; an excluded local file is never adopted.
        let manifest_clean = replica
            .manifest
            .entries
            .iter()
            .all(|entry| !compiled_policy.is_excluded(&entry.path, entry.is_dir()));
        if let Some(digest) = desired.as_deref() {
            if digest == replica.manifest.digest
                // A verify-only caller has no source. Its current, policy-filtered manifest is
                // the desired one even when a state has no policy digest yet.
                && (verify_only || replica.policy_digest.as_deref() == Some(policy_digest.as_str()))
                && (store_complete || verify_only)
                && manifest_clean
            {
                // A no-op is only allowed when no foreign path is waiting for a sweep. Otherwise
                // the transaction path plans and commits the sweep (and can ask for a grant).
                let ownership_clean = match sync::ownership_scan(&replica, &policy) {
                    Ok(scan) => scan.entries.is_empty(),
                    Err(error) => return Action::Reply(sync_error_response(&request.id, error)),
                };
                if ownership_clean {
                    let filtered = match sync::filtered_manifest(&replica, &policy) {
                        Ok(manifest) => manifest,
                        Err(error) => return Action::Reply(error_response(&request.id, &error)),
                    };
                    if let Err(error) =
                        sync::establish_verify_only(&mut replica, &policy, &[], &[], &filtered)
                    {
                        if verify_only && error.code == "BLOB_MISSING" {
                            return Action::Reply(rpc::error(
                                &request.id,
                                "STORE_CORRUPT",
                                "the claimed tree drifted and its store blob is missing; run a full sync once",
                                false,
                            ));
                        }
                        return Action::Reply(sync_error_response(&request.id, error));
                    }
                    if let Some(binding) = self.claims.get_mut(claim) {
                        binding.replica = replica.clone();
                        // This no-op verified the claim, so a later exec verifies instead of
                        // sweeping. It is not a commit: `synced` keeps its own meaning.
                        binding.ever_synced = true;
                    }
                    return Action::Reply(rpc::response(
                        &request.id,
                        json!({
                            "mode": "noop",
                            "generation": replica.generation,
                            "manifestDigest": replica.manifest.digest,
                        }),
                    ));
                }
            }
        }

        let guard = match store::lock_shared(&replica.store) {
            Ok(guard) => guard,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let txn_id = format!("txn-{}", identity_fragment());
        let seeded = desired
            .as_deref()
            .and_then(|digest| store::load_manifest(&replica.store, digest));
        let begun = match seeded {
            Some(manifest) => sync::begin_with_entries(
                &replica,
                policy,
                base,
                &txn_id,
                claim,
                desired.clone(),
                compiled,
                manifest.entries,
            ),
            None => sync::begin_with_entries(
                &replica,
                policy,
                base,
                &txn_id,
                claim,
                None,
                compiled,
                Vec::new(),
            ),
        };
        match begun {
            Ok(record) => {
                let mode = if record.source_manifest.is_some() {
                    "known"
                } else {
                    "entries"
                };
                self.transactions.insert(
                    txn_id.clone(),
                    ActiveTxn {
                        record,
                        replica,
                        _store_guard: Some(guard),
                    },
                );
                Action::Reply(rpc::response(
                    &request.id,
                    json!({"txnId": txn_id, "mode": mode}),
                ))
            }
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn sync_entries(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let entries = match request.params.get("entries") {
            Some(value) => {
                match serde_json::from_value::<Vec<crate::model::Entry>>(value.clone()) {
                    Ok(entries) => entries,
                    Err(error) => {
                        return usage_error(request, &format!("invalid entries: {error}"))
                    }
                }
            }
            None => return usage_error(request, "entries are required"),
        };
        let Some((claim_id, replica)) = self
            .transactions
            .get(txn_id)
            .map(|txn| (txn.record.claim_id.clone(), txn.replica.clone()))
        else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        if request.params.get("leaseId").is_some() {
            return usage_error(request, "leaseId was removed in protocol 1.3");
        }
        if let Some(claim) = request.params.get("claimId").and_then(Value::as_str) {
            if claim != claim_id {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "transaction belongs to another claim",
                    false,
                ));
            }
        }
        let Some(txn) = self.transactions.get_mut(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        match sync::add_entries(&mut txn.record, entries, &replica) {
            Ok(()) => Action::Reply(rpc::response(&request.id, json!({"accepted": true}))),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    /// Read-only planning against a snapshot, including an absent replica.
    /// No root, state directory or journal is created.
    fn sync_preview_begin(&mut self, request: &Request) -> Action {
        if let Err(error) = reject_removed_fields(
            &request.params,
            &["leaseId", "preserve", "deleteManaged", "contract"],
        ) {
            return usage_error(request, &error);
        }
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(root) = request.params.get("root").and_then(Value::as_str) else {
            return usage_error(request, "root is required");
        };
        let replica_id = match request.params.get("replicaId") {
            Some(value) => match value.as_u64() {
                Some(id) => id,
                None => return usage_error(request, "replicaId must be an integer"),
            },
            None => 0,
        };
        let policy: Policy = match request.params.get("policy") {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(policy) => policy,
                Err(error) => return usage_error(request, &format!("invalid policy: {error}")),
            },
            None => Policy::default(),
        };
        let Some(matcher_digest) = request.params.get("matcherDigest").and_then(Value::as_str)
        else {
            return usage_error(request, "sync.previewBegin requires matcherDigest");
        };
        if !crate::model::is_digest(matcher_digest) {
            return usage_error(request, "matcherDigest must be sha256:<hex>");
        }
        let compiled = match crate::model::matcher_digest_for(&policy.excludes) {
            Ok(digest) => digest,
            Err(error) => return usage_error(request, &error),
        };
        if compiled != matcher_digest {
            return Action::Reply(rpc::error(
                &request.id,
                "POLICY_MISMATCH",
                &format!("matcher digest {matcher_digest} does not match the compiled excludes {compiled}"),
                false,
            ));
        }
        let adopt_preview = request
            .params
            .get("adopt")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (replica, state) = if replica_id == 0 {
            let workspace = match workspace::preview_workspace(workspace_id, root, adopt_preview) {
                Ok(workspace) => workspace,
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            };
            if workspace.recovery.is_some() {
                return Action::Reply(rpc::error(
                    &request.id,
                    "RECOVERY_REQUIRED",
                    "workspace has an unfinished transaction; inspect it with tug recover",
                    true,
                ));
            }
            let state = workspace.state_label;
            (workspace.replica0(), state)
        } else {
            match workspace::preview_replica(workspace_id, root, replica_id) {
                Ok(replica) => (replica, "READY"),
                Err(error) => {
                    if let Some(message) = error.strip_prefix("RECOVERY_REQUIRED ") {
                        return Action::Reply(rpc::error_data(
                            &request.id,
                            "RECOVERY_REQUIRED",
                            message,
                            true,
                            json!({"replicaId": replica_id}),
                        ));
                    }
                    return Action::Reply(error_response(&request.id, &error));
                }
            }
        };
        let txn_id = format!("txn-{}", identity_fragment());
        // A preview is read-only. It reports the ownership set and name pairs that fold under the
        // same compiled matcher as a claimed plan.
        let record = TxnRecord {
            schema: sync::SCHEMA,
            root_identity: workspace::current_root_identity(&replica.root),
            txn_id: txn_id.clone(),
            workspace: workspace_id.to_string(),
            base_generation: replica.generation,
            phase: "entries".into(),
            policy,
            matcher_digest: matcher_digest.to_string(),
            claim_id: String::new(),
            replica_id: replica.id,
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
            started_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_millis() as u64)
                .unwrap_or(0),
        };
        let generation = replica.generation;
        let replica_root = replica.root.to_string_lossy().to_string();
        let manifest_digest = replica.manifest.digest.clone();
        self.previews
            .insert(txn_id.clone(), PreviewTxn { record, replica });
        Action::Reply(rpc::response(
            &request.id,
            json!({
                "txnId": txn_id,
                "generation": generation,
                "state": state,
                "root": replica_root,
                "manifestDigest": manifest_digest,
                "replicaId": replica_id,
            }),
        ))
    }

    fn sync_preview_entries(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let entries = match request.params.get("entries") {
            Some(value) => {
                match serde_json::from_value::<Vec<crate::model::Entry>>(value.clone()) {
                    Ok(entries) => entries,
                    Err(error) => {
                        return usage_error(request, &format!("invalid entries: {error}"))
                    }
                }
            }
            None => return usage_error(request, "entries are required"),
        };
        let Some(preview) = self.previews.get_mut(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        match sync::add_entries(&mut preview.record, entries, &preview.replica) {
            Ok(()) => Action::Reply(rpc::response(&request.id, json!({"accepted": true}))),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn sync_preview_plan(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(preview) = self.previews.get_mut(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        let probe = probe::cached_or_exact(&preview.replica.root);
        match sync::compute(&mut preview.record, &preview.replica, &probe) {
            Ok(result) => Action::Reply(rpc::response(
                &request.id,
                json!({
                    "planDigest": result.plan_digest,
                    "changes": result.changes.len(),
                    "needed": result.needed.len(),
                    "foreign": result.ownership.len(),
                    "ownershipRequired": result.ownership_required,
                    "foreignDigest": result.ownership_digest,
                    "transitions": result.transitions.len(),
                    "metrics": result.metrics,
                }),
            )),
            Err(error) => Action::Reply(sync_error_response(&request.id, error)),
        }
    }

    fn sync_preview_page(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(kind) = request.params.get("kind").and_then(Value::as_str) else {
            return usage_error(request, "kind is required");
        };
        let offset = request
            .params
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let limit = request
            .params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5000)
            .min(5000) as usize;
        let Some(preview) = self.previews.get(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        let (items, total) = match kind {
            "changes" => (
                preview
                    .record
                    .changes
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|change| json!({"action": change.action, "path": change.path}))
                    .collect::<Vec<_>>(),
                preview.record.changes.len(),
            ),
            "needed" => (
                preview
                    .record
                    .needed
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|digest| json!(digest))
                    .collect::<Vec<_>>(),
                preview.record.needed.len(),
            ),
            "foreign" => (
                preview
                    .record
                    .ownership
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|entry| {
                        json!({"path": entry.path, "type": entry.identity.kind, "action": entry.action})
                    })
                    .collect::<Vec<_>>(),
                preview.record.ownership.len(),
            ),
            "exposed" => (
                preview
                    .record
                    .exposed
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|entry| json!({"path": entry.path, "type": entry.kind}))
                    .collect::<Vec<_>>(),
                preview.record.exposed.len(),
            ),
            _ => return usage_error(request, "kind must be changes, needed, foreign or exposed"),
        };
        Action::Reply(rpc::response(
            &request.id,
            json!({"items": items, "total": total, "offset": offset}),
        ))
    }

    fn sync_preview_end(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        self.previews.remove(txn_id);
        Action::Reply(rpc::response(&request.id, json!({"ok": true})))
    }

    fn sync_plan(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some((claim_id, replica)) = self
            .transactions
            .get(txn_id)
            .map(|txn| (txn.record.claim_id.clone(), txn.replica.clone()))
        else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        if request.params.get("leaseId").is_some() {
            return usage_error(request, "leaseId was removed in protocol 1.3");
        }
        if let Some(claim) = request.params.get("claimId").and_then(Value::as_str) {
            if claim != claim_id {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "transaction belongs to another claim",
                    false,
                ));
            }
        }
        let Some(txn) = self.transactions.get_mut(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        match sync::plan(&mut txn.record, &replica) {
            Ok(result) => {
                // Plan lists can exceed a control frame; they are paged via sync.planPage.
                let response = json!({
                    "planDigest": result.plan_digest,
                    "changes": result.changes.len(),
                    "needed": result.needed.len(),
                    "foreign": result.ownership.len(),
                    "ownershipRequired": result.ownership_required,
                    "foreignDigest": result.ownership_digest,
                    "transitions": result.transitions.len(),
                    "metrics": result.metrics,
                });
                Action::Reply(rpc::response(&request.id, response))
            }
            Err(error) => Action::Reply(sync_error_response(&request.id, error)),
        }
    }

    fn sync_plan_page(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(kind) = request.params.get("kind").and_then(Value::as_str) else {
            return usage_error(request, "kind is required");
        };
        let offset = request
            .params
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let limit = request
            .params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5000)
            .min(5000) as usize;
        let Some(record) = self.transactions.get(txn_id).map(|txn| &txn.record) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        let (items, total) = match kind {
            "changes" => (
                record
                    .changes
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|change| json!({"action": change.action, "path": change.path}))
                    .collect::<Vec<_>>(),
                record.changes.len(),
            ),
            "needed" => (
                record
                    .needed
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|digest| json!(digest))
                    .collect::<Vec<_>>(),
                record.needed.len(),
            ),
            "foreign" => (
                record
                    .ownership
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|entry| {
                        json!({"path": entry.path, "type": entry.identity.kind, "action": entry.action})
                    })
                    .collect::<Vec<_>>(),
                record.ownership.len(),
            ),
            "exposed" => (
                record
                    .exposed
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|entry| json!({"path": entry.path, "type": entry.kind}))
                    .collect::<Vec<_>>(),
                record.exposed.len(),
            ),
            _ => {
                return usage_error(request, "kind must be changes, needed, foreign or exposed")
            }
        };
        Action::Reply(rpc::response(
            &request.id,
            json!({"items": items, "more": offset + items.len() < total}),
        ))
    }

    fn blob_put(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(digest) = request.params.get("digest").and_then(Value::as_str) else {
            return usage_error(request, "digest is required");
        };
        if !crate::model::is_digest(digest) {
            return usage_error(request, "digest must be sha256:<hex>");
        }
        let size = request
            .params
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let Some((claim_id, replica)) = self
            .transactions
            .get(txn_id)
            .map(|txn| (txn.record.claim_id.clone(), txn.replica.clone()))
        else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        if request.params.get("leaseId").is_some() {
            return usage_error(request, "leaseId was removed in protocol 1.3");
        }
        if let Some(claim) = request.params.get("claimId").and_then(Value::as_str) {
            if claim != claim_id {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "transaction belongs to another claim",
                    false,
                ));
            }
        }
        let directory = sync::blob_dir(&replica);
        if let Err(error) = fs::create_dir_all(&directory) {
            return Action::Reply(rpc::error(
                &request.id,
                "INTERNAL",
                &error.to_string(),
                false,
            ));
        }
        let stream = self.next_stream;
        self.next_stream += 1;
        let temporary = directory.join(format!(".upload-{stream}-{}", std::process::id()));
        let file = match OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) => {
                return Action::Reply(rpc::error(
                    &request.id,
                    "INTERNAL",
                    &error.to_string(),
                    false,
                ))
            }
        };
        let target = sync::blob_path(&replica, digest);
        self.uploads.insert(
            stream,
            Upload {
                kind: UploadKind::SyncBlob {
                    txn_id: txn_id.to_string(),
                },
                digest: digest.to_string(),
                size,
                received: 0,
                next_seq: 0,
                hasher: Sha256::new(),
                temporary,
                target,
                file,
                overwrite: true,
                result_path: String::new(),
                _scratch_lock: None,
                _claim_lock: None,
            },
        );
        Action::Reply(rpc::response(&request.id, json!({"streamId": stream})))
    }

    fn transfer_put(&mut self, request: &Request) -> Action {
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(path) = request.params.get("path").and_then(Value::as_str) else {
            return usage_error(request, "path is required");
        };
        let Some(digest) = request.params.get("digest").and_then(Value::as_str) else {
            return usage_error(request, "digest is required");
        };
        if !crate::model::is_digest(digest) {
            return usage_error(request, "digest must be sha256:<hex>");
        }
        let size = request
            .params
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let overwrite = request
            .params
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(workspace) = self.registry.get(workspace_id) else {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNKNOWN",
                workspace_id,
                false,
            ));
        };
        let scratch = match self.live_registration(workspace) {
            Ok(registration) => registration == LiveRegistration::Scratch,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let mut claim_lock = None;
        let scratch_lock = if scratch {
            match workspace::acquire_scratch_shared(&workspace.state) {
                Ok(lock) => {
                    let _ = workspace::touch_scratch(&workspace.state, unix_ms());
                    Some(lock)
                }
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            // A managed upload writes replica 0's root. A shared claim keeps a sync, exec or
            // recovery out and is refused while one of them holds the replica.
            match workspace::acquire_claim_shared(&workspace::claim_lock_path(&workspace.state, 0))
            {
                Ok(Some(lock)) => {
                    claim_lock = Some(lock);
                    None
                }
                Ok(None) => return replica_claimed(request, 0),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        };
        let target = match workspace::safe_join(&workspace.root, path, true) {
            Ok(path) => path,
            Err(error) => {
                return Action::Reply(rpc::error(&request.id, "PATH_UNSAFE", &error, false))
            }
        };
        if target.exists() && !overwrite {
            return Action::Reply(rpc::error(&request.id, "DEST_EXISTS", path, false));
        }
        let parent = match target.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Action::Reply(rpc::error(&request.id, "PATH_UNSAFE", path, false)),
        };
        let stream = self.next_stream;
        self.next_stream += 1;
        let temporary = parent.join(format!(".tug-upload-{stream}-{}", std::process::id()));
        let file = match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) => {
                return Action::Reply(rpc::error(
                    &request.id,
                    "INTERNAL",
                    &error.to_string(),
                    false,
                ))
            }
        };
        self.uploads.insert(
            stream,
            Upload {
                kind: UploadKind::Transfer,
                digest: digest.to_string(),
                size,
                received: 0,
                next_seq: 0,
                hasher: Sha256::new(),
                temporary,
                target,
                file,
                overwrite,
                result_path: path.to_string(),
                _scratch_lock: scratch_lock,
                _claim_lock: claim_lock,
            },
        );
        Action::Reply(rpc::response(&request.id, json!({"streamId": stream})))
    }

    fn transfer_get(&mut self, request: &Request) -> Action {
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(path) = request.params.get("path").and_then(Value::as_str) else {
            return usage_error(request, "path is required");
        };
        let Some(workspace) = self.registry.get(workspace_id) else {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNKNOWN",
                workspace_id,
                false,
            ));
        };
        let replica_id = request
            .params
            .get("replicaId")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let scratch = match self.live_registration(workspace) {
            Ok(registration) => registration == LiveRegistration::Scratch,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let scratch_guard = if scratch {
            match workspace::acquire_scratch_shared(&workspace.state) {
                Ok(lock) => {
                    let _ = workspace::touch_scratch(&workspace.state, unix_ms());
                    Some(lock)
                }
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            None
        };
        let root = match self.replica_root(workspace, replica_id) {
            Ok(root) => root,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let claim_guard = if scratch {
            None
        } else {
            // Hold the replica's shared claim until the producer has spooled the file. A sync or
            // exec that holds the exclusive claim makes this read `WORKSPACE_BUSY`.
            match workspace::acquire_claim_shared(&workspace::claim_lock_path(
                &workspace.state,
                replica_id,
            )) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => return replica_claimed(request, replica_id),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        };
        let target = match workspace::safe_join(&root, path, false) {
            Ok(path) => path,
            Err(error) => {
                return Action::Reply(rpc::error(&request.id, "PATH_UNSAFE", &error, false))
            }
        };
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(_) => return Action::Reply(rpc::error(&request.id, "NOT_FOUND", path, false)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Action::Reply(rpc::error(
                &request.id,
                "PATH_UNSAFE",
                "not a regular file",
                false,
            ));
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
        {
            Ok(file) => file,
            Err(error) => {
                return Action::Reply(rpc::error(
                    &request.id,
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        "PATH_UNSAFE"
                    } else {
                        "INTERNAL"
                    },
                    &error.to_string(),
                    false,
                ))
            }
        };
        let mut reader = BufReader::new(file);
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut chunk = [0u8; 65536];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    hasher.update(&chunk[..count]);
                    total += count as u64;
                }
                Err(error) => {
                    return Action::Reply(rpc::error(
                        &request.id,
                        "INTERNAL",
                        &error.to_string(),
                        false,
                    ))
                }
            }
        }
        let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
        let mut file = reader.into_inner();
        if let Err(error) = file.seek(SeekFrom::Start(0)) {
            return Action::Reply(rpc::error(
                &request.id,
                "INTERNAL",
                &error.to_string(),
                false,
            ));
        }
        let stream = self.next_stream;
        self.next_stream += 1;
        let buffer = Buffer::new();
        self.out_streams.insert(
            stream,
            OutStream {
                buffer: buffer.clone(),
                credit: 0,
                seq: 0,
            },
        );
        thread::spawn(move || {
            // Hold the shared scratch/claim lock until the file is fully spooled; the reply has
            // already been sent, but the producer is still reading from the root. The lock ends
            // with spooling, not when the consumer drains the stream.
            let _scratch_guard = scratch_guard;
            let _claim_guard = claim_guard;
            let mut reader = BufReader::new(file);
            let mut chunk = [0u8; 65536];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => buffer.push(&chunk[..count]),
                    Err(_) => break,
                }
            }
            buffer.end();
        });
        Action::Reply(rpc::response(
            &request.id,
            json!({"streamId": stream, "size": total, "digest": digest, "path": path}),
        ))
    }

    fn stream_end(&mut self, request: &Request) -> Action {
        let Some(stream) = request.params.get("streamId").and_then(Value::as_u64) else {
            return usage_error(request, "streamId is required");
        };
        let Some(upload) = self.uploads.remove(&(stream as u32)) else {
            return Action::Reply(rpc::error(
                &request.id,
                "OPERATION_UNKNOWN",
                "stream",
                false,
            ));
        };
        let digest = format!("sha256:{}", hex::encode(upload.hasher.finalize()));
        if upload.received != upload.size {
            let _ = fs::remove_file(&upload.temporary);
            return Action::Reply(rpc::error(
                &request.id,
                "BLOB_CORRUPT",
                &format!("size {} is not {}", upload.received, upload.size),
                false,
            ));
        }
        if digest != upload.digest {
            let _ = fs::remove_file(&upload.temporary);
            return Action::Reply(rpc::error(&request.id, "BLOB_CORRUPT", &digest, false));
        }
        if let Err(error) = upload.file.sync_all() {
            let _ = fs::remove_file(&upload.temporary);
            return Action::Reply(rpc::error(
                &request.id,
                "INTERNAL",
                &error.to_string(),
                false,
            ));
        }
        drop(upload.file);
        match upload.kind {
            UploadKind::SyncBlob { txn_id } => {
                let created = !upload.target.exists();
                if let Err(error) = fs::rename(&upload.temporary, &upload.target) {
                    return Action::Reply(rpc::error(
                        &request.id,
                        "INTERNAL",
                        &error.to_string(),
                        false,
                    ));
                }
                if let Some(parent) = upload.target.parent() {
                    if let Ok(directory) = File::open(parent) {
                        let _ = directory.sync_all();
                    }
                }
                if created {
                    if let Some(txn) = self.transactions.get_mut(&txn_id) {
                        txn.record.store_bytes_added =
                            txn.record.store_bytes_added.saturating_add(upload.size);
                        txn.record.blobs_added = txn.record.blobs_added.saturating_add(1);
                    }
                }
                Action::Reply(rpc::response(
                    &request.id,
                    json!({"digest": digest, "txnId": txn_id}),
                ))
            }
            UploadKind::Transfer => {
                if !upload.overwrite && upload.target.exists() {
                    let _ = fs::remove_file(&upload.temporary);
                    return Action::Reply(rpc::error(
                        &request.id,
                        "DEST_EXISTS",
                        upload.result_path.as_str(),
                        false,
                    ));
                }
                if upload.overwrite {
                    if let Err(error) = fs::rename(&upload.temporary, &upload.target) {
                        return Action::Reply(rpc::error(
                            &request.id,
                            "INTERNAL",
                            &error.to_string(),
                            false,
                        ));
                    }
                } else {
                    // hard_link is the atomic no-clobber publish. The temporary
                    // file is in the target directory, so both names share a
                    // filesystem and the link cannot cross a device boundary.
                    if let Err(error) = fs::hard_link(&upload.temporary, &upload.target) {
                        let _ = fs::remove_file(&upload.temporary);
                        let code = if error.kind() == io::ErrorKind::AlreadyExists {
                            "DEST_EXISTS"
                        } else {
                            "INTERNAL"
                        };
                        return Action::Reply(rpc::error(
                            &request.id,
                            code,
                            &error.to_string(),
                            false,
                        ));
                    }
                    let _ = fs::remove_file(&upload.temporary);
                }
                Action::Reply(rpc::response(
                    &request.id,
                    json!({
                        "digest": digest,
                        "size": upload.size,
                        "path": upload.result_path,
                    }),
                ))
            }
        }
    }

    fn sync_commit(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        if request.params.get("leaseId").is_some() {
            return usage_error(request, "leaseId was removed in protocol 1.3");
        }
        let Some(claim) = request.params.get("claimId").and_then(Value::as_str) else {
            return usage_error(request, "claimId is required");
        };
        let Some(plan_digest) = request.params.get("planDigest").and_then(Value::as_str) else {
            return usage_error(request, "planDigest is required");
        };
        let Some(binding) = self.active_claim(claim) else {
            return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
        };
        if binding.kind != ClaimKind::Replica {
            return usage_error(request, "a recovery lock cannot commit a transaction");
        }
        let Some(txn) = self.transactions.get(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        let owner = txn.record.claim_id.clone();
        if owner != claim {
            return Action::Reply(rpc::error(
                &request.id,
                "LEASE_MISMATCH",
                "transaction belongs to another claim",
                false,
            ));
        }
        let grant: Option<sync::GrantRequest> = match request.params.get("ownership") {
            None => None,
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(grant) => Some(grant),
                Err(error) => {
                    return usage_error(request, &format!("invalid ownership grant: {error}"))
                }
            },
        };
        let Some(mut txn) = self.transactions.remove(txn_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
        };
        match sync::commit(
            &mut txn.record,
            &mut txn.replica,
            plan_digest,
            grant.as_ref(),
        ) {
            Ok((generation, manifest_digest, sweep_skipped)) => {
                let desired_bytes: u64 = txn
                    .record
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == "file")
                    .map(|entry| entry.size)
                    .sum();
                pool::record_growth(
                    &workspace::workspace_state_dir(&txn.replica.state),
                    pool::GrowthRun {
                        at: unix_ms(),
                        replica_id: txn.replica.id,
                        generation,
                        store_bytes_added: txn.record.store_bytes_added,
                        blobs_added: txn.record.blobs_added,
                        desired_bytes,
                    },
                );
                if let Some(binding) = self.claims.get_mut(claim) {
                    binding.replica = txn.replica.clone();
                    binding.synced = true;
                    binding.ever_synced = true;
                }
                if txn.replica.id == 0 {
                    if let Some(entry) = self.registry.get_mut(&txn.record.workspace) {
                        entry.generation = generation;
                        entry.manifest = txn.replica.manifest.clone();
                        entry.policy_digest = txn.replica.policy_digest.clone();
                        entry.origin = txn.replica.origin;
                        entry.ownership = txn.replica.ownership.clone();
                        entry.policy = txn.replica.policy.clone();
                        entry.root_identity = txn.replica.root_identity;
                        entry.recovery = None;
                        entry.state_label = "READY";
                    }
                }
                Action::Reply(rpc::response(
                    &request.id,
                    json!({
                        "generation": generation,
                        "manifestDigest": manifest_digest,
                        "sweepSkipped": sweep_skipped,
                    }),
                ))
            }
            Err(error) => {
                self.transactions.insert(txn_id.to_string(), txn);
                Action::Reply(sync_error_response(&request.id, error))
            }
        }
    }

    fn sync_recover(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(claim) = request
            .params
            .get("claimId")
            .or_else(|| request.params.get("leaseId"))
            .and_then(Value::as_str)
        else {
            return usage_error(request, "claimId or leaseId is required");
        };
        let Some((workspace_id, replica, kind, recovery_txn)) =
            self.claims.get(claim).map(|binding| {
                (
                    binding.workspace_id.clone(),
                    binding.replica.clone(),
                    binding.kind,
                    binding.recovery_txn.clone(),
                )
            })
        else {
            return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
        };
        let in_memory = self.transactions.contains_key(txn_id);
        if in_memory {
            let owner = self
                .transactions
                .get(txn_id)
                .map(|txn| txn.record.claim_id.clone())
                .unwrap_or_default();
            if kind == ClaimKind::Recovery || owner != claim {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "transaction belongs to another claim",
                    false,
                ));
            }
        } else if kind == ClaimKind::Recovery && recovery_txn.as_deref() != Some(txn_id) {
            return Action::Reply(rpc::error(
                &request.id,
                "RECOVERY_REQUIRED",
                "an orphan journal needs a recovery lock bound to its txnId",
                true,
            ));
        }
        let mut replica = replica;
        let (mut record, guard) = if in_memory {
            let Some(txn) = self.transactions.remove(txn_id) else {
                return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
            };
            (txn.record, txn._store_guard)
        } else {
            let record = match workspace::read_journal(&replica.state) {
                Ok(Some(value)) => {
                    if let Err(error) = workspace::ensure_journal_schema(&value) {
                        return Action::Reply(error_response(&request.id, &error));
                    }
                    match serde_json::from_value::<TxnRecord>(value) {
                        Ok(record) => record,
                        Err(error) => {
                            return Action::Reply(rpc::error(
                                &request.id,
                                "INTERNAL",
                                &error.to_string(),
                                false,
                            ))
                        }
                    }
                }
                _ => {
                    return Action::Reply(rpc::error(
                        &request.id,
                        "OPERATION_UNKNOWN",
                        txn_id,
                        false,
                    ))
                }
            };
            if record.txn_id != txn_id {
                return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", txn_id, false));
            }
            (record, None)
        };
        match sync::resume(&mut record, &mut replica) {
            Ok((generation, manifest_digest, sweep_skipped)) => {
                if let Some(binding) = self.claims.get_mut(claim) {
                    binding.replica = replica.clone();
                    binding.synced = true;
                    binding.ever_synced = true;
                }
                if replica.id == 0 {
                    if let Some(entry) = self.registry.get_mut(&workspace_id) {
                        entry.generation = generation;
                        entry.manifest = replica.manifest.clone();
                        entry.policy_digest = replica.policy_digest.clone();
                        entry.origin = replica.origin;
                        entry.ownership = replica.ownership.clone();
                        entry.policy = replica.policy.clone();
                        entry.root_identity = replica.root_identity;
                        entry.recovery = None;
                        entry.state_label = "READY";
                    }
                }
                drop(guard);
                Action::Reply(rpc::response(
                    &request.id,
                    json!({
                        "generation": generation,
                        "manifestDigest": manifest_digest,
                        "sweepSkipped": sweep_skipped,
                    }),
                ))
            }
            Err(error) => {
                if in_memory {
                    // The retry may come from a recovery lock that is not the original claim.
                    record.claim_id = claim.to_string();
                    self.transactions.insert(
                        txn_id.to_string(),
                        ActiveTxn {
                            record,
                            replica,
                            _store_guard: guard,
                        },
                    );
                }
                Action::Reply(sync_error_response(&request.id, error))
            }
        }
    }

    fn sync_abort(&mut self, request: &Request) -> Action {
        let Some(txn_id) = request.params.get("txnId").and_then(Value::as_str) else {
            return usage_error(request, "txnId is required");
        };
        let Some(claim) = request
            .params
            .get("claimId")
            .or_else(|| request.params.get("leaseId"))
            .and_then(Value::as_str)
        else {
            return usage_error(request, "claimId or leaseId is required");
        };
        let Some((workspace_id, replica, kind, recovery_txn)) =
            self.claims.get(claim).map(|binding| {
                (
                    binding.workspace_id.clone(),
                    binding.replica.clone(),
                    binding.kind,
                    binding.recovery_txn.clone(),
                )
            })
        else {
            return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
        };
        if let Some(txn) = self.transactions.get(txn_id) {
            let owner = txn.record.claim_id.clone();
            if kind == ClaimKind::Recovery || owner != claim {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "transaction belongs to another claim",
                    false,
                ));
            }
        } else if kind == ClaimKind::Recovery && recovery_txn.as_deref() != Some(txn_id) {
            return Action::Reply(rpc::error(
                &request.id,
                "RECOVERY_REQUIRED",
                "an orphan journal needs a recovery lock bound to its txnId",
                true,
            ));
        }
        if !self.transactions.contains_key(txn_id) {
            // An orphan journal can only be aborted when the request names its transaction.
            match workspace::read_journal(&replica.state) {
                Ok(Some(value)) if value.get("txnId").and_then(Value::as_str) == Some(txn_id) => {}
                Ok(_) => {
                    return Action::Reply(rpc::error(
                        &request.id,
                        "OPERATION_UNKNOWN",
                        txn_id,
                        false,
                    ))
                }
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        }
        match sync::abort(&replica.state) {
            Ok(()) => {
                self.transactions.remove(txn_id);
                if let Some(binding) = self.claims.get_mut(claim) {
                    binding.synced = false;
                }
                if replica.id == 0 {
                    if let Some(entry) = self.registry.get_mut(&workspace_id) {
                        entry.recovery = None;
                        entry.state_label = "READY";
                    }
                }
                Action::Reply(rpc::response(&request.id, json!({"ok": true})))
            }
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn sync_inspect(&mut self, request: &Request) -> Action {
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let root = request.params.get("root").and_then(Value::as_str);
        let workspace = if let Some(workspace) = self.registry.get(workspace_id) {
            Some(workspace.clone())
        } else if let Some(root) = root {
            match workspace::preview_workspace(workspace_id, root, false) {
                Ok(workspace) => Some(workspace),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            None
        };
        let Some(mut workspace) = workspace else {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNKNOWN",
                workspace_id,
                false,
            ));
        };
        let _state_lock = match workspace::registry_lock() {
            Ok(lock) => lock,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        if workspace.state.join("state.json").exists() {
            if let Err(error) = workspace::reload_workspace_unlocked(&mut workspace) {
                return Action::Reply(error_response(&request.id, &error));
            }
        }
        if let Some(txn) = self
            .transactions
            .values()
            .find(|txn| txn.record.workspace == workspace_id && txn.replica.id == 0)
        {
            return Action::Reply(rpc::response(
                &request.id,
                json!({
                    "state": "SYNCING",
                    "txnId": txn.record.txn_id,
                    "phase": txn.record.phase,
                    "planDigest": txn.record.plan_digest,
                    "startedAt": txn.record.started_at,
                }),
            ));
        }
        let held = !workspace::claim_is_free(&workspace.state.join("lease.lock"));
        match sync::inspect(&workspace.state) {
            Ok(Some(record)) => Action::Reply(rpc::response(
                &request.id,
                json!({
                    "state": if held { "SYNCING" } else { "RECOVERY" },
                    "txnId": record.txn_id,
                    "phase": record.phase,
                    "planDigest": record.plan_digest,
                    "startedAt": record.started_at,
                }),
            )),
            Ok(None) => Action::Reply(rpc::response(
                &request.id,
                json!({"state": "READY", "generation": workspace.generation}),
            )),
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    /// Feed one DATA frame. Returns a control response when the frame was invalid.
    pub fn handle_data(&mut self, payload: &[u8]) -> Option<String> {
        if payload.len() < 12 {
            return Some(rpc::error(
                &Value::Null,
                "INVALID_FRAME",
                "data frame too short",
                false,
            ));
        }
        let stream = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let seq = u64::from_be_bytes(payload[4..12].try_into().ok()?);
        let bytes = &payload[12..];
        let Some(upload) = self.uploads.get_mut(&stream) else {
            return Some(rpc::error(
                &Value::Null,
                "INVALID_FRAME",
                "unknown stream",
                false,
            ));
        };
        if seq != upload.next_seq {
            return Some(rpc::error(
                &Value::Null,
                "INVALID_FRAME",
                "sequence gap",
                false,
            ));
        }
        if upload.received + bytes.len() as u64 > upload.size {
            return Some(rpc::error(
                &Value::Null,
                "BLOB_CORRUPT",
                "more bytes than declared",
                false,
            ));
        }
        if let Err(error) = upload.file.write_all(bytes) {
            return Some(rpc::error(
                &Value::Null,
                "INTERNAL",
                &error.to_string(),
                false,
            ));
        }
        upload.hasher.update(bytes);
        upload.received += bytes.len() as u64;
        upload.next_seq += 1;
        None
    }
}

impl Session {
    fn stream_credit(&mut self, request: &Request) -> Action {
        let Some(stream) = request.params.get("streamId").and_then(Value::as_u64) else {
            return usage_error(request, "streamId is required");
        };
        let Some(bytes) = request.params.get("bytes").and_then(Value::as_u64) else {
            return usage_error(request, "bytes is required");
        };
        match self.out_streams.get_mut(&(stream as u32)) {
            Some(entry) => {
                entry.credit = entry.credit.saturating_add(bytes);
                Action::Reply(rpc::response(&request.id, json!({"ok": true})))
            }
            None => Action::Reply(rpc::error(
                &request.id,
                "OPERATION_UNKNOWN",
                "stream",
                false,
            )),
        }
    }

    fn exec_start(&mut self, request: &Request) -> Action {
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        if let Err(error) = reject_removed_fields(
            &request.params,
            &["leaseId", "preserve", "deleteManaged", "contract"],
        ) {
            return usage_error(request, &error);
        }
        let explicit_claim = request.params.get("claimId").and_then(Value::as_str);
        let Some(workspace) = self.registry.get(workspace_id).cloned() else {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNKNOWN",
                workspace_id,
                false,
            ));
        };
        let (claim_id, mut replica) = if let Some(claim) = explicit_claim {
            let Some(binding) = self.claims.get(claim) else {
                return Action::Reply(rpc::error(&request.id, "LEASE_UNKNOWN", claim, false));
            };
            if binding.workspace_id != workspace_id {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_MISMATCH",
                    "claim belongs to another workspace",
                    false,
                ));
            }
            if binding.kind != ClaimKind::Replica {
                return usage_error(request, "a recovery lock cannot start a job");
            }
            (claim.to_string(), binding.replica.clone())
        } else {
            // Scratch and other unmanaged roots have no apply and therefore no claim. A managed
            // workspace always requires one. A missing state.json is not proof of scratch: the
            // entry must still be registered, or a removed workspace would run claim-less.
            if workspace.state.join("state.json").exists() {
                return Action::Reply(rpc::error(
                    &request.id,
                    "LEASE_UNKNOWN",
                    "a claimId is required for a managed workspace",
                    false,
                ));
            }
            if !workspace.state.join("scratch.json").exists() {
                return Action::Reply(rpc::error(
                    &request.id,
                    "WORKSPACE_UNMANAGED",
                    "workspace has no registered scratch entry",
                    false,
                ));
            }
            match self.live_registration(&workspace) {
                Ok(LiveRegistration::Scratch) => {}
                Ok(LiveRegistration::Managed) => {
                    return Action::Reply(rpc::error(
                        &request.id,
                        "LEASE_UNKNOWN",
                        "a claimId is required for a managed workspace",
                        false,
                    ))
                }
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
            (
                String::new(),
                Replica {
                    workspace_id: workspace.id.clone(),
                    id: 0,
                    root: workspace.root.clone(),
                    state: workspace.state.clone(),
                    store: workspace.state.clone(),
                    generation: workspace.generation,
                    manifest: workspace.manifest.clone(),
                    policy_digest: None,
                    origin: workspace::Origin::Adopted,
                    ownership: None,
                    policy: None,
                    root_identity: workspace::current_root_identity(&workspace.root),
                },
            )
        };
        // A claim-less exec is scratch only. Hold a shared scratch lock for the job's lifetime so
        // a remove or TTL sweep cannot take the root away underneath it.
        let scratch_lock = if claim_id.is_empty() {
            match workspace::acquire_scratch_shared(&workspace.state) {
                Ok(lock) => {
                    let _ = workspace::touch_scratch(&workspace.state, unix_ms());
                    Some(lock)
                }
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            None
        };
        // A root replaced after a sync is still replaced. Check on every start, not only when the
        // claim verify path runs.
        if let Err(error) = sync::check_root_identity(&replica) {
            return Action::Reply(sync_error_response(&request.id, error));
        }
        // A root with no recorded identity (scratch, or a legacy state) still must exist and be a
        // directory before a command starts. Refuse as ROOT_MISMATCH, never as an INTERNAL spawn
        // error; nothing has been written at this point.
        if !fs::metadata(&replica.root)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false)
        {
            return Action::Reply(rpc::error_data(
                &request.id,
                "ROOT_MISMATCH",
                &format!(
                    "the workspace root {} is missing or not a readable directory",
                    replica.root.display()
                ),
                false,
                json!({
                    "replicaId": replica.id,
                    "root": replica.root.to_string_lossy(),
                }),
            ));
        }
        let Some(argv) = request.params.get("argv").and_then(Value::as_array) else {
            return usage_error(request, "argv is required");
        };
        let argv: Vec<String> = argv
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
        if argv.is_empty() {
            return usage_error(request, "argv must not be empty");
        }
        let expected = request
            .params
            .get("expectedGeneration")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let expected_manifest = request
            .params
            .get("expectedManifestDigest")
            .and_then(Value::as_str);
        let cwd = request
            .params
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let timeout_ms = request.params.get("timeoutMs").and_then(Value::as_u64);
        let mut env = Vec::new();
        if let Some(value) = request.params.get("env") {
            if let Some(object) = value.as_object() {
                for (key, value) in object {
                    if let Some(value) = value.as_str() {
                        env.push((key.clone(), value.to_string()));
                    }
                }
            }
        }
        if !claim_id.is_empty()
            && (self.claim_has_active_txn(&claim_id) || self.claim_has_active_job(&claim_id))
        {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_BUSY",
                "claim still has an active transaction or job",
                true,
            ));
        }
        let mut repaired = 0usize;
        let mut sweep_skipped: Vec<sync::SweepSkip> = Vec::new();
        if !claim_id.is_empty() {
            let held_journal = {
                let _lock = match workspace::registry_lock() {
                    Ok(lock) => lock,
                    Err(error) => return Action::Reply(error_response(&request.id, &error)),
                };
                workspace::journal_exists(&replica.state)
            };
            if held_journal {
                return Action::Reply(rpc::error(
                    &request.id,
                    "RECOVERY_REQUIRED",
                    "replica has an unfinished transaction",
                    true,
                ));
            }
            if let Some(expected) = expected_manifest {
                if expected != replica.manifest.digest {
                    return Action::Reply(rpc::error_data(
                        &request.id,
                        "MANIFEST_MISMATCH",
                        &format!(
                            "expected manifest {expected} but replica {} has {}",
                            replica.id, replica.manifest.digest
                        ),
                        false,
                        json!({
                            "replicaId": replica.id,
                            "expected": expected,
                            "actual": replica.manifest.digest,
                        }),
                    ));
                }
            }
            if expected != u64::MAX && replica.generation != expected {
                return Action::Reply(rpc::error_data(
                    &request.id,
                    "GENERATION_MISMATCH",
                    &format!("expected {expected} actual {}", replica.generation),
                    false,
                    json!({"replicaId": replica.id, "expected": expected, "actual": replica.generation}),
                ));
            }
            let (synced, ever_synced, claim_policy) = self
                .claims
                .get(&claim_id)
                .map(|binding| (binding.synced, binding.ever_synced, binding.policy.clone()))
                .unwrap_or((false, false, Policy::default()));
            if !synced {
                if !ever_synced {
                    match sync::establish_for_exec(&mut replica, &claim_policy) {
                        Ok(outcome) => {
                            repaired = outcome.repaired;
                            sweep_skipped = outcome.skipped;
                        }
                        Err(error) => {
                            return Action::Reply(sync_error_response(&request.id, error))
                        }
                    }
                    if let Some(binding) = self.claims.get_mut(&claim_id) {
                        // The invariant now holds; a later exec must verify only.
                        binding.ever_synced = true;
                        binding.synced = true;
                    }
                } else {
                    // Keep a previous command's output: verify and repair only, and never touch a
                    // path the claim excludes.
                    let filtered = match sync::filtered_manifest(&replica, &claim_policy) {
                        Ok(manifest) => manifest,
                        Err(error) => return Action::Reply(error_response(&request.id, &error)),
                    };
                    repaired = match sync::verify_and_repair_filtered(&mut replica, &filtered) {
                        Ok(repaired) => repaired,
                        Err(error) => {
                            return Action::Reply(sync_error_response(&request.id, error))
                        }
                    };
                }
            }
        }
        if let Some(value) = cwd.as_deref() {
            if let Err(error) = workspace::safe_directory(&replica.root, value) {
                return Action::Reply(rpc::error(&request.id, "PATH_UNSAFE", &error, false));
            }
        }
        let job_id = format!("job-{}", identity_fragment());
        let stdout_stream = self.next_stream;
        let stderr_stream = stdout_stream + 1;
        self.next_stream += 2;
        let spawn_request = exec::SpawnRequest {
            job_id: job_id.clone(),
            workspace: workspace.id.clone(),
            workspace_root: replica.root.clone(),
            argv,
            cwd,
            env,
            timeout_ms,
            state_dir: Some(replica.state.clone()),
            managed: !claim_id.is_empty(),
        };
        match exec::spawn(spawn_request) {
            Ok(job) => {
                self.out_streams.insert(
                    stdout_stream,
                    OutStream {
                        buffer: job.stdout.clone(),
                        credit: 0,
                        seq: 0,
                    },
                );
                self.out_streams.insert(
                    stderr_stream,
                    OutStream {
                        buffer: job.stderr.clone(),
                        credit: 0,
                        seq: 0,
                    },
                );
                let record = job.status();
                let _ = exec::persist(&replica.state, &record);
                if let Some(lock) = scratch_lock {
                    self.scratch_locks.insert(job_id.clone(), lock);
                }
                self.jobs.insert(job_id.clone(), Arc::new(job));
                if !claim_id.is_empty() {
                    self.job_claims.insert(job_id.clone(), claim_id.clone());
                    if let Some(binding) = self.claims.get_mut(&claim_id) {
                        binding.replica = replica.clone();
                        // A command may mutate the replica; the next exec/no-op sync verifies.
                        binding.synced = false;
                    }
                }
                let mut response = json!({
                    "jobId": job_id,
                    "state": record.state,
                    "stdoutStream": stdout_stream,
                    "stderrStream": stderr_stream,
                    "replicaId": replica.id,
                    "repaired": repaired,
                });
                if !sweep_skipped.is_empty() {
                    response["sweepSkipped"] = json!(sweep_skipped);
                }
                Action::Reply(rpc::response(&request.id, response))
            }
            Err(error) => Action::Reply(error_response(&request.id, &error)),
        }
    }

    fn exec_status(&mut self, request: &Request) -> Action {
        let Some(job_id) = request.params.get("jobId").and_then(Value::as_str) else {
            return usage_error(request, "jobId is required");
        };
        let Some(job) = self.jobs.get(job_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", job_id, false));
        };
        let record = job.status();
        if record.is_terminal() {
            self.scratch_locks.remove(job_id);
        }
        Action::Reply(rpc::response(
            &request.id,
            serde_json::to_value(record).unwrap_or(Value::Null),
        ))
    }

    fn exec_cancel(&mut self, request: &Request) -> Action {
        let Some(job_id) = request.params.get("jobId").and_then(Value::as_str) else {
            return usage_error(request, "jobId is required");
        };
        let grace = request
            .params
            .get("graceMs")
            .and_then(Value::as_u64)
            .unwrap_or(2000);
        let Some(job) = self.jobs.get(job_id) else {
            return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", job_id, false));
        };
        job.cancel(grace);
        Action::Reply(rpc::response(&request.id, json!({"accepted": true})))
    }

    fn exec_list(&mut self, request: &Request) -> Action {
        let finished: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.status().is_terminal())
            .map(|(job_id, _)| job_id.clone())
            .collect();
        for job_id in finished {
            self.scratch_locks.remove(&job_id);
        }
        let records: Vec<Value> = self
            .jobs
            .values()
            .map(|job| serde_json::to_value(job.status()).unwrap_or(Value::Null))
            .collect();
        Action::Reply(rpc::response(&request.id, json!({"jobs": records})))
    }

    fn artifact_open(&mut self, request: &Request) -> Action {
        let Some(workspace_id) = request.params.get("workspaceId").and_then(Value::as_str) else {
            return usage_error(request, "workspaceId is required");
        };
        let Some(path) = request.params.get("path").and_then(Value::as_str) else {
            return usage_error(request, "path is required");
        };
        let Some(workspace) = self.registry.get(workspace_id) else {
            return Action::Reply(rpc::error(
                &request.id,
                "WORKSPACE_UNKNOWN",
                workspace_id,
                false,
            ));
        };
        let replica_id = request
            .params
            .get("replicaId")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let scratch = match self.live_registration(workspace) {
            Ok(registration) => registration == LiveRegistration::Scratch,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let _scratch_guard = if scratch {
            match workspace::acquire_scratch_shared(&workspace.state) {
                Ok(lock) => Some(lock),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        } else {
            None
        };
        let root = match self.replica_root(workspace, replica_id) {
            Ok(root) => root,
            Err(error) => return Action::Reply(error_response(&request.id, &error)),
        };
        let _claim_guard = if scratch {
            None
        } else {
            // An artifact read is a read of the replica root: it holds the same shared claim as a
            // transfer, so an exclusive claim refuses it instead of racing the tree.
            match workspace::acquire_claim_shared(&workspace::claim_lock_path(
                &workspace.state,
                replica_id,
            )) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => return replica_claimed(request, replica_id),
                Err(error) => return Action::Reply(error_response(&request.id, &error)),
            }
        };
        let target = match workspace::safe_join(&root, path, false) {
            Ok(path) => path,
            Err(error) => {
                return Action::Reply(rpc::error(&request.id, "PATH_UNSAFE", &error, false))
            }
        };
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(_) => {
                return Action::Reply(rpc::error(&request.id, "OPERATION_UNKNOWN", path, false))
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Action::Reply(rpc::error(
                &request.id,
                "PATH_UNSAFE",
                "not a regular file",
                false,
            ));
        }
        if metadata.len() > 64 * 1024 * 1024 {
            return Action::Reply(rpc::error(
                &request.id,
                "RESOURCE_EXHAUSTED",
                "artifact exceeds the 64 MiB legacy limit; use transfer.get",
                false,
            ));
        }
        let bytes = match fs::read(&target) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Action::Reply(rpc::error(
                    &request.id,
                    "INTERNAL",
                    &error.to_string(),
                    false,
                ))
            }
        };
        let digest = format!("sha256:{}", crate::model::sha256_hex(&bytes));
        let buffer = Buffer::new();
        buffer.push(&bytes);
        buffer.end();
        let stream = self.next_stream;
        self.next_stream += 1;
        self.out_streams.insert(
            stream,
            OutStream {
                buffer,
                credit: 0,
                seq: 0,
            },
        );
        Action::Reply(rpc::response(
            &request.id,
            json!({"streamId": stream, "size": bytes.len(), "digest": digest}),
        ))
    }

    fn pump<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let mut finished: Vec<(u32, u64)> = Vec::new();
        for (id, stream) in self.out_streams.iter_mut() {
            if stream.credit == 0 {
                continue;
            }
            let limit = stream.credit.min(exec::CHUNK as u64) as usize;
            match stream.buffer.take(limit) {
                None => finished.push((*id, stream.seq)),
                Some(bytes) if bytes.is_empty() => {}
                Some(bytes) => {
                    let mut payload = Vec::with_capacity(12 + bytes.len());
                    payload.extend_from_slice(&id.to_be_bytes());
                    payload.extend_from_slice(&stream.seq.to_be_bytes());
                    payload.extend_from_slice(&bytes);
                    frame::write_frame(writer, frame::DATA, &payload)?;
                    stream.seq += 1;
                    stream.credit -= bytes.len() as u64;
                }
            }
        }
        for (id, seq) in finished {
            frame::write_control(
                writer,
                &rpc::notification("stream.end", json!({"streamId": id, "seq": seq})),
            )?;
            self.out_streams.remove(&id);
        }
        Ok(())
    }
}

fn identity_fragment() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", nanos, std::process::id())
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn usage_error(request: &Request, message: &str) -> Action {
    Action::Reply(rpc::error(&request.id, "INVALID_REQUEST", message, false))
}

/// A transfer or artifact read found an exclusive claim on the replica. The controller may retry
/// once the claim is released; the replica id is structured so it can pick or report the right one.
fn replica_claimed(request: &Request, replica_id: u64) -> Action {
    Action::Reply(rpc::error_data(
        &request.id,
        "WORKSPACE_BUSY",
        &format!("replica {replica_id} is claimed"),
        true,
        json!({"replicaId": replica_id}),
    ))
}

/// Refuse every field protocol 1.3 removed, including one nested under `policy`, and every key
/// that is not part of the typed `policy` object. One contract means one vocabulary: an unknown
/// nested key is a caller bug, never silently ignored.
fn reject_removed_fields(params: &Value, names: &[&str]) -> Result<(), String> {
    for name in names {
        if params.get(*name).is_some() {
            return Err(format!("{name} was removed in protocol 1.3"));
        }
    }
    let Some(policy) = params.get("policy") else {
        return Ok(());
    };
    let Some(policy) = policy.as_object() else {
        return Err("policy must be an object".into());
    };
    for name in policy.keys() {
        match name.as_str() {
            "excludes" => {}
            "preserve" | "deleteManaged" | "contract" | "leaseId" => {
                return Err(format!("policy.{name} was removed in protocol 1.3"))
            }
            _ => return Err(format!("policy.{name} is not a known policy field")),
        }
    }
    Ok(())
}

/// Read `excludes` as an array of strings. Empty is valid; a missing or malformed value is not.
fn excludes_param(params: &Value) -> Result<Vec<String>, String> {
    let Some(value) = params.get("excludes") else {
        return Err("excludes is required".into());
    };
    let Some(entries) = value.as_array() else {
        return Err("excludes must be an array of strings".into());
    };
    let mut patterns = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(pattern) = entry.as_str() else {
            return Err(format!("excludes[{index}] must be a string"));
        };
        patterns.push(pattern.to_string());
    }
    Ok(patterns)
}

fn error_response(id: &Value, message: &str) -> String {
    let mut parts = message.splitn(2, ' ');
    // `SyncError::to_string` is `CODE: message`; the colon is not part of the code.
    let candidate = parts.next().unwrap_or("INTERNAL").trim_end_matches(':');
    let rest = parts.next().unwrap_or(message);
    let known = [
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
        "DEST_EXISTS",
        "NOT_FOUND",
        "UNSUPPORTED_METADATA",
        "PLAN_MISMATCH",
        "BLOB_MISSING",
        "BLOB_CORRUPT",
        "DISK_FULL",
        "PERMISSION_DENIED",
        "RESOURCE_EXHAUSTED",
        "OPERATION_UNKNOWN",
        "INVALID_REQUEST",
        "INTERNAL",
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
    if known.contains(&candidate) {
        rpc::error(
            id,
            candidate,
            rest,
            matches!(
                candidate,
                "WORKSPACE_BUSY" | "RECOVERY_REQUIRED" | "REPLICA_POOL_EXHAUSTED"
            ),
        )
    } else {
        rpc::error(id, "INTERNAL", message, false)
    }
}

fn sync_error_response(id: &Value, error: sync::SyncError) -> String {
    match error.data {
        Some(data) => rpc::error_data(id, &error.code, &error.message, error.retryable, data),
        None => rpc::error(id, &error.code, &error.message, error.retryable),
    }
}

fn pool_error_response(id: &Value, error: PoolError) -> String {
    match error.data {
        Some(data) => rpc::error_data(id, error.code, &error.message, error.retryable, data),
        None => rpc::error(id, error.code, &error.message, error.retryable),
    }
}

pub fn run_stdio() -> io::Result<()> {
    let mut session = Session::new()?;
    session.run(BufReader::new(io::stdin()), io::stdout())
}

impl Session {
    pub fn run<R: Read + Send + 'static, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> io::Result<()> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || loop {
            match frame::read_frame(&mut reader) {
                Ok(Some(frame)) => {
                    if sender.send(Ok(frame)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = sender.send(Err(()));
                    break;
                }
                Err(_) => {
                    let _ = sender.send(Err(()));
                    break;
                }
            }
        });

        loop {
            self.pump(&mut writer)?;
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(frame)) => match frame.kind {
                    frame::CONTROL => {
                        let Ok(text) = std::str::from_utf8(&frame.payload) else {
                            let response = rpc::error(
                                &Value::Null,
                                "INVALID_FRAME",
                                "control frame is not UTF-8",
                                false,
                            );
                            frame::write_control(&mut writer, &response)?;
                            return Ok(());
                        };
                        match self.handle(text) {
                            Action::Reply(response) => {
                                frame::write_control(&mut writer, &response)?
                            }
                            Action::Close(response) => {
                                if let Some(response) = response {
                                    frame::write_control(&mut writer, &response)?;
                                }
                                return Ok(());
                            }
                        }
                    }
                    frame::DATA => {
                        if let Some(response) = self.handle_data(&frame.payload) {
                            frame::write_control(&mut writer, &response)?;
                            return Ok(());
                        }
                    }
                    _ => unreachable!("frame kind validated by read_frame"),
                },
                Ok(Err(())) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sha256_hex;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn reply(session: &mut Session, text: &str) -> Value {
        match session.handle(text) {
            Action::Reply(response) | Action::Close(Some(response)) => {
                serde_json::from_str(&response).unwrap()
            }
            Action::Close(None) => Value::Null,
        }
    }

    fn init(session: &mut Session) {
        let value = reply(
            session,
            r#"{"jsonrpc":"2.0","id":"1","method":"session.initialize","params":{"protocol":{"major":1,"minor":3}}}"#,
        );
        assert!(value.get("result").is_some(), "{value}");
    }

    fn test_session(name: &str) -> (Session, workspace::TestStateRootGuard) {
        let base = std::env::temp_dir().join(format!(
            "tug-agent-session-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // Session::new creates the installation identity; keep it out of HOME and the real state.
        let guard = workspace::set_test_state_root(base);
        (Session::new().unwrap(), guard)
    }

    #[test]
    fn handshake_returns_identity_and_limits() {
        let (mut session, _guard) = test_session("handshake");
        let response = reply(
            &mut session,
            r#"{"jsonrpc":"2.0","id":"1","method":"session.initialize","params":{"protocol":{"major":1,"minor":3}}}"#,
        );
        assert_eq!(response["result"]["protocol"]["major"], 1);
        assert_eq!(
            response["result"]["agent"]["installationId"]
                .as_str()
                .unwrap()
                .len(),
            32
        );
        assert!(response["result"]["limits"]["maxControl"].as_u64().unwrap() > 0);
    }

    #[test]
    fn method_before_handshake_is_refused() {
        let (mut session, _guard) = test_session("method-before-handshake");
        let response = reply(
            &mut session,
            r#"{"jsonrpc":"2.0","id":3,"method":"workspace.status","params":{}}"#,
        );
        assert_eq!(response["error"]["code"], "NOT_INITIALIZED");
    }

    #[test]
    fn policy_rpc_compiles_and_classifies_with_the_same_ast() {
        let (mut session, _guard) = test_session("policy-rpc");
        init(&mut session);
        let compiled = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"policy.compile","params":{
                "excludes":["build/**","/dist","*.log"]}}),
        );
        let digest = compiled["result"]["matcherDigest"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(crate::model::is_digest(&digest), "{compiled}");
        let classified = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"k","method":"policy.classify","params":{
            "excludes":["build/**","/dist","*.log"],
            "matcherDigest":digest,
            "entries":[
                {"path":"build","isDir":true},
                {"path":"build/x","isDir":false},
                {"path":"src/dist","isDir":true},
                {"path":"","isDir":false},
                {"path":"資料/ログ.log","isDir":false}
            ]}}),
        );
        assert_eq!(
            classified["result"]["excluded"],
            json!([true, true, false, false, true])
        );
        let mismatch = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"m","method":"policy.classify","params":{
                "excludes":["*.log"],
                "matcherDigest":digest,
                "entries":[]}}),
        );
        assert_eq!(mismatch["error"]["code"], "POLICY_MISMATCH");
        assert_eq!(
            call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"i","method":"policy.compile","params":{
                    "excludes":[".."]}}),
            )["error"]["code"],
            "INVALID_REQUEST"
        );
    }

    #[test]
    fn protocol_minor_mismatch_closes_before_mutation() {
        let (mut session, _guard) = test_session("protocol-minor");
        match session.handle(
            r#"{"jsonrpc":"2.0","id":2,"method":"session.initialize","params":{"protocol":{"major":1,"minor":0}}}"#,
        ) {
            Action::Close(Some(response)) => {
                let value: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(value["error"]["code"], "UNSUPPORTED_PROTOCOL");
            }
            _ => panic!("expected close with error"),
        }
    }

    #[test]
    fn version_mismatch_closes() {
        let (mut session, _guard) = test_session("version-mismatch");
        match session.handle(r#"{"jsonrpc":"2.0","id":2,"method":"session.initialize","params":{"protocol":{"major":2}}}"#) {
            Action::Close(Some(response)) => {
                let value: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(value["error"]["code"], "UNSUPPORTED_PROTOCOL");
            }
            _ => panic!("expected close with error"),
        }
    }

    fn call(session: &mut Session, value: Value) -> Value {
        reply(session, &value.to_string())
    }

    fn claim_replica_zero(session: &mut Session, workspace_id: &str) -> String {
        let claimed = call(
            session,
            json!({"jsonrpc":"2.0","id":"claim0","method":"replica.claim","params":{
                "workspaceId":workspace_id,"operationId":"test","excludes":[],
                "matcherDigest":empty_matcher()}}),
        );
        assert!(claimed.get("result").is_some(), "{claimed}");
        claimed["result"]["claimId"].as_str().unwrap().to_string()
    }

    fn pool_workspace(
        name: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        workspace::TestStateRootGuard,
    ) {
        let base = std::env::temp_dir().join(format!(
            "tug-agent-pool-session-{}-{}",
            name,
            std::process::id()
        ));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&state).unwrap();
        let guard = workspace::set_test_state_root(state.clone());
        (root, state, guard)
    }

    fn commit_file(
        session: &mut Session,
        workspace_id: &str,
        claim_id: &str,
        base_generation: u64,
        path: &str,
        content: &[u8],
    ) -> (u64, String) {
        let digest = format!("sha256:{}", sha256_hex(content));
        let begin = call(
            session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.begin","params":{
                "workspaceId":workspace_id,"claimId":claim_id,
                "baseGeneration":base_generation,"policy":{"excludes":[]},
                "matcherDigest":empty_matcher()}}),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        assert_eq!(begin["result"]["mode"], "entries", "{begin}");
        let entries = json!([{
            "path":path,"type":"file","mode":"0644","size":content.len(),
            "mtimeMs":0,"digest":digest
        }]);
        call(
            session,
            json!({"jsonrpc":"2.0","id":"e","method":"sync.entries","params":{
                "txnId":txn,"entries":entries}}),
        );
        let plan = call(
            session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.plan","params":{"txnId":txn}}),
        );
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        let put = call(
            session,
            json!({"jsonrpc":"2.0","id":"u","method":"blob.put","params":{
                "txnId":txn,"digest":digest,"size":content.len()}}),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
        let mut frame_bytes = Vec::new();
        frame_bytes.extend_from_slice(&stream.to_be_bytes());
        frame_bytes.extend_from_slice(&0u64.to_be_bytes());
        frame_bytes.extend_from_slice(content);
        assert!(session.handle_data(&frame_bytes).is_none());
        call(
            session,
            json!({"jsonrpc":"2.0","id":"s","method":"stream.end","params":{"streamId":stream}}),
        );
        let commit = call(
            session,
            json!({"jsonrpc":"2.0","id":"c","method":"sync.commit","params":{
                "txnId":txn,"claimId":claim_id,"planDigest":plan_digest}}),
        );
        assert!(commit.get("result").is_some(), "{commit}");
        (
            commit["result"]["generation"].as_u64().unwrap(),
            commit["result"]["manifestDigest"]
                .as_str()
                .unwrap()
                .to_string(),
        )
    }

    fn commit_entries(
        session: &mut Session,
        workspace_id: &str,
        claim_id: &str,
        base_generation: u64,
        entries: Value,
        blobs: &[(String, Vec<u8>)],
    ) -> (u64, String) {
        let begin = call(
            session,
            json!({"jsonrpc":"2.0","id":"be","method":"sync.begin","params":{
                "workspaceId":workspace_id,"claimId":claim_id,
                "baseGeneration":base_generation,"policy":{"excludes":[]},
                "matcherDigest":empty_matcher()}}),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        assert_eq!(begin["result"]["mode"], "entries", "{begin}");
        call(
            session,
            json!({"jsonrpc":"2.0","id":"ee","method":"sync.entries","params":{
                "txnId":txn,"entries":entries}}),
        );
        let plan = call(
            session,
            json!({"jsonrpc":"2.0","id":"pe","method":"sync.plan","params":{"txnId":txn}}),
        );
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        for (digest, content) in blobs {
            let put = call(
                session,
                json!({"jsonrpc":"2.0","id":"bu","method":"blob.put","params":{
                    "txnId":txn,"digest":digest,"size":content.len()}}),
            );
            let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
            let mut frame_bytes = Vec::new();
            frame_bytes.extend_from_slice(&stream.to_be_bytes());
            frame_bytes.extend_from_slice(&0u64.to_be_bytes());
            frame_bytes.extend_from_slice(content);
            assert!(session.handle_data(&frame_bytes).is_none());
            call(
                session,
                json!({"jsonrpc":"2.0","id":"bs","method":"stream.end","params":{
                    "streamId":stream}}),
            );
        }
        let commit = call(
            session,
            json!({"jsonrpc":"2.0","id":"ce","method":"sync.commit","params":{
                "txnId":txn,"claimId":claim_id,"planDigest":plan_digest}}),
        );
        assert!(commit.get("result").is_some(), "{commit}");
        (
            commit["result"]["generation"].as_u64().unwrap(),
            commit["result"]["manifestDigest"]
                .as_str()
                .unwrap()
                .to_string(),
        )
    }

    #[test]
    fn a_commit_records_advisory_growth_and_capacity() {
        let (root, state, _guard) = pool_workspace("growth");
        let workspace_id = "growth";
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"open","method":"workspace.open","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let claim = claim_replica_zero(&mut session, workspace_id);
        commit_file(
            &mut session,
            workspace_id,
            &claim,
            0,
            "one.txt",
            b"1234567890",
        );
        commit_file(
            &mut session,
            workspace_id,
            &claim,
            1,
            "two.txt",
            b"abcdefghijklmnopqrstuvwxyz0123456789",
        );
        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"l","method":"replica.list","params":{
                "workspaceId":workspace_id}}),
        );
        let replica = listed["result"]["replicas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["replicaId"] == 0)
            .unwrap();
        assert_eq!(replica["growth"]["runs"], 2, "{listed}");
        assert_eq!(replica["growth"]["medianStoreBytes"], 23, "{listed}");
        assert_eq!(replica["growth"]["maxStoreBytes"], 36, "{listed}");
        assert_eq!(replica["growth"]["lastDesiredBytes"], 36, "{listed}");
        assert!(
            replica["capacity"]["storeFreeBytes"].as_u64().unwrap() > 0,
            "{listed}"
        );
        assert!(
            replica["capacity"]["rootFreeBytes"].as_u64().unwrap() > 0,
            "{listed}"
        );

        // A failed growth write is advisory: the commit still succeeds.
        let growth = state.join(workspace_id).join("growth.json");
        fs::remove_file(&growth).unwrap();
        fs::create_dir_all(&growth).unwrap();
        let (generation, _) =
            commit_file(&mut session, workspace_id, &claim, 2, "three.txt", b"third");
        assert_eq!(generation, 3);
        assert!(growth.is_dir(), "a failed growth write was replaced");
        fs::remove_dir_all(&growth).unwrap();
    }

    #[test]
    fn workspace_lease_consent_clears_the_journal_grant() {
        let (root, state, _guard) = pool_workspace("lease-consent-grant");
        let workspace_id = "lease-consent-grant";
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"open","method":"workspace.open","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");

        let state_dir = state.join(workspace_id);
        let current = workspace::current_root_identity(&root).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        let state_file = state_dir.join("state.json");
        let mut state_value: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        state_value["rootIdentity"] = serde_json::to_value(recorded).unwrap();
        fs::write(&state_file, state_value.to_string()).unwrap();
        let journal = json!({
            "schema": 3,
            "rootIdentity": current,
            "txnId": "grant-txn",
            "workspace": workspace_id,
            "baseGeneration": 0,
            "phase": "applying",
            "policy": {"excludes": []},
            "matcherDigest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "claimId": "claim",
            "replicaId": 0,
            "entries": [],
            "changes": [],
            "needed": [],
            "ownership": [],
            "ownershipGrant": {
                "matcherDigest": empty_matcher(),
                "foreignDigest": "sha256:2222222222222222222222222222222222222222222222222222222222222222",
                "grantedAt": 1
            },
            "retained": [],
            "transitions": [],
            "pre": [],
            "startedAt": 0
        });
        workspace::write_journal(&state_dir, &journal).unwrap();
        let digest = workspace::root_consent_digest(&state_dir, &root, Some(&recorded), &current);

        let lease = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"lease","method":"workspace.lease","params":{
                "workspaceId":workspace_id,"operationId":"consent","ttlMs":60000,
                "recovery":true,"txnId":"grant-txn",
                "acceptRoot":{"consentDigest":digest}}}),
        );
        assert!(lease.get("result").is_some(), "{lease}");
        let lease_id = lease["result"]["leaseId"].as_str().unwrap().to_string();
        let recovered = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"recover","method":"sync.recover","params":{
                "txnId":"grant-txn","leaseId":lease_id}}),
        );
        assert!(recovered.get("result").is_some(), "{recovered}");
        assert!(!state_dir.join("journal.json").exists());
        let after: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(after["ownership"], Value::Null);
        assert_eq!(after["origin"], "adopted");
        let generation = after["generation"].as_u64().unwrap();

        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"release","method":"workspace.release","params":{
                "leaseId": lease_id}}),
        );
        fs::write(root.join("foreign.txt"), b"foreign\n").unwrap();
        let claim_id = claim_replica_zero(&mut session, workspace_id);
        let begin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"begin","method":"sync.begin","params":{
                "workspaceId":workspace_id,"claimId":claim_id,
                "baseGeneration":generation,"policy":{"excludes":[]},
                "matcherDigest":empty_matcher()}}),
        );
        let txn_id = begin["result"]["txnId"].as_str().unwrap().to_string();
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"plan","method":"sync.plan","params":{
                "txnId":txn_id,"claimId":claim_id}}),
        );
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        let commit = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"commit","method":"sync.commit","params":{
                "txnId":txn_id,"claimId":claim_id,"planDigest":plan_digest}}),
        );
        assert_eq!(commit["error"]["code"], "OWNERSHIP_REQUIRED", "{commit}");
    }

    #[test]
    fn workspace_lease_requires_the_journal_txn_id() {
        let (root, state, _guard) = pool_workspace("lease-txn-id");
        let workspace_id = "lease-txn-id";
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"open","method":"workspace.open","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let state_dir = state.join(workspace_id);
        let current = workspace::current_root_identity(&root).unwrap();
        let recorded = workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        };
        let state_file = state_dir.join("state.json");
        let mut state_value: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        state_value["rootIdentity"] = serde_json::to_value(recorded).unwrap();
        fs::write(&state_file, state_value.to_string()).unwrap();
        let digest = workspace::root_consent_digest(&state_dir, &root, Some(&recorded), &current);
        workspace::write_journal(
            &state_dir,
            &json!({
                "schema": 3,
                "txnId": "the-journal",
                "matcherDigest": empty_matcher(),
                "phase": "planned",
                "rootIdentity": serde_json::to_value(recorded).unwrap()
            }),
        )
        .unwrap();
        let state_before = fs::read(&state_file).unwrap();
        let journal_before = fs::read(state_dir.join("journal.json")).unwrap();

        // A valid consent digest is present so a moved comparison would rewrite state and journal
        // before refusing; the wrong txnId must still be refused first.
        let wrong = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"wrong","method":"workspace.lease","params":{
                "workspaceId":workspace_id,"operationId":"wrong","ttlMs":60000,
                "recovery":true,"txnId":"not-the-journal",
                "acceptRoot":{"consentDigest":digest}}}),
        );
        assert_eq!(wrong["error"]["code"], "INVALID_REQUEST", "{wrong}");
        assert!(
            workspace::claim_is_free(&state_dir.join("lease.lock")),
            "a refused lease left the claim lock held"
        );
        assert_eq!(
            fs::read(&state_file).unwrap(),
            state_before,
            "a refused lease rewrote state"
        );
        assert_eq!(
            fs::read(state_dir.join("journal.json")).unwrap(),
            journal_before,
            "a refused lease rewrote the journal"
        );

        let right = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"right","method":"workspace.lease","params":{
                "workspaceId":workspace_id,"operationId":"right","ttlMs":60000,
                "recovery":true,"txnId":"the-journal"}}),
        );
        assert!(right.get("result").is_some(), "{right}");
        let lease_id = right["result"]["leaseId"].as_str().unwrap();
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"release","method":"workspace.release","params":{
                "leaseId":lease_id}}),
        );
    }

    #[test]
    fn workspace_list_and_remove_default_to_a_dry_run() {
        let (root, state, _guard) = pool_workspace("admin-rpc");
        let workspace_id = "admin-rpc";
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");

        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"l","method":"workspace.list","params":{}}),
        );
        let rows = listed["result"]["workspaces"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| row["workspaceId"] == workspace_id)
            .unwrap();
        assert_eq!(row["state"], "READY");
        assert_eq!(row["replicas"][0]["replicaId"], 0);

        let dry = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"d","method":"workspace.remove","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy()}}),
        );
        assert_eq!(dry["result"]["dryRun"], true);
        assert_eq!(dry["result"]["removed"], false);
        assert!(state.join(workspace_id).join("state.json").exists());

        let applied = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":workspace_id,"root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(applied["result"]["removed"], true, "{applied}");
        assert_eq!(applied["result"]["rootKept"], true);
        assert!(root.exists());
        assert!(!state.join(workspace_id).exists());
    }

    #[test]
    fn replica_pool_wire_modes_and_lease() {
        let (root, _state, _env) = pool_workspace("wire");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"pool-wire","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");

        let lease_id = claim_replica_zero(&mut session, "pool-wire");
        // workspace.lease is a recovery lock only; it is not a sync credential.
        let refused_lease = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"l","method":"workspace.lease","params":{
                "workspaceId":"pool-wire","operationId":"legacy","ttlMs":60000}}),
        );
        assert_eq!(
            refused_lease["error"]["code"], "INVALID_REQUEST",
            "{refused_lease}"
        );
        let (generation, digest) = commit_file(
            &mut session,
            "pool-wire",
            &lease_id,
            0,
            "src/app.txt",
            b"pool payload",
        );
        assert_eq!(generation, 1);
        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rl","method":"replica.list","params":{
                "workspaceId":"pool-wire"}}),
        );
        assert_eq!(listed["result"]["replicas"][0]["state"], "HELD", "{listed}");
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rr","method":"replica.release","params":{
                "claimId":lease_id}}),
        );

        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rc","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"pool-wire","operationId":"new","desiredManifestDigest":digest,
                "verify":true}}),
        );
        assert_eq!(claim["result"]["replicaId"], 0, "{claim}");
        let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        assert_eq!(claim["result"]["manifestDigest"], digest);
        assert_eq!(claim["result"]["verified"], true);
        let noop = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"nb","method":"sync.begin","params":{"matcherDigest":empty_matcher(),
                "claimId":claim_id,"workspaceId":"pool-wire","baseGeneration":1,
                "desiredManifestDigest":digest,"policy":{}}}),
        );
        assert_eq!(noop["result"]["mode"], "noop", "{noop}");
        assert!(noop["result"].get("txnId").is_none());

        // While replica 0 is held, a new claim gets a derived replica. The store manifest seeds
        // the transaction (`known`) so no entries are streamed.
        let second = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"pool-wire","operationId":"parallel",
                "desiredManifestDigest":digest,"maxReplicas":2}}),
        );
        assert_eq!(second["result"]["replicaId"], 1, "{second}");
        assert_eq!(second["result"]["created"], true);
        let second_id = second["result"]["claimId"].as_str().unwrap().to_string();
        // Replica 0 was held while the selector created a derived replica.
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rc0","method":"replica.release","params":{
                "claimId":claim_id}}),
        );
        let known = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"kb","method":"sync.begin","params":{"matcherDigest":empty_matcher(),
                "claimId":second_id,"workspaceId":"pool-wire","baseGeneration":0,
                "desiredManifestDigest":digest,"policy":{}}}),
        );
        assert_eq!(known["result"]["mode"], "known", "{known}");
        let txn = known["result"]["txnId"].as_str().unwrap().to_string();
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"kp","method":"sync.plan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["result"]["changes"], 1);
        assert_eq!(plan["result"]["needed"], 0);
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        let commit = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"kc","method":"sync.commit","params":{
                "txnId":txn,"claimId":second_id,"planDigest":plan_digest}}),
        );
        assert_eq!(commit["result"]["generation"], 1, "{commit}");
        let derived_root = root.parent().unwrap().join("replica.tug/replicas/1");
        assert_eq!(
            fs::read(derived_root.join("src/app.txt")).unwrap(),
            b"pool payload"
        );

        // A derived replica's exclusive claim also refuses an artifact read.
        let artifact = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"art","method":"artifact.open","params":{
                "workspaceId":"pool-wire","path":"src/app.txt","replicaId":1}}),
        );
        assert_eq!(artifact["error"]["code"], "WORKSPACE_BUSY", "{artifact}");
        assert_eq!(artifact["error"]["data"]["replicaId"], 1, "{artifact}");

        // A claim-covered exec rejects a manifest that is not the replica's.
        let mismatch = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"xm","method":"exec.start","params":{
                "workspaceId":"pool-wire","claimId":second_id,
                "expectedManifestDigest":format!("sha256:{}", "b".repeat(64)),
                "argv":["true"]}}),
        );
        assert_eq!(mismatch["error"]["code"], "MANIFEST_MISMATCH", "{mismatch}");
        assert_eq!(mismatch["error"]["data"]["replicaId"], 1);

        // Claim covers exec: with the claim, exec starts in the derived root.
        let exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"pool-wire","claimId":second_id,
                "expectedManifestDigest":digest,"expectedGeneration":1,
                "argv":["sh","-c","pwd"]}}),
        );
        assert!(exec.get("result").is_some(), "{exec}");
        assert_eq!(exec["result"]["replicaId"], 1);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"xc","method":"exec.cancel","params":{
                "jobId":exec["result"]["jobId"],"graceMs":100}}),
        );
        for _ in 0..200 {
            let status = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"xs","method":"exec.status","params":{
                    "jobId":exec["result"]["jobId"]}}),
            );
            let state = status["result"]["state"].as_str().unwrap_or("unknown");
            if matches!(state, "succeeded" | "failed" | "cancelled" | "unknown") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let released = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rr2","method":"replica.release","params":{
                "claimId":second_id}}),
        );
        assert_eq!(released["result"]["released"], true, "{released}");

        // With the claim released, the same artifact read resolves the replica and streams.
        let artifact = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"art2","method":"artifact.open","params":{
                "workspaceId":"pool-wire","path":"src/app.txt","replicaId":1}}),
        );
        assert_eq!(artifact["result"]["size"], 12, "{artifact}");
        let artifact_stream = artifact["result"]["streamId"].as_u64().unwrap() as u32;
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"ac","method":"stream.credit","params":{
                "streamId":artifact_stream,"bytes":4096}}),
        );
        let mut artifact_output = Vec::new();
        for _ in 0..50 {
            session.pump(&mut artifact_output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let artifact_frames = read_data_frames(&artifact_output);
        assert_eq!(
            artifact_frames
                .get(&artifact_stream)
                .map(|value| value.as_slice()),
            Some(&b"pool payload"[..])
        );

        // Entries mode for a digest the store does not have.
        let missing = format!("sha256:{}", "a".repeat(64));
        let third = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c3","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"pool-wire","operationId":"entries","maxReplicas":4}}),
        );
        let third_id = third["result"]["claimId"].as_str().unwrap().to_string();
        let entries_mode = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"eb","method":"sync.begin","params":{"matcherDigest":empty_matcher(),
                "claimId":third_id,"workspaceId":"pool-wire","baseGeneration":third["result"]["generation"],
                "desiredManifestDigest":missing,"policy":{}}}),
        );
        assert_eq!(entries_mode["result"]["mode"], "entries", "{entries_mode}");
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"ab","method":"sync.abort","params":{
                "txnId":entries_mode["result"]["txnId"],"claimId":third_id}}),
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rr3","method":"replica.release","params":{
                "claimId":third_id}}),
        );
        let again = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rr4","method":"replica.release","params":{
                "claimId":third_id}}),
        );
        assert_eq!(again["result"]["released"], false);

        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rl2","method":"replica.list","params":{
                "workspaceId":"pool-wire"}}),
        );
        assert_eq!(
            listed["result"]["replicas"].as_array().unwrap().len(),
            2,
            "{listed}"
        );
        assert!(listed["result"]["store"]["manifests"].as_u64().unwrap() >= 1);

        let pin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pin","method":"store.pin","params":{
                "workspaceId":"pool-wire","manifestDigest":digest,"ttlMs":60000}}),
        );
        assert!(pin["result"]["pinId"].is_string(), "{pin}");
        let unpin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"unpin","method":"store.unpin","params":{
                "workspaceId":"pool-wire","pinId":pin["result"]["pinId"]}}),
        );
        assert_eq!(unpin["result"]["released"], true);
        let gc = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"gc","method":"store.gc","params":{
                "workspaceId":"pool-wire","minAgeMs":0}}),
        );
        assert_eq!(gc["result"]["skipped"], false, "{gc}");
    }

    #[test]
    fn store_operations_work_without_an_open_on_this_connection() {
        let (root, _state_root, _env) = pool_workspace("store-fresh");
        let mut first = Session::new().unwrap();
        init(&mut first);
        call(
            &mut first,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"store-fresh","root":root.to_string_lossy(),"adopt":true}}),
        );
        let lease_id = claim_replica_zero(&mut first, "store-fresh");
        let (_, digest) = commit_file(&mut first, "store-fresh", &lease_id, 0, "a.txt", b"store");
        call(
            &mut first,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":lease_id}}),
        );

        // A different connection never opened this workspace.
        let mut second = Session::new().unwrap();
        init(&mut second);
        let pin = call(
            &mut second,
            json!({"jsonrpc":"2.0","id":"p","method":"store.pin","params":{
                "workspaceId":"store-fresh","manifestDigest":digest,"ttlMs":60000}}),
        );
        assert!(pin["result"]["pinId"].is_string(), "{pin}");
        let pin_id = pin["result"]["pinId"].as_str().unwrap().to_string();
        let gc = call(
            &mut second,
            json!({"jsonrpc":"2.0","id":"g","method":"store.gc","params":{
                "workspaceId":"store-fresh","dryRun":true,"minAgeMs":0}}),
        );
        assert_eq!(gc["result"]["skipped"], false, "{gc}");
        let unpin = call(
            &mut second,
            json!({"jsonrpc":"2.0","id":"u","method":"store.unpin","params":{
                "workspaceId":"store-fresh","pinId":pin_id}}),
        );
        assert_eq!(unpin["result"]["released"], true, "{unpin}");
    }

    #[test]
    fn a_store_operation_for_an_unknown_workspace_is_refused() {
        let (_root, _state_root, _env) = pool_workspace("store-unknown");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let missing = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"g","method":"store.gc","params":{
                "workspaceId":"store-never-opened","dryRun":true}}),
        );
        assert_eq!(missing["error"]["code"], "WORKSPACE_UNKNOWN", "{missing}");
    }

    #[test]
    fn create_derived_false_never_creates_an_empty_replica() {
        let (root, _state_root, _env) = pool_workspace("no-create");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"no-create","root":root.to_string_lossy(),"adopt":true}}),
        );
        let held = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c1","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"no-create","operationId":"one","owner":"a","maxReplicas":1}}),
        );
        assert!(held["result"]["claimId"].is_string(), "{held}");
        let refused = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"no-create","operationId":"two","owner":"b","maxReplicas":1,
                "createDerived":false}}),
        );
        assert_eq!(
            refused["error"]["code"], "REPLICA_POOL_EXHAUSTED",
            "{refused}"
        );
        assert!(!root.join(".tug/replicas/1").exists());
    }

    #[test]
    fn scratch_unmanaged_open_migrates_old_managed_scratch_state() {
        let (root, state, _env) = pool_workspace("scratch-migrate");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch-migrate","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(state.join("scratch-migrate/state.json").exists());
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"u","method":"workspace.open","params":{
                "workspaceId":"scratch-migrate","root":root.to_string_lossy(),"unmanaged":true}}),
        );
        assert_eq!(opened["result"]["state"], "UNMANAGED", "{opened}");
        assert!(!state.join("scratch-migrate/state.json").exists());
        assert!(state.join("scratch-migrate/scratch.json").exists());
        assert!(state.join("scratch-migrate.managed-legacy").is_dir());
        assert!(!state
            .join("scratch-migrate.managed-legacy/state.json")
            .exists());
    }

    #[test]
    fn scratch_unmanaged_open_still_refuses_a_managed_non_scratch_id() {
        let (root, _state, _env) = pool_workspace("managed-refusal");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"managed-refusal","root":root.to_string_lossy(),"adopt":true}}),
        );
        let refused = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"u","method":"workspace.open","params":{
                "workspaceId":"managed-refusal","root":root.to_string_lossy(),"unmanaged":true}}),
        );
        assert_eq!(refused["error"]["code"], "WORKSPACE_MANAGED", "{refused}");
    }

    fn sorted_names(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn preview_can_target_a_derived_replica() {
        let (root, state_root, _env) = pool_workspace("preview-a-replica");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"preview-replica","root":root.to_string_lossy(),"adopt":true}}),
        );

        let lease_id = claim_replica_zero(&mut session, "preview-replica");
        let (_, c0_digest) = commit_file(
            &mut session,
            "preview-replica",
            &lease_id,
            0,
            "a.txt",
            b"c0 payload",
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"lr","method":"replica.release","params":{
                "claimId":lease_id}}),
        );

        // Hold c0 so the second claim creates a derived replica, then commit a different
        // manifest there.
        let c0 = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c0","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","operationId":"c0","prefer":0}}),
        );
        let c0_claim = c0["result"]["claimId"].as_str().unwrap().to_string();
        let c1 = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c1","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","operationId":"c1"}}),
        );
        assert_eq!(c1["result"]["replicaId"], 1, "{c1}");
        let c1_claim = c1["result"]["claimId"].as_str().unwrap().to_string();
        let c1_root = c1["result"]["root"].as_str().unwrap().to_string();
        let (c1_generation, c1_digest) = commit_file(
            &mut session,
            "preview-replica",
            &c1_claim,
            0,
            "b.txt",
            b"c1 payload",
        );
        assert_ne!(c0_digest, c1_digest);

        // A held sync on the derived replica does not block previewing its last committed
        // manifest.
        let held_txn = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"hb","method":"sync.begin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","claimId":c1_claim,
                "baseGeneration":c1_generation,"policy":{}}}),
        );
        let held_txn_id = held_txn["result"]["txnId"].as_str().unwrap().to_string();
        let held_preview = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"hp","method":"sync.previewBegin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","root":root.to_string_lossy(),
                "replicaId":1,"policy":{}}}),
        );
        assert_eq!(held_preview["result"]["manifestDigest"], c1_digest);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"hpe","method":"sync.previewEnd","params":{
                "txnId":held_preview["result"]["txnId"]}}),
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"ha","method":"sync.abort","params":{
                "txnId":held_txn_id,"claimId":c1_claim}}),
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c1r","method":"replica.release","params":{
                "claimId":c1_claim}}),
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c0r","method":"replica.release","params":{
                "claimId":c0_claim}}),
        );

        let replica_state = state_root
            .join("preview-replica")
            .join("replicas")
            .join("1");
        let state_before = sorted_names(&replica_state);
        let root_before = sorted_names(Path::new(&c1_root));

        let preview = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pv","method":"sync.previewBegin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","root":root.to_string_lossy(),
                "replicaId":1,"policy":{}}}),
        );
        assert_eq!(preview["result"]["replicaId"], 1, "{preview}");
        assert_eq!(preview["result"]["generation"], 1, "{preview}");
        assert_eq!(preview["result"]["state"], "READY");
        assert_eq!(preview["result"]["manifestDigest"], c1_digest);
        assert_eq!(preview["result"]["root"], c1_root);
        let txn = preview["result"]["txnId"].as_str().unwrap().to_string();
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pe","method":"sync.previewEntries","params":{
                "txnId":txn,"entries":[]}}),
        );
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pp","method":"sync.previewPlan","params":{
                "txnId":txn}}),
        );
        assert_eq!(plan["result"]["changes"], 1, "{plan}");
        let page = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pg","method":"sync.previewPage","params":{
                "txnId":txn,"kind":"changes","offset":0,"limit":100}}),
        );
        assert_eq!(page["result"]["items"][0]["path"], "b.txt", "{page}");
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pend","method":"sync.previewEnd","params":{
                "txnId":txn}}),
        );

        assert_eq!(sorted_names(&replica_state), state_before);
        assert_eq!(sorted_names(Path::new(&c1_root)), root_before);

        let unknown = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p99","method":"sync.previewBegin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"preview-replica","root":root.to_string_lossy(),
                "replicaId":99,"policy":{}}}),
        );
        assert_eq!(unknown["error"]["code"], "REPLICA_UNKNOWN", "{unknown}");
        assert!(!state_root
            .join("preview-replica")
            .join("replicas")
            .join("99")
            .exists());
    }

    #[test]
    fn unmanaged_scratch_open_and_exec_without_claim() {
        let (base_root, state_root, _env) = pool_workspace("unmanaged-scratch");
        let base = base_root.parent().unwrap().to_path_buf();
        let scratch = base.join("scratch");
        let scratch_state = state_root.join("scratch");
        assert!(!scratch.exists());
        assert!(!scratch_state.exists());

        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch","root":scratch.to_string_lossy(),"unmanaged":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        assert_eq!(opened["result"]["state"], "UNMANAGED");
        assert_eq!(opened["result"]["absent"], false);
        assert_eq!(opened["result"]["generation"], 0);
        assert_eq!(
            opened["result"]["manifestDigest"],
            crate::model::Manifest::empty().digest
        );
        assert_eq!(opened["result"]["recovery"], false);
        assert!(scratch.exists());
        assert_eq!(
            fs::metadata(&scratch).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(scratch_state.join("scratch.json").exists());
        assert!(!scratch_state.join("state.json").exists());
        assert!(!scratch_state.join("manifest.json").exists());
        let scratch_book: Value =
            serde_json::from_str(&fs::read_to_string(scratch_state.join("scratch.json")).unwrap())
                .unwrap();
        assert_eq!(scratch_book["root"], scratch.to_string_lossy().as_ref());

        // transfer.put works without managed state.
        let content = b"scratch payload";
        let digest = format!("sha256:{}", sha256_hex(content));
        let put = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"tp","method":"transfer.put","params":{
                "workspaceId":"scratch","path":"input.txt","size":content.len(),
                "digest":digest,"overwrite":true}}),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
        let mut frame_bytes = Vec::new();
        frame_bytes.extend_from_slice(&stream.to_be_bytes());
        frame_bytes.extend_from_slice(&0u64.to_be_bytes());
        frame_bytes.extend_from_slice(content);
        assert!(session.handle_data(&frame_bytes).is_none());
        let end = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"te","method":"stream.end","params":{
                "streamId":stream}}),
        );
        assert!(end.get("result").is_some(), "{end}");
        assert_eq!(fs::read(scratch.join("input.txt")).unwrap(), content);

        // A managed open of a scratch root under another id is a root conflict.
        let managed_error = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"mo","method":"workspace.open","params":{
                "workspaceId":"scratch-managed","root":scratch.to_string_lossy()}}),
        );
        assert_eq!(
            managed_error["error"]["code"], "WORKSPACE_ROOT_CONFLICT",
            "{managed_error}"
        );

        // exec.start without a claim runs in the unmanaged scratch root.
        let exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"scratch","argv":["sh","-c","cat input.txt"]}}),
        );
        assert!(exec.get("result").is_some(), "{exec}");
        let stdout = exec["result"]["stdoutStream"].as_u64().unwrap() as u32;
        let stderr = exec["result"]["stderrStream"].as_u64().unwrap() as u32;
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"sc","method":"stream.credit","params":{
                "streamId":stdout,"bytes":1048576}}),
        );
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"ec","method":"stream.credit","params":{
                "streamId":stderr,"bytes":1048576}}),
        );
        let mut output = Vec::new();
        for _ in 0..200 {
            session.pump(&mut output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let streams = read_data_frames(&output);
        assert_eq!(
            streams.get(&stdout).map(|value| value.as_slice()),
            Some(&b"scratch payload"[..])
        );

        // A managed workspace still refuses exec without a claim.
        let managed_root = base.join("managed");
        let managed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"m","method":"workspace.open","params":{
                "workspaceId":"managed","root":managed_root.to_string_lossy()}}),
        );
        assert!(managed.get("result").is_some(), "{managed}");
        let managed_exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"mx","method":"exec.start","params":{
                "workspaceId":"managed","argv":["true"]}}),
        );
        assert_eq!(
            managed_exec["error"]["code"], "LEASE_UNKNOWN",
            "{managed_exec}"
        );
        let managed_unmanaged = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"mu","method":"workspace.open","params":{
                "workspaceId":"managed","root":managed_root.to_string_lossy(),
                "unmanaged":true}}),
        );
        assert_eq!(
            managed_unmanaged["error"]["code"], "WORKSPACE_MANAGED",
            "{managed_unmanaged}"
        );
    }

    #[test]
    fn exec_start_refuses_a_removed_managed_workspace_without_a_claim() {
        let (root, state, _env) = pool_workspace("exec-removed");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-removed","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"exec-removed","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        let state_dir = state.join("exec-removed");
        assert!(!state_dir.exists());

        let exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"exec-removed","argv":["sh","-c","touch started"]}}),
        );
        assert_eq!(exec["error"]["code"], "WORKSPACE_UNMANAGED", "{exec}");
        assert!(!root.join("started").exists(), "the command was started");
        assert!(
            !state_dir.exists(),
            "exec.start recreated the state directory"
        );
    }

    #[test]
    fn a_running_scratch_job_blocks_removal_and_keeps_its_entry() {
        let (base_root, state, _env) = pool_workspace("scratch-busy-remove");
        let root = base_root.with_file_name("scratch-busy-remove");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch-busy-remove","root":root.to_string_lossy(),
                "unmanaged":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let state_dir = state.join("scratch-busy-remove");
        assert!(state_dir.join("scratch.json").exists());

        let exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"scratch-busy-remove","argv":["sh","-c","sleep 0.15; touch finished"]}}),
        );
        assert!(exec.get("result").is_some(), "{exec}");
        let job_id = exec["result"]["jobId"].as_str().unwrap().to_string();
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"scratch-busy-remove","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["error"]["code"], "WORKSPACE_BUSY", "{removed}");
        assert!(
            removed["error"]["data"]["holders"][0]["lock"]
                .as_str()
                .unwrap_or_default()
                .ends_with("scratch.lock"),
            "{removed}"
        );
        assert!(state_dir.join("scratch.json").exists());
        assert!(root.exists());

        // The entry is still listed while the job runs.
        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"l","method":"workspace.list","params":{}}),
        );
        assert!(
            listed["result"]["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["workspaceId"] == "scratch-busy-remove"),
            "{listed}"
        );

        wait_terminal(&mut session, &job_id);
        assert!(root.join("finished").exists(), "the job did not finish");
        // The session drops its scratch lock when it observes the terminal state, but a child
        // forked by a concurrent job (this suite, or any other workspace on the agent) can hold a
        // duplicate of that file description between fork and exec. The lock is therefore free
        // momentarily after the terminal state, so the removal is retried instead of assuming it.
        let remove = || {
            json!({"jsonrpc":"2.0","id":"r2","method":"workspace.remove","params":{
                "workspaceId":"scratch-busy-remove","root":root.to_string_lossy(),"dryRun":false}})
        };
        let mut removed = call(&mut session, remove());
        for _ in 0..200 {
            if removed.get("result").is_some() {
                break;
            }
            assert_eq!(removed["error"]["code"], "WORKSPACE_BUSY", "{removed}");
            std::thread::sleep(std::time::Duration::from_millis(5));
            removed = call(&mut session, remove());
        }
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        assert_eq!(removed["result"]["rootKept"], false, "{removed}");
        assert!(!state_dir.exists());
        assert!(
            !root.exists(),
            "a created scratch root is deleted with its entry"
        );
    }

    #[test]
    fn scratch_ttl_sweeps_created_roots_but_keeps_adopted_roots() {
        let (base_root, state, _env) = pool_workspace("scratch-ttl");
        let base = base_root.parent().unwrap().to_path_buf();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let open = |session: &mut Session, id: &str, root: &std::path::Path, idle: Option<u64>| {
            let mut params = json!({
                "workspaceId": id,
                "root": root.to_string_lossy(),
                "unmanaged": true,
            });
            if let Some(idle) = idle {
                params["idleMs"] = json!(idle);
            }
            call(
                session,
                json!({"jsonrpc":"2.0","id":format!("open-{id}"),"method":"workspace.open","params":params}),
            )
        };
        let expired_root = base.join("expired");
        let expired_state = state.join("scratch-expired");
        let opened = open(&mut session, "scratch-expired", &expired_root, None);
        assert!(opened.get("result").is_some(), "{opened}");
        assert!(
            opened["result"]["space"]["freeBytes"].as_u64().unwrap() > 0,
            "{opened}"
        );
        let adopted_root = base.join("adopted");
        fs::create_dir_all(&adopted_root).unwrap();
        let adopted_state = state.join("scratch-adopted");
        let opened = open(&mut session, "scratch-adopted", &adopted_root, None);
        assert!(opened.get("result").is_some(), "{opened}");

        for state_dir in [&expired_state, &adopted_state] {
            let file = state_dir.join("scratch.json");
            let mut value: workspace::ScratchState =
                serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            value.last_used_at = Some(0);
            fs::write(&file, serde_json::to_string(&value).unwrap()).unwrap();
        }
        let swept = open(
            &mut session,
            "scratch-new",
            &base.join("new"),
            Some(60 * 60 * 1000),
        );
        assert!(swept.get("result").is_some(), "{swept}");
        assert!(
            !expired_state.exists(),
            "a created scratch entry was not swept"
        );
        assert!(
            !expired_root.exists(),
            "a created scratch root was not deleted with its entry"
        );
        assert!(
            !adopted_state.exists(),
            "an adopted scratch entry was not unregistered"
        );
        assert!(
            adopted_root.exists(),
            "an adopted scratch root must survive the TTL sweep"
        );

        // A legacy entry without the new fields loads as adopted and is only unregistered.
        let legacy_root = base.join("legacy-root");
        fs::create_dir_all(&legacy_root).unwrap();
        fs::write(legacy_root.join("keep.txt"), "keep").unwrap();
        let legacy_state = state.join("legacy");
        fs::create_dir_all(&legacy_state).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(
            legacy_state.join("scratch.json"),
            serde_json::to_string(&json!({
                "root": legacy_root.to_string_lossy(),
                "createdAt": now.saturating_sub(200 * 60 * 60 * 1000),
            }))
            .unwrap(),
        )
        .unwrap();
        let listed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"ls","method":"workspace.list","params":{"sizes":true}}),
        );
        let row = listed["result"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["workspaceId"] == "legacy")
            .unwrap()
            .clone();
        assert_eq!(row["origin"], "adopted", "{row}");
        assert_eq!(row["size"]["bytes"], 4, "{row}");
        assert_eq!(row["size"]["complete"], true, "{row}");
        let reopened = open(&mut session, "legacy", &legacy_root, None);
        assert!(reopened.get("result").is_some(), "{reopened}");
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"rm","method":"workspace.remove","params":{
                "workspaceId":"legacy","root":legacy_root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        assert_eq!(removed["result"]["rootKept"], true, "{removed}");
        assert!(!legacy_state.exists());
        assert!(legacy_root.join("keep.txt").exists());
    }

    #[test]
    fn a_transfer_get_holds_the_scratch_lock_until_the_file_is_spooled() {
        let (base_root, state, _env) = pool_workspace("scratch-get-lock");
        let root = base_root.with_file_name("scratch-get-lock");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch-get-lock","root":root.to_string_lossy(),
                "unmanaged":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let state_dir = state.join("scratch-get-lock");
        // Larger than the stream spool so the producer thread blocks and keeps the lock.
        let bytes = vec![b'x'; exec::SPOOL_LIMIT + 1];
        fs::write(root.join("large.bin"), &bytes).unwrap();

        let get = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"g","method":"transfer.get","params":{
                "workspaceId":"scratch-get-lock","path":"large.bin"}}),
        );
        let stream = get["result"]["streamId"].as_u64().unwrap() as u32;
        let busy = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"scratch-get-lock","root":root.to_string_lossy(),
                "dryRun":false}}),
        );
        assert_eq!(busy["error"]["code"], "WORKSPACE_BUSY", "{busy}");
        assert!(state_dir.exists());

        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"stream.credit","params":{
                "streamId":stream,"bytes":64 * 1024 * 1024}}),
        );
        let mut output = Vec::new();
        for _ in 0..4000 {
            session.pump(&mut output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(session.out_streams.is_empty(), "the stream did not drain");
        // The producer may still be returning after `buffer.end()`; wait for its guard to drop.
        let mut ready = false;
        for _ in 0..200 {
            let probe = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"probe","method":"workspace.remove","params":{
                    "workspaceId":"scratch-get-lock","root":root.to_string_lossy(),
                    "dryRun":true}}),
            );
            if probe.get("result").is_some() {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            ready,
            "the scratch lock was not released after the file was spooled"
        );

        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r2","method":"workspace.remove","params":{
                "workspaceId":"scratch-get-lock","root":root.to_string_lossy(),
                "dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        assert_eq!(removed["result"]["rootKept"], false, "{removed}");
        assert!(!root.exists());
        assert!(!state_dir.exists());
    }

    #[test]
    fn a_managed_claim_refuses_transfers_and_artifact_reads() {
        let (root, _state, _env) = pool_workspace("transfer-claim");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"transfer-claim","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        fs::write(root.join("data.txt"), b"payload").unwrap();
        let claim_id = claim_replica_zero(&mut session, "transfer-claim");
        let empty = format!("sha256:{}", sha256_hex(b""));

        let put = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"transfer.put","params":{
                "workspaceId":"transfer-claim","path":"upload.txt","size":0,
                "digest":empty,"overwrite":true}}),
        );
        assert_eq!(put["error"]["code"], "WORKSPACE_BUSY", "{put}");
        assert_eq!(put["error"]["data"]["replicaId"], 0, "{put}");
        let get = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"g","method":"transfer.get","params":{
                "workspaceId":"transfer-claim","path":"data.txt"}}),
        );
        assert_eq!(get["error"]["code"], "WORKSPACE_BUSY", "{get}");
        assert_eq!(get["error"]["data"]["replicaId"], 0, "{get}");
        let artifact = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"a","method":"artifact.open","params":{
                "workspaceId":"transfer-claim","path":"data.txt"}}),
        );
        assert_eq!(artifact["error"]["code"], "WORKSPACE_BUSY", "{artifact}");
        assert_eq!(artifact["error"]["data"]["replicaId"], 0, "{artifact}");
        assert!(
            fs::read_dir(&root).unwrap().flatten().all(|entry| {
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tug-upload-")
            }),
            "a refused upload created a temporary"
        );

        let released = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":claim_id}}),
        );
        assert_eq!(released["result"]["released"], true, "{released}");

        let put = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p2","method":"transfer.put","params":{
                "workspaceId":"transfer-claim","path":"upload.txt","size":0,
                "digest":empty,"overwrite":true}}),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
        let end = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p3","method":"stream.end","params":{"streamId":stream}}),
        );
        assert!(end.get("result").is_some(), "{end}");
        assert_eq!(fs::read(root.join("upload.txt")).unwrap(), b"");

        for method in ["transfer.get", "artifact.open"] {
            let opened = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"g2","method":method,"params":{
                    "workspaceId":"transfer-claim","path":"data.txt"}}),
            );
            let stream = opened["result"]["streamId"].as_u64().unwrap() as u32;
            call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"gc","method":"stream.credit","params":{
                    "streamId":stream,"bytes":4096}}),
            );
            let mut output = Vec::new();
            for _ in 0..50 {
                session.pump(&mut output).unwrap();
                if session.out_streams.is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let frames = read_data_frames(&output);
            assert_eq!(
                frames.get(&stream).map(|value| value.as_slice()),
                Some(&b"payload"[..]),
                "{method}"
            );
        }
    }

    #[test]
    fn a_managed_transfer_get_holds_the_shared_claim_until_spooled() {
        let (root, _state, _env) = pool_workspace("transfer-claim-hold");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"transfer-claim-hold","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        // Larger than the stream spool so the producer blocks and keeps the shared claim.
        fs::write(root.join("large.bin"), vec![b'x'; exec::SPOOL_LIMIT + 1]).unwrap();
        let get = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"g","method":"transfer.get","params":{
                "workspaceId":"transfer-claim-hold","path":"large.bin"}}),
        );
        let stream = get["result"]["streamId"].as_u64().unwrap() as u32;

        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{
                "workspaceId":"transfer-claim-hold","operationId":"racer","excludes":[],
                "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false,
                "maxReplicas":1}}),
        );
        assert_eq!(
            claim["error"]["code"], "REPLICA_POOL_EXHAUSTED",
            "a transfer's shared claim must make replica.claim fail: {claim}"
        );

        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"gc","method":"stream.credit","params":{
                "streamId":stream,"bytes":64 * 1024 * 1024}}),
        );
        let mut output = Vec::new();
        for _ in 0..4000 {
            session.pump(&mut output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(session.out_streams.is_empty(), "the stream did not drain");

        let mut claimed = None;
        for _ in 0..200 {
            let attempt = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{
                    "workspaceId":"transfer-claim-hold","operationId":"after","excludes":[],
                    "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false,
                    "maxReplicas":1}}),
            );
            if attempt.get("result").is_some() {
                claimed = Some(attempt);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let claimed = claimed.expect("the shared claim was not released after spooling");
        let claim_id = claimed["result"]["claimId"].as_str().unwrap();
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":claim_id}}),
        );
    }

    #[test]
    fn a_managed_upload_holds_the_shared_claim_until_stream_end() {
        let (root, _state, _env) = pool_workspace("upload-claim-hold");
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"upload-claim-hold","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let content = b"payload";
        let digest = format!("sha256:{}", sha256_hex(content));
        let put = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"transfer.put","params":{
                "workspaceId":"upload-claim-hold","path":"upload.txt","size":content.len(),
                "digest":digest,"overwrite":true}}),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
        let mut frame_bytes = Vec::new();
        frame_bytes.extend_from_slice(&stream.to_be_bytes());
        frame_bytes.extend_from_slice(&0u64.to_be_bytes());
        frame_bytes.extend_from_slice(content);
        assert!(session.handle_data(&frame_bytes).is_none());

        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{
                "workspaceId":"upload-claim-hold","operationId":"racer","excludes":[],
                "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false,
                "maxReplicas":1}}),
        );
        assert_eq!(
            claim["error"]["code"], "REPLICA_POOL_EXHAUSTED",
            "an open upload's shared claim must make replica.claim fail: {claim}"
        );

        let end = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pe","method":"stream.end","params":{"streamId":stream}}),
        );
        assert!(end.get("result").is_some(), "{end}");
        let claimed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{
                "workspaceId":"upload-claim-hold","operationId":"after","excludes":[],
                "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false,
                "maxReplicas":1}}),
        );
        assert!(
            claimed.get("result").is_some(),
            "the shared claim was not released at stream.end: {claimed}"
        );
        let claim_id = claimed["result"]["claimId"].as_str().unwrap().to_string();
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":claim_id}}),
        );
    }

    #[test]
    fn workspace_remove_refuses_an_open_managed_upload() {
        let (root, _state, _env) = pool_workspace("remove-upload");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"remove-upload","root":root.to_string_lossy()}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let content = b"payload";
        let digest = format!("sha256:{}", sha256_hex(content));
        let put = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"transfer.put","params":{
                "workspaceId":"remove-upload","path":"upload.txt","size":content.len(),
                "digest":digest,"overwrite":true}}),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;

        let busy = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"remove-upload","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(busy["error"]["code"], "WORKSPACE_BUSY", "{busy}");
        assert!(
            busy["error"]["data"]["holders"]
                .as_array()
                .is_some_and(|holders| !holders.is_empty()),
            "{busy}"
        );

        let mut frame_bytes = Vec::new();
        frame_bytes.extend_from_slice(&stream.to_be_bytes());
        frame_bytes.extend_from_slice(&0u64.to_be_bytes());
        frame_bytes.extend_from_slice(content);
        assert!(session.handle_data(&frame_bytes).is_none());
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pe","method":"stream.end","params":{"streamId":stream}}),
        );
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r2","method":"workspace.remove","params":{
                "workspaceId":"remove-upload","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        assert!(!root.exists());
    }

    #[test]
    fn exec_start_rejects_a_cached_scratch_object_registered_to_another_root() {
        let (root, state, _env) = pool_workspace("exec-reregister");
        let elsewhere = root.with_file_name("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch-q","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        // The old session keeps this object after the entry is removed and re-registered.
        let stale = session.registry.get("scratch-q").cloned().unwrap();
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"scratch-q","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        let owner = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"own","method":"workspace.open","params":{
                "workspaceId":"owner","root":root.to_string_lossy(),"adopt":true}}),
        );
        assert!(owner.get("result").is_some(), "{owner}");
        let scratch = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"s","method":"workspace.open","params":{
                "workspaceId":"scratch-q","root":elsewhere.to_string_lossy(),"unmanaged":true}}),
        );
        assert!(scratch.get("result").is_some(), "{scratch}");
        session.registry.insert(stale);

        let exec = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"scratch-q","argv":["sh","-c","touch started"]}}),
        );
        assert_eq!(exec["error"]["code"], "WORKSPACE_UNMANAGED", "{exec}");
        assert!(
            exec["error"]["message"]
                .as_str()
                .unwrap()
                .contains("another root"),
            "{exec}"
        );
        assert!(
            !root.join("started").exists(),
            "the old session ran in the owner's root"
        );
        assert!(!state.join("scratch-q/jobs").exists());
    }

    #[test]
    fn transfer_put_and_get_require_a_live_matching_registration() {
        let (root, state, _env) = pool_workspace("transfer-live");
        let elsewhere = root.with_file_name("transfer-elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let digest = format!("sha256:{}", sha256_hex(b""));
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"scratch-t","root":root.to_string_lossy(),"unmanaged":true}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let stale = session.registry.get("scratch-t").cloned().unwrap();
        let removed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"workspace.remove","params":{
                "workspaceId":"scratch-t","root":root.to_string_lossy(),"dryRun":false}}),
        );
        assert_eq!(removed["result"]["removed"], true, "{removed}");
        assert!(!state.join("scratch-t").exists());

        for method in ["transfer.put", "transfer.get"] {
            let response = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"t","method":method,"params":{
                    "workspaceId":"scratch-t","path":"uploaded.txt","digest":digest,"size":0}}),
            );
            assert_eq!(
                response["error"]["code"], "WORKSPACE_UNMANAGED",
                "{method}: {response}"
            );
        }
        assert!(!root.join("uploaded.txt").exists());
        assert!(fs::read_dir(&root).unwrap().flatten().all(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".tug-upload-")
        }));

        let reopened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"s","method":"workspace.open","params":{
                "workspaceId":"scratch-t","root":elsewhere.to_string_lossy(),"unmanaged":true}}),
        );
        assert!(reopened.get("result").is_some(), "{reopened}");
        session.registry.insert(stale);
        let mismatched = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"m","method":"transfer.put","params":{
                "workspaceId":"scratch-t","path":"uploaded.txt","digest":digest,"size":0}}),
        );
        assert_eq!(
            mismatched["error"]["code"], "WORKSPACE_UNMANAGED",
            "{mismatched}"
        );
        assert!(!root.join("uploaded.txt").exists());
        assert!(fs::read_dir(&root).unwrap().flatten().all(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".tug-upload-")
        }));
    }

    #[test]
    fn replica_pool_exhaustion_has_structured_holders() {
        let (root, _state, _env) = pool_workspace("exhausted");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"pool-full","root":root.to_string_lossy(),"adopt":true}}),
        );
        let first = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c1","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"pool-full","operationId":"one","maxReplicas":1}}),
        );
        assert_eq!(first["result"]["replicaId"], 0);
        let second = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"pool-full","operationId":"two","maxReplicas":1}}),
        );
        assert_eq!(
            second["error"]["code"], "REPLICA_POOL_EXHAUSTED",
            "{second}"
        );
        assert_eq!(second["error"]["retryable"], true);
        assert_eq!(second["error"]["data"]["maxReplicas"], 1);
        assert_eq!(second["error"]["data"]["holders"][0]["replicaId"], 0);
        assert_eq!(second["error"]["data"]["holders"][0]["operationId"], "one");
    }

    #[test]
    fn full_sync_through_the_session() {
        let base = std::env::temp_dir().join(format!("tug-agent-session-{}", std::process::id()));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&state).unwrap();
        let _guard = workspace::set_test_state_root(state.clone());

        let mut session = Session::new().unwrap();
        init(&mut session);
        let open = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"2","method":"workspace.open","params":{
                "workspaceId":"demo","root":root.to_string_lossy(),"adopt":true}})
            .to_string(),
        );
        assert!(open.get("result").is_some(), "{open}");
        let claim = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"3","method":"replica.claim","params":{
                "workspaceId":"demo","operationId":"op1","excludes":[],
                "matcherDigest":empty_matcher()}})
            .to_string(),
        );
        assert!(claim.get("result").is_some(), "{claim}");
        let lease_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        let begin = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"4","method":"sync.begin","params":{
                "workspaceId":"demo","claimId":lease_id,"baseGeneration":0,
                "policy":{"excludes":[]},"matcherDigest":empty_matcher()}})
            .to_string(),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();

        let content = b"hello through the wire\n";
        let digest = format!("sha256:{}", sha256_hex(content));
        let entries = json!([{
            "path":"src/app.txt","type":"file","mode":"0644","size":content.len(),
            "mtimeMs":0,"digest":digest
        }]);
        let entries_reply = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"5","method":"sync.entries","params":{"txnId":txn,"entries":entries}}).to_string(),
        );
        assert!(entries_reply.get("result").is_some(), "{entries_reply}");
        let plan = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"6","method":"sync.plan","params":{"txnId":txn}})
                .to_string(),
        );
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        assert_eq!(plan["result"]["needed"], 1);

        let put = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"7","method":"blob.put","params":{
                "txnId":txn,"digest":digest,"size":content.len()}})
            .to_string(),
        );
        let stream = put["result"]["streamId"].as_u64().unwrap() as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&stream.to_be_bytes());
        frame.extend_from_slice(&0u64.to_be_bytes());
        frame.extend_from_slice(content);
        assert!(session.handle_data(&frame).is_none());
        let end = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"8","method":"stream.end","params":{"streamId":stream}})
                .to_string(),
        );
        assert!(end.get("result").is_some(), "{end}");
        let commit = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"9","method":"sync.commit","params":{
                "txnId":txn,"claimId":lease_id,"planDigest":plan_digest}})
            .to_string(),
        );
        assert_eq!(commit["result"]["generation"], 1, "{commit}");
        assert_eq!(fs::read(root.join("src/app.txt")).unwrap(), content);
    }

    fn read_data_frames(output: &[u8]) -> HashMap<u32, Vec<u8>> {
        let mut streams: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut cursor = std::io::Cursor::new(output.to_vec());
        while let Ok(Some(frame)) = frame::read_frame(&mut cursor) {
            if frame.kind != frame::DATA || frame.payload.len() < 12 {
                continue;
            }
            let id = u32::from_be_bytes([
                frame.payload[0],
                frame.payload[1],
                frame.payload[2],
                frame.payload[3],
            ]);
            streams
                .entry(id)
                .or_default()
                .extend_from_slice(&frame.payload[12..]);
        }
        streams
    }

    #[test]
    fn exec_streams_output_and_reports_exit() {
        let base = std::env::temp_dir().join(format!("tug-agent-exec-{}", std::process::id()));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&state).unwrap();
        let _guard = workspace::set_test_state_root(state.clone());
        let mut session = Session::new().unwrap();
        init(&mut session);
        reply(&mut session, &json!({"jsonrpc":"2.0","id":"1","method":"workspace.open","params":{"workspaceId":"exec-demo","root":root.to_string_lossy(),"adopt":true}}).to_string());
        let claim = reply(&mut session, &json!({"jsonrpc":"2.0","id":"2","method":"replica.claim","params":{"workspaceId":"exec-demo","operationId":"op","excludes":[],"matcherDigest":empty_matcher()}}).to_string());
        let lease_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        let start = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"3","method":"exec.start","params":{
            "workspaceId":"exec-demo","claimId":lease_id,"expectedGeneration":0,
            "argv":["sh","-c","printf hello; printf err >&2; exit 3"]}})
            .to_string(),
        );
        let job = start["result"]["jobId"].as_str().unwrap().to_string();
        let stdout = start["result"]["stdoutStream"].as_u64().unwrap() as u32;
        let stderr = start["result"]["stderrStream"].as_u64().unwrap() as u32;
        reply(&mut session, &json!({"jsonrpc":"2.0","id":"4","method":"stream.credit","params":{"streamId":stdout,"bytes":1048576}}).to_string());
        reply(&mut session, &json!({"jsonrpc":"2.0","id":"5","method":"stream.credit","params":{"streamId":stderr,"bytes":1048576}}).to_string());
        let mut output = Vec::new();
        for _ in 0..200 {
            session.pump(&mut output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let streams = read_data_frames(&output);
        assert_eq!(
            String::from_utf8_lossy(streams.get(&stdout).unwrap()),
            "hello"
        );
        assert_eq!(
            String::from_utf8_lossy(streams.get(&stderr).unwrap()),
            "err"
        );
        let mut status = reply(
            &mut session,
            &json!({"jsonrpc":"2.0","id":"6","method":"exec.status","params":{"jobId":job}})
                .to_string(),
        );
        for _ in 0..200 {
            if status["result"]["state"] != "running" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            status = reply(
                &mut session,
                &json!({"jsonrpc":"2.0","id":"7","method":"exec.status","params":{"jobId":job}})
                    .to_string(),
            );
        }
        assert_eq!(status["result"]["state"], "failed");
        assert_eq!(status["result"]["exitCode"], 3);
    }

    #[test]
    fn artifact_streams_a_file_with_digest() {
        let base = std::env::temp_dir().join(format!("tug-agent-artifact-{}", std::process::id()));
        let root = base.join("replica");
        let state = base.join("state");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&state).unwrap();
        let _guard = workspace::set_test_state_root(state.clone());
        fs::write(root.join("out.bin"), b"artifact").unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        reply(&mut session, &json!({"jsonrpc":"2.0","id":"1","method":"workspace.open","params":{"workspaceId":"artifact-demo","root":root.to_string_lossy(),"adopt":true}}).to_string());
        let open = reply(&mut session, &json!({"jsonrpc":"2.0","id":"2","method":"artifact.open","params":{"workspaceId":"artifact-demo","path":"out.bin"}}).to_string());
        let stream = open["result"]["streamId"].as_u64().unwrap() as u32;
        assert_eq!(open["result"]["size"], 8);
        reply(&mut session, &json!({"jsonrpc":"2.0","id":"3","method":"stream.credit","params":{"streamId":stream,"bytes":4096}}).to_string());
        let mut output = Vec::new();
        for _ in 0..50 {
            session.pump(&mut output).unwrap();
            if session.out_streams.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let streams = read_data_frames(&output);
        assert_eq!(
            String::from_utf8_lossy(streams.get(&stream).unwrap()),
            "artifact"
        );
    }

    fn empty_matcher() -> String {
        crate::model::matcher_digest_for(&[]).unwrap()
    }

    fn wait_terminal(session: &mut Session, job_id: &str) {
        for _ in 0..200 {
            let status = call(
                session,
                json!({"jsonrpc":"2.0","id":"st","method":"exec.status","params":{"jobId":job_id}}),
            );
            let state = status["result"]["state"].as_str().unwrap_or("unknown");
            if matches!(state, "succeeded" | "failed" | "cancelled" | "unknown") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("job {job_id} did not reach a terminal state");
    }

    #[test]
    fn the_one_claim_contract_requires_a_matcher_and_excludes_only() {
        let (root, _state, _env) = pool_workspace("one-contract");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"one-contract","root":root.to_string_lossy(),"adopt":true}}),
        );
        let missing = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c0","method":"replica.claim","params":{
                "workspaceId":"one-contract","operationId":"op"}}),
        );
        assert_eq!(missing["error"]["code"], "INVALID_REQUEST", "{missing}");
        let contract = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"cc","method":"replica.claim","params":{
                "workspaceId":"one-contract","operationId":"op","contract":"invariant",
                "excludes":[],"matcherDigest":empty_matcher()}}),
        );
        assert_eq!(contract["error"]["code"], "INVALID_REQUEST", "{contract}");
        for policy in [
            json!({"excludes":[],"preserve":[]}),
            json!({"excludes":[],"deleteManaged":false}),
            json!({"excludes":[],"contract":"invariant"}),
            json!({"excludes":[],"leaseId":"op"}),
            json!({"excludes":[],"bogus":1}),
        ] {
            let refused = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"cp","method":"replica.claim","params":{
                    "workspaceId":"one-contract","operationId":"op","policy":policy,
                    "excludes":[],"matcherDigest":empty_matcher()}}),
            );
            assert_eq!(refused["error"]["code"], "INVALID_REQUEST", "{refused}");
        }
        let mismatch = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"cm","method":"replica.claim","params":{
                "workspaceId":"one-contract","operationId":"op","excludes":[],
                "matcherDigest":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}}),
        );
        assert_eq!(mismatch["error"]["code"], "POLICY_MISMATCH", "{mismatch}");
        let claimed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{
                "workspaceId":"one-contract","operationId":"op","excludes":[],
                "matcherDigest":empty_matcher()}}),
        );
        let claim_id = claimed["result"]["claimId"].as_str().unwrap().to_string();
        for policy in [
            json!({"excludes":[],"preserve":["x"]}),
            json!({"excludes":[],"deleteManaged":false}),
            json!({"excludes":[],"contract":"invariant"}),
            json!({"excludes":[],"leaseId":"op"}),
            json!({"excludes":[],"bogus":1}),
        ] {
            let refused = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"p","method":"sync.begin","params":{
                    "claimId":claim_id,"baseGeneration":0,"policy":policy,
                    "matcherDigest":empty_matcher()}}),
            );
            assert_eq!(refused["error"]["code"], "INVALID_REQUEST", "{refused}");
        }
        for policy in [
            json!({"excludes":[],"preserve":["x"]}),
            json!({"excludes":[],"contract":"invariant"}),
            json!({"excludes":[],"bogus":1}),
        ] {
            let refused = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"e","method":"exec.start","params":{
                    "workspaceId":"one-contract","claimId":claim_id,"argv":["true"],
                    "policy":policy}}),
            );
            assert_eq!(refused["error"]["code"], "INVALID_REQUEST", "{refused}");
        }
        for policy in [
            json!({"excludes":[],"preserve":["x"]}),
            json!({"excludes":[],"bogus":1}),
        ] {
            let refused = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"v","method":"sync.previewBegin","params":{
                    "workspaceId":"one-contract","root":root.to_string_lossy(),
                    "policy":policy,"matcherDigest":empty_matcher()}}),
            );
            assert_eq!(refused["error"]["code"], "INVALID_REQUEST", "{refused}");
        }
        let lease = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"l","method":"sync.begin","params":{
                "claimId":claim_id,"leaseId":claim_id,"baseGeneration":0,
                "policy":{"excludes":[]},"matcherDigest":empty_matcher()}}),
        );
        assert_eq!(lease["error"]["code"], "INVALID_REQUEST", "{lease}");
        let contract = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"k","method":"sync.begin","params":{
                "claimId":claim_id,"contract":"invariant","baseGeneration":0,
                "policy":{"excludes":[]},"matcherDigest":empty_matcher()}}),
        );
        assert_eq!(contract["error"]["code"], "INVALID_REQUEST", "{contract}");
        let ok = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.begin","params":{
                "claimId":claim_id,"baseGeneration":0,"policy":{"excludes":[]},
                "matcherDigest":empty_matcher()}}),
        );
        assert_eq!(ok["result"]["mode"], "entries", "{ok}");
    }

    #[test]
    fn a_noop_with_a_foreign_path_takes_the_known_transaction_path() {
        let (root, _state, _env) = pool_workspace("foreign-noop");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"foreign-noop","root":root.to_string_lossy()}}),
        );
        let matcher = empty_matcher();
        let plain = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c0","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"foreign-noop","operationId":"plain","prefer":0,"createDerived":false}}),
        );
        let plain_id = plain["result"]["claimId"].as_str().unwrap().to_string();
        let (generation, digest) = commit_file(
            &mut session,
            "foreign-noop",
            &plain_id,
            0,
            "app.txt",
            b"app",
        );
        let released = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":plain_id}}),
        );
        assert_eq!(released["result"]["released"], true, "{released}");
        let claimed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"foreign-noop","operationId":"op",
                "matcherDigest":matcher,"excludes":[],"prefer":0,"createDerived":false}}),
        );
        let claim_id = claimed["result"]["claimId"].as_str().unwrap().to_string();
        assert_eq!(claimed["result"]["generation"], generation, "{claimed}");
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let begin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.begin","params":{
                "claimId":claim_id,"baseGeneration":generation,
                "desiredManifestDigest":digest,
                "policy":{"excludes":[]},
                "matcherDigest":matcher}}),
        );
        assert_eq!(begin["result"]["mode"], "known", "{begin}");
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.plan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["result"]["foreign"], 1, "{plan}");
        assert_eq!(plan["result"]["ownershipRequired"], false, "{plan}");
        let page = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pp","method":"sync.planPage","params":{
                "txnId":txn,"kind":"foreign","offset":0,"limit":10}}),
        );
        assert_eq!(page["result"]["items"][0]["path"], "foreign.txt", "{page}");
        assert_eq!(page["result"]["items"][0]["action"], "delete", "{page}");
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        let committed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"sync.commit","params":{
                "txnId":txn,"claimId":claim_id,"planDigest":plan_digest}}),
        );
        assert!(committed.get("result").is_some(), "{committed}");
        assert!(!root.join("foreign.txt").exists());
        let second = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b2","method":"sync.begin","params":{
                "claimId":claim_id,"baseGeneration":generation,
                "desiredManifestDigest":digest,
                "policy":{"excludes":[]},
                "matcherDigest":matcher}}),
        );
        assert_eq!(second["result"]["mode"], "noop", "{second}");
    }

    #[test]
    fn a_large_foreign_set_pages_and_truncates_the_error() {
        let (root, _state, _env) = pool_workspace("foreign-paging");
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"foreign-paging","root":root.to_string_lossy(),"adopt":true}}),
        );
        // The root was empty at M0; every file below appears after adoption and is foreign.
        for index in 0..120 {
            fs::write(root.join(format!("foreign-{index:03}.txt")), b"x").unwrap();
        }
        let matcher = empty_matcher();
        let claimed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"foreign-paging","operationId":"op",
                "matcherDigest":matcher,"excludes":[],"prefer":0,"createDerived":false}}),
        );
        let claim_id = claimed["result"]["claimId"].as_str().unwrap().to_string();
        let begin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.begin","params":{
                "claimId":claim_id,"baseGeneration":0,
                "policy":{"excludes":[]},
                "matcherDigest":matcher}}),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.plan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["result"]["foreign"], 120, "{plan}");
        assert_eq!(plan["result"]["ownershipRequired"], true, "{plan}");
        let first = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p1","method":"sync.planPage","params":{
                "txnId":txn,"kind":"foreign","offset":0,"limit":50}}),
        );
        assert_eq!(first["result"]["items"].as_array().unwrap().len(), 50);
        assert_eq!(first["result"]["more"], true, "{first}");
        let last = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p2","method":"sync.planPage","params":{
                "txnId":txn,"kind":"foreign","offset":100,"limit":50}}),
        );
        assert_eq!(last["result"]["items"].as_array().unwrap().len(), 20);
        assert_eq!(last["result"]["more"], false, "{last}");
        let plan_digest = plan["result"]["planDigest"].as_str().unwrap().to_string();
        let commit = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"sync.commit","params":{
                "txnId":txn,"claimId":claim_id,"planDigest":plan_digest}}),
        );
        assert_eq!(commit["error"]["code"], "OWNERSHIP_REQUIRED", "{commit}");
        assert_eq!(commit["error"]["data"]["count"], 120);
        assert_eq!(
            commit["error"]["data"]["paths"].as_array().unwrap().len(),
            100
        );
        assert_eq!(commit["error"]["data"]["truncated"], true);
    }

    #[test]
    fn exec_start_establishes_the_one_managed_contract() {
        let (root, _state, _env) = pool_workspace("exec-sweep");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-sweep","root":root.to_string_lossy()}}),
        );
        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c1","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"exec-sweep","operationId":"one","prefer":0,"createDerived":false}}),
        );
        let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        fs::write(root.join("foreign.txt"), b"foreign").unwrap();
        let job = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                "workspaceId":"exec-sweep","claimId":claim_id,"argv":["true"]}}),
        );
        assert!(job.get("result").is_some(), "{job}");
        let job_id = job["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &job_id);
        assert!(
            !root.join("foreign.txt").exists(),
            "every claim establishes the invariant before exec"
        );
        let released = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r","method":"replica.release","params":{"claimId":claim_id}}),
        );
        assert_eq!(released["result"]["released"], true, "{released}");
    }

    #[test]
    fn exec_start_reports_repair_and_sweep_skips() {
        let (root, _state, _env) = pool_workspace("exec-report");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-report","root":root.to_string_lossy()}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");

        let first_claim = claim_replica_zero(&mut session, "exec-report");
        let (generation, manifest) = commit_file(
            &mut session,
            "exec-report",
            &first_claim,
            0,
            "src/app.txt",
            b"payload",
        );
        assert_eq!(generation, 1);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r1","method":"replica.release","params":{"claimId":first_claim}}),
        );

        // A fresh claim establishes the invariant at exec.start. Drift is repaired and counted.
        fs::write(root.join("src/app.txt"), b"drifted").unwrap();
        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c2","method":"replica.claim","params":{
                "workspaceId":"exec-report","operationId":"report","excludes":[],
                "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false}}),
        );
        let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        let job = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x1","method":"exec.start","params":{
                "workspaceId":"exec-report","claimId":claim_id,
                "expectedManifestDigest":manifest,"argv":["true"]}}),
        );
        assert_eq!(job["result"]["repaired"], 1, "{job}");
        let job_id = job["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &job_id);
        assert_eq!(fs::read(root.join("src/app.txt")).unwrap(), b"payload");

        // A later start under the same claim takes the verify-only branch and still reports
        // repaired drift.
        fs::write(root.join("src/app.txt"), b"drifted again").unwrap();
        let repair = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x2","method":"exec.start","params":{
                "workspaceId":"exec-report","claimId":claim_id,"argv":["true"]}}),
        );
        assert_eq!(repair["result"]["repaired"], 1, "{repair}");
        let repair_id = repair["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &repair_id);

        // A clean start under the same claim verifies without repairing.
        let clean = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x3","method":"exec.start","params":{
                "workspaceId":"exec-report","claimId":claim_id,"argv":["true"]}}),
        );
        assert_eq!(clean["result"]["repaired"], 0, "{clean}");
        let clean_id = clean["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &clean_id);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r2","method":"replica.release","params":{"claimId":claim_id}}),
        );

        // A retained path is passed through as sweepSkipped, and the establish branch still
        // reports its repair count.
        fs::write(root.join("src/app.txt"), b"drifted again").unwrap();
        fs::create_dir_all(root.join("keep")).unwrap();
        fs::write(root.join("keep/local.txt"), b"local").unwrap();
        let matcher = crate::model::matcher_digest_for(&["keep/local.txt".to_string()]).unwrap();
        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c3","method":"replica.claim","params":{
                "workspaceId":"exec-report","operationId":"retained","excludes":["keep/local.txt"],
                "matcherDigest":matcher,"prefer":0,"createDerived":false}}),
        );
        let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();
        let job = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x3","method":"exec.start","params":{
                "workspaceId":"exec-report","claimId":claim_id,
                "expectedManifestDigest":manifest,"argv":["true"]}}),
        );
        assert_eq!(job["result"]["repaired"], 1, "{job}");
        let skipped = job["result"]["sweepSkipped"].as_array().unwrap_or_else(|| {
            panic!("sweepSkipped was not passed through: {job}");
        });
        assert!(
            skipped
                .iter()
                .any(|entry| entry["path"] == "keep" && entry["reason"] == "content"),
            "{job}"
        );
        let job_id = job["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &job_id);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r3","method":"replica.release","params":{"claimId":claim_id}}),
        );
    }

    #[test]
    fn exec_start_counts_a_restored_empty_directory() {
        let (root, _state, _env) = pool_workspace("exec-dir-report");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-dir-report","root":root.to_string_lossy()}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");

        let first_claim = claim_replica_zero(&mut session, "exec-dir-report");
        let content = b"keep";
        let digest = format!("sha256:{}", sha256_hex(content));
        let entries = json!([
            {"path":"empty","type":"dir","mode":"0755","size":0,"mtimeMs":0},
            {"path":"keep.txt","type":"file","mode":"0644",
             "size":content.len(),"mtimeMs":0,"digest":digest}
        ]);
        let (generation, manifest) = commit_entries(
            &mut session,
            "exec-dir-report",
            &first_claim,
            0,
            entries,
            &[(digest, content.to_vec())],
        );
        assert_eq!(generation, 1);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r1","method":"replica.release","params":{"claimId":first_claim}}),
        );

        let claim = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{
                "workspaceId":"exec-dir-report","operationId":"dir","excludes":[],
                "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false}}),
        );
        let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();

        // First start: the establish engine recreates the missing committed directory and counts
        // it. A later start under the same claim takes the verify-only fast path and counts it
        // there too.
        for expected in [1, 1] {
            fs::remove_dir(root.join("empty")).unwrap();
            let job = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                    "workspaceId":"exec-dir-report","claimId":claim_id,
                    "expectedManifestDigest":manifest,"argv":["true"]}}),
            );
            assert_eq!(job["result"]["repaired"], expected, "{job}");
            let job_id = job["result"]["jobId"].as_str().unwrap().to_string();
            wait_terminal(&mut session, &job_id);
            assert!(
                root.join("empty").is_dir(),
                "the directory was not restored"
            );
        }

        let clean = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x2","method":"exec.start","params":{
                "workspaceId":"exec-dir-report","claimId":claim_id,"argv":["true"]}}),
        );
        assert_eq!(clean["result"]["repaired"], 0, "{clean}");
        let clean_id = clean["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &clean_id);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r2","method":"replica.release","params":{"claimId":claim_id}}),
        );
    }

    #[test]
    fn exec_start_counts_a_restored_transition_once() {
        let (root, _state, _env) = pool_workspace("exec-transition-report");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-transition-report","root":root.to_string_lossy()}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let first_claim = claim_replica_zero(&mut session, "exec-transition-report");
        let (generation, manifest) = commit_file(
            &mut session,
            "exec-transition-report",
            &first_claim,
            0,
            "target.txt",
            b"payload",
        );
        assert_eq!(generation, 1);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"r1","method":"replica.release","params":{"claimId":first_claim}}),
        );

        // A trusted baseline plus an engine transition must count one restored path, not both the
        // engine event and the drift repair that follows it.
        for replacement in ["symlink", "directory"] {
            if replacement == "symlink" {
                fs::remove_file(root.join("target.txt")).unwrap();
                std::os::unix::fs::symlink("elsewhere", root.join("target.txt")).unwrap();
            } else {
                fs::remove_file(root.join("target.txt")).unwrap();
                fs::create_dir(root.join("target.txt")).unwrap();
            }
            let claim = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{
                    "workspaceId":"exec-transition-report","operationId":"transition","excludes":[],
                    "matcherDigest":empty_matcher(),"prefer":0,"createDerived":false}}),
            );
            let claim_id = claim["result"]["claimId"].as_str().unwrap().to_string();
            let job = call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"x","method":"exec.start","params":{
                    "workspaceId":"exec-transition-report","claimId":claim_id,
                    "expectedManifestDigest":manifest,"argv":["true"]}}),
            );
            assert_eq!(job["result"]["repaired"], 1, "{replacement}: {job}");
            let job_id = job["result"]["jobId"].as_str().unwrap().to_string();
            wait_terminal(&mut session, &job_id);
            let metadata = fs::symlink_metadata(root.join("target.txt")).unwrap();
            assert!(metadata.is_file() && !metadata.file_type().is_symlink());
            assert_eq!(fs::read(root.join("target.txt")).unwrap(), b"payload");
            call(
                &mut session,
                json!({"jsonrpc":"2.0","id":"r2","method":"replica.release","params":{"claimId":claim_id}}),
            );
        }
    }

    #[test]
    fn previewing_an_unmanaged_root_scans_it_read_only_when_adopt_is_requested() {
        let (root, state, _env) = pool_workspace("adopt-preview");
        fs::write(root.join("existing.txt"), b"existing").unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let refused = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.previewBegin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"adopt-preview","root":root.to_string_lossy(),
                "policy":{"excludes":[]}}}),
        );
        assert_eq!(refused["error"]["code"], "WORKSPACE_UNMANAGED", "{refused}");
        let adopt = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.previewBegin","params":{"matcherDigest":empty_matcher(),
                "workspaceId":"adopt-preview","root":root.to_string_lossy(),"adopt":true,
                "policy":{"excludes":[]}}}),
        );
        let txn = adopt["result"]["txnId"].as_str().unwrap().to_string();
        assert_eq!(adopt["result"]["state"], "UNMANAGED", "{adopt}");
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"pp","method":"sync.previewPlan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["result"]["changes"], 1, "{plan}");
        assert!(
            plan["result"]["changes"] == 1,
            "the preview shows M0 minus M_new: {plan}"
        );
        assert!(
            adopt["result"]["manifestDigest"]
                .as_str()
                .unwrap_or_default()
                .starts_with("sha256:"),
            "the preview returns the M0 digest: {adopt}"
        );
        assert!(!state.join("adopt-preview/state.json").exists());
        assert!(root.join("existing.txt").exists());
    }

    #[test]
    fn a_preview_reports_case_distinct_names_on_an_exact_filesystem() {
        let (root, _state, _env) = pool_workspace("preview-case-exact");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe::exact());
        let matcher = empty_matcher();
        let begin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.previewBegin","params":{
                "workspaceId":"preview-case-exact","root":root.to_string_lossy(),
                "policy":{"excludes":[]},
                "matcherDigest":matcher}}),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        let entries = json!([
            {"path":"Makefile","type":"file","mode":"0644","size":5,"mtimeMs":0,
             "digest":format!("sha256:{}", sha256_hex(b"upper"))},
            {"path":"makefile","type":"file","mode":"0644","size":5,"mtimeMs":0,
             "digest":format!("sha256:{}", sha256_hex(b"lower"))}
        ]);
        let accepted = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"e","method":"sync.previewEntries","params":{
                "txnId":txn,"entries":entries}}),
        );
        assert_eq!(accepted["result"]["accepted"], true, "{accepted}");
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.previewPlan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["result"]["changes"], 2, "{plan}");
        assert_eq!(plan["result"]["foreign"], 0, "{plan}");
        let _ = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"end","method":"sync.previewEnd","params":{"txnId":txn}}),
        );
    }

    #[test]
    fn a_preview_rejects_names_that_fold_on_an_insensitive_filesystem() {
        let (root, _state, _env) = pool_workspace("preview-case-folding");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let _guard = crate::probe::set_test_probe(crate::probe::FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        });
        let matcher = empty_matcher();
        let begin = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"b","method":"sync.previewBegin","params":{
                "workspaceId":"preview-case-folding","root":root.to_string_lossy(),
                "policy":{"excludes":[]},
                "matcherDigest":matcher}}),
        );
        let txn = begin["result"]["txnId"].as_str().unwrap().to_string();
        let entries = json!([
            {"path":"Makefile","type":"file","mode":"0644","size":5,"mtimeMs":0,
             "digest":format!("sha256:{}", sha256_hex(b"upper"))},
            {"path":"makefile","type":"file","mode":"0644","size":5,"mtimeMs":0,
             "digest":format!("sha256:{}", sha256_hex(b"lower"))}
        ]);
        call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"e","method":"sync.previewEntries","params":{
                "txnId":txn,"entries":entries}}),
        );
        let plan = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"p","method":"sync.previewPlan","params":{"txnId":txn}}),
        );
        assert_eq!(plan["error"]["code"], "NAME_COLLISION", "{plan}");
        assert_eq!(plan["error"]["data"]["fold"], "case", "{plan}");
    }

    #[test]
    fn a_second_exec_under_an_invariant_claim_keeps_the_first_output() {
        let (root, _state, _env) = pool_workspace("exec-twice");
        fs::remove_dir_all(&root).unwrap();
        let mut session = Session::new().unwrap();
        init(&mut session);
        let opened = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"o","method":"workspace.open","params":{
                "workspaceId":"exec-twice","root":root.to_string_lossy()}}),
        );
        assert!(opened.get("result").is_some(), "{opened}");
        let matcher = empty_matcher();
        let claimed = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"c","method":"replica.claim","params":{"excludes":[],"matcherDigest":empty_matcher(),
                "workspaceId":"exec-twice","operationId":"twice","prefer":0,"createDerived":false,
                "matcherDigest":matcher,"excludes":[]}}),
        );
        let claim_id = claimed["result"]["claimId"].as_str().unwrap().to_string();
        let first = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x1","method":"exec.start","params":{
                "workspaceId":"exec-twice","claimId":claim_id,
                "argv":["sh","-c","printf out > out.txt"]}}),
        );
        let first_id = first["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &first_id);
        let first_status = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"s1","method":"exec.status","params":{"jobId":first_id}}),
        );
        assert_eq!(
            first_status["result"]["state"], "succeeded",
            "{first_status}"
        );
        assert!(
            root.join("out.txt").exists(),
            "the command wrote its output"
        );
        let second = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"x2","method":"exec.start","params":{
                "workspaceId":"exec-twice","claimId":claim_id,
                "argv":["test","-f","out.txt"]}}),
        );
        let second_id = second["result"]["jobId"].as_str().unwrap().to_string();
        wait_terminal(&mut session, &second_id);
        let second_status = call(
            &mut session,
            json!({"jsonrpc":"2.0","id":"s2","method":"exec.status","params":{"jobId":second_id}}),
        );
        assert_eq!(
            second_status["result"]["state"], "succeeded",
            "{second_status}"
        );
        assert!(
            root.join("out.txt").exists(),
            "a second exec must not sweep the first command's output"
        );
    }

    #[test]
    fn run_loop_answers_over_a_byte_stream() {
        let mut request = Vec::new();
        frame::write_control(&mut request, r#"{"jsonrpc":"2.0","id":"1","method":"session.initialize","params":{"protocol":{"major":1,"minor":3}}}"#).unwrap();
        frame::write_control(
            &mut request,
            r#"{"jsonrpc":"2.0","id":"2","method":"session.shutdown"}"#,
        )
        .unwrap();
        let mut output = Vec::new();
        let (mut session, _guard) = test_session("run-loop");
        session.run(Cursor::new(request), &mut output).unwrap();
        let mut reader = Cursor::new(output);
        let first = frame::read_frame(&mut reader).unwrap().unwrap();
        let value: Value = serde_json::from_slice(&first.payload).unwrap();
        assert_eq!(value["id"], "1");
        let second = frame::read_frame(&mut reader).unwrap().unwrap();
        let value: Value = serde_json::from_slice(&second.payload).unwrap();
        assert_eq!(value["id"], "2");
    }
}
