//! Lightweight background Tokio worker owning HyperClix sessions, discovery, clipboard, and MiShare.

use crate::{clipboard_win, settings::{self, ConnectionPolicy}};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{
    Account, AccountRecord, AccountStore, ConnectOptions, DeviceProfile, LinkKind, QrLogin,
    ServiceRegion, Session, SessionEvent,
    clipboard::{Clipboard, ClipboardContent, ClipboardFile},
    discovery::{self, DeviceEndpoint},
    hotspot::LYRA_AP_SERVICE,
    mishare::{MiShare, TransferEvent, TransferTask},
    proximity::{
        AdvKeyStore, BleAdvClipboardEvent, BleDevice, NearbyOptions, NearbyScanner, UpgradeClient,
        watch_adv_clipboard,
    },
};
use std::{
    collections::HashSet,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug)]
pub struct BackendConfig {
    pub device_name: String,
    pub auto_clipboard: bool,
    pub always_receive_mishare: bool,
    pub auto_connect: bool,
    pub connection_policy: ConnectionPolicy,
    pub p2p_idle_timeout_secs: u64,
    pub preferred_device_addr: String,
    pub preferred_device_name: String,
    pub hotspot_ssid: String,
    pub download_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct DiscoveredDeviceView {
    pub name: String,
    pub address: String,
    pub source: &'static str,
    pub rssi_text: String,
    pub same_account: bool,
    pub device_type: String,
    pub endpoint_ip: String,
    pub endpoint_port: i32,
    pub local_ip: String,
    pub address_type: String,
}

#[derive(Clone, Debug)]
pub struct AccountView {
    pub logged_in: bool,
    pub account_id: String,
    pub uid: String,
    pub short_id: String,
    pub profile: String,
    pub region: String,
    pub accounts_dir: String,
}

#[derive(Clone, Debug)]
pub struct ClipboardLogView {
    pub direction: &'static str,
    pub is_outgoing: bool,
    pub kind: &'static str,
    pub timestamp: String,
    pub preview: String,
    pub copy_value: String,
    pub open_path: String,
}

#[derive(Clone, Debug)]
pub struct TransferLogView {
    pub direction: &'static str,
    pub title: String,
    pub detail: String,
    pub open_path: String,
    pub is_error: bool,
}

#[derive(Clone, Debug)]
pub struct QrImageData {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum BackendEvent {
    Status {
        level: i32, // 0=info, 1=success, 2=warning, 3=error
        text: String,
    },
    Account(AccountView),
    Interfaces(String),
    Scanning(bool),
    Busy(bool),
    Devices(Vec<DiscoveredDeviceView>),
    Connected {
        peer_name: String,
        peer_id: String,
        link_kind: String,
        endpoint: String,
    },
    Disconnected,
    ClipboardState(bool),
    ClipboardLog(ClipboardLogView),
    PreferredDevice {
        name: String,
        address: String,
    },
    TransferState {
        active: bool,
        receiving_waiting: bool,
        progress: f32,
        title: String,
        detail: String,
    },
    TransferLog(TransferLogView),
    QrState {
        active: bool,
        status: String,
        image: Option<QrImageData>,
    },
}

#[derive(Debug)]
pub enum UiCommand {
    Init,
    AutoConnect,
    ConnectHotspot,
    ScanBle,
    ScanMdns,
    ConnectDevice {
        index: usize,
        mode: String, // "ble" | "lan"
    },
    ConnectManualLan {
        ip: String,
        port: String,
    },
    Disconnect,
    ToggleClipboard(bool),
    ToggleAlwaysReceive(bool),
    SetAutoConnect(bool),
    SetConnectionPolicy(ConnectionPolicy),
    SetP2pIdleTimeout(u64),
    UpgradeToDirect,
    DowngradeToBle,
    ClearPreferredDevice,
    UpdateHotspotSsid(String),
    SendClipboardText(String),
    SendClipboardFiles(Vec<PathBuf>),
    SendMiShareFiles(Vec<PathBuf>),
    StartReceiveMiShare(PathBuf),
    CancelTransfer,
    StartQrLogin {
        region_index: i32,
        profile_index: i32,
    },
    CancelQrLogin,
    UpdateConfig {
        device_name: String,
        auto_clipboard: bool,
    },
    Shutdown(std::sync::mpsc::Sender<()>),
}

enum DiscoveredEntry {
    Ble(BleDevice),
    Mdns(DeviceEndpoint),
}

struct ActiveClipboard {
    handle: Clipboard,
    stop_tx: watch::Sender<bool>,
}

struct WorkerState {
    record: Option<AccountRecord>,
    account: Option<Account>,
    devices: Vec<DiscoveredEntry>,
    session: Option<Session>,
    session_watch_stop: Option<watch::Sender<bool>>,
    clipboard: Option<ActiveClipboard>,
    adv_key_store: AdvKeyStore,
    transfer: Option<TransferTask>,
    recv_loop_stop: Option<watch::Sender<bool>>,
    recv_current_task: Arc<Mutex<Option<TransferTask>>>,
    qr_cancel: Option<watch::Sender<bool>>,
    device_name: String,
    auto_clipboard: bool,
    always_receive_mishare: bool,
    auto_connect: bool,
    auto_connect_attempted: bool,
    connection_policy: ConnectionPolicy,
    p2p_idle_timeout_secs: u64,
    isolated_nets: HashSet<String>,
    last_direct_activity: Arc<Mutex<Option<Instant>>>,
    active_transfer_count: Arc<std::sync::atomic::AtomicUsize>,
    preferred_device_addr: String,
    preferred_device_name: String,
    hotspot_ssid: String,
    download_dir: PathBuf,
}

impl WorkerState {
    fn new(cfg: BackendConfig) -> Self {
        Self {
            record: None,
            account: None,
            devices: Vec::new(),
            session: None,
            session_watch_stop: None,
            clipboard: None,
            adv_key_store: AdvKeyStore::open_default(),
            transfer: None,
            recv_loop_stop: None,
            recv_current_task: Arc::new(Mutex::new(None)),
            qr_cancel: None,
            device_name: cfg.device_name,
            auto_clipboard: cfg.auto_clipboard,
            always_receive_mishare: cfg.always_receive_mishare,
            auto_connect: cfg.auto_connect,
            auto_connect_attempted: false,
            connection_policy: cfg.connection_policy,
            p2p_idle_timeout_secs: cfg.p2p_idle_timeout_secs,
            isolated_nets: HashSet::new(),
            last_direct_activity: Arc::new(Mutex::new(None)),
            active_transfer_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            preferred_device_addr: cfg.preferred_device_addr,
            preferred_device_name: cfg.preferred_device_name,
            hotspot_ssid: cfg.hotspot_ssid,
            download_dir: cfg.download_dir,
        }
    }

    fn touch_direct_activity(&self) {
        if let Ok(mut g) = self.last_direct_activity.lock() {
            *g = Some(Instant::now());
        }
    }
}

pub type EventCallback = Arc<dyn Fn(BackendEvent) + Send + Sync + 'static>;

pub fn spawn_backend(
    config: BackendConfig,
    on_event: EventCallback,
) -> mpsc::UnboundedSender<UiCommand> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let cmd_tx_self = cmd_tx.clone();

    thread::Builder::new()
        .name("hyperclix-backend".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");

            rt.block_on(async move {
                let mut state = WorkerState::new(config);
                let mut idle_tick = tokio::time::interval(Duration::from_secs(15));
                idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let cmd = tokio::select! {
                        maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                            Some(cmd) => cmd,
                            None => break,
                        },
                        _ = idle_tick.tick() => {
                            maybe_idle_downgrade(&mut state, &on_event).await;
                            continue;
                        }
                    };
                    match cmd {
                        UiCommand::Shutdown(done) => {
                            stop_clipboard(&mut state, &on_event).await;
                            stop_recv_loop(&mut state, &on_event);
                            if let Some(task) = state.transfer.take() {
                                task.cancel();
                            }
                            disconnect_session(&mut state, &on_event, false).await;
                            let _ = done.send(());
                            break;
                        }
                        UiCommand::Init => handle_init(&mut state, &on_event, &cmd_tx_self).await,
                        UiCommand::AutoConnect => {
                            handle_auto_connect(&mut state, &on_event, &cmd_tx_self, false).await;
                        }
                        UiCommand::ConnectHotspot => {
                            handle_connect_hotspot(&mut state, &on_event, &cmd_tx_self).await;
                        }
                        UiCommand::ScanBle => handle_scan_ble(&mut state, &on_event).await,
                        UiCommand::ScanMdns => handle_scan_mdns(&mut state, &on_event).await,
                        UiCommand::ConnectDevice { index, mode } => {
                            handle_connect_device(&mut state, &on_event, &cmd_tx_self, index, &mode)
                                .await;
                        }
                        UiCommand::ConnectManualLan { ip, port } => {
                            handle_connect_manual_lan(
                                &mut state,
                                &on_event,
                                &cmd_tx_self,
                                &ip,
                                &port,
                            )
                            .await;
                        }
                        UiCommand::Disconnect => {
                            disconnect_session(&mut state, &on_event, true).await;
                        }
                        UiCommand::ToggleClipboard(enable) => {
                            if enable {
                                start_clipboard(&mut state, &on_event).await;
                            } else {
                                stop_clipboard(&mut state, &on_event).await;
                                emit_status(&on_event, 0, "剪贴板同步已关闭");
                            }
                        }
                        UiCommand::ToggleAlwaysReceive(enable) => {
                            state.always_receive_mishare = enable;
                            if enable {
                                if state
                                    .session
                                    .as_ref()
                                    .is_some_and(|s| matches!(s.link_kind(), Some(LinkKind::Lan | LinkKind::Direct)))
                                {
                                    start_recv_loop(&mut state, &on_event);
                                    emit_status(&on_event, 1, "已开启 MiShare 常驻接收");
                                } else {
                                    emit_status(&on_event, 0, "已开启常驻接收，连接 LAN/热点后自动生效");
                                }
                            } else {
                                stop_recv_loop(&mut state, &on_event);
                                emit_status(&on_event, 0, "已关闭 MiShare 常驻接收");
                            }
                        }
                        UiCommand::SetAutoConnect(enable) => {
                            state.auto_connect = enable;
                        }
                        UiCommand::SetConnectionPolicy(policy) => {
                            state.connection_policy = policy;
                            if policy == ConnectionPolicy::SmartPower {
                                state.touch_direct_activity();
                            }
                        }
                        UiCommand::SetP2pIdleTimeout(secs) => {
                            state.p2p_idle_timeout_secs = secs;
                            state.touch_direct_activity();
                        }
                        UiCommand::UpgradeToDirect => {
                            let _ = handle_upgrade_to_direct(&mut state, &on_event).await;
                        }
                        UiCommand::DowngradeToBle => {
                            handle_downgrade_to_ble(&mut state, &on_event, "manual").await;
                        }
                        UiCommand::ClearPreferredDevice => {
                            state.preferred_device_addr.clear();
                            state.preferred_device_name.clear();
                            on_event(BackendEvent::PreferredDevice {
                                name: String::new(),
                                address: String::new(),
                            });
                            emit_status(&on_event, 0, "已清除首选自动连接设备");
                        }
                        UiCommand::UpdateHotspotSsid(ssid) => {
                            state.hotspot_ssid = ssid.trim().to_owned();
                        }
                        UiCommand::SendClipboardText(text) => {
                            handle_send_clipboard_text(&state, &on_event, &text).await;
                        }
                        UiCommand::SendClipboardFiles(paths) => {
                            handle_send_clipboard_files(&state, &on_event, paths).await;
                        }
                        UiCommand::SendMiShareFiles(paths) => {
                            handle_send_mishare(&mut state, &on_event, paths).await;
                        }
                        UiCommand::StartReceiveMiShare(dest) => {
                            handle_recv_mishare(&mut state, &on_event, dest).await;
                        }
                        UiCommand::CancelTransfer => {
                            if let Some(task) = state.transfer.take() {
                                task.cancel();
                                on_event(BackendEvent::TransferState {
                                    active: false,
                                    receiving_waiting: state.recv_loop_stop.is_some(),
                                    progress: 0.0,
                                    title: String::new(),
                                    detail: String::new(),
                                });
                                emit_status(&on_event, 2, "已取消文件传输");
                            } else if let Some(task) = state
                                .recv_current_task
                                .lock()
                                .ok()
                                .and_then(|mut g| g.take())
                            {
                                task.cancel();
                                emit_status(&on_event, 2, "已取消当前接收任务");
                            }
                        }
                        UiCommand::StartQrLogin {
                            region_index,
                            profile_index,
                        } => {
                            handle_start_qr_login(
                                &mut state,
                                &on_event,
                                &cmd_tx_self,
                                region_index,
                                profile_index,
                            )
                            .await;
                        }
                        UiCommand::CancelQrLogin => {
                            if let Some(tx) = state.qr_cancel.take() {
                                let _ = tx.send(true);
                            }
                            on_event(BackendEvent::QrState {
                                active: false,
                                status: "已取消二维码登录".into(),
                                image: None,
                            });
                        }
                        UiCommand::UpdateConfig {
                            device_name,
                            auto_clipboard,
                        } => {
                            state.device_name = device_name;
                            state.auto_clipboard = auto_clipboard;
                        }
                    }
                }
            });
        })
        .expect("failed to spawn backend thread");

    cmd_tx
}

