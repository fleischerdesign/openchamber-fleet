//! Node-side connector service.
//!
//! One QUIC connection carries one agent session: a bidirectional stream for the agent's stdin and
//! stdout, and one connector→helper unidirectional stream for the agent's stderr. Admission,
//! limits, revocation and process teardown live here; the agent stays a stdio process.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use iroh::endpoint::{Connection, Incoming, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointId, RelayMode};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::allowlist::Allowlist;
use crate::config::{ConnectorConfig, RelaySetting, check_agent_executable};
use crate::key;
use crate::{ALPN, CloseCode};

/// Fixed limit for forwarded agent stderr.
const STDERR_FORWARD_LIMIT: usize = 64 * 1024;
/// Space kept inside the limit for the truncation marker, so the controller's own cap (also
/// 64 KiB) forwards the marker instead of dropping it.
const STDERR_MARKER_RESERVE: usize = 128;
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);
const CHILD_TERM_GRACE: Duration = Duration::from_secs(2);
const CHILD_KILL_GRACE: Duration = Duration::from_secs(2);
const CLOSE_DELIVERY_GRACE: Duration = Duration::from_millis(500);
const STREAM_DELIVERY_GRACE: Duration = Duration::from_secs(5);

/// A bound connector endpoint plus the sockets it prints at startup.
pub struct BoundConnector {
    pub endpoint: Endpoint,
    pub node_id: EndpointId,
    pub sockets: Vec<std::net::SocketAddr>,
}

/// Shutdown and revalidation triggers shared by the signal handler, the service and tests.
#[derive(Clone)]
pub struct Control {
    shutdown: Arc<watch::Sender<bool>>,
    revalidate: Arc<Notify>,
}

impl Control {
    pub fn new() -> Self {
        let (shutdown, _receiver) = watch::channel(false);
        Control {
            shutdown: Arc::new(shutdown),
            revalidate: Arc::new(Notify::new()),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Ask the service to stop accepting and tear down live sessions.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Ask for an immediate allowlist revalidation, as SIGHUP does.
    pub fn revalidate(&self) {
        self.revalidate.notify_one();
    }

    pub fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    fn revalidate_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.revalidate.notified()
    }
}

impl Default for Control {
    fn default() -> Self {
        Control::new()
    }
}

/// Validate everything `run` needs, without binding a socket or spawning anything.
pub fn check(config: &ConnectorConfig) -> Result<EndpointId> {
    let key = key::load_existing_strict(&config.key)?;
    Allowlist::load(&config.allowlist)?;
    check_agent_executable(&config.agent)?;
    Ok(key.public())
}

/// Load the key and bind the QUIC endpoint. No accept loop runs yet.
pub async fn bind(config: &ConnectorConfig) -> Result<BoundConnector> {
    let key = key::load_or_create(&config.key)?;
    let endpoint = build_endpoint(config, key).await?;
    let sockets = endpoint.bound_sockets();
    Ok(BoundConnector {
        node_id: endpoint.id(),
        endpoint,
        sockets,
    })
}

/// `fleet-connector run`: print identity and sockets, then serve until a signal stops us.
pub async fn run(config: ConnectorConfig) -> Result<()> {
    let bound = bind(&config).await?;
    println!("node id: {}", bound.node_id);
    for socket in &bound.sockets {
        println!("listening on {socket}");
    }
    use std::io::Write as _;
    std::io::stdout().flush().context("flush startup lines")?;

    if matches!(&config.relay, RelaySetting::N0) {
        // Registration is not a precondition for accepting a direct connection, so do not hold
        // the accept loop behind it. A failed or slow relay registration is logged, not fatal.
        let endpoint = bound.endpoint.clone();
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(10), endpoint.online())
                .await
                .is_err()
            {
                eprintln!(
                    "fleet-connector: n0 relay registration did not complete within 10s; continuing"
                );
            }
        });
    }

    let control = Control::new();
    spawn_signal_task(control.clone())?;
    serve(bound, config, control).await
}

