//! Read-only workspace administration and deliberate removal.
//!
//! `workspace.list` never takes a claim or writes state. `workspace.remove` rechecks the same
//! guards under the registry lock and then removes outside it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::model::Manifest;
use crate::pool::{self, PoolError};
use crate::workspace::{self, Origin, ScratchState, Workspace, WorkspaceState};

fn internal(message: impl Into<String>) -> PoolError {
    PoolError::new("INTERNAL", message, false)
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

fn replica_paths(state_dir: &Path, root: &Path, id: u64) -> (PathBuf, PathBuf) {
    (
        workspace::replica_state(state_dir, id),
        workspace::replica_root(root, id),
    )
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

fn plan_replicas(
    state_dir: &Path,
    root: &Path,
    origin: Origin,
    ids: &[u64],
    executed: bool,
) -> (Vec<Value>, bool, u64) {
    let mut bytes = 0;
    let root_deleted = origin == Origin::Created;
    let mut replicas = vec![json!({
        "replicaId": 0,
        "root": root,
        "state": match (executed, root_deleted) {
            (false, true) => "delete",
            (false, false) => "keep",
            (true, true) => "deleted",
            (true, false) => "kept",
        },
    })];
    if root_deleted {
        bytes += dir_size(root);
    }
    for id in ids {
        let (state, replica_root) = replica_paths(state_dir, root, *id);
        bytes += dir_size(&state) + dir_size(&replica_root);
        replicas.push(json!({
            "replicaId": id,
            "root": replica_root,
            "state": if executed { "deleted" } else { "delete" },
        }));
    }
    (replicas, !root_deleted, bytes)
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
    let (kind, stored_root, mut origin) = if state_dir.join("state.json").exists() {
        let state = read_state(&state_dir)
            .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
        ("managed", PathBuf::from(&state.root), state.origin)
    } else if state_dir.join("scratch.json").exists() {
        let scratch = read_scratch(&state_dir)
            .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
        ("scratch", PathBuf::from(&scratch.root), Origin::Adopted)
    } else {
        return Err(PoolError::new(
            "STORE_CORRUPT",
            "workspace state directory has no state.json or scratch.json",
            false,
        ));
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
    let (replicas, root_kept, bytes) = plan_replicas(&state_dir, &stored_root, origin, &ids, false);
    let planned = json!({
        "workspaceId": id,
        "dryRun": true,
        "removed": false,
        "rootKept": root_kept,
        "stateDir": state_dir,
        "replicas": replicas,
        "deletedBytes": bytes,
    });
    if dry_run {
        return Ok(planned);
    }

    // Recheck under the registry lock, then rename the state directory to a tombstone. The
    // actual deletions happen after the lock is released.
    let tombstone;
    {
        let _lock = workspace::registry_lock().map_err(internal)?;
        let (kind_again, stored_root_again, origin_again) = if state_dir.join("state.json").exists()
        {
            let state = read_state(&state_dir)
                .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
            ("managed", PathBuf::from(&state.root), state.origin)
        } else if state_dir.join("scratch.json").exists() {
            let scratch = read_scratch(&state_dir)
                .map_err(|error| PoolError::new("STORE_CORRUPT", error, false))?;
            ("scratch", PathBuf::from(&scratch.root), Origin::Adopted)
        } else {
            return Ok(json!({
                "workspaceId": id,
                "dryRun": false,
                "removed": false,
                "reason": "unknown",
                "rootKept": true,
                "stateDir": state_dir,
                "replicas": [],
            }));
        };
        if kind_again != kind
            || !workspace::root_path_matches(&stored_root_again.to_string_lossy(), &requested)
        {
            return Err(PoolError::new(
                "ROOT_MISMATCH",
                "the workspace changed while remove was planned",
                false,
            ));
        }
        let ids_again = replica_ids(&state_dir, &stored_root_again);
        guard(&state_dir, &stored_root_again, &ids_again)?;
        ids = ids_again;
        origin = origin_again;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        tombstone = workspace::state_root().join(format!(".remove-{id}-{stamp}"));
        fs::rename(&state_dir, &tombstone).map_err(|error| {
            PoolError::new(
                "INTERNAL",
                format!("cannot rename {}: {error}", state_dir.display()),
                false,
            )
        })?;
    }

    let (final_replicas, _root_kept, bytes) =
        plan_replicas(&tombstone, &stored_root, origin, &ids, true);
    let mut remains = Vec::new();
    for value in &final_replicas {
        if value["replicaId"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let path = PathBuf::from(value["root"].as_str().unwrap_or_default());
        if let Err(error) = fs::remove_dir_all(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                remains.push(json!({"path": path, "error": error.to_string()}));
            }
        }
    }
    let mut removed = true;
    if let Err(error) = fs::remove_dir_all(&tombstone) {
        if error.kind() != std::io::ErrorKind::NotFound {
            removed = false;
            remains.push(json!({"path": tombstone, "error": error.to_string()}));
        }
    }
    if origin == Origin::Created {
        if let Err(error) = fs::remove_dir_all(&stored_root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                remains.push(json!({"path": stored_root, "error": error.to_string()}));
            }
        }
    }
    let mut result = json!({
        "workspaceId": id,
        "dryRun": false,
        "removed": removed,
        "rootKept": stored_root.exists(),
        "stateDir": state_dir,
        "replicas": final_replicas,
        "deletedBytes": bytes,
    });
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
            root_identity: None,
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
            root_identity: None,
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

        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], true);
        assert!(root.exists());
        assert!(!state_dir.exists());
        assert!(!workspace::replica_root(&root, 1).exists());
    }

    #[test]
    fn remove_created_deletes_the_replica_zero_root() {
        let (base, state_root, _guard) = temp("created");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let state_dir = state_root.join("ws");
        write_state(&state_dir, &root, Origin::Created);
        seed_derived(&state_dir, &root, 1);

        let applied = remove("ws", root.to_str().unwrap(), false).unwrap();
        assert_eq!(applied["removed"], true);
        assert_eq!(applied["rootKept"], false);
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
