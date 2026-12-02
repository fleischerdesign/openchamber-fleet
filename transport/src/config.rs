//! Connector configuration (version 1).
//!
//! The file is strict on purpose: unknown keys, relative paths and out-of-range limits are
//! configuration errors, never silently ignored.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use iroh::RelayUrl;
use serde::{Deserialize, Deserializer};

/// Default `sessionsPerPeer` and the contract's maximum.
pub const DEFAULT_SESSIONS_PER_PEER: usize = 16;
pub const MAX_SESSIONS_PER_PEER: usize = 16;
/// Default global session limit and the contract's maximum.
pub const DEFAULT_SESSIONS: usize = 64;
pub const MAX_SESSIONS: usize = 64;

pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_KEEP_ALIVE_MS: u64 = 15_000;
pub const DEFAULT_SHUTDOWN_GRACE_MS: u64 = 5_000;
pub const DEFAULT_REVOCATION_CHECK_MS: u64 = 30_000;

/// Relay and discovery selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaySetting {
    /// n0 relay and n0 discovery. The connector publishes; the helper resolves only.
    N0,
    /// No relay and no address lookup; direct `--addr` only.
    Disabled,
    /// A custom relay URL; no publishing.
    Custom(RelayUrl),
}

impl Default for RelaySetting {
    fn default() -> Self {
        RelaySetting::N0
    }
}

impl RelaySetting {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "n0" => Ok(RelaySetting::N0),
            "disabled" => Ok(RelaySetting::Disabled),
            value if value.starts_with("http://") || value.starts_with("https://") => value
                .parse::<RelayUrl>()
                .map(RelaySetting::Custom)
                .map_err(|error| format!("invalid relay URL {value:?}: {error}")),
            other => Err(format!(
                "relay must be \"n0\", \"disabled\" or an http(s) URL, got {other:?}"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for RelaySetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        RelaySetting::parse(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default = "default_sessions_per_peer", rename = "sessionsPerPeer")]
    pub sessions_per_peer: usize,
    #[serde(default = "default_sessions")]
    pub sessions: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            sessions_per_peer: DEFAULT_SESSIONS_PER_PEER,
            sessions: DEFAULT_SESSIONS,
        }
    }
}

const fn default_sessions_per_peer() -> usize {
    DEFAULT_SESSIONS_PER_PEER
}

const fn default_sessions() -> usize {
    DEFAULT_SESSIONS
}

const fn default_bind() -> SocketAddr {
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
}

const fn default_idle_timeout_ms() -> u64 {
    DEFAULT_IDLE_TIMEOUT_MS
}

const fn default_keep_alive_ms() -> u64 {
    DEFAULT_KEEP_ALIVE_MS
}

const fn default_shutdown_grace_ms() -> u64 {
    DEFAULT_SHUTDOWN_GRACE_MS
}

const fn default_revocation_check_ms() -> u64 {
    DEFAULT_REVOCATION_CHECK_MS
}

/// Node-side connector configuration. Paths must be absolute.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorConfig {
    pub version: u32,
    #[serde(deserialize_with = "absolute_path")]
    pub key: PathBuf,
    #[serde(deserialize_with = "absolute_path")]
    pub allowlist: PathBuf,
    #[serde(deserialize_with = "absolute_path")]
    pub agent: PathBuf,
    #[serde(default, rename = "agentEnv")]
    pub agent_env: BTreeMap<String, String>,
    #[serde(default)]
    pub relay: RelaySetting,
    #[serde(
        default = "default_bind",
        deserialize_with = "socket_addr",
        rename = "bind"
    )]
    pub bind: SocketAddr,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default = "default_idle_timeout_ms", rename = "idleTimeoutMs")]
    pub idle_timeout_ms: u64,
    #[serde(default = "default_keep_alive_ms", rename = "keepAliveMs")]
    pub keep_alive_ms: u64,
    #[serde(default = "default_shutdown_grace_ms", rename = "shutdownGraceMs")]
    pub shutdown_grace_ms: u64,
    #[serde(default = "default_revocation_check_ms", rename = "revocationCheckMs")]
    pub revocation_check_ms: u64,
}

impl ConnectorConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let data = crate::trust::read_trusted_file(path, "connector config", 1024 * 1024)?;
        let config: ConnectorConfig = serde_json::from_slice(&data)
            .with_context(|| format!("parse connector config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!(
                "connector config version {} is not supported (expected 1)",
                self.version
            );
        }
        for (name, path) in [
            ("key", &self.key),
            ("allowlist", &self.allowlist),
            ("agent", &self.agent),
        ] {
            if !path.is_absolute() {
                bail!("connector config {name} must be an absolute path");
            }
        }
        for (name, value) in &self.agent_env {
            if name.is_empty() || name.contains('=') || name.contains('\0') {
                bail!("agentEnv key {name:?} must be non-empty and contain no '=' or NUL");
            }
            if value.contains('\0') {
                bail!("agentEnv value for {name:?} contains NUL");
            }
        }
        if self.shutdown_grace_ms > 60_000 {
            bail!("shutdownGraceMs must be at most 60000");
        }
        if !(1..=MAX_SESSIONS_PER_PEER).contains(&self.limits.sessions_per_peer) {
            bail!(
                "limits.sessionsPerPeer must be between 1 and {MAX_SESSIONS_PER_PEER}, got {}",
                self.limits.sessions_per_peer
            );
        }
        if !(1..=MAX_SESSIONS).contains(&self.limits.sessions) {
            bail!(
                "limits.sessions must be between 1 and {MAX_SESSIONS}, got {}",
                self.limits.sessions
            );
        }
        if self.idle_timeout_ms == 0 {
            bail!("idleTimeoutMs must be greater than zero");
        }
        if self.keep_alive_ms == 0 {
            bail!("keepAliveMs must be greater than zero");
        }
        if self.revocation_check_ms == 0 {
            bail!("revocationCheckMs must be greater than zero");
        }
        Ok(())
    }

    pub fn idle_timeout(&self) -> Duration {
        Duration::from_millis(self.idle_timeout_ms)
    }

    pub fn keep_alive(&self) -> Duration {
        Duration::from_millis(self.keep_alive_ms)
    }

    pub fn shutdown_grace(&self) -> Duration {
        Duration::from_millis(self.shutdown_grace_ms)
    }

    pub fn revocation_check(&self) -> Duration {
        Duration::from_millis(self.revocation_check_ms)
    }
}