fn emit_status(on_event: &EventCallback, level: i32, text: impl Into<String>) {
    on_event(BackendEvent::Status {
        level,
        text: text.into(),
    });
}

fn now_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Shift by local UTC offset? Simple UTC+8 fallback isn't universally right; show HH:MM:SS cleanly.
    let tod = (secs + 8 * 3600) % 86_400;
    format!("{:02}:{:02}:{:02}", tod / 3600, (tod % 3600) / 60, tod % 60)
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    decoded.trim().to_owned()
}

fn preview_text(text: &str) -> String {
    let single = text.replace('\r', " ").replace('\n', " ");
    if single.chars().count() > 96 {
        let head: String = single.chars().take(96).collect();
        format!("{head}… ({} 字)", text.chars().count())
    } else {
        single
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn device_type_label(ty: u32) -> &'static str {
    match ty {
        1 => "手机",
        2 => "平板",
        3 => "笔记本",
        4 | 21 => "PC",
        _ => "小米设备",
    }
}

fn link_kind_label(kind: Option<LinkKind>) -> &'static str {
    match kind {
        Some(LinkKind::Ble) => "BLE",
        Some(LinkKind::Lan) => "LAN",
        Some(LinkKind::Direct) => "Wi-Fi Direct",
        None => "未知",
    }
}

fn region_from_index(idx: i32) -> ServiceRegion {
    match idx {
        1 => ServiceRegion::parse_slug("sg"),
        2 => ServiceRegion::parse_slug("de"),
        3 => ServiceRegion::parse_slug("ru"),
        4 => ServiceRegion::parse_slug("i2"),
        5 => ServiceRegion::parse_slug("us"),
        _ => ServiceRegion::parse_slug("cn"),
    }
    .unwrap()
}

fn profile_from_index(idx: i32) -> DeviceProfile {
    match idx {
        0 => DeviceProfile::parse_slug("pc"),
        _ => DeviceProfile::parse_slug("other-pc"),
    }
    .unwrap()
}

fn build_account_view(record: Option<&AccountRecord>, account: Option<&Account>) -> AccountView {
    let accounts_dir = hyperclix_core::paths::accounts_dir()
        .to_string_lossy()
        .into_owned();
    if let (Some(rec), Some(acc)) = (record, account) {
        AccountView {
            logged_in: true,
            account_id: rec.id.clone(),
            uid: acc.uid.clone(),
            short_id: acc.short_id(),
            profile: acc.profile().label().to_owned(),
            region: rec.region.slug().to_owned(),
            accounts_dir,
        }
    } else {
        AccountView {
            logged_in: false,
            account_id: String::new(),
            uid: String::new(),
            short_id: String::new(),
            profile: String::new(),
            region: String::new(),
            accounts_dir,
        }
    }
}

fn refresh_interfaces(on_event: &EventCallback) {
    let text = match discovery::interfaces() {
        Ok(list) if list.is_empty() => "未检测到可用局域网网卡".into(),
        Ok(list) => list
            .into_iter()
            .map(|i| format!("{} ({})", i.name, i.address))
            .collect::<Vec<_>>()
            .join("  |  "),
        Err(err) => format!("读取失败: {err:#}"),
    };
    on_event(BackendEvent::Interfaces(text));
}

fn to_device_views(entries: &[DiscoveredEntry]) -> Vec<DiscoveredDeviceView> {
    entries
        .iter()
        .map(|entry| match entry {
            DiscoveredEntry::Ble(d) => DiscoveredDeviceView {
                name: d.name.clone(),
                address: d.address.clone(),
                source: "BLE",
                rssi_text: d
                    .rssi
                    .map(|r| format!("{r} dBm"))
                    .unwrap_or_default(),
                same_account: d.advertisement.same_account == Some(true),
                device_type: device_type_label(u32::from(d.advertisement.device_type)).into(),
                endpoint_ip: String::new(),
                endpoint_port: 0,
                local_ip: String::new(),
                address_type: d.address_type.to_owned(),
            },
            DiscoveredEntry::Mdns(ep) => DiscoveredDeviceView {
                name: ep.name.clone(),
                address: format!("{}:{}", ep.ip, ep.port),
                source: "mDNS",
                rssi_text: String::new(),
                same_account: false,
                device_type: device_type_label(ep.device_type).into(),
                endpoint_ip: ep.ip.to_string(),
                endpoint_port: i32::from(ep.port),
                local_ip: ep.local_ip.to_string(),
                address_type: String::new(),
            },
        })
        .collect()
}

async fn handle_init(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
) {
    refresh_interfaces(on_event);
    on_event(BackendEvent::PreferredDevice {
        name: state.preferred_device_name.clone(),
        address: state.preferred_device_addr.clone(),
    });
    let store = AccountStore::default_store();
    match store.load_active().await {
        Ok(Some((rec, acc))) => {
            on_event(BackendEvent::Account(build_account_view(
                Some(&rec),
                Some(&acc),
            )));
            state.record = Some(rec.clone());
            state.account = Some(acc);
            if state.auto_connect && state.session.is_none() && !state.auto_connect_attempted {
                state.auto_connect_attempted = true;
                emit_status(
                    on_event,
                    0,
                    format!("已加载账号 {}，正在自动扫描并连接手机...", rec.id),
                );
                let _ = cmd_tx.send(UiCommand::AutoConnect);
            } else {
                emit_status(
                    on_event,
                    1,
                    format!("已加载账号 {}，可以开始扫描附近设备", rec.id),
                );
            }
        }
        Ok(None) => {
            on_event(BackendEvent::Account(build_account_view(None, None)));
            emit_status(on_event, 2, "尚未登录小米账号，请前往「账号」页扫码登录");
        }
        Err(err) => {
            on_event(BackendEvent::Account(build_account_view(None, None)));
            emit_status(on_event, 3, format!("加载账号失败: {err:#}"));
        }
    }
}

fn pick_auto_connect_target(
    devices: &[BleDevice],
    pref_addr: &str,
    pref_name: &str,
) -> Option<usize> {
    let pref_addr = pref_addr.trim();
    let pref_name = pref_name.trim();
    devices
        .iter()
        .enumerate()
        .filter(|(_, d)| d.advertisement.same_account == Some(true))
        .min_by_key(|(_, d)| {
            let addr_match = !pref_addr.is_empty() && d.address.eq_ignore_ascii_case(pref_addr);
            let name_match = !pref_name.is_empty() && d.name.eq_ignore_ascii_case(pref_name);
            let is_phone = d.advertisement.device_type == 1;
            (
                !addr_match,
                !name_match,
                !is_phone,
                std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)),
            )
        })
        .map(|(idx, _)| idx)
}

fn save_preferred_device(state: &mut WorkerState, on_event: &EventCallback, dev: &BleDevice) {
    if state.preferred_device_addr.eq_ignore_ascii_case(&dev.address)
        && state.preferred_device_name == dev.name
    {
        return;
    }
    state.preferred_device_addr = dev.address.clone();
    state.preferred_device_name = dev.name.clone();
    let mut cfg = settings::load();
    cfg.preferred_device_addr = dev.address.clone();
    cfg.preferred_device_name = dev.name.clone();
    let _ = settings::save(&cfg);
    on_event(BackendEvent::PreferredDevice {
        name: dev.name.clone(),
        address: dev.address.clone(),
    });
}

async fn scan_ble_sorted(account: &Account, duration: Duration) -> Result<Vec<BleDevice>> {
    let mut scanner = NearbyScanner::start(
        account,
        NearbyOptions {
            adapter: None,
            duration,
        },
    )
    .await?;
    let mut found = scanner.wait().await?;
    found.sort_by_key(|d| {
        (
            d.advertisement.same_account != Some(true),
            std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)),
        )
    });
    Ok(found)
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn build_wlan_profile_xml(ssid: &str, password: &str) -> String {
    let escaped_ssid = escape_xml(ssid);
    let security = if password.is_empty() {
        "<authEncryption><authentication>open</authentication><encryption>none</encryption><useOneX>false</useOneX></authEncryption>".to_owned()
    } else {
        let escaped_pwd = escape_xml(password);
        format!(
            "<authEncryption><authentication>WPA2PSK</authentication><encryption>AES</encryption><useOneX>false</useOneX></authEncryption><sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>{escaped_pwd}</keyMaterial></sharedKey>"
        )
    };
    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
    <name>{escaped_ssid}</name>
    <SSIDConfig>
        <SSID>
            <name>{escaped_ssid}</name>
        </SSID>
    </SSIDConfig>
    <connectionType>ESS</connectionType>
    <connectionMode>auto</connectionMode>
    <MSM>
        <security>
            {security}
        </security>
    </MSM>
</WLANProfile>"#
    )
}