/// Serve an already bound connector. Returns after live sessions have drained and the endpoint is
/// closed. Tests drive this directly with [`Control`].
pub async fn serve(bound: BoundConnector, config: ConnectorConfig, control: Control) -> Result<()> {
    let BoundConnector {
        endpoint,
        node_id: _,
        sockets: _,
    } = bound;
    let config = Arc::new(config);
    let drain_timeout = config.shutdown_grace() + Duration::from_secs(13);
    let limits = Arc::new(Mutex::new(LimitState::default()));
    let registry = Arc::new(Mutex::new(Registry::default()));
    let mut shutdown_rx = control.subscribe();
    if *shutdown_rx.borrow() {
        endpoint.close().await;
        return Ok(());
    }

    let revoker = spawn_revoker(config.clone(), registry.clone(), control.clone());
    let context = SessionContext {
        config,
        limits,
        registry,
        control: control.clone(),
    };

    let mut sessions = JoinSet::new();
    loop {
        // A finished task keeps its allocation until it is joined. Denied handshakes and
        // short-lived sessions are cheap to create, so reap them on every iteration instead of
        // letting the set grow for the lifetime of the service.
        while sessions.try_join_next().is_some() {}
        tokio::select! {
            _ = shutdown_rx.wait_for(|value| *value) => break,
            incoming = endpoint.accept() => {
                match incoming {
                    Some(incoming) => {
                        let context = context.clone();
                        sessions.spawn(async move {
                            handle_incoming(incoming, context).await;
                        });
                    }
                    None => break,
                }
            }
        }
    }

    control.shutdown();
    let drain = async { while sessions.join_next().await.is_some() {} };
    if tokio::time::timeout(drain_timeout, drain).await.is_err() {
        sessions.abort_all();
        while sessions.join_next().await.is_some() {}
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), revoker).await;
    endpoint.close().await;
    Ok(())
}

async fn build_endpoint(config: &ConnectorConfig, secret_key: iroh::SecretKey) -> Result<Endpoint> {
    let idle = iroh::endpoint::IdleTimeout::try_from(config.idle_timeout())
        .context("idleTimeoutMs is out of range")?;
    let transport = QuicTransportConfig::builder()
        .max_idle_timeout(Some(idle))
        .keep_alive_interval(config.keep_alive())
        .build();

    let builder = match &config.relay {
        RelaySetting::N0 => Endpoint::builder(presets::N0),
        RelaySetting::Custom(url) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::custom([url.clone()]))
            .clear_address_lookup(),
        RelaySetting::Disabled => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup(),
    };

    // A single configured bind, not the default wildcard pair: `listening on` prints exactly the
    // sockets the operator configured.
    let builder = builder
        .clear_ip_transports()
        .bind_addr(config.bind)
        .context("bind address is invalid")?
        .secret_key(secret_key)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport);

    // The TLS layer offers a 0-RTT allowance, so a resuming client can send early data. The
    // helper never opts into `into_0rtt`, and a 0-RTT stream is refused below before any spawn.
    builder.bind().await.context("bind iroh endpoint")
}

fn spawn_signal_task(control: Control) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut hangup = signal(SignalKind::hangup()).context("install SIGHUP handler")?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = terminate.recv() => {
                    eprintln!("fleet-connector: shutting down");
                    control.shutdown();
                    break;
                }
                _ = interrupt.recv() => {
                    control.shutdown();
                    break;
                }
                _ = hangup.recv() => {
                    control.revalidate();
                }
            }
        }
    });
    Ok(())
}

fn spawn_revoker(
    config: Arc<ConnectorConfig>,
    registry: Arc<Mutex<Registry>>,
    control: Control,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let path = config.allowlist.clone();
        let mut interval = tokio::time::interval(config.revocation_check());
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut shutdown_rx = control.subscribe();
        if *shutdown_rx.borrow() {
            return;
        }
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = control.revalidate_notified() => {}
                _ = shutdown_rx.wait_for(|value| *value) => break,
            }
            let allowlist = match Allowlist::load(&path) {
                Ok(allowlist) => allowlist,
                Err(error) => {
                    eprintln!("fleet-connector: allowlist denied all: {error:#}");
                    Allowlist::default()
                }
            };
            let entries: Vec<(EndpointId, watch::Sender<bool>)> = {
                let registry = registry.lock().expect("registry poisoned");
                registry
                    .sessions
                    .values()
                    .map(|entry| (entry.peer, entry.allow.clone()))
                    .collect()
            };
            for (peer, allow) in entries {
                let _ = allow.send(allowlist.contains(&peer));
            }
        }
    })
}

#[derive(Clone)]
struct SessionContext {
    config: Arc<ConnectorConfig>,
    limits: Arc<Mutex<LimitState>>,
    registry: Arc<Mutex<Registry>>,
    control: Control,
}

