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

fn managed_entry(id: &str, state_dir: &Path) -> Result<Value, String> {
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
    if let Some(retained) = retained {
        entry["retained"] = retained;
    }
    Ok(entry)
}

fn scratch_entry(id: &str, state_dir: &Path) -> Result<Value, String> {
    let scratch = read_scratch(state_dir)?;
    Ok(json!({
        "workspaceId": id,
        "root": scratch.root,
        "kind": "scratch",
        "origin": Origin::Adopted,
        "generation": 0,
        "manifestDigest": Manifest::empty().digest,
        "state": "UNMANAGED",
        "replicas": [],
    }))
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
pub fn list(include_retained: bool) -> Result<Value, PoolError> {
    let base = workspace::state_root();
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
        if id.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        let state_dir = entry.path();
        let value = if state_dir.join("state.json").exists() {
            managed_entry(&id, &state_dir).unwrap_or_else(|error| unreadable_entry(&id, error))
        } else if state_dir.join("scratch.json").exists() {
            scratch_entry(&id, &state_dir).unwrap_or_else(|error| unreadable_entry(&id, error))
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

fn replica_ids(state_dir: &Path, root: &Path) -> Vec<u64> {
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
    ids.into_iter().collect()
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
    if !workspace::claim_is_free(&state_dir.join("lease.lock")) {
        holders.push(holder_json(state_dir, 0));
    }
    for id in ids {
        if !workspace::claim_is_free(&workspace::replica_state(state_dir, *id).join("claim.lock")) {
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
    bytes: u64,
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
    if parsed.origin != Origin::Created {
        planned.reason = Some("not-owned");
        return planned;
    }
    // A derived root lives under Fleet's own `.fleet/replicas` namespace. It is deleted only as a
    // real directory at the expected path, and a recorded identity must still compare Same or
    // Renumbered. An unrecorded identity is acceptable for a created derived root; a recorded one
    // is never ignored.
    let Ok(metadata) = fs::symlink_metadata(&expected) else {
        return planned;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        planned.reason = Some("missing");
        return planned;
    }
    if let Some(recorded) = parsed.root_identity {
        let Some(current) = workspace::current_root_identity(&expected) else {
            planned.reason = Some("missing");
            return planned;
        };
        match recorded.compare(&current) {
            RootComparison::Same | RootComparison::Renumbered => planned.delete_root = true,
            RootComparison::Unverifiable => planned.reason = Some("unverifiable"),
            RootComparison::Replaced => planned.reason = Some("replaced"),
        }
    } else {
        planned.delete_root = true;
    }
    planned
}

fn plan_removal(
    state_dir: &Path,
    root: &Path,
    state: Option<&WorkspaceState>,
    ids: &[u64],
) -> RemovalPlan {
    let mut replicas = Vec::new();
    let mut retained = Vec::new();
    let (root_kept, root_identity) = if let Some(state) = state {
        let (delete_root, reason) = replica0_plan(state, root);
        replicas.push(PlannedReplica {
            id: 0,
            root: root.to_path_buf(),
            state: state_dir.to_path_buf(),
            delete_root,
            delete_state: false,
            reason: None,
            root_exists: fs::symlink_metadata(root).is_ok(),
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
            root_exists: fs::symlink_metadata(root).is_ok(),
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
    let bytes = dir_size(state_dir)
        + replicas
            .iter()
            .filter(|replica| replica.delete_root && replica.root_exists)
            .map(|replica| dir_size(&replica.root))
            .sum::<u64>();
    RemovalPlan {
        replicas,
        root_kept,
        root_identity,
        retained,
        bytes,
    }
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
        "deletedBytes": plan.bytes,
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

/// Remove one workspace. `dryRun` is the default at the call site; this function mutates only
/// when it is explicitly false.
pub fn remove(id: &str, root_input: &str, dry_run: bool) -> Result<Value, PoolError> {
    workspace::validate_workspace_id(id)
        .map_err(|error| PoolError::new("INVALID_REQUEST", error, false))?;
    let requested = PathBuf::from(root_input);
    if !requested.is_absolute() {
        return Err(PoolError::new(
            "INVALID_REQUEST",
            "root must be absolute",
            false,
        ));
    }
    let state_dir = state_dir_of(id);
    if !state_dir.is_dir() {
        return Ok(json!({
            "workspaceId": id,
            "dryRun": dry_run,
            "removed": false,
            "reason": "unknown",
            "rootKept": true,
            "stateDir": state_dir,
            "replicas": [],
        }));
    }
    let read_entry = |state_dir: &Path| -> Result<Option<WorkspaceState>, PoolError> {
        if state_dir.join("state.json").exists() {
            let state = read_state(state_dir)
                .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
            Ok(Some(state))
        } else if state_dir.join("scratch.json").exists() {
            Ok(None)
        } else {
            Err(PoolError::new(
                "STORE_CORRUPT",
                "workspace state directory has no state.json or scratch.json",
                false,
            ))
        }
    };
    let mut state = read_entry(&state_dir)?;
    let stored_root = match &state {
        Some(state) => PathBuf::from(&state.root),
        None => {
            let scratch = read_scratch(&state_dir)
                .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
            PathBuf::from(&scratch.root)
        }
    };
    if !workspace::root_path_matches(&stored_root.to_string_lossy(), &requested) {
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
    let mut ids = replica_ids(&state_dir, &stored_root);
    guard(&state_dir, &stored_root, &ids)?;
    let plan = plan_removal(&state_dir, &stored_root, state.as_ref(), &ids);
    let planned = removal_response(id, &state_dir, &plan, true, false);
    if dry_run {
        return Ok(planned);
    }

    let (tombstone, plan, moves, leftovers) = {
        let _lock = workspace::registry_lock().map_err(internal)?;
        let state_again = read_entry(&state_dir)?;
        let stored_root_again = match &state_again {
            Some(state) => PathBuf::from(&state.root),
            None => {
                let scratch = read_scratch(&state_dir)
                    .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
                PathBuf::from(&scratch.root)
            }
        };
        if !workspace::root_path_matches(&stored_root_again.to_string_lossy(), &requested) {
            return Err(PoolError::new(
                "ROOT_MISMATCH",
                "the workspace changed while remove was planned",
                false,
            ));
        }
        ids = replica_ids(&state_dir, &stored_root_again);
        guard(&state_dir, &stored_root_again, &ids)?;
        state = state_again;
        let plan = plan_removal(&state_dir, &stored_root_again, state.as_ref(), &ids);
        let stamp = stamp();
        let state_tombstone = workspace::state_root().join(format!(".remove-{id}-{stamp}"));
        let trash = if plan
            .replicas
            .iter()
            .any(|replica| replica.delete_root && replica.root_exists)
        {
            Some(ensure_trash_dir(&stored_root_again)?)
        } else {
            None
        };
        let mut leftovers = Vec::new();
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
    if !remains.is_empty() {
        result["remains"] = json!(remains);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::TestStateRootGuard;
    use serde_json::json;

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
            })
            .unwrap(),
        )
        .unwrap();

        let broken = state_root.join("broken");
        fs::create_dir_all(broken.join("replicas")).unwrap();
        fs::write(broken.join("state.json"), "{").unwrap();

        let value = list(true).unwrap();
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

        let plan = remove("ws", root.to_str().unwrap(), true).unwrap();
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
        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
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

        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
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
            })
            .unwrap(),
        )
        .unwrap();

        let applied = remove("scratch-id", root.to_str().unwrap(), false).unwrap();
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!state_dir.exists());
        let again = remove("scratch-id", root.to_str().unwrap(), true).unwrap();
        assert_eq!(again["removed"], false);
        assert_eq!(again["reason"], "unknown");
    }

    #[test]
    fn created_root_with_a_weak_identity_is_kept_and_reported() {
        for label in ["unverifiable", "replaced"] {
            let (base, state_root, _guard) = temp(&format!("weak-{label}"));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            let state_dir = state_root.join("ws");
            write_state(&state_dir, &root, Origin::Created);
            let state_file = state_dir.join("state.json");
            let mut state: WorkspaceState =
                serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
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

            let plan = remove("ws", root.to_str().unwrap(), true).unwrap();
            assert_eq!(plan["rootKept"], true, "{label}: {plan}");
            assert_eq!(plan["rootIdentity"], label, "{plan}");
            assert!(root.exists());

            let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
            assert_eq!(applied["rootKept"], true, "{label}: {applied}");
            assert_eq!(applied["rootIdentity"], label, "{applied}");
            assert!(root.exists());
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

        let plan = remove("ws", root.to_str().unwrap(), true).unwrap();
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

        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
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

        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
        assert_eq!(applied["retained"][0]["replicaId"], 1);
        assert_eq!(applied["retained"][0]["reason"], "unverifiable");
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
        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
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
        let error = remove("ws", root.to_str().unwrap(), true).unwrap_err();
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
        let error = remove("ws", root.to_str().unwrap(), true).unwrap_err();
        assert_eq!(error.code, "RECOVERY_REQUIRED", "{error:?}");
        fs::remove_file(state_dir.join("journal.json")).unwrap();

        let other = base.join("other");
        fs::create_dir_all(&other).unwrap();
        let error = remove("ws", other.to_str().unwrap(), true).unwrap_err();
        assert_eq!(error.code, "ROOT_MISMATCH", "{error:?}");
    }
}