#[cfg(windows)]
fn connect_windows_wifi_with_credentials(ssid: &str, password: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!(
        "hyperclix-wlan-{}-{nonce}.xml",
        std::process::id()
    ));
    let xml = build_wlan_profile_xml(ssid, password);
    std::fs::write(&tmp_path, xml.as_bytes()).context("写入临时 Wi-Fi 配置失败")?;

    let add_out = std::process::Command::new("netsh")
        .args([
            "wlan",
            "add",
            "profile",
            &format!("filename={}", tmp_path.display()),
            "user=current",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    // Always delete the temporary profile immediately because it contains the Wi-Fi password.
    let _ = std::fs::remove_file(&tmp_path);

    let add_out = add_out.context("执行 netsh wlan add profile 失败")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        let stdout = String::from_utf8_lossy(&add_out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        tracing::warn!(
            target: "hotspot_ui",
            "netsh wlan add profile failed for {ssid}: {detail}; trying existing profile"
        );
    }

    connect_windows_wifi_profile(ssid)
}

#[cfg(not(windows))]
fn connect_windows_wifi_with_credentials(_ssid: &str, _password: &str) -> Result<()> {
    anyhow::bail!("当前系统不支持 netsh wlan profile 连接");
}

#[cfg(windows)]
fn connect_windows_wifi_profile(ssid: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("netsh")
        .args(["wlan", "connect", &format!("name={ssid}")])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("执行 netsh wlan connect 失败")?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    anyhow::bail!("无法连接 Wi-Fi「{ssid}」：{detail}");
}

#[cfg(not(windows))]
fn connect_windows_wifi_profile(_ssid: &str) -> Result<()> {
    anyhow::bail!("当前系统不支持 netsh wlan connect");
}

async fn wait_for_default_gateway(max_wait: Duration) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        if let Ok(Some(pair)) = discovery::find_default_gateway_for_lan(None) {
            return Some(pair);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn scan_ble_fast(
    account: &Account,
    pref_addr: &str,
    pref_name: &str,
    max_duration: Duration,
) -> Result<Vec<BleDevice>> {
    let mut scanner = NearbyScanner::start(
        account,
        NearbyOptions {
            adapter: None,
            duration: max_duration,
        },
    )
    .await?;
    let mut updates = scanner.subscribe();
    let pref_addr = pref_addr.trim().to_owned();
    let pref_name = pref_name.trim().to_owned();
    let started = Instant::now();
    let mut first_same_phone_at: Option<Instant> = None;

    let deadline = tokio::time::sleep(max_duration);
    tokio::pin!(deadline);

    loop {
        let mut early_wait: Option<Duration> = None;
        {
            let list = updates.borrow();
            let pref_found = !pref_addr.is_empty()
                && list.iter().any(|d| {
                    d.advertisement.same_account == Some(true)
                        && d.address.eq_ignore_ascii_case(&pref_addr)
                });
            let pref_name_found = !pref_name.is_empty()
                && list.iter().any(|d| {
                    d.advertisement.same_account == Some(true)
                        && d.name.eq_ignore_ascii_case(&pref_name)
                });
            let any_same_phone = list
                .iter()
                .any(|d| d.advertisement.same_account == Some(true) && d.advertisement.device_type == 1);

            if pref_found || pref_name_found {
                // Give WinRT ~400ms to deliver any follow-up LocalName/RSSI packet.
                early_wait = Some(Duration::from_millis(400));
            } else if any_same_phone {
                let first = *first_same_phone_at.get_or_insert_with(Instant::now);
                if first.elapsed() >= Duration::from_millis(1200)
                    || started.elapsed() >= Duration::from_millis(1800)
                {
                    break;
                }
                early_wait = Some(
                    Duration::from_millis(1200).saturating_sub(first.elapsed()),
                );
            }
        }

        if let Some(wait) = early_wait {
            let timer = tokio::time::sleep(wait);
            tokio::pin!(timer);
            tokio::select! {
                _ = &mut deadline => break,
                _ = &mut timer => break,
                res = updates.changed() => {
                    if res.is_err() {
                        break;
                    }
                    // If preferred device is already seen, still wait out the short settle window.
                    let list = updates.borrow();
                    if (!pref_addr.is_empty()
                        && list.iter().any(|d| d.advertisement.same_account == Some(true) && d.address.eq_ignore_ascii_case(&pref_addr)))
                        || (!pref_name.is_empty()
                            && list.iter().any(|d| d.advertisement.same_account == Some(true) && d.name.eq_ignore_ascii_case(&pref_name)))
                    {
                        break;
                    }
                }
            }
        } else {
            tokio::select! {
                _ = &mut deadline => break,
                res = updates.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    }

    let _ = scanner.close().await;
    let mut found = updates.borrow().clone();
    found.sort_by_key(|d| {
        (
            d.advertisement.same_account != Some(true),
            std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)),
        )
    });
    tracing::info!(
        target: "session_ui",
        "[smart] fast BLE scan finished in {}ms (devices={})",
        started.elapsed().as_millis(),
        found.len()
    );
    Ok(found)
}

fn isolated_net_key(peer_ip: Ipv4Addr, phone_ssid: Option<&str>) -> String {
    let [a, b, c, _] = peer_ip.octets();
    let ssid = phone_ssid.unwrap_or("").trim();
    format!("{a}.{b}.{c}.0/24|{ssid}")
}

fn build_connected_event(session: &Session) -> BackendEvent {
    let link_kind = link_kind_label(session.link_kind()).to_owned();
    let endpoint = if session.peer_ip().is_unspecified() {
        String::new()
    } else if let Some(port) = session.peer_port() {
        format!("{}:{port}", session.peer_ip())
    } else {
        session.peer_ip().to_string()
    };
    BackendEvent::Connected {
        peer_name: session.peer_display_name().to_owned(),
        peer_id: session.peer_short_id().to_owned(),
        link_kind,
        endpoint,
    }
}

async fn connect_ble_smart_flow(
    state: &mut WorkerState,
    account: &Account,
    target: &BleDevice,
    policy: ConnectionPolicy,
    force_lan_probe: bool,
    on_event: &EventCallback,
) -> Result<Session> {
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let mut opts = connect_options(&state.device_name);

    #[cfg(target_os = "windows")]
    let upgrader = if policy != ConnectionPolicy::BleOnly {
        match UpgradeClient::new("").await {
            Ok(u) => {
                opts.wifi_capabilities = Some(u.capabilities());
                opts.p2p_device_address = Some(u.address().to_owned());
                Some(u)
            }
            Err(err) => {
                tracing::warn!(target: "session_ui", "UpgradeClient::new failed: {err:#}");
                None
            }
        }
    } else {
        None
    };

    emit_status(on_event, 0, format!("正在连接 {}（单次 BLE 握手）...", target.name));
    let ble_session = Session::connect_ble(account, target, opts.clone(), cancel_rx.clone()).await?;

    if policy == ConnectionPolicy::BleOnly {
        return Ok(ble_session);
    }

    // Wait briefly for phone Networking LAN info while keeping BLE open.
    if let Some((peer_ip, _port, ssid)) = ble_session
        .wait_peer_lan_endpoint(Duration::from_millis(1800), &mut cancel_rx)
        .await
    {
        let same_subnet = discovery::find_local_ip_in_subnet(peer_ip, None)
            .ok()
            .flatten()
            .is_some();
        if same_subnet {
            let net_key = isolated_net_key(peer_ip, ssid.as_deref());
            let cached_isolated = !force_lan_probe && state.isolated_nets.contains(&net_key);
            if cached_isolated {
                tracing::info!(
                    target: "session_ui",
                    "[smart] skipping LAN probe (cached isolated network {net_key})"
                );
            } else {
                emit_status(
                    on_event,
                    0,
                    format!("正在快速探测局域网 LAN ({peer_ip}, 2s)...",),
                );
                let mut lan_opts = connect_options(&state.device_name);
                lan_opts.timeout = Duration::from_secs(2);
                if let Some((lan_session, _local_ip)) = ble_session
                    .probe_lan_fast(None, lan_opts, Duration::from_secs(2), &mut cancel_rx)
                    .await
                {
                    let _ = ble_session.close().await;
                    return Ok(lan_session);
                }
                state.isolated_nets.insert(net_key.clone());
                tracing::info!(
                    target: "session_ui",
                    "[smart] marked network {net_key} as isolated for this session"
                );
            }
        }
    }

    if policy == ConnectionPolicy::SmartPower {
        return Ok(ble_session);
    }

    // PreferDirect: upgrade the SAME authenticated BLE session in-place!
    #[cfg(target_os = "windows")]
    if let Some(upgrader) = upgrader {
        emit_status(
            on_event,
            0,
            format!("局域网不可达，正在原地开启 5G Wi-Fi Direct 直连 {}...", target.name),
        );
        if let Err(err) = upgrader
            .upgrade_as_go(&ble_session, Duration::from_secs(20), cancel_rx)
            .await
        {
            tracing::warn!(
                target: "session_ui",
                "[smart] in-place Wi-Fi Direct GO upgrade failed ({err:#}); keeping BLE online"
            );
            emit_status(
                on_event,
                2,
                format!("Wi-Fi Direct 升级失败，已保持 BLE 在线（{err:#}）"),
            );
        }
    }
    Ok(ble_session)
}

async fn handle_upgrade_to_direct(
    state: &mut WorkerState,
    on_event: &EventCallback,
) -> Result<()> {
    let Some(session) = state.session.clone() else {
        emit_status(on_event, 2, "请先连接设备");
        anyhow::bail!("no active session");
    };
    match session.link_kind() {
        Some(LinkKind::Direct | LinkKind::Lan) => {
            state.touch_direct_activity();
            return Ok(());
        }
        Some(LinkKind::Ble) => {}
        None => anyhow::bail!("session link unavailable"),
    }

    #[cfg(target_os = "windows")]
    {
        on_event(BackendEvent::Busy(true));
        emit_status(
            on_event,
            0,
            format!("正在原地开启 5G Wi-Fi Direct 直连 {}...", session.peer_display_name()),
        );
        let upgrader = match UpgradeClient::new("").await {
            Ok(u) => u,
            Err(err) => {
                on_event(BackendEvent::Busy(false));
                emit_status(on_event, 3, format!("初始化 Wi-Fi Direct 失败: {err:#}"));
                return Err(err);
            }
        };
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let res = upgrader
            .upgrade_as_go(&session, Duration::from_secs(20), cancel_rx)
            .await;
        on_event(BackendEvent::Busy(false));
        match res {
            Ok(()) => {
                state.touch_direct_activity();
                on_event(build_connected_event(&session));
                if state.always_receive_mishare {
                    start_recv_loop(state, on_event);
                }
                emit_status(
                    on_event,
                    1,
                    format!("已升为 Wi-Fi Direct · 5G 直连 {}", session.peer_display_name()),
                );
                Ok(())
            }
            Err(err) => {
                emit_status(on_event, 3, format!("升级 Wi-Fi Direct 失败（仍保持 BLE 在线）: {err:#}"));
                Err(err)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        emit_status(on_event, 3, "当前平台不支持 Wi-Fi Direct GO 升级");
        anyhow::bail!("unsupported platform")
    }
}

async fn handle_downgrade_to_ble(
    state: &mut WorkerState,
    on_event: &EventCallback,
    reason: &str,
) {
    let Some(session) = state.session.clone() else {
        return;
    };
    if session.link_kind() != Some(LinkKind::Direct) {
        return;
    }
    stop_recv_loop(state, on_event);
    if let Err(err) = session.downgrade_to_primary(reason).await {
        tracing::warn!(target: "session_ui", "downgrade_to_primary failed: {err:#}");
        emit_status(on_event, 3, format!("降回 BLE 失败: {err:#}"));
        return;
    }
    if let Ok(mut g) = state.last_direct_activity.lock() {
        *g = None;
    }
    on_event(build_connected_event(&session));
    let msg = if reason == "idle timeout" {
        "Wi-Fi Direct 空闲超时，已自动降回 BLE 省电待机"
    } else {
        "已降回 BLE 省电待机（已关闭 5G 虚拟 AP）"
    };
    emit_status(on_event, 0, msg);
}

async fn maybe_idle_downgrade(state: &mut WorkerState, on_event: &EventCallback) {
    if state.connection_policy != ConnectionPolicy::SmartPower {
        return;
    }
    let timeout_secs = state.p2p_idle_timeout_secs;
    if timeout_secs == 0 {
        return;
    }
    let Some(ref session) = state.session else {
        return;
    };
    if session.link_kind() != Some(LinkKind::Direct) {
        return;
    }
    if state
        .active_transfer_count
        .load(std::sync::atomic::Ordering::Relaxed)
        > 0
    {
        state.touch_direct_activity();
        return;
    }
    let last = state.last_direct_activity.lock().ok().and_then(|g| *g);
    let Some(last) = last else {
        state.touch_direct_activity();
        return;
    };
    if last.elapsed() >= Duration::from_secs(timeout_secs) {
        tracing::info!(
            target: "session_ui",
            "[smart] Wi-Fi Direct idle for {}s (>= {}s); downgrading to BLE",
            last.elapsed().as_secs(),
            timeout_secs
        );
        handle_downgrade_to_ble(state, on_event, "idle timeout").await;
    }
}

async fn handle_auto_connect(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
    lan_only: bool,
) {
    let Some(account) = state.account.clone() else {
        emit_status(on_event, 2, "请先登录小米账号后再连接设备");
        return;
    };
    on_event(BackendEvent::Scanning(true));
    emit_status(
        on_event,
        0,
        if lan_only {
            "正在快速扫描附近小米手机以连接热点/LAN..."
        } else {
            "自动连接：正在快速扫描附近同账号设备..."
        },
    );
    let scan_res = scan_ble_fast(
        &account,
        &state.preferred_device_addr,
        &state.preferred_device_name,
        Duration::from_secs(6),
    )
    .await;
    on_event(BackendEvent::Scanning(false));

    let found = match scan_res {
        Ok(list) => list,
        Err(err) => {
            emit_status(on_event, 3, format!("自动连接扫描失败: {err:#}"));
            return;
        }
    };
    let Some(target_idx) = pick_auto_connect_target(
        &found,
        &state.preferred_device_addr,
        &state.preferred_device_name,
    ) else {
        state.devices = found.into_iter().map(DiscoveredEntry::Ble).collect();
        on_event(BackendEvent::Devices(to_device_views(&state.devices)));
        emit_status(
            on_event,
            2,
            "未发现同账号小米设备，可靠近电脑后点击「BLE 扫描」",
        );
        return;
    };
    let target = found[target_idx].clone();
    state.devices = found.into_iter().map(DiscoveredEntry::Ble).collect();
    on_event(BackendEvent::Devices(to_device_views(&state.devices)));

    let had_ble = state
        .session
        .as_ref()
        .is_some_and(|s| s.link_kind() == Some(LinkKind::Ble));
    if state.session.is_some() {
        disconnect_session(state, on_event, false).await;
        if had_ble {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
    }

    on_event(BackendEvent::Busy(true));
    if lan_only {
        let mut lan_opts = connect_options(&state.device_name);
        lan_opts.timeout = Duration::from_secs(6);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let lan_res = Session::connect_ble_to_lan(
            &account,
            &target,
            Ipv4Addr::UNSPECIFIED,
            lan_opts,
            cancel_rx,
        )
        .await;
        on_event(BackendEvent::Busy(false));
        match lan_res {
            Ok(session) => {
                save_preferred_device(state, on_event, &target);
                install_session(state, session, on_event, cmd_tx).await;
            }
            Err(lan_err) => {
                emit_status(
                    on_event,
                    3,
                    format!("连接手机热点/LAN 失败: {lan_err:#}（请确认手机已开启个人热点或在同一 Wi-Fi）"),
                );
            }
        }
        return;
    }

    let policy = state.connection_policy;
    let res = connect_ble_smart_flow(state, &account, &target, policy, false, on_event).await;
    on_event(BackendEvent::Busy(false));
    match res {
        Ok(session) => {
            save_preferred_device(state, on_event, &target);
            install_session(state, session, on_event, cmd_tx).await;
        }
        Err(err) => emit_status(on_event, 3, format!("自动连接失败: {err:#}")),
    }
}

async fn handle_connect_hotspot(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
) {
    let Some(account) = state.account.clone() else {
        emit_status(on_event, 2, "请先登录小米账号");
        return;
    };

    // 1. Prefer true remote hotspot activation over BLE (`LyraAccountApService`).
    let mut remote_result: Result<(hyperclix_core::hotspot::HotspotCredentials, Option<u16>)> =
        Err(anyhow::anyhow!("未尝试远程开启"));

    if let Some(session) = state.session.clone()
        && session.link_kind() == Some(LinkKind::Ble)
        && session.peer_services().contains_key(LYRA_AP_SERVICE)
    {
        on_event(BackendEvent::Busy(true));
        emit_status(
            on_event,
            0,
            format!("正在通过 BLE 远程开启 {} 的个人热点...", session.peer_display_name()),
        );
        let active_ble_port = session.peer_lan_port();
        match session.request_start_hotspot(Duration::from_secs(15)).await {
            Ok(creds) => {
                disconnect_session(state, on_event, false).await;
                remote_result = Ok((creds, active_ble_port));
            }
            Err(err) => {
                tracing::warn!(
                    target: "hotspot_ui",
                    "remote start hotspot over active BLE failed: {err:#}"
                );
                remote_result = Err(err);
            }
        }
        on_event(BackendEvent::Busy(false));
    } else {
        on_event(BackendEvent::Scanning(true));
        emit_status(on_event, 0, "正在扫描附近小米手机以远程开启热点...");
        let scan_res = scan_ble_sorted(&account, Duration::from_secs(6)).await;
        on_event(BackendEvent::Scanning(false));

        if let Ok(found) = scan_res {
            let target_opt = pick_auto_connect_target(
                &found,
                &state.preferred_device_addr,
                &state.preferred_device_name,
            )
            .map(|i| found[i].clone());
            state.devices = found.into_iter().map(DiscoveredEntry::Ble).collect();
            on_event(BackendEvent::Devices(to_device_views(&state.devices)));

            if let Some(target) = target_opt {
                let had_ble = state
                    .session
                    .as_ref()
                    .is_some_and(|s| s.link_kind() == Some(LinkKind::Ble));
                if state.session.is_some() {
                    disconnect_session(state, on_event, false).await;
                    if had_ble {
                        tokio::time::sleep(Duration::from_millis(450)).await;
                    }
                }
                on_event(BackendEvent::Busy(true));
                emit_status(
                    on_event,
                    0,
                    format!("正在通过 BLE 连接 {} 并远程开启热点...", target.name),
                );
                let (_cancel_tx, cancel_rx) = watch::channel(false);
                match Session::connect_ble(
                    &account,
                    &target,
                    connect_options(&state.device_name),
                    cancel_rx,
                )
                .await
                {
                    Ok(ble_session) => {
                        let known_port = ble_session.peer_lan_port();
                        if ble_session.peer_services().contains_key(LYRA_AP_SERVICE) {
                            match ble_session
                                .request_start_hotspot(Duration::from_secs(15))
                                .await
                            {
                                Ok(creds) => {
                                    let _ = ble_session.close().await;
                                    save_preferred_device(state, on_event, &target);
                                    remote_result = Ok((creds, known_port));
                                }
                                Err(err) => {
                                    let _ = ble_session.close().await;
                                    remote_result = Err(err);
                                }
                            }
                        } else {
                            let _ = ble_session.close().await;
                            remote_result = Err(anyhow::anyhow!(
                                "目标设备 {} 不支持远程开启热点 (LyraAccountApService)",
                                target.name
                            ));
                        }
                    }
                    Err(err) => {
                        remote_result = Err(err);
                    }
                }
                on_event(BackendEvent::Busy(false));
            }
        }
    }

    if let Ok((creds, known_port)) = remote_result {
        on_event(BackendEvent::Busy(true));
        emit_status(
            on_event,
            0,
            format!("已远程开启手机热点「{}」，正在连接电脑 Wi-Fi...", creds.ssid),
        );
        // Save the discovered hotspot SSID so the UI reflects it (never save the password).
        if !creds.ssid.is_empty() && state.hotspot_ssid != creds.ssid {
            state.hotspot_ssid = creds.ssid.clone();
            let mut cfg = settings::load();
            cfg.hotspot_ssid = creds.ssid.clone();
            let _ = settings::save(&cfg);
        }
        let wifi_res = connect_windows_wifi_with_credentials(&creds.ssid, &creds.password);
        if let Err(err) = wifi_res {
            on_event(BackendEvent::Busy(false));
            emit_status(on_event, 3, format!("热点已开启，但自动连接 Wi-Fi 失败: {err:#}"));
            return;
        }
        emit_status(
            on_event,
            0,
            format!("正在等待热点「{}」分配网络网关...", creds.ssid),
        );
        let gw = wait_for_default_gateway(Duration::from_secs(12)).await;
        refresh_interfaces(on_event);

        if let (Some((local_ip, gw_ip)), Some(port)) = (gw, known_port) {
            for attempt in 1..=2 {
                emit_status(
                    on_event,
                    0,
                    format!("正在直连手机热点 LAN KCP ({gw_ip}:{port}, 第 {attempt} 次)..."),
                );
                let endpoint = DeviceEndpoint::new(local_ip, gw_ip, port);
                let (_cancel_tx, cancel_rx) = watch::channel(false);
                match Session::connect(
                    &account,
                    &endpoint,
                    connect_options(&state.device_name),
                    cancel_rx,
                )
                .await
                {
                    Ok(session) => {
                        on_event(BackendEvent::Busy(false));
                        install_session(state, session, on_event, cmd_tx).await;
                        emit_status(
                            on_event,
                            1,
                            format!("已远程开启并连接手机热点「{}」", creds.ssid),
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::info!(
                            target: "hotspot_ui",
                            "hotspot direct LAN KCP attempt {attempt} failed: {err:#}"
                        );
                        if attempt == 1 {
                            tokio::time::sleep(Duration::from_millis(800)).await;
                        }
                    }
                }
            }
        }
        on_event(BackendEvent::Busy(false));
        handle_auto_connect(state, on_event, cmd_tx, true).await;
        return;
    }

    // 2. Fallback: manual hotspot SSID profile if configured.
    let ssid = state.hotspot_ssid.trim().to_owned();
    let remote_err = remote_result.err().map(|e| format!("{e:#}")).unwrap_or_default();
    if !ssid.is_empty() {
        on_event(BackendEvent::Busy(true));
        emit_status(
            on_event,
            2,
            format!("远程开启热点失败（{remote_err}），正在尝试切换已保存热点「{ssid}」..."),
        );
        let connect_res = connect_windows_wifi_profile(&ssid);
        if let Err(err) = connect_res {
            on_event(BackendEvent::Busy(false));
            emit_status(
                on_event,
                3,
                format!("{err:#}（请先确认手机已开启个人热点，且电脑已保存该 Wi-Fi 配置）"),
            );
            return;
        }
        emit_status(on_event, 0, format!("正在等待热点「{ssid}」分配网络网关..."));
        let gw = wait_for_default_gateway(Duration::from_secs(8)).await;
        refresh_interfaces(on_event);
        on_event(BackendEvent::Busy(false));
        if gw.is_none() {
            emit_status(
                on_event,
                2,
                format!("已尝试连接「{ssid}」，但未检测到默认网关，仍将尝试 BLE → LAN 探测..."),
            );
        }
        handle_auto_connect(state, on_event, cmd_tx, true).await;
    } else {
        emit_status(
            on_event,
            3,
            format!("远程开启热点失败: {remote_err}（也可在「设置」中配置已保存的热点名称作为回退）"),
        );
    }
}

async fn handle_scan_ble(state: &mut WorkerState, on_event: &EventCallback) {
    let Some(account) = state.account.clone() else {
        emit_status(on_event, 2, "请先登录小米账号后再扫描 BLE 设备");
        return;
    };
    on_event(BackendEvent::Scanning(true));
    emit_status(on_event, 0, "正在通过 WinRT BLE 扫描附近小米设备 (6s)...");
    let result = async {
        let mut scanner = NearbyScanner::start(
            &account,
            NearbyOptions {
                adapter: None,
                duration: Duration::from_secs(6),
            },
        )
        .await?;
        scanner.wait().await
    }
    .await;
    on_event(BackendEvent::Scanning(false));

    match result {
        Ok(mut found) => {
            found.sort_by_key(|d| {
                (
                    d.advertisement.same_account != Some(true),
                    std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)),
                )
            });
            let count = found.len();
            state.devices = found.into_iter().map(DiscoveredEntry::Ble).collect();
            on_event(BackendEvent::Devices(to_device_views(&state.devices)));
            if count == 0 {
                emit_status(on_event, 2, "未发现小米 BLE 广播（可重试或靠近设备）");
            } else {
                emit_status(on_event, 1, format!("BLE 扫描完成，发现 {count} 台设备"));
            }
        }
        Err(err) => emit_status(on_event, 3, format!("BLE 扫描失败: {err:#}")),
    }
}

async fn handle_scan_mdns(state: &mut WorkerState, on_event: &EventCallback) {
    on_event(BackendEvent::Scanning(true));
    emit_status(on_event, 0, "正在局域网扫描 mDNS 设备 (4s)...");
    let result = discovery::discover_all(Duration::from_secs(4)).await;
    on_event(BackendEvent::Scanning(false));

    match result {
        Ok(found) => {
            let count = found.len();
            state.devices = found.into_iter().map(DiscoveredEntry::Mdns).collect();
            on_event(BackendEvent::Devices(to_device_views(&state.devices)));
            if count == 0 {
                emit_status(
                    on_event,
                    2,
                    "局域网未发现 mDNS 设备；可改用「BLE 扫描」跨网络发现",
                );
            } else {
                emit_status(on_event, 1, format!("mDNS 扫描完成，发现 {count} 台设备"));
            }
        }
        Err(err) => emit_status(on_event, 3, format!("mDNS 扫描失败: {err:#}")),
    }
}

fn connect_options(device_name: &str) -> ConnectOptions {
    ConnectOptions {
        device_name: device_name.to_owned(),
        publish_calling: false,
        ..ConnectOptions::default()
    }
}

async fn install_session(
    state: &mut WorkerState,
    session: Session,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
) {
    disconnect_session(state, on_event, false).await;

    let link = link_kind_label(session.link_kind()).to_owned();
    let endpoint = if session.peer_ip().is_unspecified() {
        String::new()
    } else if let Some(port) = session.peer_port() {
        format!("{}:{port}", session.peer_ip())
    } else {
        session.peer_ip().to_string()
    };
    let peer_name = session.peer_display_name().to_owned();
    let peer_id = session.peer_short_id().to_owned();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let mut events = session.events();
    let on_ev = on_event.clone();
    let tx_back = cmd_tx.clone();
    let is_ble_session = session.link_kind() == Some(LinkKind::Ble);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                ev = events.recv() => match ev {
                    Ok(SessionEvent::Disconnected(reason)) => {
                        emit_status(&on_ev, 2, format!("连接已断开: {reason}"));
                        let _ = tx_back.send(UiCommand::Disconnect);
                        break;
                    }
                    Ok(SessionEvent::Phase(msg)) => {
                        tracing::info!(target: "session_ui", "[phase] {msg}");
                        if msg.starts_with("clipboard content handler failed:") {
                            let detail = msg
                                .strip_prefix("clipboard content handler failed:")
                                .unwrap_or(&msg)
                                .trim();
                            let friendly = if is_ble_session
                                && (detail.contains("Wi-Fi Direct")
                                    || detail.contains("BLE same-account"))
                            {
                                "手机剪贴板需要数据通道拉取完整内容；当前为 BLE 直连，无法拉取。请连接同一 Wi-Fi 后使用「BLE → LAN」或等待短文本预览".to_owned()
                            } else {
                                format!("接收手机剪贴板失败: {detail}")
                            };
                            emit_status(&on_ev, 2, friendly.clone());
                            on_ev(BackendEvent::ClipboardLog(ClipboardLogView {
                                direction: "失败",
                                is_outgoing: false,
                                kind: "提示",
                                timestamp: now_hms(),
                                preview: friendly,
                                copy_value: String::new(),
                                open_path: String::new(),
                            }));
                        } else if msg.starts_with("clipboard metadata decode failed:") {
                            emit_status(&on_ev, 3, format!("解析手机剪贴板失败: {msg}"));
                        }
                    }
                    Ok(SessionEvent::Failed { stage, reason }) => {
                        tracing::warn!(target: "session_ui", "[failed] stage={stage}: {reason}");
                        emit_status(&on_ev, 3, format!("{stage} 失败: {reason}"));
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        }
    });

    let is_direct = session.link_kind() == Some(LinkKind::Direct);
    let is_ble = session.link_kind() == Some(LinkKind::Ble);
    persist_session_adv_key(state, &session);
    state.session = Some(session);
    state.session_watch_stop = Some(stop_tx);
    if is_direct {
        state.touch_direct_activity();
    } else if let Ok(mut g) = state.last_direct_activity.lock() {
        *g = None;
    }

    on_event(BackendEvent::Connected {
        peer_name: peer_name.clone(),
        peer_id,
        link_kind: link.clone(),
        endpoint,
    });
    if is_ble && state.connection_policy == ConnectionPolicy::SmartPower {
        emit_status(
            on_event,
            1,
            format!("已通过 BLE 省电待机连接 {peer_name}（发文件或点「升为高速直连」自动开启 5G Wi-Fi Direct）"),
        );
    } else {
        emit_status(on_event, 1, format!("已通过 {link} 连接 {peer_name}"));
    }

    if state.auto_clipboard {
        start_clipboard(state, on_event).await;
    }
    if state.always_receive_mishare
        && matches!(
            state.session.as_ref().and_then(Session::link_kind),
            Some(LinkKind::Lan | LinkKind::Direct)
        )
    {
        start_recv_loop(state, on_event);
    }
}

async fn handle_connect_device(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
    index: usize,
    mode: &str,
) {
    let Some(account) = state.account.clone() else {
        emit_status(on_event, 2, "请先登录小米账号");
        return;
    };
    let Some(entry) = state.devices.get(index) else {
        emit_status(on_event, 3, "设备列表已变化，请重新扫描");
        return;
    };
    let target = match entry {
        DiscoveredEntry::Ble(dev) => DiscoveredEntry::Ble(dev.clone()),
        DiscoveredEntry::Mdns(ep) => DiscoveredEntry::Mdns(ep.clone()),
    };

    // Release any existing session (especially an active WinRT BLE GATT handle)
    // before opening a new connection to the same phone/tablet.
    let had_ble = state
        .session
        .as_ref()
        .is_some_and(|s| s.link_kind() == Some(LinkKind::Ble));
    if state.session.is_some() {
        disconnect_session(state, on_event, false).await;
        if had_ble && matches!(target, DiscoveredEntry::Ble(_)) {
            tokio::time::sleep(Duration::from_millis(450)).await;
        }
    }

    on_event(BackendEvent::Busy(true));
    let opts = connect_options(&state.device_name);
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let result = match (&target, mode) {
        (DiscoveredEntry::Ble(dev), "lan") => {
            // Single BLE handshake + fast LAN probe + in-place Wi-Fi Direct GO upgrade.
            connect_ble_smart_flow(
                state,
                &account,
                dev,
                ConnectionPolicy::PreferDirect,
                true,
                on_event,
            )
            .await
        }
        (DiscoveredEntry::Ble(dev), "p2p") => {
            connect_ble_smart_flow(
                state,
                &account,
                dev,
                ConnectionPolicy::PreferDirect,
                false,
                on_event,
            )
            .await
        }
        (DiscoveredEntry::Ble(dev), _) => {
            emit_status(on_event, 0, format!("正在通过 WinRT BLE 连接 {}...", dev.name));
            let mut ble_opts = opts;
            #[cfg(target_os = "windows")]
            if let Ok(u) = UpgradeClient::new("").await {
                ble_opts.wifi_capabilities = Some(u.capabilities());
                ble_opts.p2p_device_address = Some(u.address().to_owned());
            }
            Session::connect_ble(&account, dev, ble_opts, cancel_rx).await
        }
        (DiscoveredEntry::Mdns(ep), _) => {
            emit_status(on_event, 0, format!("正在通过 LAN 连接 {} ({}:{})...", ep.name, ep.ip, ep.port));
            Session::connect(&account, ep, opts, cancel_rx).await
        }
    };
    on_event(BackendEvent::Busy(false));

    match result {
        Ok(session) => {
            if let DiscoveredEntry::Ble(ref dev) = target {
                save_preferred_device(state, on_event, dev);
            }
            install_session(state, session, on_event, cmd_tx).await;
        }
        Err(err) => emit_status(on_event, 3, format!("连接失败: {err:#}")),
    }
}

async fn handle_connect_manual_lan(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
    ip_str: &str,
    port_str: &str,
) {
    let Some(account) = state.account.clone() else {
        emit_status(on_event, 2, "请先登录小米账号");
        return;
    };
    let Ok(peer_ip) = ip_str.trim().parse::<Ipv4Addr>() else {
        emit_status(on_event, 3, "IP 地址格式无效");
        return;
    };
    let Ok(peer_port) = port_str.trim().parse::<u16>() else {
        emit_status(on_event, 3, "端口格式无效");
        return;
    };
    if peer_port == 0 {
        emit_status(on_event, 3, "端口必须大于 0");
        return;
    }
    let local_ip = match discovery::find_local_ip_in_subnet(peer_ip, None) {
        Ok(Some(ip)) => ip,
        Ok(None) => {
            emit_status(on_event, 3, format!("没有与 {peer_ip} 同网段的本地网卡"));
            return;
        }
        Err(err) => {
            emit_status(on_event, 3, format!("查找本地网卡失败: {err:#}"));
            return;
        }
    };

    on_event(BackendEvent::Busy(true));
    emit_status(on_event, 0, format!("正在直连 LAN {peer_ip}:{peer_port}..."));
    let endpoint = DeviceEndpoint::new(local_ip, peer_ip, peer_port);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let result = Session::connect(
        &account,
        &endpoint,
        connect_options(&state.device_name),
        cancel_rx,
    )
    .await;
    on_event(BackendEvent::Busy(false));

    match result {
        Ok(session) => install_session(state, session, on_event, cmd_tx).await,
        Err(err) => emit_status(on_event, 3, format!("LAN 直连失败: {err:#}")),
    }
}

async fn disconnect_session(
    state: &mut WorkerState,
    on_event: &EventCallback,
    announce: bool,
) {
    stop_clipboard(state, on_event).await;
    stop_recv_loop(state, on_event);
    if let Some(task) = state.transfer.take() {
        task.cancel();
    }
    if let Some(stop_tx) = state.session_watch_stop.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(session) = state.session.take() {
        if session.link_kind() == Some(LinkKind::Direct) {
            let _ = session.downgrade_to_primary("session closing").await;
        }
        let _ = session.close().await;
    }
    if let Ok(mut g) = state.last_direct_activity.lock() {
        *g = None;
    }
    on_event(BackendEvent::Disconnected);
    on_event(BackendEvent::TransferState {
        active: false,
        receiving_waiting: false,
        progress: 0.0,
        title: String::new(),
        detail: String::new(),
    });
    if announce {
        emit_status(on_event, 0, "已断开设备连接");
    }
}

fn persist_session_adv_key(state: &WorkerState, session: &Session) {
    if let Some(key) = session.peer_adv_key() {
        let short_id = session.peer_short_id();
        if !short_id.is_empty()
            && let Err(err) = state.adv_key_store.insert(&short_id, key)
        {
            tracing::warn!(target: "clipboard", "[clipboard] failed to persist adv_key for {short_id}: {err:#}");
        } else if !short_id.is_empty() {
            tracing::info!(target: "clipboard", "[clipboard] cached adv_key for {short_id} (pure-BLE clipboard recv ready)");
        }
    }
}

async fn start_clipboard(state: &mut WorkerState, on_event: &EventCallback) {
    if state.clipboard.is_some() {
        return;
    }
    let Some(session) = state.session.clone() else {
        on_event(BackendEvent::ClipboardState(false));
        emit_status(on_event, 2, "请先连接设备再开启剪贴板同步");
        return;
    };
    persist_session_adv_key(state, &session);
    let account_uid = state.account.as_ref().map(|a| a.uid.clone());
    let key_store = state.adv_key_store.clone();
    let cache = settings::clipboard_cache_dir();
    match Clipboard::open(&session, &cache).await {
        Ok(clipboard) => {
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let (adv_tx, mut adv_rx) = mpsc::unbounded_channel::<BleAdvClipboardEvent>();
            if let Some(uid) = account_uid {
                let adv_stop = stop_rx.clone();
                let adv_cb = Arc::new(move |ev: BleAdvClipboardEvent| {
                    let _ = adv_tx.send(ev);
                });
                tokio::spawn(async move {
                    if let Err(err) = watch_adv_clipboard(uid, key_store, adv_stop, adv_cb).await {
                        tracing::warn!(target: "clipboard", "[clipboard] BLE adv clipboard watcher failed: {err:#}");
                    }
                });
            }
            let mut incoming = clipboard.subscribe();
            let mut clip_closed = clipboard.closed();
            let clip_for_poll = clipboard.clone();
            let on_ev = on_event.clone();
            tokio::spawn(async move {
                let mut last_seq = clipboard_win::sequence_number();
                let mut last_text: Option<String> = None;
                let mut last_inbound_at: Option<Instant> = None;
                let mut poll = tokio::time::interval(Duration::from_millis(350));
                poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        changed = clip_closed.changed() => {
                            if changed.is_ok() {
                                let state_now = clip_closed.borrow().clone();
                                if let hyperclix_core::clipboard::ClipboardState::Closed(reason) = state_now {
                                    tracing::warn!(target: "clipboard_ui", "[clipboard] receiver closed: {reason}");
                                    on_ev(BackendEvent::ClipboardState(false));
                                    emit_status(&on_ev, 2, format!("剪贴板同步已停止: {reason}"));
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        adv_ev = adv_rx.recv() => {
                            if let Some(adv_ev) = adv_ev {
                                match adv_ev.inline {
                                    Some(content) => {
                                        let text_payload = match (content.text, content.html) {
                                            (Some(text), _) => Some(("文本 · BLE", text)),
                                            (None, Some(html)) => {
                                                let stripped = strip_html_tags(&html);
                                                let chosen = if stripped.is_empty() { html } else { stripped };
                                                Some(("HTML · BLE", chosen))
                                            }
                                            (None, None) => None,
                                        };
                                        if let Some((kind, text)) = text_payload {
                                            let is_dup = last_text.as_deref() == Some(text.as_str())
                                                && last_inbound_at.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                                            if !is_dup {
                                                match clipboard_win::write_text(&text) {
                                                    Ok(()) => {
                                                        last_text = Some(text.clone());
                                                        last_inbound_at = Some(Instant::now());
                                                        last_seq = clipboard_win::sequence_number();
                                                    }
                                                    Err(err) => {
                                                        tracing::warn!(target: "clipboard_ui", "write_text (BLE adv) failed: {err:#}");
                                                        emit_status(&on_ev, 3, format!("写入 Windows 剪贴板失败: {err:#}"));
                                                    }
                                                }
                                                on_ev(BackendEvent::ClipboardLog(ClipboardLogView {
                                                    direction: "收到",
                                                    is_outgoing: false,
                                                    kind,
                                                    timestamp: now_hms(),
                                                    preview: preview_text(&text),
                                                    copy_value: text,
                                                    open_path: String::new(),
                                                }));
                                            }
                                        }
                                    }
                                    None => {
                                        emit_status(
                                            &on_ev,
                                            0,
                                            "检测到手机复制了长文本/图片/文件，可升级 LAN / 直连拉取完整内容",
                                        );
                                    }
                                }
                            }
                        }
                        ev = incoming.recv() => match ev {
                            Ok(content) => {
                                let text_payload = match (content.text, content.html) {
                                    (Some(text), _) => Some(("文本", text)),
                                    (None, Some(html)) => {
                                        let stripped = strip_html_tags(&html);
                                        let chosen = if stripped.is_empty() { html } else { stripped };
                                        Some(("HTML", chosen))
                                    }
                                    (None, None) => None,
                                };
                                if let Some((kind, text)) = text_payload {
                                    let is_dup = last_text.as_deref() == Some(text.as_str())
                                        && last_inbound_at.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                                    if !is_dup {
                                        match clipboard_win::write_text(&text) {
                                            Ok(()) => {
                                                last_text = Some(text.clone());
                                                last_inbound_at = Some(Instant::now());
                                                last_seq = clipboard_win::sequence_number();
                                            }
                                            Err(err) => {
                                                tracing::warn!(target: "clipboard_ui", "write_text failed: {err:#}");
                                                emit_status(&on_ev, 3, format!("写入 Windows 剪贴板失败: {err:#}"));
                                            }
                                        }
                                        on_ev(BackendEvent::ClipboardLog(ClipboardLogView {
                                            direction: "收到",
                                            is_outgoing: false,
                                            kind,
                                            timestamp: now_hms(),
                                            preview: preview_text(&text),
                                            copy_value: text,
                                            open_path: String::new(),
                                        }));
                                    }
                                }
                                for file in content.files {
                                    let path_str = file.path.to_string_lossy().into_owned();
                                    on_ev(BackendEvent::ClipboardLog(ClipboardLogView {
                                        direction: "收到",
                                        is_outgoing: false,
                                        kind: "文件",
                                        timestamp: now_hms(),
                                        preview: format!(
                                            "{} ({})",
                                            file.path
                                                .file_name()
                                                .map(|n| n.to_string_lossy().into_owned())
                                                .unwrap_or_else(|| path_str.clone()),
                                            file.mime_type
                                        ),
                                        copy_value: String::new(),
                                        open_path: path_str,
                                    }));
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        },
                        _ = poll.tick() => {
                            let seq = clipboard_win::sequence_number();
                            if seq != last_seq {
                                last_seq = seq;
                                if let Ok(Some(text)) = clipboard_win::read_text()
                                    && !text.is_empty()
                                    && last_text.as_deref() != Some(text.as_str())
                                {
                                    match clip_for_poll.send_text(&text).await {
                                        Ok(()) => {
                                            last_text = Some(text.clone());
                                            on_ev(BackendEvent::ClipboardLog(ClipboardLogView {
                                                direction: "发出",
                                                is_outgoing: true,
                                                kind: "文本",
                                                timestamp: now_hms(),
                                                preview: preview_text(&text),
                                                copy_value: text,
                                                open_path: String::new(),
                                            }));
                                        }
                                        Err(err) => {
                                            tracing::warn!(target: "clipboard_ui", "send_text failed: {err:#}");
                                            emit_status(&on_ev, 3, format!("推送剪贴板到手机失败: {err:#}"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });

            state.clipboard = Some(ActiveClipboard {
                handle: clipboard,
                stop_tx,
            });
            on_event(BackendEvent::ClipboardState(true));
            emit_status(on_event, 1, "跨设备剪贴板双向同步已开启");
        }
        Err(err) => {
            on_event(BackendEvent::ClipboardState(false));
            emit_status(on_event, 3, format!("开启剪贴板同步失败: {err:#}"));
        }
    }
}

async fn stop_clipboard(state: &mut WorkerState, on_event: &EventCallback) {
    if let Some(active) = state.clipboard.take() {
        let _ = active.stop_tx.send(true);
        let _ = active.handle.close().await;
    }
    on_event(BackendEvent::ClipboardState(false));
}

async fn handle_send_clipboard_text(
    state: &WorkerState,
    on_event: &EventCallback,
    text: &str,
) {
    let Some(ref active) = state.clipboard else {
        emit_status(on_event, 2, "请先开启剪贴板双向同步");
        return;
    };
    if text.is_empty() {
        return;
    }
    match active.handle.send_text(text).await {
        Ok(()) => {
            on_event(BackendEvent::ClipboardLog(ClipboardLogView {
                direction: "发出",
                is_outgoing: true,
                kind: "文本",
                timestamp: now_hms(),
                preview: preview_text(text),
                copy_value: text.to_owned(),
                open_path: String::new(),
            }));
            emit_status(on_event, 1, "已发送文本到对端剪贴板");
        }
        Err(err) => emit_status(on_event, 3, format!("发送文本失败: {err:#}")),
    }
}

async fn handle_send_clipboard_files(
    state: &WorkerState,
    on_event: &EventCallback,
    paths: Vec<PathBuf>,
) {
    let Some(ref active) = state.clipboard else {
        emit_status(on_event, 2, "请先开启剪贴板双向同步");
        return;
    };
    if paths.is_empty() {
        return;
    }
    let mut files = Vec::with_capacity(paths.len());
    for path in &paths {
        let mime_type = mime_guess::from_path(path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned();
        files.push(ClipboardFile {
            path: path.clone(),
            mime_type,
        });
    }
    let count = files.len();
    match active
        .handle
        .publish(&ClipboardContent {
            files,
            ..Default::default()
        })
        .await
    {
        Ok(()) => {
            let label = paths
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
                .join(", ");
            on_event(BackendEvent::ClipboardLog(ClipboardLogView {
                direction: "发出",
                is_outgoing: true,
                kind: "文件",
                timestamp: now_hms(),
                preview: format!("{count} 个文件: {label}"),
                copy_value: String::new(),
                open_path: paths
                    .first()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            }));
            emit_status(on_event, 1, format!("已发布 {count} 个文件到跨设备剪贴板"));
        }
        Err(err) => emit_status(on_event, 3, format!("发送剪贴板文件失败: {err:#}")),
    }
}

fn watch_transfer(
    task: TransferTask,
    direction: &'static str,
    on_event: EventCallback,
    fallback_dir: Option<PathBuf>,
) {
    watch_transfer_tracked(
        task,
        direction,
        on_event,
        fallback_dir,
        Arc::new(Mutex::new(None)),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
}

fn watch_transfer_tracked(
    task: TransferTask,
    direction: &'static str,
    on_event: EventCallback,
    fallback_dir: Option<PathBuf>,
    last_activity: Arc<Mutex<Option<Instant>>>,
    active_count: Arc<std::sync::atomic::AtomicUsize>,
) {
    let mut events = task.subscribe();
    active_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut g) = last_activity.lock() {
        *g = Some(Instant::now());
    }
    tokio::spawn(async move {
        struct ActiveGuard {
            count: Arc<std::sync::atomic::AtomicUsize>,
            last: Arc<Mutex<Option<Instant>>>,
        }
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                self.count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut g) = self.last.lock() {
                    *g = Some(Instant::now());
                }
            }
        }
        let _guard = ActiveGuard {
            count: active_count,
            last: last_activity.clone(),
        };
        let mut waiting = direction == "接收";
        loop {
            match events.recv().await {
                Ok(TransferEvent::Preparing) => on_event(BackendEvent::TransferState {
                    active: true,
                    receiving_waiting: waiting,
                    progress: 0.0,
                    title: format!("正在准备{direction}..."),
                    detail: String::new(),
                }),
                Ok(TransferEvent::WaitingForIncoming) => {
                    waiting = true;
                    on_event(BackendEvent::TransferState {
                        active: true,
                        receiving_waiting: true,
                        progress: 0.0,
                        title: "等待对端发送文件...".into(),
                        detail: "请在手机或平板上选择文件并发送到本机".into(),
                    });
                }
                Ok(TransferEvent::WaitingForPhone) => on_event(BackendEvent::TransferState {
                    active: true,
                    receiving_waiting: false,
                    progress: 0.0,
                    title: "等待对端确认接收...".into(),
                    detail: String::new(),
                }),
                Ok(TransferEvent::Offer(files)) => {
                    waiting = false;
                    if let Ok(mut g) = last_activity.lock() {
                        *g = Some(Instant::now());
                    }
                    let total: u64 = files.iter().map(|f| f.size).sum();
                    on_event(BackendEvent::TransferState {
                        active: true,
                        receiving_waiting: false,
                        progress: 0.0,
                        title: format!("{direction} {} 个文件", files.len()),
                        detail: format!("总大小 {}", format_bytes(total)),
                    });
                }
                Ok(TransferEvent::Progress {
                    filename,
                    transferred,
                    total,
                    file_index,
                    file_count,
                }) => {
                    waiting = false;
                    if let Ok(mut g) = last_activity.lock() {
                        *g = Some(Instant::now());
                    }
                    let progress = if total > 0 {
                        (transferred as f64 / total as f64).clamp(0.0, 1.0) as f32
                    } else {
                        1.0
                    };
                    on_event(BackendEvent::TransferState {
                        active: true,
                        receiving_waiting: false,
                        progress,
                        title: format!("[{file_index}/{file_count}] {filename}"),
                        detail: format!(
                            "{:.0}% · {} / {}",
                            progress * 100.0,
                            format_bytes(transferred),
                            format_bytes(total)
                        ),
                    });
                }
                Ok(TransferEvent::Complete(summary)) => {
                    let first_path = summary
                        .files
                        .first()
                        .map(|f| f.path.to_string_lossy().into_owned())
                        .or_else(|| {
                            fallback_dir.map(|d| d.to_string_lossy().into_owned())
                        })
                        .unwrap_or_default();
                    on_event(BackendEvent::TransferState {
                        active: false,
                        receiving_waiting: false,
                        progress: 1.0,
                        title: String::new(),
                        detail: String::new(),
                    });
                    on_event(BackendEvent::TransferLog(TransferLogView {
                        direction,
                        title: format!(
                            "{} 个文件 ({})",
                            summary.files.len(),
                            format_bytes(summary.bytes)
                        ),
                        detail: format!("{} · 已完成", now_hms()),
                        open_path: first_path,
                        is_error: false,
                    }));
                    emit_status(&on_event, 1, format!("MiShare {direction}完成"));
                    break;
                }
                Ok(TransferEvent::Cancelled) => {
                    on_event(BackendEvent::TransferState {
                        active: false,
                        receiving_waiting: false,
                        progress: 0.0,
                        title: String::new(),
                        detail: String::new(),
                    });
                    break;
                }
                Ok(TransferEvent::Failed(err)) => {
                    on_event(BackendEvent::TransferState {
                        active: false,
                        receiving_waiting: false,
                        progress: 0.0,
                        title: String::new(),
                        detail: String::new(),
                    });
                    on_event(BackendEvent::TransferLog(TransferLogView {
                        direction,
                        title: format!("{direction}失败"),
                        detail: err.clone(),
                        open_path: String::new(),
                        is_error: true,
                    }));
                    emit_status(&on_event, 3, format!("MiShare {direction}失败: {err}"));
                    break;
                }
                Ok(TransferEvent::FileComplete(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

async fn handle_send_mishare(
    state: &mut WorkerState,
    on_event: &EventCallback,
    paths: Vec<PathBuf>,
) {
    let Some(mut session) = state.session.clone() else {
        emit_status(on_event, 2, "请先连接设备");
        return;
    };
    if paths.is_empty() {
        return;
    }
    if session.link_kind() == Some(LinkKind::Ble) {
        if handle_upgrade_to_direct(state, on_event).await.is_err() {
            return;
        }
        let Some(upgraded) = state.session.clone() else {
            return;
        };
        session = upgraded;
    }
    if !matches!(session.link_kind(), Some(LinkKind::Lan | LinkKind::Direct)) {
        emit_status(on_event, 2, "MiShare 需要 LAN 或 Wi-Fi Direct 直连");
        return;
    }
    state.touch_direct_activity();
    let mishare = MiShare::new(session, state.device_name.clone());
    let task = mishare.send_files(paths);
    state.transfer = Some(task.clone());
    watch_transfer_tracked(
        task,
        "发送",
        on_event.clone(),
        None,
        state.last_direct_activity.clone(),
        state.active_transfer_count.clone(),
    );
}

fn stop_recv_loop(state: &mut WorkerState, on_event: &EventCallback) {
    if let Some(stop_tx) = state.recv_loop_stop.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(task) = state
        .recv_current_task
        .lock()
        .ok()
        .and_then(|mut g| g.take())
    {
        task.cancel();
    }
    on_event(BackendEvent::TransferState {
        active: false,
        receiving_waiting: false,
        progress: 0.0,
        title: String::new(),
        detail: String::new(),
    });
}

fn start_recv_loop(state: &mut WorkerState, on_event: &EventCallback) {
    if state.recv_loop_stop.is_some() {
        return;
    }
    let Some(session) = state.session.clone() else {
        return;
    };
    if !matches!(session.link_kind(), Some(LinkKind::Lan | LinkKind::Direct)) {
        return;
    }
    let (stop_tx, mut stop_rx) = watch::channel(false);
    state.recv_loop_stop = Some(stop_tx);
    let device_name = state.device_name.clone();
    let dest = state.download_dir.clone();
    let on_ev = on_event.clone();
    let current_slot = state.recv_current_task.clone();
    let last_activity = state.last_direct_activity.clone();
    let active_count = state.active_transfer_count.clone();

    on_ev(BackendEvent::TransferState {
        active: false,
        receiving_waiting: true,
        progress: 0.0,
        title: String::new(),
        detail: String::new(),
    });

    tokio::spawn(async move {
        let _ = std::fs::create_dir_all(&dest);
        let mishare = MiShare::new(session.clone(), device_name);
        loop {
            if *stop_rx.borrow()
                || !matches!(session.link_kind(), Some(LinkKind::Lan | LinkKind::Direct))
            {
                break;
            }
            let task = mishare.receive_files(dest.clone(), false);
            if let Ok(mut guard) = current_slot.lock() {
                *guard = Some(task.clone());
            }
            let mut events = task.subscribe();
            let mut saw_error = false;
            let mut in_transfer = false;
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            if in_transfer {
                                active_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            task.cancel();
                            if let Ok(mut guard) = current_slot.lock() {
                                *guard = None;
                            }
                            on_ev(BackendEvent::TransferState {
                                active: false,
                                receiving_waiting: false,
                                progress: 0.0,
                                title: String::new(),
                                detail: String::new(),
                            });
                            return;
                        }
                    }
                    ev = events.recv() => match ev {
                        Ok(TransferEvent::Preparing) | Ok(TransferEvent::WaitingForIncoming) => {
                            on_ev(BackendEvent::TransferState {
                                active: false,
                                receiving_waiting: true,
                                progress: 0.0,
                                title: String::new(),
                                detail: String::new(),
                            });
                        }
                        Ok(TransferEvent::Offer(files)) => {
                            if !in_transfer {
                                in_transfer = true;
                                active_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            if let Ok(mut g) = last_activity.lock() {
                                *g = Some(Instant::now());
                            }
                            let total: u64 = files.iter().map(|f| f.size).sum();
                            on_ev(BackendEvent::TransferState {
                                active: true,
                                receiving_waiting: true,
                                progress: 0.0,
                                title: format!("正在接收 {} 个文件", files.len()),
                                detail: format!("总大小 {}", format_bytes(total)),
                            });
                        }
                        Ok(TransferEvent::Progress {
                            filename,
                            transferred,
                            total,
                            file_index,
                            file_count,
                        }) => {
                            if let Ok(mut g) = last_activity.lock() {
                                *g = Some(Instant::now());
                            }
                            let progress = if total > 0 {
                                (transferred as f64 / total as f64).clamp(0.0, 1.0) as f32
                            } else {
                                1.0
                            };
                            on_ev(BackendEvent::TransferState {
                                active: true,
                                receiving_waiting: true,
                                progress,
                                title: format!("[{file_index}/{file_count}] {filename}"),
                                detail: format!(
                                    "{:.0}% · {} / {}",
                                    progress * 100.0,
                                    format_bytes(transferred),
                                    format_bytes(total)
                                ),
                            });
                        }
                        Ok(TransferEvent::Complete(summary)) => {
                            if in_transfer {
                                in_transfer = false;
                                active_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            if let Ok(mut g) = last_activity.lock() {
                                *g = Some(Instant::now());
                            }
                            let first_path = summary
                                .files
                                .first()
                                .map(|f| f.path.to_string_lossy().into_owned())
                                .unwrap_or_else(|| dest.to_string_lossy().into_owned());
                            on_ev(BackendEvent::TransferState {
                                active: false,
                                receiving_waiting: true,
                                progress: 0.0,
                                title: String::new(),
                                detail: String::new(),
                            });
                            on_ev(BackendEvent::TransferLog(TransferLogView {
                                direction: "接收",
                                title: format!(
                                    "{} 个文件 ({})",
                                    summary.files.len(),
                                    format_bytes(summary.bytes)
                                ),
                                detail: format!("{} · 已完成", now_hms()),
                                open_path: first_path,
                                is_error: false,
                            }));
                            emit_status(&on_ev, 1, "MiShare 接收完成，继续常驻等待新文件");
                            break;
                        }
                        Ok(TransferEvent::Cancelled) => {
                            if in_transfer {
                                in_transfer = false;
                                active_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            on_ev(BackendEvent::TransferState {
                                active: false,
                                receiving_waiting: !*stop_rx.borrow(),
                                progress: 0.0,
                                title: String::new(),
                                detail: String::new(),
                            });
                            break;
                        }
                        Ok(TransferEvent::Failed(err)) => {
                            if in_transfer {
                                in_transfer = false;
                                active_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            saw_error = true;
                            on_ev(BackendEvent::TransferState {
                                active: false,
                                receiving_waiting: !*stop_rx.borrow(),
                                progress: 0.0,
                                title: String::new(),
                                detail: String::new(),
                            });
                            on_ev(BackendEvent::TransferLog(TransferLogView {
                                direction: "接收",
                                title: "接收失败".into(),
                                detail: err.clone(),
                                open_path: String::new(),
                                is_error: true,
                            }));
                            tracing::warn!(target: "mishare_ui", "always-on receive failed: {err}");
                            break;
                        }
                        Ok(TransferEvent::WaitingForPhone) | Ok(TransferEvent::FileComplete(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            if let Ok(mut guard) = current_slot.lock() {
                *guard = None;
            }
            if *stop_rx.borrow()
                || !matches!(session.link_kind(), Some(LinkKind::Lan | LinkKind::Direct))
            {
                break;
            }
            if saw_error {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }
        on_ev(BackendEvent::TransferState {
            active: false,
            receiving_waiting: false,
            progress: 0.0,
            title: String::new(),
            detail: String::new(),
        });
    });
}

async fn handle_recv_mishare(
    state: &mut WorkerState,
    on_event: &EventCallback,
    dest: PathBuf,
) {
    let Some(session) = state.session.clone() else {
        emit_status(on_event, 2, "请先通过 LAN 连接设备");
        return;
    };
    if !matches!(session.link_kind(), Some(LinkKind::Lan | LinkKind::Direct)) {
        emit_status(on_event, 2, "MiShare 需要 LAN 连接，请先使用「BLE → LAN」或手动直连");
        return;
    }
    if state.always_receive_mishare {
        start_recv_loop(state, on_event);
        return;
    }
    let mishare = MiShare::new(session, state.device_name.clone());
    let task = mishare.receive_files(dest.clone(), false);
    state.transfer = Some(task.clone());
    watch_transfer(task, "接收", on_event.clone(), Some(dest));
}

fn load_qr_rgba(path: &Path) -> Result<QrImageData> {
    let img = image::open(path)
        .with_context(|| format!("failed to open QR image {}", path.display()))?
        .to_rgba8();
    let (width, height) = img.dimensions();
    Ok(QrImageData {
        width,
        height,
        rgba: img.into_raw(),
    })
}

async fn handle_start_qr_login(
    state: &mut WorkerState,
    on_event: &EventCallback,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
    region_index: i32,
    profile_index: i32,
) {
    if let Some(prev) = state.qr_cancel.take() {
        let _ = prev.send(true);
    }
    let region = region_from_index(region_index);
    let profile = profile_from_index(profile_index);
    let store = AccountStore::default_store();
    let staging = match store.new_staging_dir() {
        Ok(d) => d,
        Err(err) => {
            emit_status(on_event, 3, format!("创建临时目录失败: {err:#}"));
            return;
        }
    };

    emit_status(on_event, 0, "正在向 Xiaomi 获取登录二维码...");
    let qr = match QrLogin::begin(&staging, "miconnect", region, "zh_CN").await {
        Ok(qr) => qr,
        Err(err) => {
            emit_status(on_event, 3, format!("获取二维码失败: {err:#}"));
            on_event(BackendEvent::QrState {
                active: false,
                status: format!("获取失败: {err:#}"),
                image: None,
            });
            return;
        }
    };

    let image = match load_qr_rgba(&qr.image_path) {
        Ok(img) => Some(img),
        Err(err) => {
            emit_status(on_event, 2, format!("二维码解码失败，已尝试系统打开: {err:#}"));
            let _ = open::that(&qr.image_path);
            None
        }
    };
    on_event(BackendEvent::QrState {
        active: true,
        status: format!("请使用手机小米账号扫码确认登录（{} 秒内有效）", qr.expires_in.as_secs()),
        image,
    });

    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    state.qr_cancel = Some(cancel_tx);
    let on_ev = on_event.clone();
    let tx_back = cmd_tx.clone();
    tokio::spawn(async move {
        let result: Result<(AccountRecord, Account)> = tokio::select! {
            _ = cancel_rx.changed() => Err(anyhow::anyhow!("cancelled")),
            res = async {
                let creds = qr.wait().await?;
                ensure!(creds.sid == "miconnect", "unexpected sid {}", creds.sid);
                on_ev(BackendEvent::QrState {
                    active: true,
                    status: "扫码已确认，正在签发设备证书...".into(),
                    image: None,
                });
                store.complete_login(&staging, &creds, profile).await
            } => res,
        };
        match result {
            Ok((rec, _acc)) => {
                on_ev(BackendEvent::QrState {
                    active: false,
                    status: format!("登录成功：{}", rec.id),
                    image: None,
                });
                let _ = tx_back.send(UiCommand::Init);
            }
            Err(err) if format!("{err}") == "cancelled" => {}
            Err(err) => {
                on_ev(BackendEvent::QrState {
                    active: false,
                    status: format!("登录失败: {err:#}"),
                    image: None,
                });
                emit_status(&on_ev, 3, format!("扫码登录失败: {err:#}"));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{build_wlan_profile_xml, escape_xml, pick_auto_connect_target, strip_html_tags};
    use hyperclix_core::proximity::BleDevice;

    fn fake_ble(name: &str, addr: &str, ty: u8, rssi: i16, same: Option<bool>) -> BleDevice {
        let mut dev = BleDevice::from_address(addr, "random");
        dev.name = name.into();
        dev.rssi = Some(rssi);
        dev.advertisement.device_type = ty;
        dev.advertisement.name = Some(name.into());
        dev.advertisement.same_account = same;
        dev
    }

    #[test]
    fn strips_simple_html_and_entities() {
        assert_eq!(
            strip_html_tags("<p>Hello&nbsp;<b>World</b> &amp; 你好</p>"),
            "Hello World & 你好"
        );
    }

    #[test]
    fn picks_preferred_then_same_account_phone() {
        let list = vec![
            fake_ble("Stranger Phone", "AA:00:00:00:00:01", 1, -30, Some(false)),
            fake_ble("Xiaomi Pad 7S Pro", "BB:00:00:00:00:02", 2, -35, Some(true)),
            fake_ble("Xiaomi 17 Ultra", "CC:00:00:00:00:03", 1, -55, Some(true)),
        ];
        // No preference -> picks phone over tablet (never stranger)
        assert_eq!(pick_auto_connect_target(&list, "", ""), Some(2));
        // Explicit preference for tablet -> picks tablet
        assert_eq!(
            pick_auto_connect_target(&list, "bb:00:00:00:00:02", ""),
            Some(1)
        );
        // Only strangers -> None
        let strangers = vec![fake_ble("Other", "AA:00:00:00:00:01", 1, -30, Some(false))];
        assert_eq!(pick_auto_connect_target(&strangers, "", ""), None);
    }

    #[test]
    fn escapes_xml_and_builds_wlan_profile() {
        assert_eq!(escape_xml("A&B<C>\"D'"), "A&amp;B&lt;C&gt;&quot;D&apos;");
        let wpa = build_wlan_profile_xml("Phone&AP", "p<w>d&1");
        assert!(wpa.contains("<name>Phone&amp;AP</name>"));
        assert!(wpa.contains("<authentication>WPA2PSK</authentication>"));
        assert!(wpa.contains("<keyMaterial>p&lt;w&gt;d&amp;1</keyMaterial>"));
        let open = build_wlan_profile_xml("OpenAP", "");
        assert!(open.contains("<authentication>open</authentication>"));
        assert!(!open.contains("keyMaterial"));
    }
}