/// A node-side `check` verifies that `run` could spawn the agent at all: a trusted regular file
/// with an execute bit.
pub fn check_agent_executable(path: &Path) -> Result<()> {
    crate::trust::require_trusted_executable(path)
}

fn absolute_path<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(serde::de::Error::custom(format!(
            "path {:?} must be absolute",
            path
        )));
    }
    Ok(path)
}

fn socket_addr<'de, D>(deserializer: D) -> Result<SocketAddr, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    SocketAddr::from_str(&value).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "key": "/tmp/connector.key",
            "allowlist": "/tmp/allowlist",
            "agent": "/tmp/fleet-agent"
        })
    }

    fn parse(value: serde_json::Value) -> Result<ConnectorConfig> {
        let config: ConnectorConfig = serde_json::from_value(value)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn defaults_match_the_contract() {
        let config = parse(minimal()).unwrap();
        assert_eq!(config.relay, RelaySetting::N0);
        assert_eq!(config.bind, "0.0.0.0:0".parse().unwrap());
        assert_eq!(config.limits.sessions_per_peer, 16);
        assert_eq!(config.limits.sessions, 64);
        assert_eq!(config.idle_timeout_ms, 60_000);
        assert_eq!(config.keep_alive_ms, 15_000);
        assert_eq!(config.shutdown_grace_ms, 5_000);
        assert_eq!(config.revocation_check_ms, 30_000);
        assert!(config.agent_env.is_empty());
    }

    #[test]
    fn explicit_values_round_trip() {
        let mut value = minimal();
        value["relay"] = serde_json::json!("disabled");
        value["bind"] = serde_json::json!("127.0.0.1:0");
        value["limits"] = serde_json::json!({"sessionsPerPeer": 1, "sessions": 2});
        value["agentEnv"] = serde_json::json!({"FLEET_AGENT_STATE_DIR": "/tmp/state"});
        let config = parse(value).unwrap();
        assert_eq!(config.relay, RelaySetting::Disabled);
        assert_eq!(config.bind, "127.0.0.1:0".parse().unwrap());
        assert_eq!(config.limits.sessions_per_peer, 1);
        assert_eq!(config.limits.sessions, 2);
        assert_eq!(
            config.agent_env.get("FLEET_AGENT_STATE_DIR").unwrap(),
            "/tmp/state"
        );
    }

    #[test]
    fn unknown_keys_are_rejected_at_every_level() {
        let mut value = minimal();
        value["unknown"] = serde_json::json!(true);
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["limits"] = serde_json::json!({"sessions": 2, "extra": 1});
        assert!(parse(value).is_err());
    }

    #[test]
    fn relative_paths_are_rejected() {
        let mut value = minimal();
        value["key"] = serde_json::json!("connector.key");
        assert!(parse(value).is_err());
    }

    #[test]
    fn version_must_be_one() {
        let mut value = minimal();
        value["version"] = serde_json::json!(2);
        assert!(parse(value).is_err());
    }

    #[test]
    fn limits_must_fit_the_contract() {
        let mut value = minimal();
        value["limits"] = serde_json::json!({"sessionsPerPeer": 17});
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["limits"] = serde_json::json!({"sessions": 65});
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["limits"] = serde_json::json!({"sessionsPerPeer": 0});
        assert!(parse(value).is_err());
    }

    #[test]
    fn relay_forms() {
        assert_eq!(RelaySetting::parse("n0").unwrap(), RelaySetting::N0);
        assert_eq!(
            RelaySetting::parse("disabled").unwrap(),
            RelaySetting::Disabled
        );
        assert!(matches!(
            RelaySetting::parse("https://relay.example/").unwrap(),
            RelaySetting::Custom(_)
        ));
        assert!(RelaySetting::parse("staging").is_err());
        assert!(RelaySetting::parse("relay.example").is_err());
    }

    #[test]
    fn bind_must_be_a_socket_address() {
        let mut value = minimal();
        value["bind"] = serde_json::json!("0.0.0.0");
        assert!(parse(value).is_err());
    }

    #[test]
    fn agent_env_names_and_values_are_validated() {
        let mut value = minimal();
        value["agentEnv"] = serde_json::json!({"A=B": "x"});
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["agentEnv"] = serde_json::json!({"A": "x\u{0}y"});
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["agentEnv"] = serde_json::json!({"FLEET_AGENT_STATE_DIR": "/tmp/state"});
        assert!(parse(value).is_ok());
    }

    #[test]
    fn shutdown_grace_is_bounded() {
        let mut value = minimal();
        value["shutdownGraceMs"] = serde_json::json!(60_001);
        assert!(parse(value).is_err());

        let mut value = minimal();
        value["shutdownGraceMs"] = serde_json::json!(60_000);
        assert!(parse(value).is_ok());
    }
}