impl SessionContext {
    fn admit(&self, peer: EndpointId) -> Option<AdmissionGuard> {
        let mut state = self.limits.lock().expect("limits poisoned");
        let per_peer = state.per_peer.get(&peer).copied().unwrap_or(0);
        if per_peer >= self.config.limits.sessions_per_peer {
            return None;
        }
        if state.total >= self.config.limits.sessions {
            return None;
        }
        state.total += 1;
        *state.per_peer.entry(peer).or_insert(0) += 1;
        Some(AdmissionGuard {
            limits: self.limits.clone(),
            peer,
        })
    }

    fn register(&self, peer: EndpointId, allow: watch::Sender<bool>) -> RegistryGuard {
        let mut registry = self.registry.lock().expect("registry poisoned");
        let id = registry.next;
        registry.next += 1;
        registry.sessions.insert(id, RegistryEntry { peer, allow });
        RegistryGuard {
            registry: self.registry.clone(),
            id,
        }
    }
}

#[derive(Default)]
struct LimitState {
    total: usize,
    per_peer: HashMap<EndpointId, usize>,
}

struct AdmissionGuard {
    limits: Arc<Mutex<LimitState>>,
    peer: EndpointId,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        let mut state = self.limits.lock().expect("limits poisoned");
        state.total = state.total.saturating_sub(1);
        if let Some(count) = state.per_peer.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.per_peer.remove(&self.peer);
            }
        }
    }
}

#[derive(Default)]
struct Registry {
    next: u64,
    sessions: HashMap<u64, RegistryEntry>,
}

struct RegistryEntry {
    peer: EndpointId,
    allow: watch::Sender<bool>,
}

struct RegistryGuard {
    registry: Arc<Mutex<Registry>>,
    id: u64,
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        let mut registry = self.registry.lock().expect("registry poisoned");
        registry.sessions.remove(&self.id);
    }
}

enum FirstStream {
    Bi(SendStream, RecvStream),
    Revoked,
    Shutdown,
    Protocol,
    Closed,
    Error(String),
}

async fn handle_incoming(incoming: Incoming, context: SessionContext) {
    let accepting = match incoming.accept() {
        Ok(accepting) => accepting,
        Err(error) => {
            eprintln!("fleet-connector: connection handshake failed: {error}");
            return;
        }
    };
    let conn = match accepting.await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("fleet-connector: connection handshake failed: {error}");
            return;
        }
    };
    let peer = conn.remote_id();

    if conn.alpn() != ALPN {
        close_and_wait(&conn, CloseCode::Protocol, "unexpected ALPN").await;
        return;
    }

    let allowlist = load_allowlist(&context.config.allowlist, peer);
    if !allowlist.contains(&peer) {
        close_and_wait(&conn, CloseCode::Denied, "peer is not allowlisted").await;
        return;
    }

    let Some(_admission) = context.admit(peer) else {
        close_and_wait(&conn, CloseCode::Busy, "session limit reached").await;
        return;
    };

    let (allow_tx, mut allow_rx) = watch::channel(true);
    let _registry = context.register(peer, allow_tx);

    // Re-read after registering. A SIGHUP revalidation that runs between the first load and the
    // registration would otherwise miss this session until the next periodic check.
    if !load_allowlist(&context.config.allowlist, peer).contains(&peer) {
        close_and_wait(&conn, CloseCode::Denied, "peer is not allowlisted").await;
        return;
    }
    let mut shutdown_rx = context.control.subscribe();

    let first = loop {
        tokio::select! {
            result = conn.accept_bi() => {
                match result {
                    Ok((send, recv)) => break FirstStream::Bi(send, recv),
                    Err(error) => break FirstStream::Error(error.to_string()),
                }
            }
            _ = allow_rx.wait_for(|value| !*value) => break FirstStream::Revoked,
            _ = shutdown_rx.wait_for(|value| *value) => break FirstStream::Shutdown,
            result = conn.accept_uni() => break match result {
                Ok(_) => FirstStream::Protocol,
                Err(_) => FirstStream::Closed,
            },
            _ = conn.closed() => break FirstStream::Closed,
        }
    };

    let (send, recv) = match first {
        FirstStream::Bi(send, recv) => (send, recv),
        FirstStream::Revoked => {
            close_and_wait(&conn, CloseCode::Revoked, "peer is no longer allowlisted").await;
            return;
        }
        FirstStream::Shutdown => {
            close_and_wait(&conn, CloseCode::Shutdown, "connector is stopping").await;
            return;
        }
        FirstStream::Protocol => {
            close_and_wait(&conn, CloseCode::Protocol, "peer opened an extra stream").await;
            return;
        }
        FirstStream::Error(error) => {
            eprintln!("fleet-connector: agent stream from {peer} failed: {error}");
            return;
        }
        FirstStream::Closed => return,
    };

    // The normal handshake is 1-RTT; a 0-RTT stream can only arrive through the opt-in API this
    // transport never calls. Refuse one anyway rather than serving it unvalidated.
    if recv.is_0rtt() {
        close_and_wait(&conn, CloseCode::Protocol, "0-RTT is not supported").await;
        return;
    }

    let uni = match conn.open_uni().await {
        Ok(uni) => uni,
        Err(error) => {
            eprintln!("fleet-connector: open stderr stream for {peer}: {error}");
            close_and_wait(&conn, CloseCode::Internal, "could not open stderr stream").await;
            return;
        }
    };

    let child = match spawn_agent(&context.config) {
        Ok(child) => child,
        Err(error) => {
            eprintln!("fleet-connector: agent could not be started: {error:#}");
            close_and_wait(
                &conn,
                CloseCode::AgentUnavailable,
                "agent could not be started",
            )
            .await;
            return;
        }
    };

    let _ = supervise(
        conn,
        send,
        recv,
        uni,
        child,
        context.config.shutdown_grace(),
        allow_rx,
        shutdown_rx,
    )
    .await;
}

