//! One-time migration from the product's Fleet names to Tug.
//!
//! Fleet was the product name until 0.16.0. This module is the only place in the agent that
//! knows the old state root or the old `<root>.fleet` marker; the rest of the agent reads
//! `tug-agent`, `TUG_AGENT_STATE_DIR` and `<root>.tug`.
//!
//! The migration runs before `Session::new()` for `stdio` and `doctor`. A journal is refused only
//! where it is legacy state: in the `fleet-agent` root before the rename, or in a workspace that
//! still carries the `fleet` marker. A journal written by 0.16 in the current root is ordinary
//! recovery state; refusing it would keep the agent from starting at all and make `tug recover`
//! impossible.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::workspace;

const HOME_STATE_DIR: &str = ".local/state/tug-agent";
const LEGACY_HOME_STATE_DIR: &str = ".local/state/fleet-agent";
const WORKSPACES: &str = "workspaces";
const REPLICAS: &str = "replicas";
const STATE_FILE: &str = "state.json";
const JOURNAL_FILE: &str = "journal.json";
const STAT_FILE: &str = "stat.json";
const OLD_MARKER: &str = "fleet";
const NEW_MARKER: &str = "tug";

/// Run the default migration for this process. A `TUG_AGENT_STATE_DIR` override skips the
/// installation state-root move; the caller already chose the directory and still gets marker
/// and derived-state migration under it.
pub fn run() -> Result<(), String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let override_dir = env::var_os("TUG_AGENT_STATE_DIR").map(PathBuf::from);
    migrate(&home, override_dir)
}

fn migrate(home: &Path, override_dir: Option<PathBuf>) -> Result<(), String> {
    match override_dir {
        Some(state_root) => migrate_workspaces(&state_root),
        None => {
            let old = home.join(LEGACY_HOME_STATE_DIR);
            let new = home.join(HOME_STATE_DIR);
            if !old.exists() {
                return migrate_workspaces(&new);
            }
            if new.exists() {
                return Err(conflict(&old, &new));
            }
            // Validate everything that can refuse the migration before moving the state root:
            // a refusal must leave the 0.15 agent able to start.
            validate_workspaces(&old, true)?;
            fs::rename(&old, &new).map_err(|error| {
                format!(
                    "MIGRATION_BLOCKED cannot move {} to {}: {error}",
                    old.display(),
                    new.display()
                )
            })?;
            migrate_workspaces(&new)
        }
    }
}

/// Refuse journals that cannot be resumed by this agent.
///
/// `legacy_root` marks the pre-rename `fleet-agent` root: every journal there was written by 0.15
/// and must be finished with that agent. In the current root a journal is only refused while its
/// workspace still carries the legacy `fleet` marker (a workspace the rename has not reached).
/// A state directory without a root string has no marker to classify, so only the legacy pass
/// refuses it on a journal alone.
fn validate_workspaces(state_root: &Path, legacy_root: bool) -> Result<(), String> {
    for state_dir in workspace_dirs(state_root)? {
        if legacy_root {
            reject_journals(&state_dir)?;
        }
        let Some(root) = stored_root(&state_dir)? else {
            continue;
        };
        let old = marker(&root, OLD_MARKER);
        let new = marker(&root, NEW_MARKER);
        if old.exists() && new.exists() {
            return Err(conflict(&old, &new));
        }
        if !legacy_root && old.exists() {
            reject_journals(&state_dir)?;
        }
    }
    Ok(())
}

fn reject_journals(state_dir: &Path) -> Result<(), String> {
    let journal = state_dir.join(JOURNAL_FILE);
    if journal.exists() {
        return Err(blocked_journal(&journal));
    }
    let replicas = state_dir.join(REPLICAS);
    let entries = match fs::read_dir(&replicas) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                replicas.display()
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                replicas.display()
            )
        })?;
        if !entry.path().is_dir() {
            continue;
        }
        let journal = entry.path().join(JOURNAL_FILE);
        if journal.exists() {
            return Err(blocked_journal(&journal));
        }
    }
    Ok(())
}

fn blocked_journal(journal: &Path) -> String {
    format!(
        "MIGRATION_BLOCKED {} is an unfinished transaction; finish or abort it with the 0.15 fleet-agent before starting 0.16",
        journal.display()
    )
}

fn migrate_workspaces(state_root: &Path) -> Result<(), String> {
    validate_workspaces(state_root, false)?;
    for state_dir in workspace_dirs(state_root)? {
        migrate_workspace(&state_dir)?;
    }
    Ok(())
}

