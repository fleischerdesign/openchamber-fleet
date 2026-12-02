//! Real-binary end-to-end test: the connector, the controller helper and a shell agent.
//!
//! The connector and helper are the actual compiled binaries, not the in-process server used by
//! the other integration tests. Relay and discovery are disabled, so this is loopback UDP only.

mod common;

use common::*;
use iroh::EndpointId;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

#[tokio::test]
async fn real_binaries_bridge_a_line_and_sigterm_exits_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();

    // Generate the controller key with the real helper; its `id` output is the allowlist entry.
    let helper_key = root.join("helper.key");
    let output = tokio::time::timeout(
        TEST_TIMEOUT,
        Command::new(env!("CARGO_BIN_EXE_fleet-iroh"))
            .args(["id", "--key", helper_key.to_str().unwrap()])
            .output(),
    )
    .await
    .expect("fleet-iroh id timed out")
    .expect("run fleet-iroh id");
    assert!(output.status.success(), "fleet-iroh id failed");
    let helper_id: EndpointId = String::from_utf8(output.stdout)
        .expect("helper id is UTF-8")
        .trim()
        .parse()
        .expect("helper id is an endpoint id");

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    // The connector creates its own key (and the 0700 parent) on first start.
    let connector_key = root.join("state").join("iroh.key");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({ "shutdownGraceMs": 200 }),
    );

    let mut connector = ConnectorProcess::spawn(&config).await;
    assert!(
        connector.addr.ip().is_loopback(),
        "connector bound {} instead of loopback",
        connector.addr
    );

    let mut helper = Helper::spawn(connector.node_id, &helper_key, connector.addr).await;
    helper.stdin().write_all(b"e2e-line\n").await.unwrap();
    let mut echoed = vec![0u8; b"e2e-line\n".len()];
    tokio::time::timeout(TEST_TIMEOUT, helper.stdout.read_exact(&mut echoed))
        .await
        .expect("echo timed out")
        .expect("read echo through the real bridge");
    assert_eq!(&echoed, b"e2e-line\n");

    // ADR-0011 shutdown contract: SIGTERM drains live sessions and exits 0.
    connector.signal(libc::SIGTERM).await;
    let status = tokio::time::timeout(TEST_TIMEOUT, connector.wait_exit())
        .await
        .expect("connector did not exit after SIGTERM");
    assert_eq!(status.code(), Some(0), "SIGTERM must be a clean shutdown");

    // A connector shutdown closes the session with SHUTDOWN, which maps to helper exit 9.
    let code = tokio::time::timeout(TEST_TIMEOUT, helper.wait_code())
        .await
        .expect("helper did not exit after the connector drained the session");
    let stderr = helper.read_stderr().await;
    assert_eq!(code, 9, "stderr: {stderr}");
    assert!(stderr.contains("fleet-iroh: shutdown:"), "stderr: {stderr}");
}
