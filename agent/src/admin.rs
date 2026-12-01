//! Read-only workspace administration and deliberate removal.
//!
//! `workspace.list` never takes a claim or writes state. `workspace.remove` rechecks the same
//! guards under the registry lock and then removes outside it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::model::Manifest;
use crate::pool::{self, PoolError};
use crate::workspace::{self, Origin, RootComparison, ScratchState, Workspace, WorkspaceState};

fn internal(message: impl Into<String>) -> PoolError {
    PoolError::new("INTERNAL", message, false)
}

#[cfg(test)]
thread_local! {
    static AFTER_STAGE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_REMOVE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static UNDER_REMOVE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_EVICT_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static MEASURE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_stage() {
    let hook = AFTER_STAGE_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_after_stage_hook(hook: impl FnOnce() + 'static) {
    AFTER_STAGE_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn before_remove_lock() {
    let hook = BEFORE_REMOVE_LOCK_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_before_remove_lock_hook(hook: impl FnOnce() + 'static) {
    BEFORE_REMOVE_LOCK_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn under_remove_lock() {
    let hook = UNDER_REMOVE_LOCK_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_under_remove_lock_hook(hook: impl FnOnce() + 'static) {
    UNDER_REMOVE_LOCK_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn before_evict_lock() {
    let hook = BEFORE_EVICT_LOCK_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_before_evict_lock_hook(hook: impl FnOnce() + 'static) {
    BEFORE_EVICT_LOCK_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn measure_hook() {
    let hook = MEASURE_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn set_measure_hook(hook: impl FnOnce() + 'static) {
    MEASURE_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

fn state_dir_of(id: &str) -> PathBuf {
    workspace::state_root().join(id)
}

fn read_state(state_dir: &Path) -> Result<WorkspaceState, String> {
    let text = fs::read_to_string(state_dir.join("state.json")).map_err(|error| {
        format!(
            "cannot read {}: {error}",
            state_dir.join("state.json").display()
        )
    })?;
    serde_json::from_str(&text).map_err(|error| format!("state.json is corrupt: {error}"))
}

fn read_scratch(state_dir: &Path) -> Result<ScratchState, String> {
    let text = fs::read_to_string(state_dir.join("scratch.json")).map_err(|error| {
        format!(
            "cannot read {}: {error}",
            state_dir.join("scratch.json").display()
        )
    })?;
    serde_json::from_str(&text).map_err(|error| format!("scratch.json is corrupt: {error}"))
}

fn looks_like_state_dir(state_dir: &Path) -> bool {
    state_dir.join("replicas").is_dir()
        || state_dir.join("manifest.json").exists()
        || state_dir.join("journal.json").exists()
}

fn replica_origin(state_dir: &Path, id: u64) -> Origin {
    if id == 0 {
        return Origin::Adopted;
    }
    fs::read_to_string(workspace::replica_state(state_dir, id).join("state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<WorkspaceState>(&text).ok())
        .map(|state| state.origin)
        .unwrap_or(Origin::Created)
}

/// One call-level entry budget shared by every root in a `workspace.list {sizes:true}` response.
struct SizeBudget {
    remaining: u64,
}

fn root_size(root: &Path, budget: &mut SizeBudget) -> Value {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = fs::symlink_metadata(root) else {
        return json!({"bytes": 0, "entries": 0, "complete": false});
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return json!({"bytes": metadata.len(), "entries": 1, "complete": true});
    }
    let device = metadata.dev();
    let mut bytes = 0u64;
    let mut entries = 0u64;
    let mut complete = true;
    let mut stack: Vec<PathBuf> = match fs::read_dir(root) {
        Ok(children) => children.flatten().map(|entry| entry.path()).collect(),
        Err(_) => {
            complete = false;
            Vec::new()
        }
    };
    while let Some(path) = stack.pop() {
        if budget.remaining == 0 {
            complete = false;
            break;
        }
        budget.remaining -= 1;
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            complete = false;
            continue;
        };
        entries += 1;
        if metadata.file_type().is_symlink() {
            // Never followed; the target length is the entry's own size.
            bytes += metadata.len();
            continue;
        }
        if metadata.is_dir() {
            if metadata.dev() != device {
                // Never cross a mount; the entry is counted but its contents are not.
                complete = false;
                continue;
            }
            match fs::read_dir(&path) {
                Ok(children) => stack.extend(children.flatten().map(|entry| entry.path())),
                Err(_) => complete = false,
            }
        } else if metadata.is_file() {
            bytes += metadata.len();
        }
    }
    json!({"bytes": bytes, "entries": entries, "complete": complete})
}

fn managed_entry(
    id: &str,
    state_dir: &Path,
    sizes: bool,
    budget: &mut SizeBudget,
) -> Result<Value, String> {
    let state = read_state(state_dir)?;
    let root = PathBuf::from(&state.root);
    let workspace = Workspace {
        id: id.to_string(),
        root: root.clone(),
        state: state_dir.to_path_buf(),
        generation: state.generation,
        manifest: Manifest::empty(),
        recovery: None,
        state_label: "READY",
        policy_digest: state.policy_digest.clone(),
        origin: state.origin,
        ownership: None,
        policy: state.policy.clone(),
        root_identity: state.root_identity,
    };
    let listing = pool::list(&workspace, pool::HARD_MAX_REPLICAS, pool::DEFAULT_IDLE_MS)?;
    let mut retained = None;
    let mut replica0_size: Option<Value> = None;
    let replicas: Vec<Value> = listing
        .replicas
        .iter()
        .map(|replica| {
            let cause = replica
                .recovery
                .as_ref()
                .and_then(|cause| serde_json::to_value(cause).ok());
            if retained.is_none() {
                retained = cause.clone();
            }
            let mut value = json!({
                "replicaId": replica.replica_id,
                "root": replica.root,
                "state": replica.state,
                "origin": if replica.replica_id == 0 {
                    state.origin
                } else {
                    replica_origin(state_dir, replica.replica_id)
                },
                "generation": replica.generation,
                "manifestDigest": replica.manifest_digest,
            });
            if sizes {
                let size = if replica.replica_id == 0 {
                    replica0_size
                        .get_or_insert_with(|| root_size(&root, budget))
                        .clone()
                } else {
                    root_size(Path::new(&replica.root), budget)
                };
                value["size"] = size;
            }
            if let Some(cause) = cause {
                value["retained"] = cause;
            }
            value
        })
        .collect();
    let replica0 = listing
        .replicas
        .iter()
        .find(|replica| replica.replica_id == 0);
    let state_label = if retained.is_some() {
        "RETAINED"
    } else if replica0
        .map(|replica| replica.state == "SYNCING")
        .unwrap_or(false)
    {
        "SYNCING"
    } else if replica0
        .map(|replica| replica.state == "STALE")
        .unwrap_or(false)
    {
        "RECOVERY"
    } else {
        "READY"
    };
    let mut entry = json!({
        "workspaceId": id,
        "root": state.root,
        "kind": "managed",
        "origin": state.origin,
        "generation": state.generation,
        "manifestDigest": state.manifest_digest,
        "state": state_label,
        "replicas": replicas,
    });
    if sizes {
        let size = replica0_size.unwrap_or_else(|| root_size(&root, budget));
        entry["size"] = size;
    }
    if let Some(retained) = retained {
        entry["retained"] = retained;
    }
    Ok(entry)
}

fn scratch_entry(
    id: &str,
    state_dir: &Path,
    sizes: bool,
    budget: &mut SizeBudget,
) -> Result<Value, String> {
    let scratch = read_scratch(state_dir)?;
    let mut entry = json!({
        "workspaceId": id,
        "root": scratch.root,
        "kind": "scratch",
        "origin": scratch.origin,
        "generation": 0,
        "manifestDigest": Manifest::empty().digest,
        "state": "UNMANAGED",
        "replicas": [],
    });
    if sizes {
        entry["size"] = root_size(Path::new(&scratch.root), budget);
    }
    Ok(entry)
}

fn unreadable_entry(id: &str, error: String) -> Value {
    json!({
        "workspaceId": id,
        "root": Value::Null,
        "kind": "managed",
        "origin": Value::Null,
        "generation": 0,
        "manifestDigest": Manifest::empty().digest,
        "state": "UNREADABLE",
        "error": error,
        "replicas": [],
    })
}

/// List every workspace state entry. A corrupt entry is one `UNREADABLE` row, not a failed call.
/// `sizes` is off by default; when on, each listed root is walked without following symlinks or
/// crossing mounts, sharing one 1,000,000-entry budget across the whole response.
pub fn list(include_retained: bool, sizes: bool) -> Result<Value, PoolError> {
    let base = workspace::state_root();
    let mut budget = SizeBudget {
        remaining: 1_000_000,
    };
    let entries = match fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"workspaces": []}))
        }
        Err(error) => return Err(internal(format!("cannot read {}: {error}", base.display()))),
    };
    let mut workspaces = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| internal(format!("cannot read {}: {error}", base.display())))?;
        let id = entry.file_name().to_string_lossy().to_string();
        if workspace::is_internal_state_name(&id) || !entry.path().is_dir() {
            continue;
        }
        let state_dir = entry.path();
        let value = if state_dir.join("state.json").exists() {
            managed_entry(&id, &state_dir, sizes, &mut budget)
                .unwrap_or_else(|error| unreadable_entry(&id, error))
        } else if state_dir.join("scratch.json").exists() {
            scratch_entry(&id, &state_dir, sizes, &mut budget)
                .unwrap_or_else(|error| unreadable_entry(&id, error))
        } else if looks_like_state_dir(&state_dir) {
            unreadable_entry(
                &id,
                "state directory has no readable state.json or scratch.json".into(),
            )
        } else {
            continue;
        };
        if !include_retained && value["state"] == "RETAINED" {
            continue;
        }
        workspaces.push(value);
    }
    workspaces.sort_by(|left, right| {
        left["workspaceId"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["workspaceId"].as_str().unwrap_or_default())
    });
    Ok(json!({"workspaces": workspaces}))
}

fn replica_ids(state_dir: &Path, root: &Path) -> Result<Vec<u64>, PoolError> {
    workspace::assert_fleet_dir_safe(root).map_err(PoolError::from_message)?;
    workspace::assert_replica_state_dir_safe(state_dir).map_err(PoolError::from_message)?;
    let mut ids = BTreeSet::new();
    for base in [
        state_dir.join(workspace::REPLICA_STATE_DIR),
        workspace::fleet_dir(root).join("replicas"),
    ] {
        let Ok(entries) = fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            if let Ok(id) = entry.file_name().to_string_lossy().parse::<u64>() {
                if id > 0 {
                    ids.insert(id);
                }
            }
        }
    }
    Ok(ids.into_iter().collect())
}

fn holder_json(state_dir: &Path, id: u64) -> Value {
    let state = workspace::replica_state(state_dir, id);
    let claim = fs::read_to_string(state.join("claim.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let mut value = json!({
        "replicaId": id,
        "lock": state.join(if id == 0 { "lease.lock" } else { "claim.lock" }),
    });
    if let Some(claim) = claim {
        value["claim"] = claim;
    }
    value
}

fn claims_held(state_dir: &Path, ids: &[u64]) -> Vec<Value> {
    let mut holders = Vec::new();
    // The admin guard uses the exclusive probe: a running managed transfer or artifact read
    // holds the claim file shared and must block removal. Pool selection keeps `claim_is_free`.
    if workspace::claim_is_held(&state_dir.join("lease.lock")) {
        holders.push(holder_json(state_dir, 0));
    }
    for id in ids {
        if workspace::claim_is_held(&workspace::replica_state(state_dir, *id).join("claim.lock")) {
            holders.push(holder_json(state_dir, *id));
        }
    }
    holders
}

fn journal_causes(state_dir: &Path, root: &Path, ids: &[u64]) -> Vec<Value> {
    let mut causes = Vec::new();
    if workspace::journal_exists(state_dir) {
        causes.push(json!({
            "replicaId": 0,
            "state": state_dir,
            "root": root,
        }));
    }
    for id in ids {
        let state = workspace::replica_state(state_dir, *id);
        if workspace::journal_exists(&state) {
            causes.push(json!({
                "replicaId": id,
                "state": state,
                "root": workspace::replica_root(root, *id),
            }));
        }
    }
    causes
}

fn guard(state_dir: &Path, root: &Path, ids: &[u64]) -> Result<(), PoolError> {
    let holders = claims_held(state_dir, ids);
    if !holders.is_empty() {
        return Err(
            PoolError::new("WORKSPACE_BUSY", "a workspace claim is held", true)
                .with_data(json!({"holders": holders})),
        );
    }
    let journals = journal_causes(state_dir, root, ids);
    if !journals.is_empty() {
        return Err(PoolError::new(
            "RECOVERY_REQUIRED",
            "the workspace has an unfinished transaction; move the journal and state aside deliberately per SPEC 7.7",
            true,
        )
        .with_data(json!({"cause": journals})));
    }
    Ok(())
}

fn dir_size(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return metadata.len();
    }
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|entry| dir_size(&entry.path())).sum())
        .unwrap_or(0)
}

#[derive(Clone)]
struct PlannedReplica {
    id: u64,
    root: PathBuf,
    state: PathBuf,
    delete_root: bool,
    delete_state: bool,
    reason: Option<&'static str>,
    root_exists: bool,
}

struct RemovalPlan {
    replicas: Vec<PlannedReplica>,
    root_kept: bool,
    root_identity: Option<&'static str>,
    retained: Vec<Value>,
}

fn replica0_plan(state: &WorkspaceState, root: &Path) -> (bool, Option<&'static str>) {
    if state.origin != Origin::Created {
        return (false, None);
    }
    let Some(recorded) = state.root_identity else {
        return (false, Some("unverifiable"));
    };
    let Some(current) = workspace::current_root_identity(root) else {
        return (false, Some("missing"));
    };
    match recorded.compare(&current) {
        RootComparison::Same | RootComparison::Renumbered => (true, None),
        RootComparison::Unverifiable => (false, Some("unverifiable")),
        RootComparison::Replaced => (false, Some("replaced")),
    }
}

fn derived_plan(state_dir: &Path, root: &Path, id: u64) -> PlannedReplica {
    let state = workspace::replica_state(state_dir, id);
    let expected = workspace::replica_root(root, id);
    let root_exists = fs::symlink_metadata(&expected).is_ok();
    let mut planned = PlannedReplica {
        id,
        root: expected.clone(),
        state: state.clone(),
        delete_root: false,
        delete_state: state.exists(),
        reason: None,
        root_exists,
    };
    let Ok(text) = fs::read_to_string(state.join("state.json")) else {
        planned.reason = Some("state-missing");
        return planned;
    };
    let Ok(parsed) = serde_json::from_str::<WorkspaceState>(&text) else {
        planned.reason = Some("state-unreadable");
        return planned;
    };
    if !workspace::root_path_matches(&parsed.root, &expected) {
        planned.reason = Some("root-mismatch");
        return planned;
    }
    if !root_exists {
        // The state entry is removed with the workspace; there is no root to delete.
        return planned;
    }
    // Root deletion uses exactly the idle-eviction proof: loadable state and manifest,
    // `origin:created`, a recorded birth time and a real root whose identity compares
    // Same/Renumbered. A weaker identity never deletes a root.
    match pool::eviction_hold(&state, &expected) {
        None => planned.delete_root = true,
        Some(pool::EvictionHold::NotOwned) => planned.reason = Some("not-owned"),
        Some(pool::EvictionHold::WeakRootIdentity) => planned.reason = Some("weak-root-identity"),
    }
    planned
}

fn scratch_root_plan(scratch: &ScratchState, root: &Path) -> (bool, Option<&'static str>) {
    if scratch.origin != Origin::Created {
        return (false, None);
    }
    let Some(recorded) = scratch.root_identity else {
        return (false, Some("unverifiable"));
    };
    if recorded.birth_ns.is_none() {
        return (false, Some("unverifiable"));
    }
    let Some(current) = workspace::current_root_identity(root) else {
        return (false, Some("missing"));
    };
    match recorded.compare(&current) {
        RootComparison::Same | RootComparison::Renumbered => (true, None),
        RootComparison::Unverifiable => (false, Some("unverifiable")),
        RootComparison::Replaced => (false, Some("replaced")),
    }
}

fn plan_removal(state_dir: &Path, root: &Path, entry: &EntryState, ids: &[u64]) -> RemovalPlan {
    let mut replicas = Vec::new();
    let mut retained = Vec::new();
    let root_exists = fs::symlink_metadata(root).is_ok();
    let (root_kept, root_identity) = if let Some(state) = entry.state.as_ref() {
        let (delete_root, reason) = replica0_plan(state, root);
        replicas.push(PlannedReplica {
            id: 0,
            root: root.to_path_buf(),
            state: state_dir.to_path_buf(),
            delete_root,
            delete_state: false,
            reason: None,
            root_exists,
        });
        (!delete_root, reason)
    } else if let Some(scratch) = entry.scratch.as_ref() {
        let (delete_root, reason) = scratch_root_plan(scratch, root);
        replicas.push(PlannedReplica {
            id: 0,
            root: root.to_path_buf(),
            state: state_dir.to_path_buf(),
            delete_root,
            delete_state: false,
            reason: None,
            root_exists,
        });
        (!delete_root, reason)
    } else {
        replicas.push(PlannedReplica {
            id: 0,
            root: root.to_path_buf(),
            state: state_dir.to_path_buf(),
            delete_root: false,
            delete_state: false,
            reason: None,
            root_exists,
        });
        (true, None)
    };
    for id in ids {
        let planned = derived_plan(state_dir, root, *id);
        if let Some(reason) = planned.reason {
            retained.push(json!({
                "replicaId": id,
                "root": planned.root,
                "reason": reason,
            }));
        }
        replicas.push(planned);
    }
    RemovalPlan {
        replicas,
        root_kept,
        root_identity,
        retained,
    }
}

/// Measure a removal plan without mutating or holding the registry lock. The dry run reports this
/// number; the apply measures the staged trash instead.
fn plan_size(state_dir: &Path, plan: &RemovalPlan) -> u64 {
    #[cfg(test)]
    measure_hook();
    dir_size(state_dir)
        + plan
            .replicas
            .iter()
            .filter(|replica| replica.delete_root && replica.root_exists)
            .map(|replica| dir_size(&replica.root))
            .sum::<u64>()
}

fn replica_state_name(planned: &PlannedReplica, executed: bool) -> &'static str {
    if planned.reason.is_some() {
        if executed {
            "retained"
        } else {
            "retain"
        }
    } else if planned.id == 0 || planned.delete_root || planned.delete_state {
        if executed {
            if planned.delete_root || planned.delete_state {
                "deleted"
            } else {
                "kept"
            }
        } else if planned.delete_root || planned.delete_state {
            "delete"
        } else {
            "keep"
        }
    } else if executed {
        "kept"
    } else {
        "keep"
    }
}

