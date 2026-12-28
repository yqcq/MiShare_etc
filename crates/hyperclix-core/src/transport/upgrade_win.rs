//! Windows/non-Linux medium negotiation implementation (LAN upgrade ready; P2P GC TBD).

use crate::Result;
use crate::protocol::messages::upgrade::{self, UpgradeMedium, UpgradeOffer};
use anyhow::{Context, bail, ensure};
use std::{fmt, net::Ipv4Addr, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeTarget {
    P2p,
}

impl UpgradeTarget {
    fn medium(self) -> UpgradeMedium {
        match self {
            Self::P2p => UpgradeMedium::P2p,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum P2pRole {
    GroupClient,
    GroupOwner,
}

pub(crate) struct DirectGroup {
    interface: String,
}

impl DirectGroup {
    pub(crate) fn interface(&self) -> &str {
        &self.interface
    }

    pub(crate) async fn close(self) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCapabilities {
    flags: u32,
}

impl WifiCapabilities {
    const SUPPORT_P2P_STATION_COEXIST: u32 = 1 << 6;
    const SUPPORT_P2P: u32 = 1 << 11;
    const SUPPORT_BAND_5G: u32 = 1 << 12;
    const SUPPORT_GO: u32 = 1 << 21;
    const SUPPORT_GC: u32 = 1 << 22;

    pub const fn p2p_gc() -> Self {
        Self {
            flags: Self::SUPPORT_P2P
                | Self::SUPPORT_GC
                | Self::SUPPORT_P2P_STATION_COEXIST
                | Self::SUPPORT_BAND_5G,
        }
    }

    pub(crate) const fn supports_gc(self) -> bool {
        let has_gc = (self.flags & Self::SUPPORT_GC) != 0;
        let has_go = (self.flags & Self::SUPPORT_GO) != 0;
        let has_p2p = (self.flags & Self::SUPPORT_P2P) != 0;
        let legacy = !has_gc && has_p2p;
        if legacy { !has_go } else { has_gc }
    }

    pub(crate) fn physical_proto(self) -> Vec<u8> {
        use crate::protocol::wire::lyra as pb;
        use prost::Message as _;

        pb::WifiCapabilities {
            flags: Some(self.flags),
        }
        .encode_to_vec()
    }
}

pub(crate) struct WifiGroup {
    pub(crate) medium: UpgradeMedium,
    #[allow(dead_code)]
    pub(crate) ssid: String,
    #[allow(dead_code)]
    pub(crate) password: String,
    pub(crate) client_ip: Option<Ipv4Addr>,
    pub endpoint: std::net::SocketAddrV4,
    pub channel: u32,
    pub(crate) server_id: Vec<u8>,
    #[allow(dead_code)]
    pub(crate) server_mac: String,
    pub role: P2pRole,
}

impl fmt::Debug for WifiGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiGroup")
            .field("medium", &self.medium)
            .field("channel", &self.channel)
            .field("role", &self.role)
            .field("has_static_ip", &self.client_ip.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct UpgradeClient {
    station: String,
    address: String,
    capabilities: WifiCapabilities,
}

impl UpgradeClient {
    pub async fn new(interface: &str) -> Result<Self> {
        Ok(Self {
            station: interface.to_owned(),
            address: "00:00:00:00:00:00".into(),
            capabilities: WifiCapabilities::p2p_gc(),
        })
    }

    pub fn capabilities(&self) -> WifiCapabilities {
        self.capabilities
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub(crate) fn query(&self, target: UpgradeTarget) -> Vec<u8> {
        upgrade::query(&self.address, target.medium())
    }

    pub(crate) async fn join_group(
        &self,
        group: &WifiGroup,
        _timeout: Duration,
    ) -> Result<(Option<DirectGroup>, Ipv4Addr)> {
        if !group.medium.is_p2p() {
            let local_ip = crate::discovery::find_local_ip_in_subnet(*group.endpoint.ip(), None)
                .ok()
                .flatten()
                .or_else(|| {
                    crate::discovery::interfaces()
                        .ok()?
                        .into_iter()
                        .find(|item| item.name == self.station)
                        .map(|item| item.address)
                })
                .with_context(|| {
                    format!(
                        "no LAN IPv4 matching {} or {}",
                        group.endpoint.ip(),
                        self.station
                    )
                })?;
            tracing::info!(
                "[direct] link=lan authenticated LAN upgrade (Windows): local={} endpoint={}",
                local_ip,
                group.endpoint
            );
            return Ok((None, local_ip));
        }
        ensure!(
            group.role == P2pRole::GroupClient,
            "phone selected p2p_role_pair requiring PC as GO"
        );
        bail!(
            "Windows WinRT Wi-Fi Direct GC join is not yet implemented (received offer on channel {})",
            group.channel
        )
    }

    pub(crate) fn server_available(frame: &[u8]) -> Result<Option<WifiGroup>> {
        let Some(offer) = UpgradeOffer::decode(frame)? else {
            return Ok(None);
        };
        let role = if offer.medium.is_p2p() {
            match offer.role_pair {
                Some(1 | 5) => P2pRole::GroupClient,
                Some(2 | 6) => P2pRole::GroupOwner,
                Some(other) => bail!("phone selected unsupported P2P role pair {other}"),
                None => P2pRole::GroupClient,
            }
        } else {
            P2pRole::GroupClient
        };
        Ok(Some(WifiGroup {
            medium: offer.medium,
            ssid: offer.wifi.ssid,
            password: offer.wifi.password,
            client_ip: offer.wifi.client_ip,
            endpoint: std::net::SocketAddrV4::new(offer.wifi.kcp_ip, offer.wifi.kcp_port),
            channel: offer.wifi.channel,
            server_id: offer.server_id,
            server_mac: offer.wifi.server_mac,
            role,
        }))
    }

    pub(crate) fn introduction(&self, device_id: &[u8], group: &WifiGroup) -> Vec<u8> {
        upgrade::introduction(device_id, &group.server_id, &self.address, group.medium)
    }
}
