mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use common::*;
use serde_json::json;
use tokio::process::Command;

async fn run(bin: &str, arguments: &[&str]) -> std::process::Output {
    tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(bin).args(arguments).output(),
    )
    .await
    .expect("command timed out")
    .expect("spawn command")
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[tokio::test]
async fn fleet_iroh_id_creates_a_private_key() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("nested").join("helper.key");
    let output = run(
        env!("CARGO_BIN_EXE_fleet-iroh"),
        &["id", "--key", key.to_str().unwrap()],
    )
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    let id = stdout(&output);
    assert_eq!(id.len(), 64);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(id, id.to_lowercase());
    assert_eq!(std::fs::read(&key).unwrap().len(), 32);
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(key.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[tokio::test]
async fn fleet_iroh_connect_requires_an_existing_private_key() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("helper.key");
    let created = run(
        env!("CARGO_BIN_EXE_fleet-iroh"),
        &["id", "--key", key.to_str().unwrap()],
    )
    .await;
    let node = stdout(&created);

    let missing = directory.path().join("absent.key");
    let output = run(
        env!("CARGO_BIN_EXE_fleet-iroh"),
        &[
            "connect",
            "--node",
            &node,
            "--key",
            missing.to_str().unwrap(),
            "--relay",
            "disabled",
            "--addr",
            "127.0.0.1:1",
            "--connect-timeout-ms",
            "100",
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));
    assert!(stderr(&output).contains("fleet-iroh: config:"));

    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = run(
        env!("CARGO_BIN_EXE_fleet-iroh"),
        &[
            "connect",
            "--node",
            &node,
            "--key",
            key.to_str().unwrap(),
            "--relay",
            "disabled",
            "--addr",
            "127.0.0.1:1",
            "--connect-timeout-ms",
            "100",
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));
    assert!(stderr(&output).contains("fleet-iroh: config:"));
}

fn valid_check_fixture(root: &Path) -> (std::path::PathBuf, String) {
    let connector_key = root.join("connector.key");
    let connector_id = write_key(&connector_key).to_string();
    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({}),
    );
    (config, connector_id)
}

#[tokio::test]
async fn connector_check_validates_config_key_allowlist_and_agent() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (config, connector_id) = valid_check_fixture(root);

    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["check", "--config", config.to_str().unwrap()],
    )
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), connector_id);

    std::fs::remove_file(root.join("agent.sh")).unwrap();
    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["check", "--config", config.to_str().unwrap()],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));

    let agent = write_script(&root.join("agent.sh"), "exec cat");
    assert!(agent.exists());
    std::fs::set_permissions(
        root.join("allowlist"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["check", "--config", config.to_str().unwrap()],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));
}

#[tokio::test]
async fn connector_check_never_creates_the_key() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let key = root.join("absent").join("connector.key");
    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &key,
        &allowlist,
        &agent,
        json!({}),
    );
    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["check", "--config", config.to_str().unwrap()],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("does not exist"),
        "{}",
        stderr(&output)
    );
    assert!(!key.exists(), "check must not create the key");
}

#[tokio::test]
async fn connector_id_creates_the_key() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let key = root.join("new").join("connector.key");
    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &key,
        &allowlist,
        &agent,
        json!({}),
    );
    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["id", "--config", config.to_str().unwrap()],
    )
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).len(), 64);
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn unknown_config_keys_are_config_errors() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (config, _) = valid_check_fixture(root);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    value["unexpected"] = json!(true);
    std::fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    let output = run(
        env!("CARGO_BIN_EXE_fleet-connector"),
        &["check", "--config", config.to_str().unwrap()],
    )
    .await;
    assert_eq!(output.status.code(), Some(3));
}

#[tokio::test]
async fn fleet_iroh_usage_errors_are_one_line_and_exit_two() {
    let output = run(env!("CARGO_BIN_EXE_fleet-iroh"), &["connect", "--nonsense"]).await;
    assert_eq!(output.status.code(), Some(2));
    let stderr = stderr(&output);
    assert_eq!(stderr.lines().count(), 1, "stderr: {stderr:?}");
    assert!(
        stderr.starts_with("fleet-iroh: usage:"),
        "stderr: {stderr:?}"
    );
}

#[tokio::test]
async fn both_binaries_report_the_crate_version() {
    for binary in [
        env!("CARGO_BIN_EXE_fleet-connector"),
        env!("CARGO_BIN_EXE_fleet-iroh"),
    ] {
        let output = run(binary, &["--version"]).await;
        assert!(output.status.success());
        // Derive the expected version from the crate so a release bump needs no test edit;
        // the two binaries must still report it themselves.
        assert!(stdout(&output).contains(env!("CARGO_PKG_VERSION")));
    }
}
