//! Node-side connector service.

use anyhow::Result;
use iroh::EndpointId;

use crate::allowlist::Allowlist;
use crate::config::{ConnectorConfig, check_agent_executable};
use crate::key;

/// Validate everything `run` needs, without binding a socket or spawning anything.
pub fn check(config: &ConnectorConfig) -> Result<EndpointId> {
    let key = key::load_or_create(&config.key)?;
    Allowlist::load(&config.allowlist)?;
    check_agent_executable(&config.agent)?;
    Ok(key.public())
}