fn migrate_workspace(state_dir: &Path) -> Result<(), String> {
    let Some(root) = stored_root(state_dir)? else {
        return Ok(());
    };
    let old = marker(&root, OLD_MARKER);
    let new = marker(&root, NEW_MARKER);
    let legacy = old.exists();
    if legacy {
        if new.exists() {
            return Err(conflict(&old, &new));
        }
        fs::rename(&old, &new).map_err(|error| {
            format!(
                "MIGRATION_BLOCKED cannot move {} to {}: {error}",
                old.display(),
                new.display()
            )
        })?;
    }

    migrate_derived(state_dir, &old, &new)?;
    if legacy {
        // Only a real 0.15 -> 0.16 marker rename drops the cache. A current workspace keeps its
        // trusted baseline across agent starts; deleting it would make every no-op rehash the
        // whole managed tree. A crash between the rename and this removal is covered by the cache
        // schema: the old file no longer describes a trusted baseline and is rebuilt.
        remove_cache(&state_dir.join(STAT_FILE))?;
    }
    Ok(())
}

fn migrate_derived(state_dir: &Path, old: &Path, new: &Path) -> Result<(), String> {
    let replicas = state_dir.join(REPLICAS);
    let entries = match fs::read_dir(&replicas) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                replicas.display()
            ))
        }
    };
    let old_prefix = old.to_string_lossy();
    let new_prefix = new.to_string_lossy();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                replicas.display()
            )
        })?;
        if !entry.path().is_dir() {
            continue;
        }
        let state_file = entry.path().join(STATE_FILE);
        if !state_file.exists() {
            continue;
        }
        let text = fs::read_to_string(&state_file).map_err(|error| {
            format!(
                "MIGRATION_BLOCKED cannot read {}: {error}",
                state_file.display()
            )
        })?;
        let mut value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
            format!(
                "MIGRATION_BLOCKED {} is not valid JSON: {error}",
                state_file.display()
            )
        })?;
        let stored = value
            .get("root")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                format!(
                    "MIGRATION_BLOCKED {} has no root string",
                    state_file.display()
                )
            })?;
        let rewritten = if let Some(suffix) = stored.strip_prefix(old_prefix.as_ref()) {
            format!("{new_prefix}{suffix}")
        } else if stored.starts_with(new_prefix.as_ref()) {
            stored.to_string()
        } else {
            return Err(format!(
                "MIGRATION_BLOCKED {} names root {stored}, outside {}",
                state_file.display(),
                old.display()
            ));
        };
        if rewritten != stored {
            value["root"] = serde_json::Value::String(rewritten);
            workspace::write_json_atomic(&state_file, &value).map_err(|error| {
                format!(
                    "MIGRATION_BLOCKED cannot rewrite {}: {error}",
                    state_file.display()
                )
            })?;
            // Only a derived replica whose stored root actually moved loses its cache. Every other
            // cache stays a valid baseline across agent starts.
            remove_cache(&entry.path().join(STAT_FILE))?;
        }
    }
    Ok(())
}

fn remove_cache(file: &Path) -> Result<(), String> {
    match fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "MIGRATION_BLOCKED cannot remove {}: {error}",
            file.display()
        )),
    }
}

fn workspace_dirs(state_root: &Path) -> Result<Vec<PathBuf>, String> {
    let workspaces = state_root.join(WORKSPACES);
    let entries = match fs::read_dir(&workspaces) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                workspaces.display()
            ))
        }
    };
    let mut result = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "MIGRATION_BLOCKED cannot inspect {}: {error}",
                workspaces.display()
            )
        })?;
        if entry.path().is_dir() {
            result.push(entry.path());
        }
    }
    Ok(result)
}

fn stored_root(state_dir: &Path) -> Result<Option<PathBuf>, String> {
    let state_file = state_dir.join(STATE_FILE);
    let text = match fs::read_to_string(&state_file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "MIGRATION_BLOCKED cannot read {}: {error}",
                state_file.display()
            ))
        }
    };
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "MIGRATION_BLOCKED {} is not valid JSON: {error}",
            state_file.display()
        )
    })?;
    let root = value
        .get("root")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            format!(
                "MIGRATION_BLOCKED {} has no root string",
                state_file.display()
            )
        })?;
    Ok(Some(PathBuf::from(root)))
}

fn marker(root: &Path, suffix: &str) -> PathBuf {
    let name = root
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".into());
    root.with_file_name(format!("{name}.{suffix}"))
}

