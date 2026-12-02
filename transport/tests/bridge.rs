mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| seed.wrapping_add((index % 251) as u8))
        .collect()
}

#[tokio::test]
async fn byte_equality_and_trailing_bytes_after_stdin_eof() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let trailer = root.join("trailer");
    let trailer_bytes = pattern(2 * 1024 * 1024, 17);
    std::fs::write(&trailer, &trailer_bytes).unwrap();

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(
        &root.join("agent.sh"),
        &format!("cat\nexec cat '{}'", trailer.display()),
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

    let input = pattern(512 * 1024, 3);
    let mut stdin = helper.take_stdin();
    let write_input = input.clone();
    let writer = tokio::spawn(async move {
        stdin.write_all(&write_input).await.unwrap();
        drop(stdin);
    });

    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(60),
        helper.stdout.read_to_end(&mut output),
    )
    .await
    .expect("stdout timed out")
    .expect("read stdout");
    writer.await.unwrap();

    let mut expected = input;
    expected.extend_from_slice(&trailer_bytes);
    assert_eq!(output.len(), expected.len(), "byte count differs");
    assert_eq!(output, expected, "byte stream differs");
    assert_eq!(helper.wait_code().await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn agent_stderr_is_forwarded() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(
        &root.join("agent.sh"),
        "printf 'diagnostic-line\\n' >&2\nexec cat",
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
    helper.stdin().write_all(b"ping").await.unwrap();
    drop(helper.take_stdin());

    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        helper.stdout.read_to_end(&mut output),
    )
    .await
    .expect("stdout timed out")
    .expect("read stdout");
    assert_eq!(output, b"ping");
    assert_eq!(helper.wait_code().await, 0);
    let stderr = helper.read_stderr().await;
    assert!(stderr.contains("diagnostic-line"), "stderr: {stderr}");
    server.shutdown().await;
}

#[tokio::test]
async fn stderr_does_not_backpressure_stdout() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(
        &root.join("agent.sh"),
        "dd if=/dev/zero bs=1024 count=1024 2>/dev/null | tr '\\0' 'e' >&2\nexec cat",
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

    let input = pattern(2 * 1024 * 1024, 41);
    let mut stdin = helper.take_stdin();
    let write_input = input.clone();
    let writer = tokio::spawn(async move {
        stdin.write_all(&write_input).await.unwrap();
        drop(stdin);
    });

    // stderr is deliberately not read until stdout has drained.
    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(60),
        helper.stdout.read_to_end(&mut output),
    )
    .await
    .expect("stdout was blocked by unread stderr")
    .expect("read stdout");
    writer.await.unwrap();
    assert_eq!(output, input);
    assert_eq!(helper.wait_code().await, 0);
    let _ = helper.read_stderr().await;
    server.shutdown().await;
}

#[tokio::test]
async fn oversized_stderr_is_truncated_with_a_marker() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(
        &root.join("agent.sh"),
        "dd if=/dev/zero bs=1024 count=70 2>/dev/null | tr '\\0' 'e' >&2\nexec cat",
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

    let mut stderr = helper.stderr.take().expect("helper stderr");
    let stderr_task = tokio::spawn(async move {
        let mut text = String::new();
        stderr.read_to_string(&mut text).await.unwrap();
        text
    });

    helper.stdin().write_all(b"x").await.unwrap();
    drop(helper.take_stdin());
    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        helper.stdout.read_to_end(&mut output),
    )
    .await
    .expect("stdout timed out")
    .expect("read stdout");
    assert_eq!(output, b"x");
    assert_eq!(helper.wait_code().await, 0);
    let stderr = tokio::time::timeout(Duration::from_secs(10), stderr_task)
        .await
        .expect("stderr timed out")
        .expect("stderr task");
    let forwarded = 64 * 1024 - 128;
    assert!(
        stderr.starts_with(&"e".repeat(forwarded)),
        "forwarded {} bytes before the marker",
        stderr.len()
    );
    assert!(
        stderr.contains("[fleet-connector: dropped 6272 bytes]"),
        "marker missing: {:?}",
        &stderr[forwarded..]
    );
    assert!(
        !stderr.contains("[fleet-iroh: dropped"),
        "the helper must pass the connector's marker through: {:?}",
        &stderr[forwarded..]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn agent_exit_closes_the_session_with_stdin_open() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(&root.join("agent.sh"), "printf 'done'");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({}),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;

    // The first byte is what makes the peer's lazy accept_bi() resolve and the agent start.
    helper.stdin().write_all(b"x").await.unwrap();
    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        helper.stdout.read_to_end(&mut output),
    )
    .await
    .expect("stdout timed out")
    .expect("read stdout");
    assert_eq!(output, b"done");
    assert_eq!(helper.wait_code().await, 0, "stdout EOF must exit 0");
    server.shutdown().await;
}
