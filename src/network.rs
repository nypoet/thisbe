//! Setting up connections between machines.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{Endpoint, RecvStream, RelayMode, SendStream, presets};
use iroh::{RelayUrl, SecretKey};
use serde::{Serialize, de::DeserializeOwned};

/// How machines find each other.
#[derive(Debug, Clone)]
pub enum Network {
    /// Through iroh's public servers, or with a relay of your own.
    Public { relay: Option<RelayUrl> },
    /// Only at addresses given in advance, without contacting any server. For tests.
    Private(MemoryLookup),
}

impl Network {
    /// The same network through this relay, or iroh's own if there is none.
    pub(crate) fn with_relay(&self, relay: Option<RelayUrl>) -> Self {
        match self {
            Network::Public { .. } => Network::Public { relay },
            Network::Private(addresses) => Network::Private(addresses.clone()),
        }
    }

    pub async fn endpoint(&self, key: SecretKey, protocols: &[&[u8]]) -> Result<Endpoint> {
        let builder = match self {
            Network::Public { relay: None } => Endpoint::builder(presets::N0),
            Network::Public { relay: Some(url) } => {
                Endpoint::builder(presets::N0).relay_mode(RelayMode::custom([url.clone()]))
            }
            Network::Private(addresses) => Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .address_lookup(addresses.clone()),
        };
        let endpoint = builder
            .secret_key(key)
            .alpns(protocols.iter().map(|p| p.to_vec()).collect())
            .bind()
            .await;
        let endpoint = endpoint.context("could not open a network connection")?;
        if let Network::Private(addresses) = self {
            addresses.add_endpoint_info(endpoint.addr());
        }
        Ok(endpoint)
    }
}

/// Sends one message, with its length first.
pub(crate) async fn send<T: Serialize>(stream: &mut SendStream, message: &T) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    stream
        .write_all(&u32::try_from(bytes.len())?.to_be_bytes())
        .await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub(crate) async fn receive<T: DeserializeOwned>(
    stream: &mut RecvStream,
    max_bytes: usize,
    patience: Duration,
) -> Result<T> {
    let bytes = tokio::time::timeout(patience, async {
        let mut length = [0u8; 4];
        stream.read_exact(&mut length).await?;
        let length = u32::from_be_bytes(length) as usize;
        ensure!(length <= max_bytes, "the other side sent too much");
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    })
    .await
    .context("the other side took too long")??;
    serde_json::from_slice(&bytes).context("the other side sent something unexpected")
}

/// This computer's address in the network it is in, such as the one at home.
pub(crate) fn own_address() -> Option<IpAddr> {
    // Nothing is sent. This only finds out which address would be used.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_loopback() && !address.is_unspecified()).then_some(address)
}
