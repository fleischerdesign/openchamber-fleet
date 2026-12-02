//! Controller-side helper: dial one node and bridge local stdio to the agent session.
//!
//! stdout is protocol bytes only. Agent stderr arrives on the connector→helper unidirectional
//! stream and is copied to the helper's stderr. Diagnostics for a failed helper are exactly one
//! line, printed by the binary.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use iroh::address_lookup::{DnsAddressLookup, PkarrResolver};
use iroh::endpoint::{Connection, ConnectionError, IdleTimeout, QuicTransportConfig, presets};
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};

use crate::config::RelaySetting;
use crate::{ALPN, CloseCode};

/// Forwarded agent stderr is capped on both sides of the connection.
const STDERR_FORWARD_LIMIT: usize = 64 * 1024;
/// Input characters kept from a peer-controlled diagnostic; escapes can expand them somewhat.
const DIAGNOSTIC_MESSAGE_LIMIT: usize = 2000;
/// 0 = no agent stderr forwarded, 1 = last byte is not a newline, 2 = last byte is a newline.
static STDERR_LAST: AtomicU8 = AtomicU8::new(0);

/// Whether the forwarded agent stderr ended in the middle of a line.
pub fn stderr_trailing_partial() -> bool {
    STDERR_LAST.load(Ordering::SeqCst) == 1
}

/// A diagnostic that is always one line: control characters and newlines are escaped, and a
/// peer-controlled message cannot forge a second `fleet-iroh: <slug>:` line.
pub fn sanitize_diagnostic(message: &str) -> String {
    let mut out = String::new();
    for (index, character) in message.chars().enumerate() {
        if index == DIAGNOSTIC_MESSAGE_LIMIT {
            out.push('…');
            break;
        }
        out.extend(character.escape_debug());
    }
    out
}

struct StderrSummary {
    #[allow(dead_code)] // read by the cap test
    forwarded: usize,
    #[allow(dead_code)]
    dropped: u64,
    last: Option<u8>,
}

/// Forward at most [`STDERR_FORWARD_LIMIT`] bytes, keep draining, and mark the truncation. The
/// controller must not trust the node to cap its own stderr.
async fn copy_stderr<R, W>(mut read: R, mut write: W) -> std::io::Result<StderrSummary>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut buffer = vec![0u8; 16 * 1024];
    let mut forwarded = 0usize;
    let mut dropped = 0u64;
    let mut last = None;
    let mut writable = true;
    loop {
        let read = match read.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => return Err(error),
        };
        let take = read.min(STDERR_FORWARD_LIMIT.saturating_sub(forwarded));
        if take > 0 && writable {
            match write.write_all(&buffer[..take]).await {
                Ok(()) => {
                    forwarded += take;
                    last = Some(buffer[take - 1]);
                }
                Err(_) => {
                    writable = false;
                    dropped += take as u64;
                }
            }
        } else {
            dropped += take as u64;
        }
        dropped += (read - take) as u64;
    }
    if dropped > 0 && writable {
        let prefix = if last.is_some() && last != Some(b'\n') {
            "\n"
        } else {
            ""
        };
        let marker = format!("{prefix}[fleet-iroh: dropped {dropped} bytes]\n");
        let _ = write.write_all(marker.as_bytes()).await;
    }
    let _ = write.flush().await;
    Ok(StderrSummary {
        forwarded,
        dropped,
        last,
    })
}

/// A helper failure, carrying the exit code and the slug printed before the message.
#[derive(Debug, Clone)]
pub struct HelperError {
    pub exit: u8,
    pub slug: &'static str,
    pub message: String,
}

impl HelperError {
    pub fn new(exit: u8, message: impl Into<String>) -> Self {
        HelperError {
            exit,
            slug: slug_for_exit(exit),
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(2, message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(3, message)
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(4, message)
    }

    pub fn lost(message: impl Into<String>) -> Self {
        Self::new(8, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(10, message)
    }
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.slug, self.message)
    }
}

impl std::error::Error for HelperError {}

pub type HelperResult<T> = Result<T, HelperError>;

pub fn slug_for_exit(exit: u8) -> &'static str {
    match exit {
        0 => "ok",
        2 => "usage",
        3 => "config",
        4 => "unreachable",
        5 => "denied",
        6 => "busy",
        7 => "agent-unavailable",
        8 => "lost",
        9 => "shutdown",
        _ => "internal",
    }
}

