mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use tokio::io::AsyncWriteExt as _;

#[tokio::test]
async fn unlisted_peer_is_denied_before_any_spawn() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    write_key(&connector_key);
    write_key(&helper_key);
    let other = write_key(&root.join("other.key"));

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[other]);

    let marker = root.join("spawned");
    let agent = write_script(
        &root.join("agent.sh"),
        &format!("touch '{}'\nexec cat", marker.display()),
    );
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({}),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    let code = helper.wait_code().await;
    let stderr = helper.read_stderr().await;
    assert_eq!(code, 5, "stderr: {stderr}");
    assert!(stderr.contains("fleet-iroh: denied:"), "stderr: {stderr}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "the connector spawned an unlisted peer");
    server.shutdown().await;
}

#[tokio::test]
async fn an_edit_applies_to_the_next_accept() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({ "revocationCheckMs": 60000 }),
    );

    let mut server = Server::start(&config).await;

    let mut first = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    first.stdin().write_all(b"a").await.unwrap();
    let mut echoed = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(10),
        tokio::io::AsyncReadExt::read_exact(&mut first.stdout, &mut echoed),
    )
    .await
    .expect("first session timed out")
    .expect("first session echo");
    assert_eq!(&echoed, b"a");

    write_allowlist(&allowlist, &[]);
    let mut second = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    let code = second.wait_code().await;
    assert_eq!(code, 5, "a new accept used a stale allowlist");

    first.kill().await;
    server.shutdown().await;
}

#[tokio::test]
async fn group_writable_allowlist_denies_every_peer() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    std::fs::set_permissions(&allowlist, std::fs::Permissions::from_mode(0o666)).unwrap();
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({}),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    let code = helper.wait_code().await;
    assert_eq!(code, 5, "a group-writable allowlist must admit nobody");
    server.shutdown().await;
}