fn removal_response(
    id: &str,
    state_dir: &Path,
    plan: &RemovalPlan,
    dry_run: bool,
    removed: bool,
) -> Value {
    let replicas: Vec<Value> = plan
        .replicas
        .iter()
        .map(|replica| {
            let mut value = json!({
                "replicaId": replica.id,
                "root": replica.root,
                "state": replica_state_name(replica, !dry_run),
            });
            if let Some(reason) = replica.reason {
                value["reason"] = json!(reason);
            }
            value
        })
        .collect();
    let mut value = json!({
        "workspaceId": id,
        "dryRun": dry_run,
        "removed": removed,
        "rootKept": plan.root_kept,
        "stateDir": state_dir,
        "replicas": replicas,
    });
    if let Some(reason) = plan.root_identity {
        value["rootIdentity"] = json!(reason);
    }
    if !plan.retained.is_empty() {
        value["retained"] = json!(plan.retained);
    }
    value
}

fn ensure_trash_dir(root: &Path) -> Result<PathBuf, PoolError> {
    workspace::assert_fleet_dir_safe(root).map_err(|error| PoolError::other(error.to_string()))?;
    let trash = workspace::fleet_dir(root).join("trash");
    fs::create_dir_all(&trash).map_err(|error| PoolError::other(error.to_string()))?;
    fs::set_permissions(
        &trash,
        fs::Permissions::from_mode(workspace::STATE_DIR_MODE),
    )
    .map_err(|error| PoolError::other(error.to_string()))?;
    Ok(trash)
}