/// Everything `fleet-iroh connect` needs after the command line is parsed.
pub struct ClientConfig {
    pub node: EndpointId,
    pub key: SecretKey,
    pub relay: RelaySetting,
    pub addrs: Vec<SocketAddr>,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub keep_alive: Duration,
}

impl ClientConfig {
    pub fn new(node: EndpointId, key: SecretKey) -> Self {
        ClientConfig {
            node,
            key,
            relay: RelaySetting::N0,
            addrs: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            keep_alive: Duration::from_secs(15),
        }
    }

    fn endpoint_addr(&self) -> EndpointAddr {
        let mut address = EndpointAddr::new(self.node);
        for addr in &self.addrs {
            address = address.with_ip_addr(*addr);
        }
        if let RelaySetting::Custom(url) = &self.relay {
            address = address.with_relay_url(url.clone());
        }
        address
    }
}

/// Build the helper's endpoint. The helper dials only: n0 discovery resolves, a custom relay is
/// used as configured, and no address is ever published.
pub async fn build_endpoint(config: &ClientConfig) -> HelperResult<Endpoint> {
    build_endpoint_with_ca(config, None).await
}

async fn build_endpoint_with_ca(
    config: &ClientConfig,
    ca: Option<CaTlsConfig>,
) -> HelperResult<Endpoint> {
    let idle = IdleTimeout::try_from(config.idle_timeout)
        .map_err(|error| HelperError::internal(format!("invalid idle timeout: {error}")))?;
    let transport = QuicTransportConfig::builder()
        .max_idle_timeout(Some(idle))
        .keep_alive_interval(config.keep_alive)
        .build();

    let mut builder = match &config.relay {
        RelaySetting::N0 => Endpoint::builder(presets::Minimal)
            .relay_mode(iroh::endpoint::default_relay_mode())
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns()),
        RelaySetting::Custom(url) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::custom([url.clone()]))
            .clear_address_lookup(),
        RelaySetting::Disabled => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup(),
    };
    builder = builder
        .secret_key(config.key.clone())
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport);
    if let Some(ca) = ca {
        builder = builder.ca_tls_config(ca);
    }
    builder
        .bind()
        .await
        .map_err(|error| HelperError::internal(format!("bind endpoint: {error}")))
}

/// `fleet-iroh connect`: dial, bridge, and map the connector's close code to an exit status.
pub async fn run_connect(config: ClientConfig) -> HelperResult<()> {
    let endpoint = build_endpoint(&config).await?;
    let address = config.endpoint_addr();
    let connect_timeout = config.connect_timeout;

    let conn = match tokio::time::timeout(connect_timeout, endpoint.connect(address, ALPN)).await {
        Err(_) => {
            close_endpoint(&endpoint).await;
            return Err(HelperError::unreachable(format!(
                "no QUIC connection within {} ms",
                connect_timeout.as_millis()
            )));
        }
        Ok(Err(error)) => {
            close_endpoint(&endpoint).await;
            return Err(HelperError::unreachable(format!("connect failed: {error}")));
        }
        Ok(Ok(conn)) => conn,
    };

    let interrupted = Arc::new(AtomicBool::new(false));
    spawn_signal_watch(conn.clone(), interrupted.clone());
    let result = bridge(conn).await;
    close_endpoint(&endpoint).await;
    if interrupted.load(Ordering::SeqCst) {
        return Err(HelperError::new(9, "interrupted by signal"));
    }
    result
}

async fn close_endpoint(endpoint: &Endpoint) {
    let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.close()).await;
}