fn conflict(old: &Path, new: &Path) -> String {
    format!(
        "MIGRATION_CONFLICT both {} and {} exist; move one aside before starting Tug",
        old.display(),
        new.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> TempDir {
        let path =
            env::temp_dir().join(format!("tug-agent-migrate-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn write_json(file: &Path, value: &serde_json::Value) {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(file, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }

    fn workspace_state(root: &Path, extra: serde_json::Value) -> serde_json::Value {
        let mut value = serde_json::json!({
            "root": root.to_string_lossy(),
            "generation": 1,
            "manifestDigest": "sha256:00",
        });
        if let serde_json::Value::Object(fields) = extra {
            for (key, item) in fields {
                value[key] = item;
            }
        }
        value
    }

    #[test]
    fn moves_the_default_state_root() {
        let home = temp("root");
        let old = home.0.join(LEGACY_HOME_STATE_DIR);
        let new = home.0.join(HOME_STATE_DIR);
        let workspace = old.join(WORKSPACES).join("ws");
        write_json(
            &workspace.join(STATE_FILE),
            &workspace_state(&home.0.join("root"), serde_json::json!({})),
        );
        fs::write(old.join("installation-id"), "abc\n").unwrap();

        migrate(&home.0, None).unwrap();

        assert!(!old.exists());
        assert_eq!(
            fs::read_to_string(new.join("installation-id")).unwrap(),
            "abc\n"
        );
    }

    #[test]
    fn moves_the_marker_and_rewrites_derived_state() {
        let home = temp("marker");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        let old_marker = marker(&root, OLD_MARKER);
        let derived_state = state.join(REPLICAS).join("1");
        let derived_root = old_marker.join(REPLICAS).join("1");
        write_json(
            &derived_state.join(STATE_FILE),
            &workspace_state(&derived_root, serde_json::json!({})),
        );
        fs::write(derived_state.join(STAT_FILE), "cache").unwrap();
        fs::write(state.join(STAT_FILE), "cache").unwrap();
        fs::create_dir_all(&derived_root).unwrap();
        fs::write(derived_root.join("file.txt"), "content").unwrap();
        fs::write(derived_state.join("manifest.json"), "{}").unwrap();

        migrate(&home.0, None).unwrap();

        assert!(!old_marker.exists());
        assert!(marker(&root, NEW_MARKER).exists());
        assert!(!derived_state.join(STAT_FILE).exists());
        assert!(!state.join(STAT_FILE).exists());
        assert_eq!(
            fs::read_to_string(derived_state.join("manifest.json")).unwrap(),
            "{}"
        );
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(derived_state.join(STATE_FILE)).unwrap())
                .unwrap();
        assert_eq!(
            value["root"],
            serde_json::json!(marker(&root, NEW_MARKER)
                .join(REPLICAS)
                .join("1")
                .to_string_lossy())
        );
        assert_eq!(
            fs::read_to_string(
                marker(&root, NEW_MARKER)
                    .join(REPLICAS)
                    .join("1")
                    .join("file.txt")
            )
            .unwrap(),
            "content"
        );
    }

    #[test]
    fn is_idempotent() {
        let home = temp("idempotent");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::create_dir_all(marker(&root, OLD_MARKER)).unwrap();

        migrate(&home.0, None).unwrap();
        migrate(&home.0, None).unwrap();

        assert!(marker(&root, NEW_MARKER).exists());
    }

    #[test]
    fn refuses_two_state_roots() {
        let home = temp("root-conflict");
        fs::create_dir_all(home.0.join(LEGACY_HOME_STATE_DIR)).unwrap();
        fs::create_dir_all(home.0.join(HOME_STATE_DIR)).unwrap();

        let error = migrate(&home.0, None).unwrap_err();

        assert!(error.contains("MIGRATION_CONFLICT"), "{error}");
        assert!(home.0.join(LEGACY_HOME_STATE_DIR).exists());
    }

    #[test]
    fn refuses_two_markers_before_moving_the_state_root() {
        let home = temp("marker-conflict");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let old_state = home.0.join(LEGACY_HOME_STATE_DIR);
        let state = old_state.join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::create_dir_all(marker(&root, OLD_MARKER)).unwrap();
        fs::create_dir_all(marker(&root, NEW_MARKER)).unwrap();

        let error = migrate(&home.0, None).unwrap_err();

        assert!(error.contains("MIGRATION_CONFLICT"), "{error}");
        assert!(
            old_state.exists(),
            "a refusal leaves the old state root in place"
        );
    }

    #[test]
    fn refuses_an_open_journal_before_moving_the_state_root() {
        let home = temp("journal");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let old_state = home.0.join(LEGACY_HOME_STATE_DIR);
        let state = old_state.join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::write(state.join(JOURNAL_FILE), "{}").unwrap();

        let error = migrate(&home.0, None).unwrap_err();

        assert!(error.contains("MIGRATION_BLOCKED"), "{error}");
        assert!(
            old_state.exists(),
            "a refusal leaves the old state root in place"
        );
    }

    #[test]
    fn refuses_a_derived_journal_before_moving_the_state_root() {
        let home = temp("derived-journal");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let old_state = home.0.join(LEGACY_HOME_STATE_DIR);
        let state = old_state.join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        let derived = state.join(REPLICAS).join("1");
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join(JOURNAL_FILE), "{}").unwrap();

        let error = migrate(&home.0, None).unwrap_err();

        assert!(error.contains("MIGRATION_BLOCKED"), "{error}");
        assert!(old_state.exists());
    }

    #[test]
    fn a_current_journal_is_recovery_state_and_does_not_block_startup() {
        let home = temp("current-journal");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(marker(&root, NEW_MARKER)).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({"origin": "created"})),
        );
        fs::write(state.join(JOURNAL_FILE), "{}").unwrap();
        let derived = state.join(REPLICAS).join("1");
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join(JOURNAL_FILE), "{}").unwrap();

        migrate(&home.0, None).unwrap();

        assert!(
            state.join(JOURNAL_FILE).exists(),
            "a 0.16 journal is recovery state and must survive startup"
        );
        assert!(derived.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn a_state_directory_without_a_root_does_not_block_on_its_journal() {
        let home = temp("current-journal-no-root");
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join(JOURNAL_FILE), "{}").unwrap();

        migrate(&home.0, None).unwrap();

        assert!(state.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn a_fleet_marked_workspace_still_blocks_on_its_journal_in_the_current_root() {
        let home = temp("current-fleet-journal");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(marker(&root, OLD_MARKER)).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::write(state.join(JOURNAL_FILE), "{}").unwrap();

        let error = migrate(&home.0, None).unwrap_err();

        assert!(error.contains("MIGRATION_BLOCKED"), "{error}");
        assert!(state.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn a_current_stat_cache_survives_a_normal_start() {
        let home = temp("current-cache");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(marker(&root, NEW_MARKER)).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        let cache =
            "{\"schema\":1,\"generation\":1,\"manifestDigest\":\"sha256:00\",\"entries\":[]}";
        fs::write(state.join(STAT_FILE), cache).unwrap();
        let derived = state.join(REPLICAS).join("1");
        fs::create_dir_all(&derived).unwrap();
        write_json(
            &derived.join(STATE_FILE),
            &workspace_state(
                &marker(&root, NEW_MARKER).join(REPLICAS).join("1"),
                serde_json::json!({}),
            ),
        );
        fs::write(derived.join(STAT_FILE), cache).unwrap();

        migrate(&home.0, None).unwrap();

        assert_eq!(
            fs::read_to_string(state.join(STAT_FILE)).unwrap(),
            cache,
            "a current workspace keeps its trusted stat baseline across a start"
        );
        assert_eq!(
            fs::read_to_string(derived.join(STAT_FILE)).unwrap(),
            cache,
            "an unmoved derived replica keeps its cache too"
        );
    }

    #[test]
    fn a_legacy_migration_still_drops_the_workspace_stat_cache() {
        let home = temp("legacy-cache");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(marker(&root, OLD_MARKER)).unwrap();
        let state = home.0.join(HOME_STATE_DIR).join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::write(state.join(STAT_FILE), "legacy cache").unwrap();

        migrate(&home.0, None).unwrap();

        assert!(marker(&root, NEW_MARKER).exists());
        assert!(
            !state.join(STAT_FILE).exists(),
            "a renamed 0.15 workspace starts without its old cache"
        );
    }

    #[test]
    fn an_override_keeps_a_current_journal() {
        let home = temp("override-journal");
        let custom = home.0.join("custom-state");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(marker(&root, NEW_MARKER)).unwrap();
        let state = custom.join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::write(state.join(JOURNAL_FILE), "{}").unwrap();

        migrate(&home.0, Some(custom.clone())).unwrap();

        assert!(state.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn an_override_migrates_markers_without_touching_the_default_root() {
        let home = temp("override");
        let default_root = home.0.join(LEGACY_HOME_STATE_DIR);
        fs::create_dir_all(&default_root).unwrap();
        let custom = home.0.join("custom-state");
        let root = home.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let state = custom.join(WORKSPACES).join("ws");
        write_json(
            &state.join(STATE_FILE),
            &workspace_state(&root, serde_json::json!({})),
        );
        fs::create_dir_all(marker(&root, OLD_MARKER)).unwrap();

        migrate(&home.0, Some(custom.clone())).unwrap();

        assert!(
            default_root.exists(),
            "the default root is not migrated under an override"
        );
        assert!(marker(&root, NEW_MARKER).exists());
        assert!(!marker(&root, OLD_MARKER).exists());
    }
}
