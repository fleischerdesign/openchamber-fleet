#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use fleet_transport::config::ConnectorConfig;
use fleet_transport::connector::{self, Control};
use iroh::{EndpointId, SecretKey};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub const TEST_TIMEOUT: Duration = Duration::from_secs(40);

pub fn agent_bin() -> Option<PathBuf> {
    std::env::var_os("FLEET_AGENT_BIN")
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

pub fn write_key(path: &Path) -> EndpointId {
    let key = SecretKey::generate();
    write_key_secret(path, &key);
    key.public()
}

pub fn write_key_secret(path: &Path, key: &SecretKey) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, key.to_bytes()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn write_allowlist(path: &Path, ids: &[EndpointId]) {
    let mut text = String::from("# test allowlist\n");
    for (index, id) in ids.iter().enumerate() {
        text.push_str(&format!("{id} controller-{index}\n"));
    }
    std::fs::write(path, text).unwrap();
}

pub fn write_script(path: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // The Nix sandbox has no /bin/sh; the transport check sets FLEET_TEST_SHELL to bash.
    let shell = std::env::var("FLEET_TEST_SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    std::fs::write(path, format!("#!{shell}\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_path_buf()
}

pub fn write_config(
    path: &Path,
    key: &Path,
    allowlist: &Path,
    agent: &Path,
    extra: Value,
) -> PathBuf {
    let mut config = json!({
        "version": 1,
        "key": key.to_string_lossy(),
        "allowlist": allowlist.to_string_lossy(),
        "agent": agent.to_string_lossy(),
        "relay": "disabled",
        "bind": "127.0.0.1:0",
        "limits": { "sessionsPerPeer": 16, "sessions": 64 },
        "idleTimeoutMs": 60000,
        "keepAliveMs": 15000,
        "shutdownGraceMs": 500,
        "revocationCheckMs": 30000,
    });
    if let (Some(base), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    path.to_path_buf()
}

/// An in-process connector bound to 127.0.0.1:0.
pub struct Server {
    pub node_id: EndpointId,
    pub addr: SocketAddr,
    pub control: Control,
    task: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Server {
    pub async fn start(config_path: &Path) -> Server {
        let config = ConnectorConfig::load(config_path).expect("load connector config");
        let bound = connector::bind(&config).await.expect("bind connector");
        let node_id = bound.node_id;
        let addr = *bound.sockets.first().expect("one bound socket");
        let control = Control::new();
        let task = tokio::spawn(connector::serve(bound, config, control.clone()));
        Server {
            node_id,
            addr,
            control,
            task: Some(task),
        }
    }

    pub async fn shutdown(&mut self) {
        self.control.shutdown();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.control.shutdown();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub struct ChildGuard(pub Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

pub struct Helper {
    pub child: ChildGuard,
    stdin: Option<ChildStdin>,
    pub stdout: BufReader<ChildStdout>,
    pub stderr: Option<tokio::process::ChildStderr>,
}

impl Helper {
    pub async fn spawn(node: EndpointId, key: &Path, addr: SocketAddr) -> Helper {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fleet-iroh"))
            .args([
                "connect",
                "--node",
                &node.to_string(),
                "--key",
                key.to_str().unwrap(),
                "--relay",
                "disabled",
                "--addr",
                &addr.to_string(),
                "--connect-timeout-ms",
                "10000",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn fleet-iroh");
        let stdin = child.stdin.take().expect("helper stdin");
        let stdout = BufReader::new(child.stdout.take().expect("helper stdout"));
        let stderr = child.stderr.take();
        Helper {
            child: ChildGuard(child),
            stdin: Some(stdin),
            stdout,
            stderr,
        }
    }

    pub fn stdin(&mut self) -> &mut ChildStdin {
        self.stdin.as_mut().expect("helper stdin")
    }

    /// Take the stdin handle. Dropping it closes the pipe and sends EOF to the helper.
    pub fn take_stdin(&mut self) -> ChildStdin {
        self.stdin.take().expect("helper stdin")
    }

    pub async fn wait_exit(&mut self) -> std::process::ExitStatus {
        tokio::time::timeout(TEST_TIMEOUT, self.child.0.wait())
            .await
            .expect("helper exit timed out")
            .expect("wait fleet-iroh")
    }

    pub async fn wait_code(&mut self) -> i32 {
        self.wait_exit().await.code().unwrap_or(-1)
    }

    pub async fn kill(&mut self) {
        let _ = self.child.0.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.0.wait()).await;
    }

    pub async fn read_stderr(&mut self) -> String {
        let Some(mut stderr) = self.stderr.take() else {
            return String::new();
        };
        let mut text = String::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut text),
        )
        .await;
        text
    }
}

pub fn control_frame(value: &Value) -> Vec<u8> {
    let payload = serde_json::to_vec(value).unwrap();
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    frame.push(1);
    frame.extend_from_slice(&payload);
    frame
}

pub async fn send_control(stdin: &mut ChildStdin, value: Value) {
    let frame = control_frame(&value);
    tokio::time::timeout(TEST_TIMEOUT, stdin.write_all(&frame))
        .await
        .expect("write control frame")
        .expect("write control frame");
    tokio::time::timeout(TEST_TIMEOUT, stdin.flush())
        .await
        .expect("flush control frame")
        .expect("flush control frame");
}

pub async fn read_control(stdout: &mut BufReader<ChildStdout>) -> Value {
    let length = tokio::time::timeout(TEST_TIMEOUT, stdout.read_u32())
        .await
        .expect("frame header timed out")
        .expect("read frame header");
    assert!(length >= 1, "empty frame");
    let mut payload = vec![0u8; length as usize];
    tokio::time::timeout(TEST_TIMEOUT, stdout.read_exact(&mut payload))
        .await
        .expect("frame body timed out")
        .expect("read frame body");
    assert_eq!(payload[0], 1, "expected a CONTROL frame");
    serde_json::from_slice(&payload[1..]).expect("control frame is JSON")
}

pub async fn initialize(helper: &mut Helper) -> Value {
    send_control(
        helper.stdin(),
        json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "session.initialize",
            "params": { "protocol": { "major": 1, "minor": 3 } }
        }),
    )
    .await;
    let response = read_control(&mut helper.stdout).await;
    assert!(response.get("result").is_some(), "{response}");
    response
}

pub async fn open_scratch(helper: &mut Helper, root: &Path) {
    send_control(
        helper.stdin(),
        json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "workspace.open",
            "params": {
                "workspaceId": "transport-test",
                "root": root.to_string_lossy(),
                "unmanaged": true
            }
        }),
    )
    .await;
    let response = read_control(&mut helper.stdout).await;
    assert!(response.get("result").is_some(), "{response}");
}

/// Start `sleep 300` in a scratch workspace and return its process-group id.
pub async fn start_sleep(helper: &mut Helper, root: &Path) -> i32 {
    initialize(helper).await;
    open_scratch(helper, root).await;
    send_control(
        helper.stdin(),
        json!({
            "jsonrpc": "2.0",
            "id": "3",
            "method": "exec.start",
            "params": { "workspaceId": "transport-test", "argv": ["sleep", "300"] }
        }),
    )
    .await;
    let started = read_control(&mut helper.stdout).await;
    assert!(started.get("result").is_some(), "{started}");
    let job_id = started["result"]["jobId"].as_str().expect("jobId");

    send_control(
        helper.stdin(),
        json!({
            "jsonrpc": "2.0",
            "id": "4",
            "method": "exec.status",
            "params": { "jobId": job_id }
        }),
    )
    .await;
    let status = read_control(&mut helper.stdout).await;
    status["result"]["pid"].as_i64().expect("exec.status pid") as i32
}

pub struct ConnectorProcess {
    pub child: ChildGuard,
    pub node_id: EndpointId,
    pub addr: SocketAddr,
    drain: Option<JoinHandle<()>>,
}

impl ConnectorProcess {
    pub async fn spawn(config_path: &Path) -> ConnectorProcess {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fleet-connector"))
            .args(["run", "--config", config_path.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn fleet-connector");
        let stdout = child.stdout.take().expect("connector stdout");
        let (sender, receiver) = oneshot::channel();
        let drain = tokio::spawn(async move {
            let mut sender = Some(sender);
            let mut lines = BufReader::new(stdout).lines();
            let mut node_id = None;
            let mut addr = None;
            let mut sent = false;
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(value) = line.strip_prefix("node id: ") {
                    node_id = value.parse::<EndpointId>().ok();
                }
                if let Some(value) = line.strip_prefix("listening on ") {
                    addr = value.parse::<SocketAddr>().ok();
                }
                if !sent && node_id.is_some() && addr.is_some() {
                    sent = true;
                    if let Some(sender) = sender.take() {
                        let _ = sender.send((node_id.expect("node"), addr.expect("addr")));
                    }
                }
            }
        });
        let (node_id, addr) = tokio::time::timeout(Duration::from_secs(20), receiver)
            .await
            .expect("connector did not print identity and socket in time")
            .expect("connector exited before printing its identity");
        ConnectorProcess {
            child: ChildGuard(child),
            node_id,
            addr,
            drain: Some(drain),
        }
    }

    pub async fn signal(&mut self, signal: i32) {
        let pid = self.child.0.id().expect("connector pid") as i32;
        unsafe {
            libc::kill(pid, signal);
        }
    }

    pub async fn wait_exit(&mut self) -> std::process::ExitStatus {
        tokio::time::timeout(Duration::from_secs(20), self.child.0.wait())
            .await
            .expect("connector exit timed out")
            .expect("wait connector")
    }

    pub async fn terminate(&mut self) {
        let _ = self.signal(libc::SIGTERM).await;
        let _ = tokio::time::timeout(Duration::from_secs(20), self.child.0.wait()).await;
    }

    pub async fn kill(&mut self) {
        let _ = self.signal(libc::SIGKILL).await;
        let _ = tokio::time::timeout(Duration::from_secs(20), self.child.0.wait()).await;
    }
}

impl Drop for ConnectorProcess {
    fn drop(&mut self) {
        let _ = self.child.0.start_kill();
        if let Some(drain) = self.drain.take() {
            drain.abort();
        }
    }
}

pub fn group_gone(pid: i32) -> bool {
    if pid <= 0 {
        return true;
    }
    let result = unsafe { libc::kill(-pid, 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub async fn wait_group_gone(pid: i32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if group_gone(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("process group {pid} still exists after 10s");
}

pub async fn wait_for_path(path: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{} was not created within 10s", path.display());
}