fn stamp() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}-{:x}", std::process::id())
}

struct EntryState {
    state: Option<WorkspaceState>,
    scratch: Option<ScratchState>,
}

fn read_entry(state_dir: &Path) -> Result<EntryState, PoolError> {
    if state_dir.join("state.json").exists() {
        let state =
            read_state(state_dir).map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
        Ok(EntryState {
            state: Some(state),
            scratch: None,
        })
    } else if state_dir.join("scratch.json").exists() {
        let scratch = read_scratch(state_dir)
            .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
        Ok(EntryState {
            state: None,
            scratch: Some(scratch),
        })
    } else {
        Err(PoolError::new(
            "STORE_CORRUPT",
            "workspace state directory has no state.json or scratch.json",
            false,
        ))
    }
}

fn stored_root_of(state_dir: &Path, entry: &EntryState) -> Result<PathBuf, PoolError> {
    if let Some(state) = &entry.state {
        return Ok(PathBuf::from(&state.root));
    }
    let _ = state_dir;
    match &entry.scratch {
        Some(scratch) => Ok(PathBuf::from(&scratch.root)),
        None => Err(PoolError::new(
            "STORE_CORRUPT",
            "workspace state directory has no state.json or scratch.json",
            false,
        )),
    }
}

/// A registered workspace snapshot used by removal: managed state or scratch bookkeeping, its
/// stored root, and every derived replica id.
type RegisteredState = Option<(EntryState, PathBuf, Vec<u64>)>;

/// Read one registration and run the same root and claim/journal guards. `None` means the state
/// directory is gone; a concurrent remove already won.
fn registered_state(
    id: &str,
    state_dir: &Path,
    requested: Option<&Path>,
) -> Result<RegisteredState, PoolError> {
    if !state_dir.is_dir() {
        return Ok(None);
    }
    let entry = read_entry(state_dir)?;
    let stored_root = stored_root_of(state_dir, &entry)?;
    if let Some(requested) = requested {
        if !workspace::root_path_matches(&stored_root.to_string_lossy(), requested) {
            return Err(PoolError::new(
                "ROOT_MISMATCH",
                format!(
                    "workspace {id} is registered at {} not {}",
                    stored_root.display(),
                    requested.display()
                ),
                false,
            )
            .with_data(json!({"workspaceId": id, "root": requested, "registered": stored_root})));
        }
    }
    // The `.fleet` namespace and the replica state container are Fleet-owned. Check them before
    // any planning can enumerate or delete through a symlink.
    workspace::assert_fleet_dir_safe(&stored_root).map_err(PoolError::from_message)?;
    let ids = replica_ids(state_dir, &stored_root)?;
    guard(state_dir, &stored_root, &ids)?;
    Ok(Some((entry, stored_root, ids)))
}

fn scratch_busy(state_dir: &Path) -> PoolError {
    PoolError::new(
        "WORKSPACE_BUSY",
        "a scratch job or transfer is running",
        true,
    )
    .with_data(json!({"holders": [{
        "replicaId": 0,
        "lock": workspace::scratch_lock_path(state_dir),
    }]}))
}

fn unknown_removal(id: &str, state_dir: &Path, dry_run: bool) -> Value {
    json!({
        "workspaceId": id,
        "dryRun": dry_run,
        "removed": false,
        "reason": "unknown",
        "rootKept": true,
        "stateDir": state_dir,
        "replicas": [],
    })
}

/// A real `<root>.fleet/trash` directory. The caller gets `WORKSPACE_ROOT_CONFLICT` for a
/// symlinked or non-directory `.fleet`/`trash`; no trash is ever read through a link.
fn existing_trash_dir(root: &Path) -> Result<Option<PathBuf>, PoolError> {
    workspace::assert_fleet_dir_safe(root).map_err(PoolError::from_message)?;
    let trash = workspace::fleet_dir(root).join("trash");
    match fs::symlink_metadata(&trash) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(Some(trash)),
        Ok(_) => Err(PoolError::new(
            "WORKSPACE_ROOT_CONFLICT",
            format!(
                "replica directory {} must be a real directory",
                trash.display()
            ),
            false,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PoolError::other(error.to_string())),
    }
}

fn leftover_tombstones(state_root: &Path, id: &str) -> Vec<PathBuf> {
    let prefix = format!(".remove-{id}@");
    let Ok(entries) = fs::read_dir(state_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect()
}

/// A crashed remove leaves `<stateRoot>/.remove-<id>@<stamp>` behind. The state directory of the
/// old id is gone, so a later remove of the same id has nothing to plan; still collect the
/// tombstone under the registry lock.
fn collect_orphan_tombstones(id: &str) -> Result<(), PoolError> {
    let base = workspace::state_root();
    if !base.is_dir() {
        // Nothing to collect, and an unknown id must not create the state root or its lock.
        return Ok(());
    }
    let tombstones = {
        let _lock = workspace::registry_lock().map_err(internal)?;
        leftover_tombstones(&base, id)
    };
    for path in tombstones {
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(PoolError::new(
                    "INTERNAL",
                    format!("could not delete leftover {}: {error}", path.display()),
                    false,
                ))
            }
        }
    }
    Ok(())
}

fn evict_hold_reason(hold: pool::EvictionHold) -> &'static str {
    match hold {
        pool::EvictionHold::NotOwned => "not-owned",
        pool::EvictionHold::WeakRootIdentity => "weak-root-identity",
    }
}

fn evicted_response(
    id: &str,
    replica_id: u64,
    dry_run: bool,
    root: &Path,
    deleted_bytes: Option<u64>,
    remains: &[Value],
) -> Value {
    let mut value = json!({
        "workspaceId": id,
        "replicaId": replica_id,
        "dryRun": dry_run,
        "evicted": !dry_run,
        "root": root,
    });
    if dry_run {
        value["wouldEvict"] = json!(true);
    }
    if let Some(bytes) = deleted_bytes {
        value["deletedBytes"] = json!(bytes);
    }
    if !remains.is_empty() {
        value["remains"] = json!(remains);
    }
    value
}

fn not_evicted_response(
    id: &str,
    replica_id: u64,
    dry_run: bool,
    root: &Path,
    reason: &str,
) -> Value {
    json!({
        "workspaceId": id,
        "replicaId": replica_id,
        "dryRun": dry_run,
        "evicted": false,
        "root": root,
        "reason": reason,
    })
}

