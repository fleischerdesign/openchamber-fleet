mod common;

use std::time::Duration;

use common::*;
use fleet_transport::ALPN;
use fleet_transport::client::{ClientConfig, build_endpoint};
use fleet_transport::config::RelaySetting;
use iroh::SecretKey;
use iroh::endpoint::ConnectionError;
use iroh::{EndpointAddr, EndpointId};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[tokio::test]
async fn a_second_session_over_the_per_peer_limit_is_busy() {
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
        json!({ "limits": { "sessionsPerPeer": 1, "sessions": 4 } }),
    );

    let mut server = Server::start(&config).await;

    let mut first = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    first.stdin().write_all(b"a").await.unwrap();
    let mut echoed = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(10),
        first.stdout.read_exact(&mut echoed),
    )
    .await
    .expect("first session timed out")
    .expect("first session echo");
    assert_eq!(&echoed, b"a");

    let mut second = Helper::spawn(server.node_id, &helper_key, server.addr).await;
    let code = second.wait_code().await;
    let stderr = second.read_stderr().await;
    assert_eq!(code, 6, "stderr: {stderr}");
    assert!(stderr.contains("fleet-iroh: busy:"), "stderr: {stderr}");

    first.kill().await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_second_bidirectional_stream_is_a_protocol_violation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let connector_key = root.join("connector.key");
    let key = SecretKey::generate();
    let client_id: EndpointId = key.public();
    write_key(&connector_key);

    let allowlist = root.join("allowlist");
    write_allowlist(&allowlist, &[client_id]);
    let agent = write_script(&root.join("agent.sh"), "exec cat");
    let config = write_config(
        &root.join("config.json"),
        &connector_key,
        &allowlist,
        &agent,
        json!({}),
    );

    let mut server = Server::start(&config).await;
    let mut client_config = ClientConfig::new(server.node_id, key);
    client_config.relay = RelaySetting::Disabled;
    client_config.addrs = vec![server.addr];
    let endpoint = build_endpoint(&client_config)
        .await
        .expect("build client endpoint");
    let conn = endpoint
        .connect(
            EndpointAddr::new(server.node_id).with_ip_addr(server.addr),
            ALPN,
        )
        .await
        .expect("connect");

    let (mut first, _first_recv) = conn.open_bi().await.expect("first bidi");
    first.write_all(b"x").await.expect("first write");
    match conn.open_bi().await {
        Ok((mut second, _recv)) => {
            let _ = second.write_all(b"y").await;
        }
        Err(_) => {}
    }

    let reason = tokio::time::timeout(Duration::from_secs(10), conn.closed())
        .await
        .expect("connector did not close the connection");
    match reason {
        ConnectionError::ApplicationClosed(close) => {
            assert_eq!(u64::from(close.error_code), 5, "{close}");
        }
        other => panic!("expected an application close, got {other}"),
    }
    endpoint.close().await;
    server.shutdown().await;
}