fn load_allowlist(path: &Path, peer: EndpointId) -> Allowlist {
    match Allowlist::load(path) {
        Ok(allowlist) => allowlist,
        Err(error) => {
            eprintln!("fleet-connector: allowlist denied all for {peer}: {error:#}");
            Allowlist::default()
        }
    }
}

fn spawn_agent(config: &ConnectorConfig) -> Result<Child> {
    let mut command = Command::new(&config.agent);
    command.arg("stdio");
    command.env_clear();
    for name in ["HOME", "PATH", "LANG"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in &config.agent_env {
        command.env(name, value);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so a teardown can signal the agent without touching the connector.
    command.process_group(0);
    command.kill_on_drop(true);
    command.spawn().context("spawn agent")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    Running,
    PeerEof,
    ChildExited,
    Revoked,
    Shutdown,
    Protocol,
    Lost,
}

async fn supervise(
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    uni: SendStream,
    mut child: Child,
    grace: Duration,
    mut allow_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Option<CloseCode> {
    let pid = child.id().map(|pid| pid as i32);
    let stdin = child.stdin.take().expect("agent stdin is piped");
    let stdout = child.stdout.take().expect("agent stdout is piped");
    let stderr = child.stderr.take().expect("agent stderr is piped");

    let mut stdin_task = Some(tokio::spawn(async move {
        let mut stdin = stdin;
        let mut recv = recv;
        let result = tokio::io::copy(&mut recv, &mut stdin).await;
        drop(stdin);
        result
    }));
    let mut stdout_task = tokio::spawn(async move {
        let mut stdout = stdout;
        let mut send = send;
        let result = tokio::io::copy(&mut stdout, &mut send).await;
        let _ = send.finish();
        let _ = tokio::time::timeout(STREAM_DELIVERY_GRACE, send.stopped()).await;
        result
    });
    let mut stderr_task = tokio::spawn(async move {
        forward_stderr(stderr, uni).await;
    });

    let monitor_conn = conn.clone();
    let mut monitor_task = tokio::spawn(async move {
        tokio::select! {
            result = monitor_conn.accept_bi() => result.is_ok(),
            result = monitor_conn.accept_uni() => result.is_ok(),
        }
    });

    let mut closed = Box::pin(conn.closed());
    let mut end = SessionEnd::Running;
    let mut stdin_done = false;
    let mut grace_deadline: Option<Instant> = None;
    let mut term_sent = false;
    let mut term_deadline: Option<Instant> = None;
    let mut kill_sent = false;
    let mut give_up: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = tokio::time::sleep(CHILD_POLL_INTERVAL) => {}
            result = async { stdin_task.as_mut().expect("guarded").await }, if stdin_task.is_some() => {
                stdin_task = None;
                stdin_done = true;
                let _ = result;
                if end == SessionEnd::Running {
                    end = SessionEnd::PeerEof;
                }
            }
            extra = &mut monitor_task, if end == SessionEnd::Running => {
                end = if extra.unwrap_or(false) {
                    SessionEnd::Protocol
                } else {
                    SessionEnd::Lost
                };
            }
            _ = allow_rx.wait_for(|value| !*value), if end == SessionEnd::Running => {
                end = SessionEnd::Revoked;
            }
            _ = shutdown_rx.wait_for(|value| *value), if end == SessionEnd::Running => {
                end = SessionEnd::Shutdown;
            }
            _ = &mut closed, if end == SessionEnd::Running => {
                end = SessionEnd::Lost;
            }
        }

        if end != SessionEnd::Running && grace_deadline.is_none() {
            // Close the agent's stdin before any signal. Aborting the pump drops the handle.
            if let Some(task) = stdin_task.take() {
                task.abort();
                let _ = task.await;
                stdin_done = true;
            }
            grace_deadline = Some(Instant::now() + grace);
        }

        match child.try_wait() {
            Ok(Some(_)) => {
                if end == SessionEnd::Running {
                    end = SessionEnd::ChildExited;
                }
                break;
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("fleet-connector: wait for agent failed: {error}");
                if end == SessionEnd::Running {
                    end = SessionEnd::Lost;
                }
                break;
            }
        }

        let now = Instant::now();
        if let Some(deadline) = grace_deadline {
            if !term_sent && now >= deadline {
                if let Some(pid) = pid {
                    unsafe {
                        libc::kill(-pid, libc::SIGTERM);
                    }
                }
                term_sent = true;
                term_deadline = Some(now + CHILD_TERM_GRACE);
            } else if term_sent && !kill_sent {
                if let Some(deadline) = term_deadline {
                    if now >= deadline {
                        if let Some(pid) = pid {
                            unsafe {
                                libc::kill(-pid, libc::SIGKILL);
                            }
                        }
                        kill_sent = true;
                        give_up = Some(now + CHILD_KILL_GRACE);
                    }
                }
            } else if kill_sent {
                if let Some(deadline) = give_up {
                    if now >= deadline {
                        break;
                    }
                }
            }
        }
    }

    if let Some(task) = stdin_task.take() {
        task.abort();
        let _ = task.await;
    }
    let _ = stdin_done;

    let close = match end {
        SessionEnd::Lost => None,
        SessionEnd::Running | SessionEnd::ChildExited | SessionEnd::PeerEof => Some(CloseCode::Ok),
        SessionEnd::Protocol => Some(CloseCode::Protocol),
        SessionEnd::Revoked => Some(CloseCode::Revoked),
        SessionEnd::Shutdown => Some(CloseCode::Shutdown),
    };

    // A revoked, stopping or misbehaving peer must not keep receiving agent output, and the helper
    // must see the close code instead of a clean EOF after a slow drain.
    if let Some(code) = close {
        if code != CloseCode::Ok {
            conn.close(code.varint(), &[]);
            let _ = tokio::time::timeout(CLOSE_DELIVERY_GRACE, conn.closed()).await;
            stdout_task.abort();
            stderr_task.abort();
            monitor_task.abort();
            return Some(code);
        }
    }

    if tokio::time::timeout(Duration::from_secs(6), &mut stdout_task)
        .await
        .is_err()
    {
        stdout_task.abort();
    }
    if tokio::time::timeout(Duration::from_secs(2), &mut stderr_task)
        .await
        .is_err()
    {
        stderr_task.abort();
    }
    monitor_task.abort();

    if let Some(code) = close {
        conn.close(code.varint(), &[]);
        let _ = tokio::time::timeout(CLOSE_DELIVERY_GRACE, conn.closed()).await;
    }
    close
}

async fn forward_stderr(mut stderr: tokio::process::ChildStderr, mut send: SendStream) {
    use tokio::io::AsyncReadExt as _;

    let mut buffer = vec![0u8; 16 * 1024];
    let mut forwarded = 0usize;
    let mut dropped = 0u64;
    let mut writable = true;
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                if !writable {
                    dropped += read as u64;
                    continue;
                }
                let remaining =
                    (STDERR_FORWARD_LIMIT - STDERR_MARKER_RESERVE).saturating_sub(forwarded);
                let take = read.min(remaining);
                if take > 0 {
                    match send.write_all(&buffer[..take]).await {
                        Ok(()) => forwarded += take,
                        Err(_) => {
                            writable = false;
                            dropped += take as u64;
                        }
                    }
                }
                dropped += (read - take) as u64;
            }
            Err(_) => break,
        }
    }
    if writable && dropped > 0 {
        let marker = format!("[fleet-connector: dropped {dropped} bytes]\n");
        let _ = send.write_all(marker.as_bytes()).await;
    }
    let _ = send.finish();
    let _ = tokio::time::timeout(STREAM_DELIVERY_GRACE, send.stopped()).await;
}

async fn close_and_wait(conn: &Connection, code: CloseCode, reason: &str) {
    conn.close(code.varint(), reason.as_bytes());
    let _ = tokio::time::timeout(CLOSE_DELIVERY_GRACE, conn.closed()).await;
}