/// Evict one derived replica without opening the workspace. The stored root and the replica's
/// state are read the same way removal reads them; replica 0 is never a target. `dryRun` reports
/// what an apply would do and stages nothing.
pub fn evict(
    id: &str,
    root_input: &str,
    replica_id: u64,
    dry_run: bool,
) -> Result<Value, PoolError> {
    workspace::validate_workspace_id(id).map_err(PoolError::from_message)?;
    if replica_id == 0 {
        return Err(PoolError::new(
            "INVALID_REQUEST",
            "replica 0 is never evicted",
            false,
        ));
    }
    let root = PathBuf::from(root_input);
    if !root.is_absolute() {
        return Err(PoolError::new(
            "INVALID_REQUEST",
            "root must be absolute",
            false,
        ));
    }
    let state_dir = state_dir_of(id);
    if !state_dir.is_dir() {
        // No registration. A derived root can still be present; it is reported as a root-only
        // slot and never renamed or deleted. Anywhere else the replica is unknown.
        workspace::assert_fleet_dir_safe(&root).map_err(PoolError::from_message)?;
        let remnant = workspace::replica_root(&root, replica_id);
        if fs::symlink_metadata(&remnant).is_ok() {
            return Ok(not_evicted_response(
                id,
                replica_id,
                dry_run,
                &remnant,
                "root-only",
            ));
        }
        return Err(PoolError::new(
            "REPLICA_UNKNOWN",
            format!("replica {replica_id} does not exist for workspace {id}"),
            false,
        )
        .with_data(json!({"replicaId": replica_id})));
    }
    let entry = read_entry(&state_dir)?;
    let Some(state) = entry.state else {
        return Err(PoolError::new(
            "REPLICA_UNKNOWN",
            format!("replica {replica_id} does not exist for a scratch workspace"),
            false,
        )
        .with_data(json!({"replicaId": replica_id})));
    };
    let stored_root = PathBuf::from(&state.root);
    if !workspace::root_path_matches(&state.root, &root) {
        return Err(PoolError::new(
            "ROOT_MISMATCH",
            format!(
                "workspace {id} is registered at {} not {}",
                stored_root.display(),
                root.display()
            ),
            false,
        )
        .with_data(json!({"workspaceId": id, "root": root, "registered": stored_root})));
    }
    workspace::assert_fleet_dir_safe(&stored_root).map_err(PoolError::from_message)?;
    workspace::assert_replica_state_dir_safe(&state_dir).map_err(PoolError::from_message)?;
    let target_state = workspace::replica_state(&state_dir, replica_id);
    let target_root = workspace::replica_root(&stored_root, replica_id);
    if fs::symlink_metadata(&target_state).is_err() && fs::symlink_metadata(&target_root).is_err() {
        return Err(PoolError::new(
            "REPLICA_UNKNOWN",
            format!("replica {replica_id} does not exist for workspace {id}"),
            false,
        )
        .with_data(json!({"replicaId": replica_id})));
    }
    let target = pool::EvictTarget {
        id: replica_id,
        workspace_root: stored_root.clone(),
        state_root: state_dir.clone(),
    };
    let policy = pool::load_policy_at(&state_dir);
    #[cfg(test)]
    before_evict_lock();
    let outcome = if dry_run {
        pool::inspect_evict(&target, &policy)
    } else {
        pool::evict_one(&target, &policy, pool::EvictMode::Explicit)
    }
    .map_err(internal)?;
    let replica_root = workspace::replica_root(&stored_root, replica_id);
    match outcome {
        pool::EvictOutcome::Evicted {
            deleted_bytes,
            remains,
        } => Ok(evicted_response(
            id,
            replica_id,
            dry_run,
            &replica_root,
            (!dry_run).then_some(deleted_bytes),
            &remains,
        )),
        pool::EvictOutcome::Busy { holders } => {
            Err(
                PoolError::new("WORKSPACE_BUSY", "the replica claim is held", true)
                    .with_data(json!({"holders": holders})),
            )
        }
        pool::EvictOutcome::Retained(cause) => {
            let cause = serde_json::to_value(&cause).unwrap_or(Value::Null);
            Err(PoolError::new(
                "RECOVERY_REQUIRED",
                "the replica has state a human must resolve; nothing was evicted",
                true,
            )
            .with_data(json!({"replicaId": replica_id, "cause": cause})))
        }
        pool::EvictOutcome::Hold(hold) => Ok(not_evicted_response(
            id,
            replica_id,
            dry_run,
            &replica_root,
            evict_hold_reason(hold),
        )),
        pool::EvictOutcome::RootOnly => Ok(not_evicted_response(
            id,
            replica_id,
            dry_run,
            &replica_root,
            "root-only",
        )),
        pool::EvictOutcome::Unknown | pool::EvictOutcome::NotIdle => Ok(not_evicted_response(
            id,
            replica_id,
            dry_run,
            &replica_root,
            "unknown",
        )),
    }
}