async fn bridge(conn: Connection) -> HelperResult<()> {
    let (send, recv) = match conn.open_bi().await {
        Ok(pair) => pair,
        Err(error) => {
            return Err(stream_failure(&conn, format!("open agent stream: {error}")).await);
        }
    };

    let stdin_task = tokio::spawn(async move {
        let mut send = send;
        let mut stdin = tokio::io::stdin();
        let result = tokio::io::copy(&mut stdin, &mut send).await;
        if result.is_ok() {
            let _ = send.finish();
        }
        result
    });

    let uni_conn = conn.clone();
    let mut stderr_task = tokio::spawn(async move {
        if let Ok(uni) = uni_conn.accept_uni().await {
            if let Ok(summary) = copy_stderr(uni, tokio::io::stderr()).await {
                STDERR_LAST.store(
                    match summary.last {
                        Some(b'\n') => 2,
                        Some(_) => 1,
                        None => 0,
                    },
                    Ordering::SeqCst,
                );
            }
        }
    });

    let mut recv = recv;
    let mut stdout_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        let result = tokio::io::copy(&mut recv, &mut stdout).await;
        let _ = tokio::io::AsyncWriteExt::flush(&mut stdout).await;
        result
    });

    // A close can arrive before the first controller byte opens the lazy bidi stream. Race the
    // close against stdout so a denied or busy session never waits on stdin.
    let mut early_close = None;
    let mut copy = tokio::select! {
        result = &mut stdout_task => Some(result),
        reason = conn.closed() => {
            early_close = Some(reason);
            None
        }
    };

    if let Some(reason) = early_close.as_ref() {
        if application_code(reason) == Some(0) {
            // A normal close may arrive just behind the final stdout bytes; let them drain.
            copy = match tokio::time::timeout(Duration::from_secs(2), &mut stdout_task).await {
                Ok(result) => Some(result),
                Err(_) => {
                    stdout_task.abort();
                    None
                }
            };
        } else {
            stdout_task.abort();
        }
    }

    // The helper read the last stdout byte, so it owns the end of the session. Drop the upload
    // side (dropping a SendStream finishes it) and give stderr a moment to drain.
    stdin_task.abort();
    let _ = stdin_task.await;
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut stderr_task).await;
    stderr_task.abort();

    let close = match early_close {
        Some(reason) => Some(reason),
        None => wait_close(&conn).await,
    };
    if let Some(reason) = close.as_ref() {
        if let Some(code) = application_code(reason) {
            if code != 0 || copy.is_none() {
                return application_result(code, reason);
            }
        }
    }

    match copy {
        Some(Ok(Ok(_))) => Ok(()),
        Some(Ok(Err(error))) => Err(HelperError::lost(format!("read agent stream: {error}"))),
        Some(Err(error)) => Err(HelperError::lost(format!("stdout task failed: {error}"))),
        None => match close.as_ref() {
            Some(reason) => Err(HelperError::lost(format!(
                "connection closed before stdout ended: {reason}"
            ))),
            None => Err(HelperError::lost("stdout ended without a clean close")),
        },
    }
}

/// Wait briefly for the connector's close. A clean stream EOF is valid even if the connection
/// close has not arrived yet.
async fn wait_close(conn: &Connection) -> Option<ConnectionError> {
    match tokio::time::timeout(Duration::from_millis(1500), conn.closed()).await {
        Ok(reason) => Some(reason),
        Err(_) => None,
    }
}

fn application_code(reason: &ConnectionError) -> Option<u64> {
    match reason {
        ConnectionError::ApplicationClosed(close) => Some(u64::from(close.error_code)),
        _ => None,
    }
}

fn close_from_code(code: u64) -> CloseCode {
    match code {
        0 => CloseCode::Ok,
        1 => CloseCode::Denied,
        2 => CloseCode::Busy,
        3 => CloseCode::AgentUnavailable,
        4 => CloseCode::Shutdown,
        5 => CloseCode::Protocol,
        6 => CloseCode::Revoked,
        _ => CloseCode::Internal,
    }
}

fn application_result(code: u64, reason: &ConnectionError) -> HelperResult<()> {
    let close = close_from_code(code);
    let exit = close.helper_exit();
    if exit == 0 {
        return Ok(());
    }
    let message = match reason {
        ConnectionError::ApplicationClosed(close) => {
            let text = String::from_utf8_lossy(&close.reason);
            if text.is_empty() {
                format!("connector closed the session with code {code}")
            } else {
                format!("connector closed the session: {text} (code {code})")
            }
        }
        other => format!("connector closed the session: {other}"),
    };
    Err(HelperError::new(exit, message))
}

async fn stream_failure(conn: &Connection, message: String) -> HelperError {
    match wait_close(conn).await {
        Some(reason) => match application_code(&reason) {
            Some(code) => application_result(code, &reason)
                .err()
                .unwrap_or_else(|| HelperError::lost(message.clone())),
            None => HelperError::lost(message),
        },
        None => HelperError::lost(message),
    }
}

