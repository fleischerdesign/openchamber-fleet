mod common;

use std::net::Ipv4Addr;
use std::time::Duration;

use common::*;
use iroh::endpoint::{QuicTransportConfig, presets};
use iroh::{Endpoint, EndpointId, RelayMode};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const WRONG_ALPN: &[u8] = b"openchamber-fleet/not-this-one";

#[tokio::test]
async fn wrong_alpn_is_unreachable_and_spawns_nothing() {
    let endpoint = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .clear_address_lookup()
        .relay_mode(RelayMode::Disabled)
        .transport_config(QuicTransportConfig::default())
        .alpns(vec![WRONG_ALPN.to_vec()])
        .bind()
        .await
        .expect("bind fake acceptor");
    let node_id: EndpointId = endpoint.id();
    let addr = endpoint.bound_sockets()[0];
    let acceptor = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            if let Ok(accepting) = incoming.accept() {
                let _ = accepting.await;
            }
        }
    });

    let directory = tempfile::tempdir().unwrap();
    let helper_key = directory.path().join("helper.key");
    write_key(&helper_key);
    let mut helper = Helper::spawn(node_id, &helper_key, addr).await;
    let code = helper.wait_code().await;
    let stderr = helper.read_stderr().await;
    assert_eq!(code, 4, "stderr: {stderr}");
    assert!(
        stderr.contains("fleet-iroh: unreachable:"),
        "stderr: {stderr}"
    );
    acceptor.abort();
}

#[tokio::test]
async fn a_killed_helper_closes_agent_stdin_and_the_agent_group() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let pidfile = root.join("agent.pid");
    let eof_marker = root.join("agent.eof");
    let agent = write_script(
        &root.join("agent.sh"),
        "echo $$ > \"$FLEET_TEST_PIDFILE\"\ncat\nprintf eof > \"$FLEET_TEST_EOFMARK\"",
    );
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({
            "idleTimeoutMs": 1000,
            "keepAliveMs": 200,
            "shutdownGraceMs": 200,
            "agentEnv": {
                "FLEET_TEST_PIDFILE": pidfile.to_string_lossy(),
                "FLEET_TEST_EOFMARK": eof_marker.to_string_lossy()
            }
        }),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    // The first byte is what makes the peer's lazy accept_bi() resolve and the agent start.
    helper.stdin().write_all(b"hello").await.unwrap();
    wait_for_path(&pidfile).await;
    let mut echoed = [0u8; 5];
    tokio::time::timeout(
        Duration::from_secs(10),
        helper.stdout.read_exact(&mut echoed),
    )
    .await
    .expect("echo timed out")
    .expect("echo");
    assert_eq!(&echoed, b"hello");

    helper.kill().await;
    wait_for_path(&eof_marker).await;
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_group_gone(pid).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_missing_agent_reports_agent_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &root.join("no-such-agent"),
        json!({}),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    helper.stdin().write_all(b"x").await.unwrap();
    drop(helper.take_stdin());
    let code = tokio::time::timeout(Duration::from_secs(15), helper.wait_code())
        .await
        .expect("helper did not exit");
    let stderr = helper.read_stderr().await;
    assert_eq!(code, 7, "stderr: {stderr}");
    assert!(
        stderr.contains("fleet-iroh: agent-unavailable:"),
        "stderr: {stderr}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn sighup_revalidates_without_waiting_for_the_interval() {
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
        json!({ "revocationCheckMs": 60000, "shutdownGraceMs": 200 }),
    );

    let mut connector = ConnectorProcess::spawn(&config).await;
    let mut helper = Helper::spawn(connector.node_id, &helper_key, connector.addr).await;
    helper.stdin().write_all(b"h").await.unwrap();
    let mut echoed = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(10),
        helper.stdout.read_exact(&mut echoed),
    )
    .await
    .expect("session did not start")
    .expect("echo");
    assert_eq!(&echoed, b"h");

    let temporary = root.join("allowlist.new");
    std::fs::write(&temporary, "").unwrap();
    std::fs::rename(&temporary, &allowlist).unwrap();
    connector.signal(libc::SIGHUP).await;

    let code = tokio::time::timeout(Duration::from_secs(10), helper.wait_code())
        .await
        .expect("SIGHUP did not trigger revalidation");
    assert_eq!(code, 5);
    connector.terminate().await;
}

#[tokio::test]
async fn revocation_tears_the_session_down() {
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
        json!({ "revocationCheckMs": 200, "shutdownGraceMs": 200 }),
    );

    let mut server = Server::start(&config).await;
    let mut helper = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    helper.stdin().write_all(b"r").await.unwrap();
    let mut echoed = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(10),
        helper.stdout.read_exact(&mut echoed),
    )
    .await
    .expect("session did not start")
    .expect("echo");
    assert_eq!(&echoed, b"r");

    // An atomic replacement is what an operator edit looks like.
    let temporary = root.join("allowlist.new");
    std::fs::write(&temporary, "").unwrap();
    std::fs::rename(&temporary, &allowlist).unwrap();

    let code = tokio::time::timeout(Duration::from_secs(10), helper.wait_code())
        .await
        .expect("revocation did not end the helper");
    let stderr = helper.read_stderr().await;
    assert_eq!(code, 5, "stderr: {stderr}");
    assert!(stderr.contains("fleet-iroh: denied:"), "stderr: {stderr}");
    server.shutdown().await;
}

async fn real_agent_session(
    root: &std::path::Path,
    idle_timeout_ms: u64,
) -> (ConnectorProcess, Helper, i32) {
    let agent = agent_bin().expect("FLEET_AGENT_BIN");
    let connector_key = root.join("connector.key");
    let helper_key = root.join("helper.key");
    let helper_id = write_key(&helper_key);
    write_key(&connector_key);
    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[helper_id]);
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({
            "idleTimeoutMs": idle_timeout_ms,
            "keepAliveMs": 250,
            "shutdownGraceMs": 500,
            "agentEnv": { "FLEET_AGENT_STATE_DIR": state.to_string_lossy() }
        }),
    );

    let mut connector = ConnectorProcess::spawn(&config).await;
    let mut helper = Helper::spawn(connector.node_id, &helper_key, connector.addr).await;
    let pid = start_sleep(&mut helper, &workspace).await;
    let _ = &mut connector;
    (connector, helper, pid)
}

#[tokio::test]
async fn a_killed_helper_terminates_a_real_agent_job() {
    let Some(_) = agent_bin() else {
        eprintln!("skipping: FLEET_AGENT_BIN is not set");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let (mut connector, mut helper, pid) = real_agent_session(directory.path(), 1000).await;
    helper.kill().await;
    wait_group_gone(pid).await;
    let _ = connector.terminate().await;
}

#[tokio::test]
async fn connector_sigterm_terminates_the_agent_process_group() {
    let Some(_) = agent_bin() else {
        eprintln!("skipping: FLEET_AGENT_BIN is not set");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let (mut connector, mut helper, pid) = real_agent_session(directory.path(), 60000).await;
    connector.signal(libc::SIGTERM).await;
    let _ = connector.wait_exit().await;
    wait_group_gone(pid).await;
    helper.kill().await;
}

#[tokio::test]
async fn connector_sigkill_still_terminates_the_agent_process_group() {
    let Some(_) = agent_bin() else {
        eprintln!("skipping: FLEET_AGENT_BIN is not set");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let (mut connector, mut helper, pid) = real_agent_session(directory.path(), 60000).await;
    connector.kill().await;
    wait_group_gone(pid).await;
    helper.kill().await;
}
