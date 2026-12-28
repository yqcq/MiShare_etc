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
    #[cfg(target_os = "windows")]
    go: Option<std::sync::Mutex<Option<WinDirectGo>>>,
}

impl DirectGroup {
    #[cfg(target_os = "windows")]
    pub(crate) fn from_win_go(go: WinDirectGo) -> Self {
        Self {
            interface: String::new(),
            go: Some(std::sync::Mutex::new(Some(go))),
        }
    }

    pub(crate) fn interface(&self) -> &str {
        &self.interface
    }

    pub(crate) async fn close(self) -> Result<()> {
        #[cfg(target_os = "windows")]
        if let Some(slot) = self.go
            && let Some(mut go) = slot.into_inner().ok().flatten()
        {
            tokio::task::spawn_blocking(move || go.stop())
                .await
                .ok();
        }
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

    /// Official Xiaomi PC Manager Windows concurrent P2P GO capability mask.
    pub const fn p2p_go() -> Self {
        Self { flags: 0x1414 }
    }

    pub const fn from_flags(flags: u32) -> Self {
        Self { flags }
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
        #[cfg(target_os = "windows")]
        let (address, capabilities) = (
            detect_windows_p2p_mac(None).unwrap_or_else(|| "00:00:00:00:00:00".into()),
            WifiCapabilities::p2p_go(),
        );
        #[cfg(not(target_os = "windows"))]
        let (address, capabilities) = (
            "00:00:00:00:00:00".into(),
            WifiCapabilities::p2p_gc(),
        );
        Ok(Self {
            station: interface.to_owned(),
            address,
            capabilities,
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

/// Active Windows concurrent Wi-Fi Direct Autonomous GO backed by WinRT
/// `WiFiDirectAdvertisementPublisher` + `LegacySettings` + `WiFiDirectConnectionListener`.
///
/// Runs on the hidden `Microsoft Wi-Fi Direct Virtual Adapter` so the primary
/// `WLAN` interface stays connected to campus/home Wi-Fi. No administrator
/// privileges or extra drivers are required.
#[cfg(target_os = "windows")]
pub struct WinDirectGo {
    publisher: Option<windows::Devices::WiFiDirect::WiFiDirectAdvertisementPublisher>,
    listener: Option<windows::Devices::WiFiDirect::WiFiDirectConnectionListener>,
    listener_token: windows::Foundation::EventRegistrationToken,
    tether: Option<windows::Networking::NetworkOperators::NetworkOperatorTetheringManager>,
    pie_guard: Option<crate::transport::intel_pie_win::IntelPieChannelGuard>,
    operating_channel: Option<u8>,
    devices: std::sync::Arc<std::sync::Mutex<Vec<windows::Devices::WiFiDirect::WiFiDirectDevice>>>,
    connection_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ssid: String,
    password: String,
    local_ip: Ipv4Addr,
    stopped: bool,
}

#[cfg(target_os = "windows")]
impl fmt::Debug for WinDirectGo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinDirectGo")
            .field("ssid", &self.ssid)
            .field("password", &"<redacted>")
            .field("local_ip", &self.local_ip)
            .field(
                "connection_requests",
                &self
                    .connection_requests
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .field("tether", &self.tether.is_some())
            .field("stopped", &self.stopped)
            .finish()
    }
}

#[cfg(target_os = "windows")]
unsafe impl Send for WinDirectGo {}

#[cfg(target_os = "windows")]
impl WinDirectGo {
    pub async fn start(timeout: Duration) -> Result<Self> {
        Self::start_with_mode("wfd-intensive", None, timeout).await
    }

    pub async fn start_with_ssid(ssid: String, timeout: Duration) -> Result<Self> {
        Self::start_with_mode("wfd-intensive", Some(ssid), timeout).await
    }

    pub async fn start_with_mode(
        mode: &str,
        ssid: Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        use rand::{Rng as _, distributions::Alphanumeric};

        let mut rng = rand::thread_rng();
        let ssid = ssid.unwrap_or_else(|| {
            let suffix: String = (0..6)
                .map(|_| rng.sample(Alphanumeric) as char)
                .collect();
            format!("DIRECT-HC-{suffix}")
        });
        let password: String = (0..12)
            .map(|_| rng.sample(Alphanumeric) as char)
            .collect();
        if mode == "tether" {
            Self::start_tethering(ssid, password, timeout).await
        } else {
            Self::start_wfd(mode, ssid, password, Some(149), timeout).await
        }
    }

    pub async fn start_with_credentials(
        ssid: String,
        password: String,
        timeout: Duration,
    ) -> Result<Self> {
        Self::start_wfd("wfd-intensive", ssid, password, Some(149), timeout).await
    }

    pub async fn start_with_mode_and_password(
        mode: &str,
        ssid: String,
        password: String,
        timeout: Duration,
    ) -> Result<Self> {
        Self::start_with_options(mode, ssid, password, Some(149), timeout).await
    }

    pub async fn start_with_options(
        mode: &str,
        ssid: String,
        password: String,
        preferred_channel: Option<u8>,
        timeout: Duration,
    ) -> Result<Self> {
        if mode == "tether" {
            Self::start_tethering(ssid, password, timeout).await
        } else {
            Self::start_wfd(mode, ssid, password, preferred_channel, timeout).await
        }
    }

    async fn start_tethering(
        ssid: String,
        password: String,
        timeout: Duration,
    ) -> Result<Self> {
        use std::sync::{Arc, Mutex, atomic::AtomicUsize};
        use windows::{
            Networking::{
                Connectivity::NetworkInformation,
                NetworkOperators::{
                    NetworkOperatorTetheringManager,
                    NetworkOperatorTetheringSessionAccessPointConfiguration,
                    TetheringOperationStatus, TetheringWiFiAuthenticationKind,
                    TetheringWiFiBand,
                },
            },
            core::HSTRING,
        };

        let existing_ips: std::collections::HashSet<Ipv4Addr> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                _ => None,
            })
            .collect();

        let profile = NetworkInformation::GetInternetConnectionProfile()
            .context("get active internet connection profile for session tethering")?;
        let mgr = NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile)
            .context("create NetworkOperatorTetheringManager")?;
        let cfg = NetworkOperatorTetheringSessionAccessPointConfiguration::new()
            .context("create session access point config")?;
        cfg.SetSsid(&HSTRING::from(ssid.as_str()))
            .context("set session hotspot SSID")?;
        cfg.SetPassphrase(&HSTRING::from(password.as_str()))
            .context("set session hotspot passphrase")?;
        if cfg
            .IsBandSupported(TetheringWiFiBand::FiveGigahertz)
            .unwrap_or(false)
        {
            let _ = cfg.SetBand(TetheringWiFiBand::FiveGigahertz);
        }
        if cfg
            .IsAuthenticationKindSupported(TetheringWiFiAuthenticationKind::Wpa2)
            .unwrap_or(false)
        {
            let _ = cfg.SetAuthenticationKind(TetheringWiFiAuthenticationKind::Wpa2);
        }
        let op = mgr
            .StartTetheringAsync2(&cfg)
            .context("call StartTetheringAsync2")?;
        let (status, msg) = tokio::task::spawn_blocking(move || {
            let res = op.get()?;
            let status = res.Status().unwrap_or(TetheringOperationStatus::Unknown);
            let msg = res
                .AdditionalErrorMessage()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            Ok::<_, windows::core::Error>((status, msg))
        })
        .await
        .context("join StartTetheringAsync2")?
        .context("StartTetheringAsync2 failed")?;
        if status != TetheringOperationStatus::Success {
            bail!("StartTetheringAsync2 returned status={status:?} msg={msg}");
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut local_ip = None;
        while tokio::time::Instant::now() < deadline {
            if let Ok(list) = if_addrs::get_if_addrs() {
                if let Some(ip) = list.into_iter().find_map(|i| match i.addr {
                    if_addrs::IfAddr::V4(v4)
                        if v4.ip.octets()[0] == 192
                            && v4.ip.octets()[1] == 168
                            && v4.ip.octets()[2] == 137
                            && (!existing_ips.contains(&v4.ip) || v4.ip.octets()[3] == 1) =>
                    {
                        Some(v4.ip)
                    }
                    _ => None,
                }) {
                    local_ip = Some(ip);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let Some(local_ip) = local_ip else {
            let _ = mgr.StopTetheringAsync().and_then(|op| op.get());
            bail!("timed out waiting for Windows session tethering IPv4");
        };
        tracing::info!(
            target: "direct",
            "[direct] WinRT session tethering AP started: ssid={ssid} local_ip={local_ip}"
        );
        Ok(Self {
            publisher: None,
            listener: None,
            listener_token: windows::Foundation::EventRegistrationToken::default(),
            tether: Some(mgr),
            pie_guard: None,
            operating_channel: None,
            devices: Arc::new(Mutex::new(Vec::new())),
            connection_requests: Arc::new(AtomicUsize::new(0)),
            ssid,
            password,
            local_ip,
            stopped: false,
        })
    }

    async fn start_wfd(
        mode: &str,
        ssid: String,
        password: String,
        preferred_channel: Option<u8>,
        timeout: Duration,
    ) -> Result<Self> {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use windows::{
            Devices::WiFiDirect::{
                WiFiDirectAdvertisementListenStateDiscoverability,
                WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatus,
                WiFiDirectConfigurationMethod, WiFiDirectConnectionListener,
                WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice,
                WiFiDirectInformationElement,
            },
            Foundation::TypedEventHandler,
            Security::Credentials::PasswordCredential,
            Storage::Streams::{DataWriter, UnicodeEncoding},
            core::HSTRING,
        };

        let existing_ips: std::collections::HashSet<Ipv4Addr> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                _ => None,
            })
            .collect();

        let devices: Arc<Mutex<Vec<WiFiDirectDevice>>> = Arc::new(Mutex::new(Vec::new()));
        let connection_requests = Arc::new(AtomicUsize::new(0));
        let use_listener = !matches!(mode, "wfd-nolistener" | "wfd-auto" | "wfd-legacyonly");
        let (listener, listener_token) = if use_listener {
            let listener = WiFiDirectConnectionListener::new()
                .context("create WiFiDirectConnectionListener")?;
            let devices_cb = Arc::clone(&devices);
            let reqs_cb = Arc::clone(&connection_requests);
            let listener_token = listener
                .ConnectionRequested(&TypedEventHandler::<
                    WiFiDirectConnectionListener,
                    WiFiDirectConnectionRequestedEventArgs,
                >::new(move |_sender, args| {
                    let n = reqs_cb.fetch_add(1, Ordering::Relaxed) + 1;
                    let Some(args) = args else {
                        tracing::info!(
                            target: "direct",
                            "[direct] WFD ConnectionRequested #{n} (empty args)"
                        );
                        return Ok(());
                    };
                    let Ok(req) = args.GetConnectionRequest() else {
                        tracing::warn!(
                            target: "direct",
                            "[direct] WFD ConnectionRequested #{n}: GetConnectionRequest failed"
                        );
                        return Ok(());
                    };
                    let Ok(info) = req.DeviceInformation() else {
                        tracing::warn!(
                            target: "direct",
                            "[direct] WFD ConnectionRequested #{n}: DeviceInformation failed"
                        );
                        return Ok(());
                    };
                    let name = info.Name().map(|s| s.to_string_lossy()).unwrap_or_default();
                    let Ok(dev_id) = info.Id() else {
                        tracing::info!(
                            target: "direct",
                            "[direct] WFD ConnectionRequested #{n}: name={name} (no device id)"
                        );
                        return Ok(());
                    };
                    tracing::info!(
                        target: "direct",
                        "[direct] WFD ConnectionRequested #{n}: name={name} id_len={}",
                        dev_id.len()
                    );
                    // Keep request alive by accepting FromIdAsync on a worker thread so Windows
                    // does not tear down the peer association immediately.
                    let dev_id_owned = dev_id.clone();
                    let devices_inner = Arc::clone(&devices_cb);
                    std::thread::spawn(move || {
                        match WiFiDirectDevice::FromIdAsync(&dev_id_owned).and_then(|op| op.get()) {
                            Ok(wfd) => {
                                let pairs_summary = wfd
                                    .GetConnectionEndpointPairs()
                                    .ok()
                                    .and_then(|pairs| {
                                        let mut out = Vec::new();
                                        let count = pairs.Size().ok()?;
                                        for i in 0..count {
                                            if let Ok(p) = pairs.GetAt(i) {
                                                let lh = p
                                                    .LocalHostName()
                                                    .ok()
                                                    .and_then(|h| h.RawName().ok())
                                                    .map(|s| s.to_string_lossy())
                                                    .unwrap_or_default();
                                                let rh = p
                                                    .RemoteHostName()
                                                    .ok()
                                                    .and_then(|h| h.RawName().ok())
                                                    .map(|s| s.to_string_lossy())
                                                    .unwrap_or_default();
                                                out.push(format!("{lh}->{rh}"));
                                            }
                                        }
                                        Some(out.join(", "))
                                    })
                                    .unwrap_or_default();
                                tracing::info!(
                                    target: "direct",
                                    "[direct] WFD ConnectionRequested #{n} accepted: pairs=[{pairs_summary}]"
                                );
                                if let Ok(mut guard) = devices_inner.lock() {
                                    guard.push(wfd);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: "direct",
                                    "[direct] WFD FromIdAsync failed for #{n}: {err}"
                                );
                            }
                        }
                        drop(req);
                    });
                    Ok(())
                }))
                .context("register WiFiDirectConnectionListener::ConnectionRequested")?;
            (Some(listener), listener_token)
        } else {
            (None, windows::Foundation::EventRegistrationToken::default())
        };

        let pie_guard = preferred_channel
            .filter(|ch| *ch > 0)
            .and_then(crate::transport::intel_pie_win::IntelPieChannelGuard::set_preferred_channel);

        let publisher = WiFiDirectAdvertisementPublisher::new()
            .context("create WiFiDirectAdvertisementPublisher")?;
        let adv = publisher
            .Advertisement()
            .context("read WiFiDirectAdvertisement")?;
        let autonomous = mode != "wfd-legacyonly";
        adv.SetIsAutonomousGroupOwnerEnabled(autonomous)
            .context("enable autonomous Group Owner")?;
        let disc = match mode {
            "wfd-normal" => {
                if let Ok(methods) = adv.SupportedConfigurationMethods() {
                    let _ = methods.Append(WiFiDirectConfigurationMethod::PushButton);
                }
                WiFiDirectAdvertisementListenStateDiscoverability::Normal
            }
            "wfd-auto" | "wfd-legacyonly" => {
                WiFiDirectAdvertisementListenStateDiscoverability::Normal
            }
            "wfd-none" => WiFiDirectAdvertisementListenStateDiscoverability::None,
            _ => WiFiDirectAdvertisementListenStateDiscoverability::Intensive,
        };
        let _ = adv.SetListenStateDiscoverability(disc);
        let legacy = adv.LegacySettings().context("read LegacySettings")?;
        // Mirror official Xiaomi PC Manager's vendor IE on the WFD GO advertisement.
        if !matches!(mode, "wfd-noie") {
            let ie = WiFiDirectInformationElement::new()
                .context("create WiFiDirectInformationElement")?;
            let oui_writer = DataWriter::new().context("create IE OUI writer")?;
            oui_writer.WriteByte(0x80)?;
            oui_writer.WriteByte(0xAD)?;
            oui_writer.WriteByte(0x16)?;
            ie.SetOui(&oui_writer.DetachBuffer()?)?;
            ie.SetOuiType(1)?;
            let val_writer = DataWriter::new().context("create IE value writer")?;
            let _ = val_writer.SetUnicodeEncoding(UnicodeEncoding::Utf8);
            val_writer.WriteString(&HSTRING::from("12345"))?;
            ie.SetValue(&val_writer.DetachBuffer()?)?;
            if let Ok(ies) = adv.InformationElements() {
                let _ = ies.Append(&ie);
            }
        }
        legacy
            .SetIsEnabled(true)
            .context("enable Wi-Fi Direct LegacySettings")?;
        legacy
            .SetSsid(&HSTRING::from(ssid.as_str()))
            .context("set Wi-Fi Direct GO SSID")?;
        let cred = PasswordCredential::new().context("create PasswordCredential")?;
        cred.SetPassword(&HSTRING::from(password.as_str()))
            .context("set Wi-Fi Direct GO passphrase")?;
        legacy
            .SetPassphrase(&cred)
            .context("apply Wi-Fi Direct GO passphrase")?;

        if let Err(err) = publisher.Start() {
            if let Some(l) = &listener {
                let _ = l.RemoveConnectionRequested(listener_token);
            }
            return Err(err).context("start WiFiDirectAdvertisementPublisher");
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut started = false;
        let mut local_ip = None;
        while tokio::time::Instant::now() < deadline {
            match publisher.Status() {
                Ok(WiFiDirectAdvertisementPublisherStatus::Started) => {
                    started = true;
                }
                Ok(WiFiDirectAdvertisementPublisherStatus::Aborted) => {
                    if let Some(l) = &listener {
                        let _ = l.RemoveConnectionRequested(listener_token);
                    }
                    let _ = publisher.Stop();
                    bail!("WiFiDirectAdvertisementPublisher aborted by Windows");
                }
                _ => {}
            }
            if started {
                if let Ok(list) = if_addrs::get_if_addrs() {
                    if let Some(ip) = list.into_iter().find_map(|i| match i.addr {
                        if_addrs::IfAddr::V4(v4)
                            if v4.ip.octets()[0] == 192
                                && v4.ip.octets()[1] == 168
                                && v4.ip.octets()[2] == 137
                                && (!existing_ips.contains(&v4.ip) || v4.ip.octets()[3] == 1) =>
                        {
                            Some(v4.ip)
                        }
                        _ => None,
                    }) {
                        local_ip = Some(ip);
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let Some(local_ip) = local_ip else {
            if let Some(l) = &listener {
                let _ = l.RemoveConnectionRequested(listener_token);
            }
            let _ = publisher.Stop();
            bail!(
                "timed out waiting for Windows Wi-Fi Direct GO IPv4 (started={started})"
            );
        };
        let operating_channel = pie_guard
            .as_ref()
            .and_then(|g| g.query_operating_channel())
            .map(|(ch, _band)| ch);
        tracing::info!(
            target: "direct",
            "[direct] WinRT concurrent Wi-Fi Direct GO started (mode={mode}, listener={use_listener}, op_ch={operating_channel:?}): ssid={ssid} local_ip={local_ip}"
        );
        Ok(Self {
            publisher: Some(publisher),
            listener,
            listener_token,
            tether: None,
            pie_guard,
            operating_channel,
            devices,
            connection_requests,
            ssid,
            password,
            local_ip,
            stopped: false,
        })
    }

    pub fn ssid(&self) -> &str {
        &self.ssid
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }

    pub fn operating_channel(&self) -> Option<u8> {
        self.operating_channel
    }

    pub fn connection_requests(&self) -> usize {
        self.connection_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn connected_devices(&self) -> usize {
        if let Some(mgr) = &self.tether {
            return mgr.ClientCount().unwrap_or(0) as usize;
        }
        self.devices.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn stop(&mut self) {
        if !self.stopped {
            if let Some(listener) = self.listener.take() {
                let _ = listener.RemoveConnectionRequested(self.listener_token);
            }
            if let Ok(mut guard) = self.devices.lock() {
                for dev in guard.drain(..) {
                    let _ = dev.Close();
                }
            }
            if let Some(publisher) = self.publisher.take() {
                let _ = publisher.Stop();
            }
            if let Some(mgr) = self.tether.take() {
                let _ = mgr.StopTetheringAsync().and_then(|op| op.get());
            }
            if let Some(mut pie) = self.pie_guard.take() {
                pie.reset();
            }
            self.stopped = true;
            tracing::info!(
                target: "direct",
                "[direct] WinRT concurrent Wi-Fi Direct GO stopped: ssid={}",
                self.ssid
            );
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn detect_windows_p2p_mac(match_ip: Option<Ipv4Addr>) -> Option<String> {
    use windows::Win32::NetworkManagement::IpHelper::{GetAdaptersInfo, IP_ADAPTER_INFO};

    let mut size: u32 = 0;
    let first = unsafe { GetAdaptersInfo(None, &mut size) };
    if first != 111 && first != 0 {
        return None;
    }
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let ret = unsafe {
        GetAdaptersInfo(
            Some(buf.as_mut_ptr().cast::<IP_ADAPTER_INFO>()),
            &mut size,
        )
    };
    if ret != 0 {
        return None;
    }

    let mut wifi_fallback: Option<String> = None;
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_INFO>();
    while !cur.is_null() {
        let info = unsafe { &*cur };
        if info.AddressLength == 6 {
            let mac = &info.Address[..6];
            let is_zero = mac.iter().all(|&b| b == 0);
            if !is_zero {
                let ip_raw = &info.IpAddressList.IpAddress.String;
                let ip_len = ip_raw.iter().position(|&b| b == 0).unwrap_or(ip_raw.len());
                let ip_bytes = unsafe { std::slice::from_raw_parts(ip_raw.as_ptr().cast::<u8>(), ip_len) };
                let ip = std::str::from_utf8(ip_bytes)
                    .ok()
                    .and_then(|s| s.parse::<Ipv4Addr>().ok());
                if let Some(target_ip) = match_ip
                    && ip == Some(target_ip)
                {
                    return Some(format!(
                        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                    ));
                }
                if info.Type == 71 && wifi_fallback.is_none() {
                    // Derive the locally-administered Wi-Fi Direct virtual adapter MAC.
                    let laa = mac[0] | 0x02;
                    wifi_fallback = Some(format!(
                        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        laa, mac[1], mac[2], mac[3], mac[4], mac[5]
                    ));
                }
            }
        }
        cur = info.Next;
    }
    wifi_fallback
}

#[cfg(target_os = "windows")]
impl Drop for WinDirectGo {
    fn drop(&mut self) {
        self.stop();
    }
}