/// Remove one workspace. `root` is optional: a registered workspace supplies its stored root, and
/// an unregistered id is only asked to collect its crash tombstone. `dryRun` is the default at the
/// call site; this function mutates only when it is explicitly false.
pub fn remove(
    id: &str,
    root_input: Option<&str>,
    dry_run: bool,
    expect_unknown: bool,
) -> Result<Value, PoolError> {
    let state_dir = state_dir_of(id);
    if workspace::is_internal_state_name(id) {
        // A `*.managed-legacy` conversion backup is Fleet bookkeeping, not a workspace. Check it
        // before id validation, which reserves that suffix.
        return Ok(unknown_removal(id, &state_dir, dry_run));
    }
    workspace::validate_workspace_id(id).map_err(PoolError::from_message)?;
    let requested = match root_input {
        Some(root) => {
            let path = PathBuf::from(root);
            if !path.is_absolute() {
                return Err(PoolError::new(
                    "INVALID_REQUEST",
                    "root must be absolute",
                    false,
                ));
            }
            Some(path)
        }
        None => None,
    };
    if expect_unknown {
        // The caller planned against an id the list did not contain. Refuse under the registry
        // lock if a registration appeared since then, on the dry run as well as the apply.
        let registered = {
            let _lock = workspace::registry_lock().map_err(internal)?;
            state_dir.join("state.json").exists() || state_dir.join("scratch.json").exists()
        };
        if registered {
            return Err(PoolError::new(
                "PLAN_STALE",
                format!("workspace {id} became registered; re-list and plan again"),
                false,
            ));
        }
        if !dry_run {
            collect_orphan_tombstones(id)?;
        }
        return Ok(unknown_removal(id, &state_dir, dry_run));
    }
    let Some((entry, stored_root, ids)) = registered_state(id, &state_dir, requested.as_deref())?
    else {
        // No registration. Collect a crash tombstone for this id so a failed remove heals on the
        // next call; the response stays the documented unknown-id answer.
        if !dry_run {
            collect_orphan_tombstones(id)?;
        }
        return Ok(unknown_removal(id, &state_dir, dry_run));
    };
    if entry.scratch.is_some() && !workspace::scratch_lock_is_free(&state_dir) {
        return Err(scratch_busy(&state_dir));
    }
    let plan = plan_removal(&state_dir, &stored_root, &entry, &ids);
    if dry_run {
        let mut planned = removal_response(id, &state_dir, &plan, true, false);
        planned["deletedBytes"] = json!(plan_size(&state_dir, &plan));
        return Ok(planned);
    }

    #[cfg(test)]
    before_remove_lock();

    let (tombstone, plan, moves, leftovers) = {
        let _lock = workspace::registry_lock().map_err(internal)?;
        // Recheck the whole registration under the registry lock: a claim taken, a journal
        // written or a concurrent remove after the initial guard must not be overwritten.
        if registered_state(id, &state_dir, requested.as_deref())?.is_none() {
            return Ok(unknown_removal(id, &state_dir, dry_run));
        }
        #[cfg(test)]
        under_remove_lock();
        // The hook may have taken a claim or staged the directory. Recheck once more before any
        // path is moved.
        let Some((entry, stored_root, ids)) =
            registered_state(id, &state_dir, requested.as_deref())?
        else {
            return Ok(unknown_removal(id, &state_dir, dry_run));
        };
        let _scratch_lock = if entry.scratch.is_some() {
            match workspace::acquire_scratch_exclusive(&state_dir)
                .map_err(PoolError::from_message)?
            {
                Some(lock) => Some(lock),
                None => return Err(scratch_busy(&state_dir)),
            }
        } else {
            None
        };
        let plan = plan_removal(&state_dir, &stored_root, &entry, &ids);
        let stamp = stamp();
        let state_tombstone = workspace::state_root().join(format!(".remove-{id}@{stamp}"));
        let trash = if plan
            .replicas
            .iter()
            .any(|replica| replica.delete_root && replica.root_exists)
        {
            Some(ensure_trash_dir(&stored_root)?)
        } else {
            existing_trash_dir(&stored_root)?
        };
        // Collect every Fleet leftover, whether or not a root is being deleted: crash tombstones
        // for this id, earlier eviction/removal trash under the root, and staged replica state.
        let mut leftovers = leftover_tombstones(&workspace::state_root(), id);
        if let Some(trash) = &trash {
            if let Ok(entries) = fs::read_dir(trash) {
                leftovers.extend(entries.flatten().map(|entry| entry.path()));
            }
        }
        if let Ok(entries) = fs::read_dir(state_dir.join("replicas")) {
            leftovers.extend(
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(".trash-"))
                    .map(|entry| entry.path()),
            );
        }
        let mut moves = Vec::new();
        for replica in &plan.replicas {
            if replica.id == 0 {
                if replica.delete_root && replica.root_exists {
                    moves.push((
                        replica.root.clone(),
                        trash.as_ref().unwrap().join(format!("0-{stamp}")),
                    ));
                }
                continue;
            }
            if replica.delete_root && replica.root_exists {
                moves.push((
                    replica.root.clone(),
                    trash
                        .as_ref()
                        .unwrap()
                        .join(format!("{}-{stamp}", replica.id)),
                ));
            }
            if replica.delete_state && replica.state.exists() {
                moves.push((
                    replica.state.clone(),
                    state_dir
                        .join("replicas")
                        .join(format!(".trash-{}-{stamp}", replica.id)),
                ));
            }
        }
        moves.push((state_dir.clone(), state_tombstone.clone()));
        workspace::rename_all_or_rollback(&moves).map_err(|error| {
            PoolError::new(
                "INTERNAL",
                format!("could not stage removal: {error}"),
                false,
            )
        })?;
        (state_tombstone, plan, moves, leftovers)
    };
    #[cfg(test)]
    after_stage();

    // Measure the staged trees after the registry lock is released, exactly like the idle sweep.
    // Sizes are advisory response data; no path is touched while the lock is held beyond the
    // rename that staged it.
    #[cfg(test)]
    measure_hook();
    let deleted_bytes: u64 = moves
        .iter()
        .map(|(_, destination)| dir_size(destination))
        .sum();

    let mut remains = Vec::new();
    let mut removed = true;
    for destination in moves
        .iter()
        .map(|(_, destination)| destination)
        .chain(leftovers.iter())
    {
        if destination == &tombstone {
            continue;
        }
        if let Err(error) = fs::remove_dir_all(destination) {
            if error.kind() != std::io::ErrorKind::NotFound {
                remains.push(json!({"path": destination, "error": error.to_string()}));
            }
        }
    }
    if let Err(error) = fs::remove_dir_all(&tombstone) {
        if error.kind() != std::io::ErrorKind::NotFound {
            removed = false;
            remains.push(json!({"path": tombstone, "error": error.to_string()}));
        }
    }
    let mut result = removal_response(id, &state_dir, &plan, false, removed);
    result["deletedBytes"] = json!(deleted_bytes);
    if !remains.is_empty() {
        result["remains"] = json!(remains);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::TestStateRootGuard;

    fn temp(name: &str) -> (PathBuf, PathBuf, TestStateRootGuard) {
        let base =
            std::env::temp_dir().join(format!("fleet-agent-admin-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let state_root = base.join("state");
        fs::create_dir_all(&state_root).unwrap();
        let guard = workspace::set_test_state_root(state_root.clone());
        (base, state_root, guard)
    }

    fn write_state(state_dir: &Path, root: &Path, origin: Origin) {
        fs::create_dir_all(state_dir).unwrap();
        let state = WorkspaceState {
            root: root.to_string_lossy().to_string(),
            generation: 1,
            manifest_digest: Manifest::empty().digest,
            policy_digest: None,
            origin,
            ownership: None,
            policy: None,
            root_identity: workspace::current_root_identity(root),
        };
        fs::write(
            state_dir.join("state.json"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
        fs::write(
            state_dir.join("manifest.json"),
            serde_json::to_string(&Manifest::empty()).unwrap(),
        )
        .unwrap();
    }

    fn seed_derived(state_dir: &Path, root: &Path, id: u64) {
        let state = workspace::replica_state(state_dir, id);
        let replica_root = workspace::replica_root(root, id);
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&replica_root).unwrap();
        let value = WorkspaceState {
            root: replica_root.to_string_lossy().to_string(),
            generation: 1,
            manifest_digest: Manifest::empty().digest,
            policy_digest: None,
            origin: Origin::Created,
            ownership: None,
            policy: None,
            root_identity: workspace::current_root_identity(&replica_root),
        };
        fs::write(
            state.join("state.json"),
            serde_json::to_string(&value).unwrap(),
        )
        .unwrap();
        fs::write(
            state.join("manifest.json"),
            serde_json::to_string(&Manifest::empty()).unwrap(),
        )
        .unwrap();
    }

    fn rewrite_derived(state_dir: &Path, id: u64, edit: impl FnOnce(&mut WorkspaceState)) {
        let state_file = workspace::replica_state(state_dir, id).join("state.json");
        let mut value: WorkspaceState =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        edit(&mut value);
        fs::write(state_file, serde_json::to_string(&value).unwrap()).unwrap();
    }

    #[test]
    fn list_reports_managed_scratch_and_unreadable_entries() {
        let (base, state_root, _guard) = temp("list");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        write_state(&state_root.join("managed"), &root, Origin::Adopted);

        let scratch_root = base.join("scratch");
        fs::create_dir_all(&scratch_root).unwrap();
        let scratch_dir = state_root.join("scratch-id");
        fs::create_dir_all(&scratch_dir).unwrap();
        fs::write(
            scratch_dir.join("scratch.json"),
            serde_json::to_string(&ScratchState {
                root: scratch_root.to_string_lossy().to_string(),
                created_at: 1,
                installation_id: None,
                origin: Origin::Adopted,
                root_identity: None,
                last_used_at: None,
            })
            .unwrap(),
        )
        .unwrap();

        let broken = state_root.join("broken");
        fs::create_dir_all(broken.join("replicas")).unwrap();
        fs::write(broken.join("state.json"), "{").unwrap();

        let value = list(true, false).unwrap();
        assert!(
            !state_root.join(".registry.lock").exists(),
            "list must not take the registry lock"
        );
        let rows = value["workspaces"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["workspaceId"], "broken");
        assert_eq!(rows[0]["state"], "UNREADABLE");
        assert_eq!(rows[1]["workspaceId"], "managed");
        assert_eq!(rows[1]["kind"], "managed");
        assert_eq!(rows[1]["state"], "READY");
        assert_eq!(rows[2]["workspaceId"], "scratch-id");
        assert_eq!(rows[2]["kind"], "scratch");
        assert_eq!(rows[2]["state"], "UNMANAGED");
    }

    #[test]
    fn remove_dry_run_keeps_everything_and_adopted_keeps_the_root() {
        let (base, state_root, _guard) = temp("remove");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);

        let plan = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap();
        assert_eq!(plan["dryRun"], true);
        assert_eq!(plan["removed"], false);
        assert_eq!(plan["rootKept"], true);
        assert_eq!(plan["replicas"][0]["state"], "keep");
        assert!(state_dir.exists());
        assert!(root.exists());
        assert!(state_dir.join("replicas/1").exists());
        assert!(workspace::replica_root(&root, 1).exists());

        let planned_states: Vec<(u64, String)> = plan["replicas"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["replicaId"].as_u64().unwrap(),
                    row["state"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!state_dir.exists());
        assert!(!workspace::replica_root(&root, 1).exists());
        for (id, planned) in planned_states {
            let actual = applied["replicas"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["replicaId"].as_u64() == Some(id))
                .unwrap()["state"]
                .as_str()
                .unwrap();
            let expected = match planned.as_str() {
                "delete" => "deleted",
                "keep" => "kept",
                "retain" => "retained",
                _ => unreachable!(),
            };
            assert_eq!(
                actual, expected,
                "dry run and execution disagree for replica {id}"
            );
        }
        assert!(!state_root
            .read_dir()
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".remove-")));
        let trash = workspace::fleet_dir(&root).join("trash");
        assert!(
            !trash.exists() || trash.read_dir().unwrap().next().is_none(),
            "successful removal left trash entries"
        );
    }

    #[test]
    fn remove_created_deletes_the_replica_zero_root() {
        let (base, state_root, _guard) = temp("created");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Created);
        seed_derived(&state_dir, &root, 1);
        let leftover_trash = workspace::fleet_dir(&root).join("trash/leftover");
        fs::create_dir_all(&leftover_trash).unwrap();
        fs::write(leftover_trash.join("old"), "old\n").unwrap();
        let leftover_state = state_dir.join("replicas/.trash-leftover");
        fs::create_dir_all(&leftover_state).unwrap();

        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], false);
        assert!(!leftover_trash.exists());
        assert!(!leftover_state.exists());
        assert_eq!(applied["replicas"][0]["state"], "deleted");
        assert!(!root.exists());
        assert!(!state_dir.exists());
        assert!(!workspace::replica_root(&root, 1).exists());
    }

    #[test]
    fn remove_scratch_keeps_the_root_and_second_remove_is_a_noop() {
        let (base, state_root, _guard) = temp("scratch");
        let root = base.join("scratch");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("scratch-id");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("scratch.json"),
            serde_json::to_string(&ScratchState {
                root: root.to_string_lossy().to_string(),
                created_at: 1,
                installation_id: None,
                origin: Origin::Adopted,
                root_identity: None,
                last_used_at: None,
            })
            .unwrap(),
        )
        .unwrap();

        let applied = remove("scratch-id", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!state_dir.exists());
        let again = remove("scratch-id", Some(root.to_str().unwrap()), true, false).unwrap();
        assert_eq!(again["removed"], false);
        assert_eq!(again["reason"], "unknown");
    }

    #[test]
    fn created_root_with_a_weak_identity_is_kept_and_reported() {
        for label in ["unverifiable", "replaced", "missing"] {
            let (base, state_root, _guard) = temp(&format!("weak-{label}"));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            let state_dir = state_root.join("ws");
            write_state(&state_dir, &root, Origin::Created);
            if label == "missing" {
                fs::remove_dir_all(&root).unwrap();
            }
            let state_file = state_dir.join("state.json");
            let mut state: WorkspaceState =
                serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
            if label != "missing" {
                let current = state.root_identity.unwrap();
                state.root_identity = Some(if label == "unverifiable" {
                    workspace::RootIdentity {
                        dev: current.dev + 1,
                        ino: current.ino,
                        birth_ns: None,
                    }
                } else {
                    workspace::RootIdentity {
                        dev: current.dev,
                        ino: current.ino,
                        birth_ns: Some(current.birth_ns.unwrap_or(0) + 1),
                    }
                });
                fs::write(&state_file, serde_json::to_string(&state).unwrap()).unwrap();
            }

            let plan = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap();
            assert_eq!(plan["rootKept"], true, "{label}: {plan}");
            assert_eq!(plan["rootIdentity"], label, "{plan}");
            assert_eq!(root.exists(), label != "missing");

            let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
            assert_eq!(applied["rootKept"], true, "{label}: {applied}");
            assert_eq!(applied["rootIdentity"], label, "{applied}");
            assert_eq!(root.exists(), label != "missing");
            assert!(!state_dir.exists());
        }
    }

    #[test]
    fn a_foreign_numeric_directory_under_fleet_replicas_is_retained() {
        let (base, state_root, _guard) = temp("foreign-derived");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        let foreign = workspace::replica_root(&root, 7);
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("precious.txt"), "third party\n").unwrap();

        let plan = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap();
        assert_eq!(plan["retained"][0]["replicaId"], 7);
        assert_eq!(plan["retained"][0]["reason"], "state-missing");
        let plan_state = plan["replicas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["replicaId"].as_u64() == Some(7))
            .unwrap()["state"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(plan_state, "retain");

        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["retained"][0]["replicaId"], 7);
        let applied_state = applied["replicas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["replicaId"].as_u64() == Some(7))
            .unwrap()["state"]
            .as_str()
            .unwrap();
        assert_eq!(applied_state, "retained");
        assert!(foreign.join("precious.txt").exists());
        assert!(!state_dir.exists());
        assert!(!state_root
            .read_dir()
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".remove-")));
    }

    #[test]
    fn derived_root_with_a_weak_identity_is_retained() {
        let (base, state_root, _guard) = temp("weak-derived");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let replica_state = state_dir.join("replicas/1/state.json");
        let mut state: WorkspaceState =
            serde_json::from_str(&fs::read_to_string(&replica_state).unwrap()).unwrap();
        let current = state.root_identity.unwrap();
        state.root_identity = Some(workspace::RootIdentity {
            dev: current.dev + 1,
            ino: current.ino,
            birth_ns: None,
        });
        fs::write(&replica_state, serde_json::to_string(&state).unwrap()).unwrap();

        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["retained"][0]["replicaId"], 1);
        assert_eq!(applied["retained"][0]["reason"], "weak-root-identity");
        assert!(workspace::replica_root(&root, 1).exists());
        assert!(!state_dir.exists());
    }

    #[test]
    fn removal_deletes_only_tombstones_not_a_recreated_root() {
        let (base, state_root, _guard) = temp("recreated-root");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Created);
        seed_derived(&state_dir, &root, 1);

        let hook_root = root.clone();
        let hook_derived = workspace::replica_root(&root, 1);
        set_after_stage_hook(move || {
            fs::create_dir_all(&hook_root).unwrap();
            fs::write(hook_root.join("SENTINEL"), "new owner\n").unwrap();
            fs::create_dir_all(&hook_derived).unwrap();
            fs::write(hook_derived.join("SENTINEL"), "new owner\n").unwrap();
        });
        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true, "{applied}");
        assert!(root.join("SENTINEL").exists());
        assert!(workspace::replica_root(&root, 1).join("SENTINEL").exists());
    }

    #[test]
    fn rename_rollback_restores_completed_moves_and_leaves_no_tombstones() {
        let (base, _state_root, _guard) = temp("rollback");
        let source = base.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("keep"), "keep\n").unwrap();
        let destination = base.join(".remove-rollback");
        let missing = base.join("missing");
        let missing_destination = base.join(".trash-missing");
        let result = workspace::rename_all_or_rollback(&[
            (source.clone(), destination.clone()),
            (missing, missing_destination.clone()),
        ]);
        assert!(result.is_err());
        assert!(source.join("keep").exists());
        assert!(!destination.exists());
        assert!(!missing_destination.exists());
    }

    #[test]
    fn remove_refuses_a_held_claim_or_a_journal_and_a_root_mismatch() {
        let (base, state_root, _guard) = temp("refusals");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let held = workspace::acquire_claim_lock(&state_dir.join("lease.lock")).unwrap();
        let error = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_BUSY", "{error:?}");
        assert!(!error.data.as_ref().unwrap()["holders"]
            .as_array()
            .unwrap()
            .is_empty());
        // A forked child can inherit the lock description; unlock explicitly like production.
        unsafe {
            libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&held), libc::LOCK_UN);
        }
        drop(held);

        fs::write(state_dir.join("journal.json"), "{}").unwrap();
        let error = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED", "{error:?}");
        fs::remove_file(state_dir.join("journal.json")).unwrap();

        let other = base.join("other");
        fs::create_dir_all(&other).unwrap();
        let error = remove("ws", Some(other.to_str().unwrap()), true, false).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH", "{error:?}");
    }

    #[test]
    fn a_crash_tombstone_does_not_block_a_new_open_and_is_collected() {
        let (base, state_root, _guard) = temp("tombstone-open");
        let root = base.join("root");
        let root_text = root.to_string_lossy().to_string();
        let first = workspace::open_workspace("old", &root_text, false, None, None, None).unwrap();
        assert!(first.state.join("state.json").exists());

        // Simulate a crash after staging the removal: the whole state directory survives as the
        // tombstone, including state.json and manifest.json.
        let tombstone = state_root.join(format!(".remove-old@{}", stamp()));
        fs::rename(&first.state, &tombstone).unwrap();
        assert!(tombstone.join("state.json").exists());

        // The same root under a new id must open; the tombstone is not a registered workspace.
        let reopened =
            workspace::open_workspace("new", &root_text, true, None, None, None).unwrap();
        assert_eq!(reopened.id, "new");

        let listed = list(true, false).unwrap();
        assert!(
            listed["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| !row["workspaceId"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with('.')),
            "{listed}"
        );

        // The failed remove heals on the next call: the old id has no state directory, but its
        // tombstone is collected and reported as an unknown id.
        let removed = remove("old", Some(root_text.as_str()), false, false).unwrap();
        assert_eq!(removed["removed"], false);
        assert_eq!(removed["reason"], "unknown");
        assert!(!tombstone.exists());
    }

    #[test]
    fn a_managed_legacy_backup_is_not_a_workspace_and_never_blocks_an_open() {
        let (base, state_root, _guard) = temp("managed-legacy");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let legacy = state_root.join("old.managed-legacy");
        write_state(&legacy, &root, Origin::Adopted);
        assert!(legacy.join("manifest.json").exists());

        let listed = list(true, false).unwrap();
        assert!(
            listed["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["workspaceId"] != "old.managed-legacy"),
            "{listed}"
        );

        // The backup still records the same root; a new id must still open it.
        let opened =
            workspace::open_workspace("new", root.to_str().unwrap(), true, None, None, None)
                .unwrap();
        assert_eq!(opened.id, "new");

        let removed = remove(
            "old.managed-legacy",
            Some(root.to_str().unwrap()),
            false,
            false,
        )
        .unwrap();
        assert_eq!(removed["removed"], false);
        assert_eq!(removed["reason"], "unknown");
        assert!(legacy.join("state.json").exists());
    }

    #[test]
    fn removing_an_adopted_root_collects_leftover_trash() {
        let (base, state_root, _guard) = temp("adopted-trash");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        let leftover = workspace::fleet_dir(&root).join("trash/leftover");
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("old"), "old").unwrap();
        let leftover_state = state_dir.join("replicas/.trash-leftover");
        fs::create_dir_all(&leftover_state).unwrap();

        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!leftover.exists());
        assert!(!leftover_state.exists());
        assert!(!state_dir.exists());
    }

    #[test]
    fn an_unreadable_scratch_entry_does_not_block_another_root() {
        let (base, state_root, _guard) = temp("unreadable-scratch");
        let broken = state_root.join("broken-scratch");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("scratch.json"), "{").unwrap();
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();

        let opened =
            workspace::open_workspace("new", root.to_str().unwrap(), true, None, None, None)
                .unwrap();
        assert_eq!(opened.id, "new");

        let listed = list(true, false).unwrap();
        let row = listed["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["workspaceId"] == "broken-scratch")
            .expect("unreadable scratch is still listed");
        assert_eq!(row["state"], "UNREADABLE");

        // A state.json that cannot be read still blocks: ownership cannot be proven.
        let broken_managed = state_root.join("broken-managed");
        fs::create_dir_all(&broken_managed).unwrap();
        fs::write(broken_managed.join("state.json"), "{").unwrap();
        let other = base.join("other");
        fs::create_dir_all(&other).unwrap();
        let error = match workspace::open_workspace(
            "another",
            other.to_str().unwrap(),
            true,
            None,
            None,
            None,
        ) {
            Ok(_) => panic!("an unreadable state.json must block another root"),
            Err(error) => error,
        };
        assert_eq!(error.code, "WORKSPACE_ROOT_CONFLICT", "{error:?}");
    }

    #[test]
    fn derived_roots_use_the_eviction_proof() {
        for label in [
            "not-owned",
            "no-identity",
            "root-mismatch",
            "symlink",
            "file",
        ] {
            let (base, state_root, _guard) = temp(&format!("derived-{label}"));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            let state_dir = state_root.join("ws");
            write_state(&state_dir, &root, Origin::Adopted);
            seed_derived(&state_dir, &root, 1);
            let replica_root = workspace::replica_root(&root, 1);
            match label {
                "not-owned" => rewrite_derived(&state_dir, 1, |value| {
                    value.origin = Origin::Adopted;
                }),
                "no-identity" => rewrite_derived(&state_dir, 1, |value| {
                    value.root_identity = None;
                }),
                "root-mismatch" => {
                    let elsewhere = base.join("elsewhere");
                    fs::create_dir_all(&elsewhere).unwrap();
                    rewrite_derived(&state_dir, 1, |value| {
                        value.root = elsewhere.to_string_lossy().to_string();
                    });
                }
                "symlink" => {
                    fs::remove_dir_all(&replica_root).unwrap();
                    fs::create_dir_all(base.join("target")).unwrap();
                    std::os::unix::fs::symlink(base.join("target"), &replica_root).unwrap();
                }
                "file" => {
                    fs::remove_dir_all(&replica_root).unwrap();
                    fs::write(&replica_root, "not a directory").unwrap();
                }
                _ => unreachable!(),
            }

            let plan = remove("ws", Some(root.to_str().unwrap()), true, false).unwrap();
            let reason = plan["retained"][0]["reason"].as_str().unwrap();
            let expected = if label == "root-mismatch" {
                "root-mismatch"
            } else if label == "not-owned" {
                "not-owned"
            } else {
                "weak-root-identity"
            };
            assert_eq!(reason, expected, "{label}: {plan}");
            assert!(fs::symlink_metadata(&replica_root).is_ok(), "{label}");

            let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
            assert_eq!(applied["retained"][0]["reason"], expected, "{label}");
            assert!(fs::symlink_metadata(&replica_root).is_ok(), "{label}");
            assert!(!state_dir.exists());
        }
    }

    #[test]
    fn remove_refuses_a_claim_taken_after_the_initial_guard() {
        use std::sync::{Arc, Mutex};
        let (base, state_root, _guard) = temp("hook-claim");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let hook_state = state_dir.clone();
        let hook_held = Arc::clone(&held);
        set_before_remove_lock_hook(move || {
            let file = workspace::acquire_claim_lock(&hook_state.join("lease.lock")).unwrap();
            *hook_held.lock().unwrap() = Some(file);
        });

        let error = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_BUSY", "{error:?}");
        assert!(state_dir.exists());
        assert!(root.exists());
        assert!(!state_root
            .read_dir()
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".remove-")));
        held.lock().unwrap().take();
    }

    #[test]
    fn remove_loses_to_a_concurrent_remove() {
        let (base, state_root, _guard) = temp("hook-remove");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let hook_root = root.clone();
        set_before_remove_lock_hook(move || {
            let inner = remove("ws", Some(hook_root.to_str().unwrap()), false, false).unwrap();
            assert_eq!(inner["removed"], true);
        });

        let outer = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(outer["removed"], false, "{outer}");
        assert_eq!(outer["reason"], "unknown", "{outer}");
        assert!(!state_dir.exists());
    }

    #[test]
    fn remove_rechecks_the_state_directory_under_the_lock() {
        let (base, state_root, _guard) = temp("hook-staged");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let moved = state_root.join("moved-by-another-agent");
        let hook_state = state_dir.clone();
        let hook_moved = moved.clone();
        set_under_remove_lock_hook(move || {
            fs::rename(&hook_state, &hook_moved).unwrap();
        });

        let outer = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(outer["removed"], false, "{outer}");
        assert_eq!(outer["reason"], "unknown", "{outer}");
        assert!(!state_dir.exists());
        assert!(moved.join("state.json").exists());
    }

    #[test]
    fn remove_holds_the_registry_lock_before_staging() {
        let (base, state_root, _guard) = temp("hook-lock");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let lock_file = state_root.join(".registry.lock");
        set_under_remove_lock_hook(move || {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_file)
                .unwrap();
            let result = unsafe {
                libc::flock(
                    std::os::unix::io::AsRawFd::as_raw_fd(&file),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
            };
            assert_ne!(
                result, 0,
                "remove must hold the registry lock while staging"
            );
        });

        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true);
    }

    #[test]
    fn symlinked_fleet_or_replica_state_namespaces_refuse_removal() {
        for label in ["fleet", "replicas", "trash", "state-replicas"] {
            let (base, state_root, _guard) = temp(&format!("symlink-{label}"));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            let state_dir = state_root.join("ws");
            write_state(&state_dir, &root, Origin::Adopted);
            let victim = base.join("victim");
            fs::create_dir_all(victim.join("trash/precious")).unwrap();
            fs::write(victim.join("trash/precious/data"), "precious").unwrap();
            match label {
                "fleet" => {
                    std::os::unix::fs::symlink(&victim, workspace::fleet_dir(&root)).unwrap();
                }
                "replicas" => {
                    fs::create_dir_all(workspace::fleet_dir(&root)).unwrap();
                    std::os::unix::fs::symlink(
                        &victim,
                        workspace::fleet_dir(&root).join("replicas"),
                    )
                    .unwrap();
                }
                "trash" => {
                    fs::create_dir_all(workspace::fleet_dir(&root)).unwrap();
                    std::os::unix::fs::symlink(&victim, workspace::fleet_dir(&root).join("trash"))
                        .unwrap();
                }
                "state-replicas" => {
                    std::os::unix::fs::symlink(&victim, state_dir.join("replicas")).unwrap();
                }
                _ => unreachable!(),
            }

            for dry_run in [true, false] {
                let error = remove("ws", Some(root.to_str().unwrap()), dry_run, false).unwrap_err();
                assert_eq!(error.code, "WORKSPACE_ROOT_CONFLICT", "{label}: {error:?}");
                assert!(
                    victim.join("trash/precious/data").exists(),
                    "{label} dry_run={dry_run}: victim was deleted"
                );
                assert!(state_dir.exists(), "{label} dry_run={dry_run}");
                assert!(!state_root
                    .read_dir()
                    .unwrap()
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with(".remove-")));
            }
        }
    }

    #[test]
    fn expect_unknown_refuses_a_registered_workspace() {
        let (base, state_root, _guard) = temp("expect-unknown");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        for dry_run in [true, false] {
            let error = remove("ws", None, dry_run, true).unwrap_err();
            assert_eq!(error.code, "PLAN_STALE", "dry_run={dry_run}: {error:?}");
            assert!(state_dir.exists(), "dry_run={dry_run}");
            assert!(root.exists(), "dry_run={dry_run}");
            assert!(!state_root
                .read_dir()
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with(".remove-")));
        }

        // A genuinely unknown id still heals its crash tombstone under the same precondition.
        let tombstone = state_root.join(".remove-ghost@123");
        fs::create_dir_all(&tombstone).unwrap();
        let ghost = remove("ghost", None, false, true).unwrap();
        assert_eq!(ghost["removed"], false);
        assert_eq!(ghost["reason"], "unknown");
        assert!(!tombstone.exists());

        // The normal registered path is unchanged.
        let applied = remove("ws", None, false, false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], true);
        assert!(!state_dir.exists());
    }

    #[test]
    fn remove_matches_only_its_own_tombstone() {
        let (base, state_root, _guard) = temp("tombstone-prefix");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let own = state_root.join(".remove-a@123");
        let sibling = state_root.join(".remove-a-b@123");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("keep"), "keep").unwrap();

        let removed = remove("a", None, false, false).unwrap();
        assert_eq!(removed["removed"], false);
        assert_eq!(removed["reason"], "unknown");
        assert!(!own.exists());
        assert!(sibling.join("keep").exists(), "a-b tombstone was collected");
    }

    #[test]
    fn remove_uses_the_stored_root_when_the_root_is_omitted() {
        let (base, state_root, _guard) = temp("omitted-root");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);

        let applied = remove("ws", None, false, false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!state_dir.exists());
    }

    #[test]
    fn the_managed_legacy_suffix_is_not_a_valid_workspace_id() {
        let (base, _state_root, _guard) = temp("reserved-suffix");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let error = match workspace::open_workspace(
            "proj.managed-legacy",
            root.to_str().unwrap(),
            true,
            None,
            None,
            None,
        ) {
            Ok(_) => panic!("the reserved suffix must not open as a workspace"),
            Err(error) => error,
        };
        assert_eq!(error.code, "INVALID_REQUEST", "{error:?}");
        let removed = remove("proj.managed-legacy", None, false, false).unwrap();
        assert_eq!(removed["removed"], false);
        assert_eq!(removed["reason"], "unknown");
    }

    #[test]
    fn remove_measures_deleted_bytes_outside_the_registry_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static UNDER_LOCK: AtomicBool = AtomicBool::new(false);
        let (base, state_root, _guard) = temp("remove-measure");
        let root = base.join("root");
        fs::create_dir_all(root.join("many")).unwrap();
        for index in 0..50 {
            fs::write(root.join(format!("many/{index}")), vec![b'x'; 32]).unwrap();
        }
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Created);
        let expected = dir_size(&state_dir) + dir_size(&root);

        set_under_remove_lock_hook(|| UNDER_LOCK.store(true, Ordering::SeqCst));
        set_after_stage_hook(|| UNDER_LOCK.store(false, Ordering::SeqCst));
        set_measure_hook(|| {
            assert!(
                !UNDER_LOCK.load(Ordering::SeqCst),
                "deleted bytes were measured while the registry lock was held"
            );
        });
        let applied = remove("ws", Some(root.to_str().unwrap()), false, false).unwrap();
        assert_eq!(applied["removed"], true, "{applied}");
        assert_eq!(applied["deletedBytes"].as_u64().unwrap(), expected);
        assert!(!root.exists());
        assert!(!state_dir.exists());
    }

    #[test]
    fn evict_refuses_replica_zero_and_unknown_ids() {
        let (base, state_root, _guard) = temp("evict-refusals");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let root_text = root.to_string_lossy().to_string();

        let error = evict("ws", &root_text, 0, true).unwrap_err();
        assert_eq!(error.code, "INVALID_REQUEST", "{error:?}");
        let error = evict("ws", &root_text, 7, true).unwrap_err();
        assert_eq!(error.code, "REPLICA_UNKNOWN", "{error:?}");

        // A root-only slot (state directory gone, root still present) is reported, never removed.
        fs::remove_dir_all(state_dir.join("replicas/1")).unwrap();
        let value = evict("ws", &root_text, 1, false).unwrap();
        assert_eq!(value["evicted"], false);
        assert_eq!(value["reason"], "root-only");
        assert!(workspace::replica_root(&root, 1).exists());

        // A workspace that never existed is unknown; nothing is created.
        let other = base.join("other");
        fs::create_dir_all(&other).unwrap();
        let error = evict("absent", other.to_str().unwrap(), 1, true).unwrap_err();
        assert_eq!(error.code, "REPLICA_UNKNOWN", "{error:?}");
        assert!(!state_root.join("absent").exists());
    }

    #[test]
    fn evict_reports_a_held_claim_and_a_retained_journal() {
        let (base, state_root, _guard) = temp("evict-guards");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let replica_state = workspace::replica_state(&state_dir, 1);
        let held = workspace::acquire_claim_lock(&replica_state.join("claim.lock")).unwrap();
        let value = evict("ws", root.to_str().unwrap(), 1, false);
        let error = value.unwrap_err();
        assert_eq!(error.code, "WORKSPACE_BUSY", "{error:?}");
        assert!(!error.data.as_ref().unwrap()["holders"]
            .as_array()
            .unwrap()
            .is_empty());
        unsafe {
            libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&held), libc::LOCK_UN);
        }
        drop(held);

        fs::write(replica_state.join("journal.json"), "{}").unwrap();
        let error = evict("ws", root.to_str().unwrap(), 1, false).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED", "{error:?}");
        assert_eq!(
            error.data.as_ref().unwrap()["cause"]["code"],
            "STATE_TOO_OLD"
        );
        assert!(workspace::replica_root(&root, 1).exists());
    }

    #[test]
    fn evict_plans_without_mutating_and_evicts_a_healthy_replica() {
        let (base, state_root, _guard) = temp("evict-healthy");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let replica_root = workspace::replica_root(&root, 1);
        fs::write(replica_root.join("marker"), vec![b'x'; 4096]).unwrap();
        let replica_state = workspace::replica_state(&state_dir, 1);

        let plan = evict("ws", root.to_str().unwrap(), 1, true).unwrap();
        assert_eq!(plan["evicted"], false);
        assert_eq!(plan["wouldEvict"], true);
        assert_eq!(plan["dryRun"], true);
        assert!(plan.get("deletedBytes").is_none());
        assert!(replica_root.join("marker").exists());
        assert!(replica_state.join("state.json").exists());
        assert!(
            !workspace::fleet_dir(&root).join("trash").exists(),
            "a dry run must not create the trash directory"
        );

        let value = evict("ws", root.to_str().unwrap(), 1, false).unwrap();
        assert_eq!(value["evicted"], true);
        assert_eq!(value["dryRun"], false);
        assert!(value["deletedBytes"].as_u64().unwrap() >= 4096);
        assert!(!replica_root.exists());
        assert!(!replica_state.exists());
        assert!(
            fs::read_dir(workspace::fleet_dir(&root).join("trash"))
                .map(|entries| entries.count())
                .unwrap_or(0)
                == 0,
            "eviction trash must be empty after a successful delete"
        );
    }

    #[test]
    fn evict_reports_an_adopted_replica_as_not_owned() {
        let (base, state_root, _guard) = temp("evict-not-owned");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        rewrite_derived(&state_dir, 1, |state| state.origin = Origin::Adopted);

        for dry_run in [true, false] {
            let value = evict("ws", root.to_str().unwrap(), 1, dry_run).unwrap();
            assert_eq!(value["evicted"], false);
            assert_eq!(value["reason"], "not-owned");
        }
        assert!(workspace::replica_root(&root, 1).exists());
        assert!(workspace::replica_state(&state_dir, 1).exists());
    }

    #[test]
    fn evict_after_a_concurrent_sweep_reports_unknown() {
        let (base, state_root, _guard) = temp("evict-race");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let root_clone = root.clone();
        let state_dir_clone = state_dir.clone();
        set_before_evict_lock_hook(move || {
            let trash = workspace::fleet_dir(&root_clone).join("trash");
            fs::create_dir_all(&trash).unwrap();
            fs::rename(
                workspace::replica_root(&root_clone, 1),
                trash.join("1-race"),
            )
            .unwrap();
            fs::rename(
                state_dir_clone.join("replicas/1"),
                state_dir_clone.join("replicas/.trash-1-race"),
            )
            .unwrap();
        });
        let value = evict("ws", root.to_str().unwrap(), 1, false).unwrap();
        assert_eq!(value["evicted"], false);
        assert_eq!(value["reason"], "unknown");
    }

    #[test]
    fn evict_refuses_a_symlinked_fleet_or_replica_state_namespace() {
        let (base, state_root, _guard) = temp("evict-symlink");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Adopted);
        seed_derived(&state_dir, &root, 1);
        let fleet = workspace::fleet_dir(&root);
        let aside = base.join("fleet-aside");
        fs::rename(&fleet, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, &fleet).unwrap();
        let error = evict("ws", root.to_str().unwrap(), 1, true).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_ROOT_CONFLICT", "{error:?}");
        fs::remove_file(&fleet).unwrap();
        fs::rename(&aside, &fleet).unwrap();

        let replicas = state_dir.join("replicas");
        let replicas_aside = state_dir.join("replicas-aside");
        fs::rename(&replicas, &replicas_aside).unwrap();
        std::os::unix::fs::symlink(&replicas_aside, &replicas).unwrap();
        let error = evict("ws", root.to_str().unwrap(), 1, true).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_ROOT_CONFLICT", "{error:?}");
    }

    #[test]
    fn size_walks_respect_the_entry_budget_and_do_not_follow_symlinks() {
        let (base, _state_root, _guard) = temp("sizes");
        let root = base.join("root");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("a"), vec![b'a'; 10]).unwrap();
        fs::write(root.join("dir/b"), vec![b'b'; 5]).unwrap();
        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("large"), vec![b'x'; 1000]).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

        let mut full = SizeBudget {
            remaining: 1_000_000,
        };
        let value = root_size(&root, &mut full);
        let link_len = fs::symlink_metadata(root.join("link")).unwrap().len();
        assert_eq!(value["entries"], 4, "{value}");
        assert_eq!(value["bytes"], 15 + link_len, "{value}");
        assert_eq!(value["complete"], true, "{value}");

        let mut small = SizeBudget { remaining: 2 };
        let value = root_size(&root, &mut small);
        assert_eq!(value["entries"], 2, "{value}");
        assert_eq!(value["complete"], false, "the budget was exhausted");
        assert_eq!(small.remaining, 0);
    }

    #[test]
    fn a_stale_workspace_object_cannot_recreate_removed_state() {
        let (base, state_root, _guard) = temp("stale-object");
        let root = base.join("root");
        let root_text = root.to_string_lossy().to_string();
        let stale = workspace::open_workspace("ws", &root_text, false, None, None, None).unwrap();
        let removed = remove("ws", Some(root_text.as_str()), false, false).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!state_root.join("ws").exists());

        let policy = pool::PoolPolicy::default();
        let error = pool::save_policy(&stale, &policy).unwrap_err();
        assert!(error.starts_with("WORKSPACE_UNMANAGED"), "{error}");
        assert!(!state_root.join("ws").exists());

        let request = pool::ClaimRequest {
            operation_id: "op".into(),
            owner: "owner".into(),
            connection_id: "conn".into(),
            prefer: None,
            accept_root: None,
            desired_manifest_digest: None,
            max_replicas: None,
            idle_ms: None,
            verify: false,
            policy: crate::model::Policy::default(),
            create_derived: true,
        };
        let error = pool::claim(&stale, &request, policy.clone()).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(!state_root.join("ws").exists());

        let error =
            pool::claim_replica_zero(&stale, "op", "owner", "conn", 60_000, false).unwrap_err();
        assert_eq!(error.code, "WORKSPACE_UNMANAGED", "{error:?}");
        assert!(!state_root.join("ws").exists());
    }
}
