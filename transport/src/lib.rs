//! iroh transport for tug.
//!
//! `tug-connector` runs on the node and turns one authenticated QUIC connection into one
//! `tug-agent stdio` process. `tug-iroh` runs on the controller and bridges its own stdio to
//! that connection. The agent and the wire protocol are unchanged: the streams carry protocol
//! bytes with no additional framing.

pub mod allowlist;
pub mod client;
pub mod config;
pub mod connector;
pub mod key;
pub mod trust;

/// The only ALPN this transport speaks.
pub const ALPN: &[u8] = b"tug/agent-stdio/1";

/// Application close codes carried by `Connection::close`.
///
/// The helper maps these to transport outcomes; see [`CloseCode::helper_exit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum CloseCode {
    /// Normal end of the session.
    Ok = 0,
    /// The controller is not allowlisted.
    Denied = 1,
    /// A session limit was reached or admission was refused.
    Busy = 2,
    /// The connector could not spawn the agent.
    AgentUnavailable = 3,
    /// The connector or helper is stopping.
    Shutdown = 4,
    /// Extra stream or transport misuse.
    Protocol = 5,
    /// The allowlist no longer admits the peer.
    Revoked = 6,
    /// Unexpected connector failure.
    Internal = 7,
}

impl CloseCode {
    pub const fn code(self) -> u32 {
        self as u32
    }

    pub fn varint(self) -> iroh::endpoint::VarInt {
        iroh::endpoint::VarInt::from(self.code())
    }

    /// Helper exit status for a close initiated by the connector.
    ///
    /// 0→0, 1→5, 2→6, 3→7, 4→9, 5→10, 6→5, 7→10. Unknown codes are internal failures.
    pub const fn helper_exit(self) -> u8 {
        match self {
            CloseCode::Ok => 0,
            CloseCode::Denied | CloseCode::Revoked => 5,
            CloseCode::Busy => 6,
            CloseCode::AgentUnavailable => 7,
            CloseCode::Shutdown => 9,
            CloseCode::Protocol | CloseCode::Internal => 10,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alpn_is_product_scoped() {
        assert_eq!(ALPN, b"tug/agent-stdio/1");
    }

    #[test]
    fn close_codes_and_helper_exits_are_exact() {
        for (close, code, exit) in [
            (CloseCode::Ok, 0, 0),
            (CloseCode::Denied, 1, 5),
            (CloseCode::Busy, 2, 6),
            (CloseCode::AgentUnavailable, 3, 7),
            (CloseCode::Shutdown, 4, 9),
            (CloseCode::Protocol, 5, 10),
            (CloseCode::Revoked, 6, 5),
            (CloseCode::Internal, 7, 10),
        ] {
            assert_eq!(close.code(), code);
            assert_eq!(close.helper_exit(), exit);
        }
    }
}