fn spawn_signal_watch(conn: Connection, interrupted: Arc<AtomicBool>) {
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            return;
        };
        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            return;
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        interrupted.store(true, Ordering::SeqCst);
        conn.close(CloseCode::Shutdown.varint(), b"shutdown");
        // The bridge normally returns as soon as the connection closes; bound the wait and exit
        // with the shutdown status if it does not.
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::process::exit(i32::from(CloseCode::Shutdown.helper_exit()));
    });
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use iroh::{Endpoint, EndpointAddr};

    use super::*;

    fn loopback_preset(builder: iroh::endpoint::Builder) -> iroh::endpoint::Builder {
        builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .expect("valid loopback address")
            .clear_address_lookup()
            .relay_mode(RelayMode::Disabled)
    }

    /// In-process relay, not part of normal `cargo test`.
    #[tokio::test]
    #[ignore = "in-process iroh relay; run explicitly"]
    async fn custom_relay_endpoint_reaches_a_server() {
        let (relay_map, relay_url, _server) =
            iroh::test_utils::run_relay_server().await.expect("relay");
        let insecure = CaTlsConfig::insecure_skip_verify();

        let server = loopback_preset(Endpoint::builder(presets::Minimal))
            .relay_mode(RelayMode::Custom(relay_map.clone()))
            .ca_tls_config(insecure.clone())
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("server bind");

        let key = SecretKey::generate();
        let mut config = ClientConfig::new(server.id(), key);
        config.relay = RelaySetting::Custom(relay_url.clone());
        config.idle_timeout = Duration::from_secs(5);
        config.keep_alive = Duration::from_secs(1);
        let client = build_endpoint_with_ca(&config, Some(insecure))
            .await
            .expect("client bind");

        let server_id = server.id();
        let accept = tokio::spawn(async move {
            let incoming = server.accept().await.expect("incoming");
            let conn = incoming.accept().expect("accept").await.expect("conn");
            let (mut send, mut recv) = conn.accept_bi().await.expect("bidi");
            let data = recv.read_to_end(1024).await.expect("read");
            send.write_all(&data).await.expect("write");
            send.finish().expect("finish");
            let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
            conn.close(0u32.into(), b"ok");
            data
        });

        let address = EndpointAddr::new(server_id).with_relay_url(relay_url);
        let conn = tokio::time::timeout(Duration::from_secs(20), client.connect(address, ALPN))
            .await
            .expect("connect timeout")
            .expect("connect");
        let (mut send, mut recv) = conn.open_bi().await.expect("open");
        send.write_all(b"relay").await.expect("write");
        send.finish().expect("finish");
        let echoed = recv.read_to_end(1024).await.expect("read");
        assert_eq!(echoed, b"relay");
        assert_eq!(accept.await.expect("join"), b"relay");
        let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
    }

    #[tokio::test]
    async fn helper_stderr_is_capped_with_a_marker() {
        let (mut producer, stderr_input) = tokio::io::duplex(8 * 1024);
        let payload = vec![b'e'; 128 * 1024];
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            producer.write_all(&payload).await.unwrap();
            producer.shutdown().await.unwrap();
        });

        let (sink, mut sink_read) = tokio::io::duplex(256 * 1024);
        let collector = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let mut out = Vec::new();
            sink_read.read_to_end(&mut out).await.unwrap();
            out
        });

        let summary = super::copy_stderr(stderr_input, sink).await.unwrap();
        writer.await.unwrap();
        let out = collector.await.unwrap();

        assert_eq!(summary.forwarded, STDERR_FORWARD_LIMIT);
        assert_eq!(
            summary.dropped,
            (128 * 1024 - STDERR_FORWARD_LIMIT) as u64,
            "the helper must drain and count the rest"
        );
        assert_eq!(summary.last, Some(b'e'));
        assert!(out.starts_with(&vec![b'e'; STDERR_FORWARD_LIMIT]));
        let tail = String::from_utf8_lossy(&out[STDERR_FORWARD_LIMIT..]);
        assert!(
            tail.contains("[fleet-iroh: dropped 65536 bytes]"),
            "marker missing: {tail:?}"
        );
        assert_eq!(out.len(), STDERR_FORWARD_LIMIT + tail.len());
    }

    #[test]
    fn diagnostics_are_one_line_and_bounded() {
        let text = sanitize_diagnostic("boom\nfleet-iroh: denied: fake\u{1b}[31m");
        assert!(!text.contains('\n'));
        assert!(text.contains("\\n"), "{text}");
        assert!(text.contains("\\u{1b}"), "{text}");

        let long = sanitize_diagnostic(&"x".repeat(5000));
        assert!(long.ends_with('…'));
        assert!(long.chars().count() <= DIAGNOSTIC_MESSAGE_LIMIT + 1);
    }
}
