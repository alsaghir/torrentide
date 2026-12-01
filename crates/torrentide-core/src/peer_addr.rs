//! Socket addresses accepted for manual peer discovery.

use std::{
    net::{AddrParseError, SocketAddr},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

/// A numeric IPv4 or IPv6 endpoint with a nonzero port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "SocketAddr", into = "SocketAddr")]
pub struct PeerAddr(SocketAddr);

/// Why an endpoint cannot be used as a manual peer.
#[derive(Debug, thiserror::Error)]
pub enum PeerAddrError {
    /// The endpoint is not a numeric IP address with a port.
    #[error("expected an IPv4 address and port, or a bracketed IPv6 address and port")]
    Syntax(#[from] AddrParseError),
    /// Port zero is not a destination.
    #[error("the peer port must not be zero")]
    ZeroPort,
}

impl FromStr for PeerAddr {
    type Err = PeerAddrError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let address: SocketAddr = text.parse()?;
        Self::try_from(address)
    }
}

impl TryFrom<SocketAddr> for PeerAddr {
    type Error = PeerAddrError;

    fn try_from(address: SocketAddr) -> Result<Self, Self::Error> {
        if address.port() == 0 {
            return Err(PeerAddrError::ZeroPort);
        }
        Ok(Self(address))
    }
}

impl From<PeerAddr> for SocketAddr {
    fn from(address: PeerAddr) -> Self {
        address.0
    }
}
