#[cfg(target_os = "windows")]
mod clipboard_win;

use anyhow::{Context, Result, bail, ensure};
use hyperclix_core::{
    Account, AccountStore, ConnectOptions, DeviceProfile, QrLogin, ServiceRegion, Session,
    SessionEvent,
    clipboard::{Clipboard, ClipboardContent, ClipboardFile},
    discovery::{self, DeviceEndpoint},
    mishare::{MiShare, TransferEvent},
    proximity::{BleDevice, NearbyOptions, NearbyScanner},
};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;

fn print_help() {
    println!(
        "\
hyperclix-win-cli - Windows CLI for HyperClix Lyra protocol stack

USAGE:
    hyperclix-win-cli <COMMAND> [OPTIONS]

COMMANDS:
    status                          Show saved Xiaomi accounts and local LAN interfaces
    login [--region cn|sg|de|ru|i2|us] [--profile pc|other-pc]
                                    Start Xiaomi QR login (opens qr.png) and issue device certs
    scan [-d <secs>]                Scan nearby Xiaomi/Lyra devices via WinRT BLE
    mdns [-d <secs>]                Discover nearby Xiaomi/Lyra devices on LAN via mDNS
    connect-ble [--match <str>] [-d <secs>] [--listen <secs>]
                                    Authenticate encrypted Lyra session over WinRT BLE (no pairing)
    connect-lan [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>] [--listen <secs>]
                                    Connect via BLE->LAN bootstrap or direct LAN KCP endpoint
    connect-p2p [--match <str>] [-d <secs>] [--timeout <secs>] [--listen <secs>]
                                    Connect over BLE and upgrade to concurrent Wi-Fi Direct (PC = GO, 5 GHz Ch 149)
    dump-services [--mode ble|lan] [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>]
                  [-d <secs>] [--listen <secs>] [--out <file>] [--raw-hex]
                                    Dump peer Networking DeviceInfo, all advertised services, and unknown protobuf fields
    hotspot-status [--mode ble|lan] [--match <str>] [-d <secs>]
                                    Query peer phone cellular/network status via LyraAccountApService (2703)
    start-hotspot [--mode ble|lan] [--match <str>] [-d <secs>] [--timeout <secs>] [--show-password]
                                    Remotely enable peer phone hotspot over BLE/LAN (redacts password by default)
    clipboard [--mode ble|lan] [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>]
              [--text <str>] [--file <path>...] [--no-system] [--listen <secs>] [-d <secs>]
                                    Universal Clipboard sync (default: BLE, works without same Wi-Fi)
                                    Use --listen 0 to stay connected until Ctrl+C
    send-file <file>... [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>] [-d <secs>]
                                    Send file(s) to peer over LAN using MiShare (MiExpress)
    recv-file [--out <dir>] [--flat] [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>] [-d <secs>]
                                    Receive file(s) from peer over LAN using MiShare (MiExpress)"
    );
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn flag_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(val) = args.get(i + 1) {
                out.push(val.clone());
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn positional_args(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if value_flags.contains(&token) {
            i += 2;
            continue;
        }
        if bool_flags.contains(&token) {
            i += 1;
            continue;
        }
        if token.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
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

fn default_download_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let downloads = Path::new(&profile).join("Downloads").join("HyperClix");
        return downloads;
    }
    PathBuf::from("HyperClix-Downloads")
}

async fn require_active_account() -> Result<(hyperclix_core::AccountRecord, Account)> {
    let store = AccountStore::default_store();
    store
        .load_active()
        .await?
        .context("No saved Xiaomi account found. Run `hyperclix-win-cli login` first.")
}

fn pick_ble_device<'a>(devices: &'a [BleDevice], query: Option<&str>) -> Option<&'a BleDevice> {
    if let Some(q) = query {
        let needle = q.trim().to_ascii_lowercase();
        return devices.iter().find(|d| {
            d.address.to_ascii_lowercase().contains(&needle)
                || d.name.to_ascii_lowercase().contains(&needle)
        });
    }
    devices
        .iter()
        .filter(|d| d.advertisement.same_account == Some(true))
        .max_by_key(|d| d.rssi.unwrap_or(i16::MIN))
        .or_else(|| devices.iter().max_by_key(|d| d.rssi.unwrap_or(i16::MIN)))
}

fn default_options() -> ConnectOptions {
    ConnectOptions {
        device_name: "HyperClix Windows".into(),
        publish_calling: false,
        ..ConnectOptions::default()
    }
}

fn print_session_summary(session: &Session) {
    println!("\n=== Authenticated Lyra Session Online ===");
    println!("  log_id          : {}", session.log_id());
    println!("  link_kind       : {:?}", session.link_kind());
    println!("  peer_name       : {}", session.peer_display_name());
    println!("  peer_short_id   : {}", session.peer_short_id());
    println!("  peer_device_id  : {}", session.peer_device_id());
    println!("  peer_device_type: {}", session.peer_device_type());
    println!("  local_ip        : {}", session.local_ip());
    println!(
        "  peer_endpoint   : {}:{:?}",
        session.peer_ip(),
        session.peer_port()
    );
    println!("  supports_calling: {}", session.peer_supports_calling());
}

async fn connect_session_from_args(
    args: &[String],
    record: &hyperclix_core::AccountRecord,
    account: &Account,
    default_mode: &str,
) -> Result<(Session, watch::Sender<bool>)> {
    let peer_ip_arg = flag_value(args, "--ip");
    let peer_port_arg = flag_value(args, "--port");
    let local_ip_arg = flag_value(args, "--local-ip");
    let query = flag_value(args, "--match");
    let mode = flag_value(args, "--mode")
        .unwrap_or_else(|| default_mode.to_owned())
        .to_ascii_lowercase();
    let duration_secs: u64 = flag_value(args, "-d")
        .or_else(|| flag_value(args, "--duration"))
        .unwrap_or_else(|| "8".into())
        .parse()?;

    let (cancel_tx, cancel_rx) = watch::channel(false);

    if let (Some(ip_str), Some(port_str)) = (peer_ip_arg, peer_port_arg) {
        let peer_ip: Ipv4Addr = ip_str.parse().context("invalid --ip")?;
        let peer_port: u16 = port_str.parse().context("invalid --port")?;
        ensure!(peer_port != 0, "--port must be non-zero");
        let local_ip = match local_ip_arg {
            Some(s) => s.parse().context("invalid --local-ip")?,
            None => discovery::find_local_ip_in_subnet(peer_ip, None)?
                .with_context(|| format!("no local LAN interface matches subnet of {peer_ip}"))?,
        };
        let endpoint = DeviceEndpoint::new(local_ip, peer_ip, peer_port);
        println!(
            "Connecting encrypted Lyra LAN KCP session (account={}): local={local_ip} -> peer={peer_ip}:{peer_port}",
            record.id
        );
        let session = Session::connect(account, &endpoint, default_options(), cancel_rx).await?;
        return Ok((session, cancel_tx));
    }

    ensure!(
        mode == "ble" || mode == "lan",
        "unknown --mode `{mode}` (expected ble|lan)"
    );

    println!(
        "Scanning WinRT BLE for {}s using account {}...",
        duration_secs, record.id
    );
    let mut scanner = NearbyScanner::start(
        account,
        NearbyOptions {
            adapter: None,
            duration: Duration::from_secs(duration_secs),
        },
    )
    .await?;
    let devices = scanner.wait().await?;
    let Some(target) = pick_ble_device(&devices, query.as_deref()) else {
        bail!(
            "No matching Xiaomi/Lyra BLE device found (saw {} device(s))",
            devices.len()
        );
    };

    if mode == "lan" {
        let preferred_local: Ipv4Addr = match local_ip_arg {
            Some(s) => s.parse().context("invalid --local-ip")?,
            None => Ipv4Addr::UNSPECIFIED,
        };
        println!(
            "Bootstrapping {} ({}, same_account={:?}) over WinRT BLE -> LAN...",
            target.name, target.address, target.advertisement.same_account
        );
        let session = Session::connect_ble_to_lan(
            account,
            target,
            preferred_local,
            default_options(),
            cancel_rx,
        )
        .await?;
        Ok((session, cancel_tx))
    } else {
        println!(
            "Connecting encrypted Lyra session over WinRT BLE to {} ({}, addr_type={}, same_account={:?})...",
            target.name, target.address, target.address_type, target.advertisement.same_account
        );
        let session = Session::connect_ble(account, target, default_options(), cancel_rx).await?;
        Ok((session, cancel_tx))
    }
}

async fn monitor_session(session: &Session, listen_secs: u64) {
    print_session_summary(session);
    println!("  listening       : {listen_secs}s for session events...");

    let mut events = session.events();
    let deadline = tokio::time::sleep(Duration::from_secs(listen_secs));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = events.recv() => match ev {
                Ok(SessionEvent::Disconnected(reason)) => {
                    println!("  [EVENT] Disconnected: {reason}");
                    break;
                }
                Ok(event) => println!("  [EVENT] {event:?}"),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    println!("  [EVENT] lagged {n} events");
                }
            }
        }
    }
}

async fn cmd_status() -> Result<()> {
    let store = AccountStore::default_store();
    let accounts_dir = hyperclix_core::paths::accounts_dir();
    println!("Accounts directory: {}", accounts_dir.display());
    let records = store.list()?;
    let active_id = store.active_id()?;
    if records.is_empty() {
        println!("Saved accounts: (none)");
    } else {
        println!("Saved accounts ({}):", records.len());
        for r in records {
            let mark = if active_id.as_deref() == Some(r.id.as_str()) {
                "* "
            } else {
                "  "
            };
            println!(
                "{mark}{} | uid={} | profile={} | region={}",
                r.id,
                r.user_id,
                r.profile.label(),
                r.region.slug()
            );
        }
    }

    println!("\nLocal usable LAN interfaces:");
    match discovery::interfaces() {
        Ok(ifaces) if ifaces.is_empty() => println!("  (none detected)"),
        Ok(ifaces) => {
            for iface in ifaces {
                println!("  - {} ({})", iface.name, iface.address);
            }
        }
        Err(err) => println!("  <error: {err:#}>"),
    }

    let wifi = hyperclix_core::probe_wifi_concurrency(&[]);
    println!("\nWi-Fi concurrency info: {}", wifi.detail);
    println!("Default MiShare download dir: {}", default_download_dir().display());
    Ok(())
}

async fn cmd_login(args: &[String]) -> Result<()> {
    let region_raw = flag_value(args, "--region").unwrap_or_else(|| "cn".into());
    let region = ServiceRegion::parse_slug(&region_raw)
        .with_context(|| format!("unknown --region `{region_raw}` (expected cn|sg|de|ru|i2|us)"))?;
    let profile_raw = flag_value(args, "--profile").unwrap_or_else(|| "other-pc".into());
    let profile = DeviceProfile::parse_slug(&profile_raw)
        .with_context(|| format!("unknown --profile `{profile_raw}` (expected pc|other-pc)"))?;

    let store = AccountStore::default_store();
    let staging = store.new_staging_dir()?;
    println!(
        "Starting Xiaomi QR login (region={}, profile={})...",
        region.slug(),
        profile.label()
    );
    let qr = QrLogin::begin(&staging, "miconnect", region, "zh_CN").await?;
    println!("QR image saved to: {}", qr.image_path.display());
    println!("Expires in: {}s", qr.expires_in.as_secs());
    let _ = open::that(&qr.image_path);
    println!("Please scan the QR code with your Xiaomi phone and confirm login...");

    let credentials = qr.wait().await?;
    println!(
        "QR login authorized! user_id={}, registering device certificates...",
        credentials.user_id
    );
    let (record, account) = store.complete_login(&staging, &credentials, profile).await?;
    println!("SUCCESS: account saved & registered!");
    println!("  account_id : {}", record.id);
    println!("  user_id    : {}", account.uid);
    println!("  short_id   : {}", account.short_id());
    println!("  profile    : {}", account.profile().label());
    Ok(())
}

async fn cmd_scan(args: &[String]) -> Result<()> {
    let duration_secs: u64 = flag_value(args, "-d")
        .or_else(|| flag_value(args, "--duration"))
        .unwrap_or_else(|| "8".into())
        .parse()?;
    let (record, account) = require_active_account().await?;
    println!(
        "Scanning WinRT BLE for {}s using account {} (uid={})...",
        duration_secs, record.id, account.uid
    );
    let mut scanner = NearbyScanner::start(
        &account,
        NearbyOptions {
            adapter: None,
            duration: Duration::from_secs(duration_secs),
        },
    )
    .await?;
    let devices = scanner.wait().await?;
    println!("\nDiscovered {} Xiaomi/Lyra BLE device(s):", devices.len());
    for d in devices {
        println!(
            "  - {} | {} ({}) | RSSI={:?} dBm | type={} | same_account={:?} | adv_id=0x{:08X}",
            d.name,
            d.address,
            d.address_type,
            d.rssi,
            d.advertisement.device_type,
            d.advertisement.same_account,
            d.advertisement.advertising_id,
        );
    }
    Ok(())
}

async fn cmd_mdns(args: &[String]) -> Result<()> {
    let duration_secs: u64 = flag_value(args, "-d")
        .or_else(|| flag_value(args, "--duration"))
        .unwrap_or_else(|| "5".into())
        .parse()?;
    println!("Discovering Lyra mDNS services on LAN for {duration_secs}s...");
    let found = discovery::discover_all(Duration::from_secs(duration_secs)).await?;
    println!("\nDiscovered {} LAN endpoint(s):", found.len());
    for ep in found {
        println!(
            "  - {} | peer={}:{} | local={} | device_type={} | instance={}",
            ep.name, ep.ip, ep.port, ep.local_ip, ep.device_type, ep.instance
        );
    }
    Ok(())
}

async fn cmd_connect_ble(args: &[String]) -> Result<()> {
    let listen_secs: u64 = flag_value(args, "--listen")
        .unwrap_or_else(|| "10".into())
        .parse()?;
    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "ble").await?;
    monitor_session(&session, listen_secs).await;
    session.close().await?;
    println!("BLE session closed cleanly.");
    Ok(())
}

async fn cmd_connect_lan(args: &[String]) -> Result<()> {
    let listen_secs: u64 = flag_value(args, "--listen")
        .unwrap_or_else(|| "10".into())
        .parse()?;
    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "lan").await?;
    monitor_session(&session, listen_secs).await;
    session.close().await?;
    println!("LAN session closed cleanly.");
    Ok(())
}

async fn cmd_connect_p2p(args: &[String]) -> Result<()> {
    let listen_secs: u64 = flag_value(args, "--listen")
        .unwrap_or_else(|| "10".into())
        .parse()?;
    let timeout_secs: u64 = flag_value(args, "--timeout")
        .unwrap_or_else(|| "20".into())
        .parse()?;
    let duration_secs: u64 = flag_value(args, "-d")
        .or_else(|| flag_value(args, "--duration"))
        .unwrap_or_else(|| "8".into())
        .parse()?;
    let query = flag_value(args, "--match");

    let (record, account) = require_active_account().await?;
    println!(
        "Scanning WinRT BLE for {}s using account {}...",
        duration_secs, record.id
    );
    let mut scanner = NearbyScanner::start(
        &account,
        NearbyOptions {
            adapter: None,
            duration: Duration::from_secs(duration_secs),
        },
    )
    .await?;
    let devices = scanner.wait().await?;
    let Some(target) = pick_ble_device(&devices, query.as_deref()) else {
        bail!(
            "No matching Xiaomi/Lyra BLE device found (saw {} device(s))",
            devices.len()
        );
    };

    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let upgrader = hyperclix_core::proximity::UpgradeClient::new("").await?;
    let mut options = default_options();
    options.wifi_capabilities = Some(upgrader.capabilities());
    options.p2p_device_address = Some(upgrader.address().to_owned());
    println!(
        "Connecting BLE to {} ({}, same_account={:?}) with p2p_go caps (mac={})...",
        target.name,
        target.address,
        target.advertisement.same_account,
        upgrader.address()
    );
    let session = Session::connect_ble(&account, target, options, cancel_rx.clone()).await?;
    println!("BLE online! Starting concurrent Wi-Fi Direct GO upgrade (timeout={timeout_secs}s)...");
    if let Err(err) = upgrader
        .upgrade_as_go(&session, Duration::from_secs(timeout_secs), cancel_rx)
        .await
    {
        let _ = session.close().await;
        return Err(err);
    }
    println!(
        "Wi-Fi Direct GO upgrade succeeded! state={:?} link_kind={:?}",
        session.state(),
        session.link_kind()
    );
    monitor_session(&session, listen_secs).await;
    session.close().await?;
    println!("P2P session closed cleanly.");
    Ok(())
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn printable_preview(bytes: &[u8], max_len: usize) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let slice = &bytes[..bytes.len().min(max_len)];
    if slice
        .iter()
        .all(|b| b.is_ascii_graphic() || *b == b' ' || *b == b'\t')
    {
        let mut s = String::from_utf8_lossy(slice).into_owned();
        if bytes.len() > max_len {
            s.push_str("...");
        }
        Some(s)
    } else {
        None
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let byte = buf[*pos];
        *pos += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

enum WireVal<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

fn parse_proto_fields(buf: &[u8]) -> Option<Vec<(u32, WireVal<'_>)>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field_num = (tag >> 3) as u32;
        let wire_type = tag & 0x07;
        if field_num == 0 {
            return None;
        }
        let val = match wire_type {
            0 => WireVal::Varint(read_varint(buf, &mut pos)?),
            1 => {
                if pos + 8 > buf.len() {
                    return None;
                }
                let v = u64::from_le_bytes(buf[pos..pos + 8].try_into().ok()?);
                pos += 8;
                WireVal::Fixed64(v)
            }
            2 => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    return None;
                }
                let s = &buf[pos..pos + len];
                pos += len;
                WireVal::Bytes(s)
            }
            5 => {
                if pos + 4 > buf.len() {
                    return None;
                }
                let v = u32::from_le_bytes(buf[pos..pos + 4].try_into().ok()?);
                pos += 4;
                WireVal::Fixed32(v)
            }
            _ => return None,
        };
        out.push((field_num, val));
    }
    Some(out)
}

fn extract_network_device_bytes(envelope_raw: &[u8]) -> Option<&[u8]> {
    let env_fields = parse_proto_fields(envelope_raw)?;
    let mut kind = 0u64;
    let mut sync_body = None;
    let mut reply_body = None;
    for (num, val) in env_fields {
        match (num, val) {
            (1, WireVal::Varint(v)) => kind = v,
            (5, WireVal::Bytes(b)) => sync_body = Some(b),
            (6, WireVal::Bytes(b)) => reply_body = Some(b),
            _ => {}
        }
    }
    let (body, dev_field) = if kind == 1 {
        (sync_body?, 2u32)
    } else if kind == 2 {
        (reply_body?, 3u32)
    } else {
        return None;
    };
    for (num, val) in parse_proto_fields(body)? {
        if num == dev_field {
            if let WireVal::Bytes(b) = val {
                return Some(b);
            }
        }
    }
    None
}

fn is_interesting_service(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("apservice")
        || k.contains("accountap")
        || k.contains("hotspot")
        || k.contains("softap")
        || k.contains("tether")
        || k.contains("wifi")
        || k.contains("bluetooth")
        || k.contains("lyra")
        || k.contains("network")
        || k.contains("relay")
        || k.contains("trust")
}

fn format_networking_dump(raw: &[u8], include_raw_hex: bool) -> String {
    use hyperclix_core::protocol::messages::device::{NetworkDeviceExt, NetworkingMessage};
    use std::fmt::Write as _;

    let mut out = String::new();
    let msg = match NetworkingMessage::decode(raw) {
        Ok(m) => m,
        Err(err) => {
            let _ = writeln!(out, "Failed to decode NetworkingMessage: {err:#}");
            if include_raw_hex {
                let _ = writeln!(out, "raw_hex ({} bytes): {}", raw.len(), to_hex(raw));
            }
            return out;
        }
    };

    let (kind_label, version, device) = match msg {
        NetworkingMessage::Sync { version, device } => ("Sync", version, device),
        NetworkingMessage::Reply {
            status,
            version,
            device,
        } => {
            let _ = writeln!(out, "reply_status    : {status}");
            ("Reply", version, device)
        }
        NetworkingMessage::Unknown(k) => {
            let _ = writeln!(out, "Unknown NetworkingMessage kind={k} ({} bytes)", raw.len());
            if include_raw_hex {
                let _ = writeln!(out, "raw_hex: {}", to_hex(raw));
            }
            return out;
        }
    };

    let _ = writeln!(out, "\n=== Peer Networking {kind_label} (version={version}, {} bytes) ===", raw.len());
    let _ = writeln!(out, "  name            : {:?}", device.name);
    let _ = writeln!(out, "  market_name     : {:?}", device.market_name);
    let _ = writeln!(out, "  device_type     : {:?}", device.device_type);
    let _ = writeln!(out, "  short_id        : {:?}", device.short_id);
    let _ = writeln!(
        out,
        "  full_id         : {:?}",
        device
            .full_id
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    );
    let _ = writeln!(out, "  region          : {:?}", device.region);
    let _ = writeln!(
        out,
        "  supported_medium: {:?} (0x{:X})",
        device.supported_medium,
        device.supported_medium.unwrap_or(0)
    );
    let _ = writeln!(out, "  service_version : {:?}", device.service_version);
    let _ = writeln!(out, "  lan_ip          : {:?}", device.lan_ip_addr());
    let _ = writeln!(out, "  lan_port        : {:?}", device.lan_port_u16());
    let _ = writeln!(out, "  wifi_ssid       : {:?}", device.wifi_ssid_str());

    let mut services = device.services_map();
    services.sort_by(|a, b| a.0.cmp(&b.0));
    let _ = writeln!(out, "\n=== Advertised Services ({}) ===", services.len());
    let mut interesting = Vec::new();
    for (key, data) in &services {
        let hex_val = to_hex(data);
        let mark = if is_interesting_service(key) {
            interesting.push((key.clone(), data.clone()));
            "   <-- [INTERESTING]"
        } else {
            ""
        };
        let _ = writeln!(out, "  {key}={hex_val}{mark}");
    }

    if !interesting.is_empty() {
        let _ = writeln!(out, "\n=== Highlighted Services Detail ===");
        for (key, data) in interesting {
            let preview = printable_preview(&data, 80)
                .map(|s| format!(" ascii={s:?}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  - {key} (len={}): hex={}{preview}",
                data.len(),
                to_hex(&data)
            );
        }
    }

    if let Some(dev_bytes) = extract_network_device_bytes(raw) {
        if let Some(fields) = parse_proto_fields(dev_bytes) {
            const KNOWN_FIELDS: &[u32] = &[1, 2, 3, 4, 8, 14, 15, 19, 20, 21, 23, 25, 35, 36];
            let _ = writeln!(out, "\n=== Extra / Unknown NetworkDevice Protobuf Fields ===");
            let mut count = 0usize;
            for (num, val) in fields {
                if KNOWN_FIELDS.contains(&num) {
                    continue;
                }
                count += 1;
                match val {
                    WireVal::Varint(v) => {
                        let _ = writeln!(out, "  field {num:>2} (varint)  = {v} (0x{v:X})");
                    }
                    WireVal::Fixed64(v) => {
                        let _ = writeln!(out, "  field {num:>2} (fixed64) = {v} (0x{v:016X})");
                    }
                    WireVal::Fixed32(v) => {
                        let _ = writeln!(out, "  field {num:>2} (fixed32) = {v} (0x{v:08X})");
                    }
                    WireVal::Bytes(b) => {
                        if let Some(text) = printable_preview(b, 200) {
                            let _ = writeln!(out, "  field {num:>2} (bytes,{:>3}) = {text:?}", b.len());
                        } else {
                            let shown = &b[..b.len().min(64)];
                            let suffix = if b.len() > 64 { "..." } else { "" };
                            let _ = writeln!(
                                out,
                                "  field {num:>2} (bytes,{:>3}) = {}{suffix}",
                                b.len(),
                                to_hex(shown)
                            );
                        }
                    }
                }
            }
            if count == 0 {
                let _ = writeln!(out, "  (none)");
            }
        }
    }

    if include_raw_hex {
        let _ = writeln!(out, "\n=== Raw Networking Envelope Hex ({} bytes) ===", raw.len());
        let _ = writeln!(out, "{}", to_hex(raw));
    }
    out
}

async fn cmd_hotspot_status(args: &[String]) -> Result<()> {
    let timeout_secs: u64 = flag_value(args, "--timeout")
        .unwrap_or_else(|| "10".into())
        .parse()?;
    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "ble").await?;
    print_session_summary(&session);
    let result = session
        .query_phone_net_status(Duration::from_secs(timeout_secs))
        .await;
    let _ = session.close().await;
    let status = result?;
    println!("\nPhoneNetStatus (2703): {status}");
    Ok(())
}

async fn cmd_start_hotspot(args: &[String]) -> Result<()> {
    let timeout_secs: u64 = flag_value(args, "--timeout")
        .unwrap_or_else(|| "15".into())
        .parse()?;
    let show_password = has_flag(args, "--show-password");
    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "ble").await?;
    print_session_summary(&session);
    let result = session
        .request_start_hotspot(Duration::from_secs(timeout_secs))
        .await;
    let _ = session.close().await;
    let creds = result?;
    println!("\n=== Remote Hotspot Ready ===");
    println!("  status   : {}", creds.status);
    println!("  flags    : {}", to_hex(&creds.flags));
    println!("  ssid     : {}", creds.ssid);
    if show_password {
        println!("  password : {}", creds.password);
    } else {
        println!(
            "  password : <redacted len={}> (pass --show-password to print)",
            creds.password.len()
        );
    }
    Ok(())
}

async fn cmd_dump_services(args: &[String]) -> Result<()> {
    let listen_secs: u64 = flag_value(args, "--listen")
        .unwrap_or_else(|| "3".into())
        .parse()?;
    let out_path = flag_value(args, "--out").map(PathBuf::from);
    let raw_hex = has_flag(args, "--raw-hex");
    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "ble").await?;
    print_session_summary(&session);

    let mut report = String::new();
    let mut events = session.events();
    let mut last_raw = session.peer_networking_raw();

    if listen_secs > 0 {
        println!("  waiting         : {listen_secs}s for any follow-up Networking updates...");
        let deadline = tokio::time::sleep(Duration::from_secs(listen_secs));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                ev = events.recv() => match ev {
                    Ok(SessionEvent::Networking { module: 0, data }) => {
                        if last_raw.as_deref() != Some(data.as_slice()) {
                            last_raw = Some(data);
                        }
                    }
                    Ok(SessionEvent::Networking { module, data }) => {
                        println!(
                            "  [EVENT] Networking module={module} len={} hex={}",
                            data.len(),
                            to_hex(&data[..data.len().min(64)])
                        );
                    }
                    Ok(SessionEvent::Disconnected(reason)) => {
                        println!("  [EVENT] Disconnected: {reason}");
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        }
    }

    if let Some(raw) = last_raw {
        let dumped = format_networking_dump(&raw, raw_hex);
        print!("{dumped}");
        report.push_str(&dumped);
    } else {
        println!("\n(no raw Networking module-0 packet captured; falling back to peer_services map)");
        for (k, v) in session.peer_services() {
            println!("  {k}={}", to_hex(&v));
        }
    }

    if let Some(path) = out_path {
        std::fs::write(&path, &report)
            .with_context(|| format!("failed to write dump to {}", path.display()))?;
        println!("\nSaved dump to: {}", path.display());
    }

    session.close().await?;
    println!("Session closed cleanly.");
    Ok(())
}

fn preview_text(text: &str) -> String {
    let single = text.replace('\r', "\\r").replace('\n', "\\n");
    if single.chars().count() > 120 {
        let head: String = single.chars().take(120).collect();
        format!("{head}... ({} bytes)", text.len())
    } else {
        single
    }
}

fn build_clipboard_files(paths: &[String]) -> Result<Vec<ClipboardFile>> {
    let mut files = Vec::with_capacity(paths.len());
    for raw in paths {
        let path = PathBuf::from(raw);
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("failed to stat clipboard file {}", path.display()))?;
        ensure!(
            meta.is_file(),
            "clipboard file is not a regular file: {}",
            path.display()
        );
        let mime_type = mime_guess::from_path(&path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned();
        files.push(ClipboardFile { path, mime_type });
    }
    Ok(files)
}

async fn cmd_clipboard(args: &[String]) -> Result<()> {
    let text_arg = flag_value(args, "--text");
    let file_args = flag_values(args, "--file");
    let sync_system = !has_flag(args, "--no-system");
    let is_one_shot = text_arg.is_some() || !file_args.is_empty();
    let listen_secs: u64 = flag_value(args, "--listen")
        .unwrap_or_else(|| if is_one_shot { "15" } else { "120" }.into())
        .parse()?;

    let clip_files = build_clipboard_files(&file_args)?;

    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "ble").await?;
    print_session_summary(&session);

    let cache_dir = hyperclix_core::paths::accounts_dir()
        .parent()
        .map(|p| p.join("clipboard-cache"))
        .unwrap_or_else(|| PathBuf::from("clipboard-cache"));

    let clipboard = Clipboard::open(&session, &cache_dir).await?;
    let mut incoming = clipboard.subscribe();
    let mut clip_state = clipboard.closed();

    #[cfg(target_os = "windows")]
    let adv_key_store = hyperclix_core::proximity::AdvKeyStore::open_default();
    #[cfg(target_os = "windows")]
    if let Some(key) = session.peer_adv_key() {
        let short_id = session.peer_short_id();
        if !short_id.is_empty() {
            if let Err(err) = adv_key_store.insert(&short_id, key) {
                tracing::warn!("failed to persist adv_key for {short_id}: {err:#}");
            } else {
                println!("  adv_key cached         : {short_id} (pure-BLE clipboard recv enabled)");
            }
        }
    }
    #[cfg(target_os = "windows")]
    let (adv_stop_tx, adv_stop_rx) = tokio::sync::watch::channel(false);
    #[cfg(target_os = "windows")]
    let (adv_tx, mut adv_rx) =
        tokio::sync::mpsc::unbounded_channel::<hyperclix_core::proximity::BleAdvClipboardEvent>();
    #[cfg(target_os = "windows")]
    {
        let uid = account.uid.clone();
        let store = adv_key_store.clone();
        let cb = std::sync::Arc::new(move |ev: hyperclix_core::proximity::BleAdvClipboardEvent| {
            let _ = adv_tx.send(ev);
        });
        tokio::spawn(async move {
            if let Err(err) =
                hyperclix_core::proximity::watch_adv_clipboard(uid, store, adv_stop_rx, cb).await
            {
                tracing::warn!("BLE adv clipboard watcher failed: {err:#}");
            }
        });
    }
    println!(
        "\nUniversal Clipboard active! cache={}",
        cache_dir.display()
    );
    println!(
        "  Windows clipboard sync : {}",
        if sync_system { "ON (bidirectional)" } else { "OFF (--no-system)" }
    );
    if listen_secs == 0 {
        println!("  duration               : until Ctrl+C");
    } else {
        println!("  duration               : {listen_secs}s (or Ctrl+C to stop)");
    }

    if let Some(ref text) = text_arg {
        clipboard.send_text(text).await?;
        println!("  [SENT TEXT] {}", preview_text(text));
    }
    if !clip_files.is_empty() {
        let count = clip_files.len();
        clipboard
            .publish(&ClipboardContent {
                files: clip_files,
                ..Default::default()
            })
            .await?;
        println!("  [SENT FILES] published {count} file(s) for peer to pull");
    }

    #[cfg(target_os = "windows")]
    let mut last_seq = if sync_system {
        clipboard_win::sequence_number()
    } else {
        0
    };
    #[cfg(target_os = "windows")]
    let mut last_remote_text: Option<String> = None;

    let mut poll = tokio::time::interval(Duration::from_millis(300));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let deadline = (listen_secs > 0).then(|| tokio::time::sleep(Duration::from_secs(listen_secs)));
    tokio::pin!(deadline);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                println!("\nCtrl+C received, closing clipboard sync...");
                break;
            }
            _ = async {
                if let Some(d) = deadline.as_mut().as_pin_mut() {
                    d.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                println!("\nClipboard listen window finished.");
                break;
            }
            changed = clip_state.changed() => {
                let state = clipboard.state();
                println!("\n[CLIPBOARD CLOSED] {state:?}");
                if changed.is_err() {
                    break;
                }
                break;
            }
            adv_ev = async {
                #[cfg(target_os = "windows")]
                {
                    adv_rx.recv().await
                }
                #[cfg(not(target_os = "windows"))]
                {
                    std::future::pending::<Option<hyperclix_core::proximity::BleAdvClipboardEvent>>().await
                }
            } => {
                if let Some(adv_ev) = adv_ev {
                    match adv_ev.inline {
                        Some(content) => {
                            if let Some(ref text) = content.text {
                                #[cfg(target_os = "windows")]
                                {
                                    if last_remote_text.as_deref() != Some(text.as_str()) {
                                        println!("  [RECV TEXT (BLE-ADV)] {}", preview_text(text));
                                        if sync_system {
                                            match clipboard_win::write_text(text) {
                                                Ok(()) => {
                                                    last_remote_text = Some(text.clone());
                                                    last_seq = clipboard_win::sequence_number();
                                                    println!("    -> copied to Windows clipboard");
                                                }
                                                Err(err) => println!("    -> failed to write Windows clipboard: {err:#}"),
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(ref html) = content.html {
                                println!("  [RECV HTML (BLE-ADV)] {} bytes", html.len());
                            }
                        }
                        None => {
                            println!(
                                "  [RECV META (BLE-ADV)] device={} seq={} (non-inline/large item; upgrade to LAN/Direct to fetch)",
                                adv_ev.device_id, adv_ev.metadata.sequence
                            );
                        }
                    }
                }
            }
            ev = incoming.recv() => match ev {
                Ok(content) => {
                    if let Some(ref text) = content.text {
                        println!("  [RECV TEXT] {}", preview_text(text));
                        #[cfg(target_os = "windows")]
                        if sync_system {
                            match clipboard_win::write_text(text) {
                                Ok(()) => {
                                    last_remote_text = Some(text.clone());
                                    last_seq = clipboard_win::sequence_number();
                                    println!("    -> copied to Windows clipboard");
                                }
                                Err(err) => println!("    -> failed to write Windows clipboard: {err:#}"),
                            }
                        }
                    }
                    if let Some(ref html) = content.html {
                        println!("  [RECV HTML] {} bytes", html.len());
                    }
                    for file in &content.files {
                        println!(
                            "  [RECV FILE] {} ({})",
                            file.path.display(),
                            file.mime_type
                        );
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    println!("  [CLIPBOARD] lagged {n} incoming item(s)");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = poll.tick(), if sync_system => {
                #[cfg(target_os = "windows")]
                {
                    let seq = clipboard_win::sequence_number();
                    if seq != last_seq {
                        last_seq = seq;
                        if let Ok(Some(text)) = clipboard_win::read_text() {
                            if !text.is_empty() && last_remote_text.as_deref() != Some(text.as_str()) {
                                match clipboard.send_text(&text).await {
                                    Ok(()) => {
                                        last_remote_text = Some(text.clone());
                                        println!("  [PUSH TEXT] {}", preview_text(&text));
                                    }
                                    Err(err) => println!("  [PUSH ERROR] {err:#}"),
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    let _ = adv_stop_tx.send(true);
    if let Err(err) = clipboard.close().await {
        tracing::warn!("clipboard close error: {err:#}");
    }
    session.close().await?;
    println!("Clipboard session closed cleanly.");
    Ok(())
}

async fn run_transfer_task(task: &hyperclix_core::mishare::TransferTask) -> Result<()> {
    let mut events = task.subscribe();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut wait = Box::pin(task.wait());

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                println!("\nCtrl+C received, cancelling transfer...");
                task.cancel();
                let _ = wait.as_mut().await;
                bail!("transfer cancelled by user");
            }
            ev = events.recv() => match ev {
                Ok(TransferEvent::Preparing) => println!("  [MiShare] preparing..."),
                Ok(TransferEvent::WaitingForIncoming) => println!("  [MiShare] online; send file(s) from your Xiaomi device now..."),
                Ok(TransferEvent::WaitingForPhone) => println!("  [MiShare] waiting for peer to accept transfer..."),
                Ok(TransferEvent::Offer(files)) => {
                    let total: u64 = files.iter().map(|f| f.size).sum();
                    println!("  [MiShare] offer: {} file(s), total {}", files.len(), format_bytes(total));
                    for f in &files {
                        println!("    - {} ({})", f.name, format_bytes(f.size));
                    }
                }
                Ok(TransferEvent::Progress { filename, transferred, total, file_index, file_count }) => {
                    let pct = if total > 0 { (transferred * 100) / total } else { 100 };
                    println!(
                        "  [MiShare] [{file_index}/{file_count}] {filename}  {pct}% ({} / {})",
                        format_bytes(transferred),
                        format_bytes(total)
                    );
                }
                Ok(TransferEvent::FileComplete(file)) => {
                    println!(
                        "  [MiShare] done: {} ({}) -> {}",
                        file.info.name,
                        format_bytes(file.info.size),
                        file.path.display()
                    );
                }
                Ok(TransferEvent::Complete(_))
                | Ok(TransferEvent::Cancelled)
                | Ok(TransferEvent::Failed(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    println!("  [MiShare] lagged {n} event(s)");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
            },
            res = &mut wait => {
                let summary = res?;
                println!(
                    "\n=== MiShare Transfer Complete: {} file(s), {} ===",
                    summary.files.len(),
                    format_bytes(summary.bytes)
                );
                for f in summary.files {
                    println!("  - {} -> {}", f.info.name, f.path.display());
                }
                return Ok(());
            }
        }
    }
}

async fn cmd_send_file(args: &[String]) -> Result<()> {
    let raw_files = positional_args(
        args,
        &["--match", "--ip", "--port", "--local-ip", "--mode", "-d", "--duration"],
        &["-h", "--help"],
    );
    ensure!(
        !raw_files.is_empty(),
        "Usage: hyperclix-win-cli send-file <file>... [--match <str> | --ip <ip> --port <port>] [--local-ip <ip>]"
    );
    let mut paths = Vec::with_capacity(raw_files.len());
    for raw in raw_files {
        let path = PathBuf::from(&raw);
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("failed to access file {}", path.display()))?;
        ensure!(meta.is_file(), "not a regular file: {}", path.display());
        paths.push(path);
    }

    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "lan").await?;
    print_session_summary(&session);

    let mishare = MiShare::new(session.clone(), "HyperClix Windows");
    let task = mishare.send_files(paths);
    let result = run_transfer_task(&task).await;
    session.close().await?;
    result
}

async fn cmd_recv_file(args: &[String]) -> Result<()> {
    let out_dir = flag_value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(default_download_dir);
    let flat = has_flag(args, "--flat");

    let (record, account) = require_active_account().await?;
    let (session, _cancel_tx) = connect_session_from_args(args, &record, &account, "lan").await?;
    print_session_summary(&session);
    println!("  download dir    : {} (flat={flat})", out_dir.display());

    let mishare = MiShare::new(session.clone(), "HyperClix Windows");
    let task = mishare.receive_files(out_dir, flat);
    let result = run_transfer_task(&task).await;
    session.close().await?;
    result
}

async fn cmd_probe_p2p(args: &[String]) -> Result<()> {
    use hyperclix_core::protocol::wire::lyra as pb;
    use prost::Message as _;

    let role = flag_value(args, "--role").unwrap_or_else(|| "gc".into());
    if role == "broadcast-go" {
        let ssid = flag_value(args, "--ssid").unwrap_or_else(|| "DIRECT-HC-TEST".into());
        let go_mode = flag_value(args, "--go-mode").unwrap_or_else(|| "wfd-intensive".into());
        let pass = flag_value(args, "--pass");
        let hold_secs: u64 = flag_value(args, "--hold")
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        println!(
            "Starting WinRT concurrent GO broadcast: mode={go_mode} ssid={ssid} hold={hold_secs}s..."
        );
        let mut go = if let Some(pw) = pass {
            hyperclix_core::proximity::WinDirectGo::start_with_mode_and_password(
                &go_mode,
                ssid,
                pw,
                Duration::from_secs(10),
            )
            .await?
        } else {
            hyperclix_core::proximity::WinDirectGo::start_with_mode(
                &go_mode,
                Some(ssid),
                Duration::from_secs(10),
            )
            .await?
        };
        println!(
            "BROADCASTING ssid={} local_ip={} op_ch={:?} (holding {}s, WiFiDirectConnectionListener active)...",
            go.ssid(),
            go.local_ip(),
            go.operating_channel(),
            hold_secs
        );
        let mut last_reqs = 0usize;
        for sec in 1..=hold_secs {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let reqs = go.connection_requests();
            if reqs != last_reqs {
                println!(
                    "  [{sec}s] ConnectionRequested count={reqs} connected={}",
                    go.connected_devices()
                );
                last_reqs = reqs;
            }
        }
        println!(
            "Stopping broadcast (total ConnectionRequested={}, connected={})",
            go.connection_requests(),
            go.connected_devices()
        );
        go.stop();
        return Ok(());
    }

    let mac = match flag_value(args, "--mac") {
        Some(m) => m,
        None => hyperclix_core::proximity::UpgradeClient::new("")
            .await
            .map(|u| u.address().to_owned())
            .unwrap_or_default(),
    };
    let (record, account) = require_active_account().await?;
    let query = flag_value(args, "--match");
    let duration_secs: u64 = flag_value(args, "-d")
        .or_else(|| flag_value(args, "--duration"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);

    // Match advertised WifiCapabilities to the role we are probing.
    let (caps_flags, can_be_server, can_be_client, role_entries) = match role.as_str() {
        "gc" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 22),
            None,
            Some(1u64),
            vec![pb::P2pRolePairInfo {
                role_pair_type: Some(1),
                can_be_server: None,
                can_be_client: Some(1),
                c_link_client_type: Some(0x20),
                c_link_server_type: Some(1),
                s_link_client_type: Some(0x20),
                s_link_server_type: Some(1),
            }],
        ),
        "go" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 21),
            Some(1u64),
            None,
            vec![
                pb::P2pRolePairInfo {
                    role_pair_type: Some(2),
                    can_be_server: Some(1),
                    can_be_client: None,
                    c_link_client_type: Some(0x20),
                    c_link_server_type: Some(1),
                    s_link_client_type: Some(0x20),
                    s_link_server_type: Some(1),
                },
                pb::P2pRolePairInfo {
                    role_pair_type: Some(6),
                    can_be_server: Some(1),
                    can_be_client: None,
                    c_link_client_type: Some(0x20),
                    c_link_server_type: Some(1),
                    s_link_client_type: Some(0x20),
                    s_link_server_type: Some(1),
                },
            ],
        ),
        "both" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 21) | (1 << 22),
            Some(1u64),
            Some(1u64),
            vec![
                pb::P2pRolePairInfo {
                    role_pair_type: Some(2),
                    can_be_server: Some(1),
                    can_be_client: None,
                    c_link_client_type: Some(0x20),
                    c_link_server_type: Some(1),
                    s_link_client_type: Some(0x20),
                    s_link_server_type: Some(1),
                },
                pb::P2pRolePairInfo {
                    role_pair_type: Some(1),
                    can_be_server: None,
                    can_be_client: Some(1),
                    c_link_client_type: Some(0x20),
                    c_link_server_type: Some(1),
                    s_link_client_type: Some(0x20),
                    s_link_server_type: Some(1),
                },
            ],
        ),
        "server-go" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 21),
            Some(1u64),
            None,
            vec![pb::P2pRolePairInfo {
                role_pair_type: Some(2),
                can_be_server: Some(1),
                can_be_client: None,
                c_link_client_type: Some(0x20),
                c_link_server_type: Some(1),
                s_link_client_type: Some(0x20),
                s_link_server_type: Some(1),
            }],
        ),
        "matrix" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 21) | (1 << 22),
            None,
            None,
            Vec::new(),
        ),
        "test-go" | "test-go-matrix" | "test-sr-matrix" | "broadcast-go" => (
            (1 << 6) | (1 << 11) | (1 << 12) | (1 << 21),
            Some(1u64),
            None,
            Vec::new(),
        ),
        other => bail!("unknown --role `{other}` (expected gc|go|both|server-go|matrix|test-go|test-go-matrix|test-sr-matrix|broadcast-go)"),
    };

    let caps_flags = flag_value(args, "--caps")
        .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(caps_flags);

    let role_mask = role_entries
        .iter()
        .fold(0u64, |acc, e| acc | e.role_pair_type.unwrap_or(0));

    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let mut scanner = NearbyScanner::start(
        &account,
        NearbyOptions {
            adapter: None,
            duration: Duration::from_secs(duration_secs),
        },
    )
    .await?;
    let devices = scanner.wait().await?;
    let Some(target) = pick_ble_device(&devices, query.as_deref()) else {
        bail!("No matching BLE device found");
    };
    println!(
        "Probing P2P role={role} (caps=0x{caps_flags:08x}, mac={mac}) on {} (account={})...",
        target.name, record.id
    );
    let mut opts = default_options();
    opts.p2p_device_address = Some(mac.clone());
    // Match advertised WifiCapabilities to the role we are probing.
    opts.wifi_capabilities = Some(hyperclix_core::WifiCapabilities::from_flags(caps_flags));
    let session = Session::connect_ble(&account, target, opts, cancel_rx).await?;

    if role == "test-sr-matrix" {
        let ch: u32 = flag_value(args, "--channel")
            .and_then(|s| s.parse().ok())
            .unwrap_or(36);
        let wait_secs: u64 = flag_value(args, "--wait")
            .and_then(|s| s.parse().ok())
            .unwrap_or(12);
        println!("Starting WinRT concurrent Wi-Fi Direct GO for SR matrix (ch={ch}, wait={wait_secs}s)...");
        let mut go = hyperclix_core::proximity::WinDirectGo::start(Duration::from_secs(10)).await?;
        let local_ip = go.local_ip();
        let udp = tokio::net::UdpSocket::bind((local_ip, 0)).await?;
        let kcp_port = udp.local_addr()?.port();
        println!("GO ready: {local_ip}:{kcp_port} ssid={}", go.ssid());

        let query_frame = pb::LinkUpgradeFrame {
            upgrade_type: Some(2),
            server_query: Some(pb::ServerQuery {
                config: Some(pb::ClientConfig {
                    medium: Some(0x20),
                    address: Some(mac.clone()),
                }),
                can_be_server: Some(1),
                can_be_client: None,
                flag4: None,
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(0x20),
                    entries: vec![pb::P2pRolePairInfo {
                        role_pair_type: Some(2),
                        can_be_server: Some(1),
                        can_be_client: None,
                        c_link_client_type: Some(0x20),
                        c_link_server_type: Some(1),
                        s_link_client_type: Some(0x20),
                        s_link_server_type: Some(1),
                    }],
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec();

        // (name, env, rpt, cbs, full_links, channel, empty_id, smac)
        let cases: Vec<(&str, u8, u64, Option<u64>, bool, u32, bool, &str)> = vec![
            ("ack_none_t1_cbs5_ch36_cmp", 1, 1, Some(5), false, ch, true, &mac),
            ("sr_v0_t1_cbs5_nolink_empty_ch36", 3, 1, Some(5), false, ch, true, &mac),
            ("sr_v0_t1_cbs5_nolink_empty_ch0", 3, 1, Some(5), false, 0, true, &mac),
            ("sr_v0_t1_cbs5_full_short_ch36", 3, 1, Some(5), true, ch, false, &mac),
            ("sr_v0_t2_cbs1_full_empty_ch36", 3, 2, Some(1), true, ch, true, &mac),
            ("sr_v1_t1_cbs5_nolink_empty_ch36", 4, 1, Some(5), false, ch, true, &mac),
            ("sr_v0_t1_cbs5_nolink_empty_mac_ch36", 3, 1, Some(5), false, ch, true, ""),
            ("upg_t1_cbs5_nolink_empty_ch36", 0, 1, Some(5), false, ch, true, &mac),
        ];

        let mut buf = [0u8; 2048];
        for (name, envelope, rpt, cbs, full_links, case_ch, empty_id, smac) in cases {
            let Ok((full, _)) = session
                .probe_link_upgrade_query_open(&query_frame, Duration::from_secs(12), true)
                .await
            else {
                println!("  [QUERY_FAIL] {name}");
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            };
            let sa = pb::LinkUpgradeFrame {
                upgrade_type: Some(1),
                server_available: Some(pb::ServerAvailable {
                    config: Some(pb::MediumConfig {
                        medium: Some(0x20),
                        lan_kcp: None,
                        wifi: Some(pb::WifiGroupConfig {
                            ssid: Some(go.ssid().to_owned()),
                            password: Some(go.password().to_owned()),
                            channel: Some(case_ch),
                            kcp: Some(pb::KcpEndpoint {
                                ip: Some(local_ip.to_string()),
                                port: Some(u32::from(kcp_port)),
                            }),
                            client_ip: None,
                            server_mac: Some(smac.to_owned()),
                        }),
                    }),
                    server_id: if empty_id {
                        Some(Vec::new())
                    } else {
                        Some(account.short_id().into_bytes())
                    },
                    roles: Some(pb::P2pRolePairs {
                        medium: Some(0x20),
                        role_pair_types: Some(0x20),
                        entries: vec![pb::P2pRolePairInfo {
                            role_pair_type: Some(rpt),
                            can_be_server: cbs,
                            can_be_client: None,
                            c_link_client_type: full_links.then_some(0x20),
                            c_link_server_type: full_links.then_some(1),
                            s_link_client_type: full_links.then_some(0x20),
                            s_link_server_type: full_links.then_some(1),
                        }],
                    }),
                }),
                ..Default::default()
            }
            .encode_to_vec();

            let reqs_before = go.connection_requests();
            let mut events = session.events();
            let t0 = std::time::Instant::now();
            if let Err(e) = session.send_link_upgrade_frame(full, &sa, envelope).await {
                println!("  [SEND_FAIL] {name}: {e:#}");
                let _ = session.cancel_upgrade_logical(full).await;
                continue;
            }
            let deadline = tokio::time::sleep(Duration::from_secs(wait_secs));
            tokio::pin!(deadline);
            let mut outcome = format!("timeout_{wait_secs}s");
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    Ok((n, addr)) = udp.recv_from(&mut buf) => {
                        outcome = format!("UDP_RX!!! {n}B from {addr} in {}ms", t0.elapsed().as_millis());
                        break;
                    }
                    ev = events.recv() => match ev {
                        Ok(SessionEvent::LinkUpgrade { full: ev_f, frame: f, .. }) if ev_f == full => {
                            outcome = format!("BLE_UPGRADE len={} in {}ms", f.len(), t0.elapsed().as_millis());
                            break;
                        }
                        Ok(SessionEvent::LinkUpgradeFailed { full: ev_f, reason }) if ev_f == full => {
                            outcome = format!("BLE_FAIL({reason}) in {}ms", t0.elapsed().as_millis());
                            break;
                        }
                        Ok(SessionEvent::Disconnected(r)) => {
                            outcome = format!("DISC({r})");
                            break;
                        }
                        _ => {}
                    }
                }
            }
            let reqs_delta = go.connection_requests().saturating_sub(reqs_before);
            println!(
                "  [{name}] => {outcome} (wfd_req+={reqs_delta}, connected={})",
                go.connected_devices()
            );
            let _ = session.cancel_upgrade_logical(full).await;
            if outcome.starts_with("UDP_RX")
                || outcome.starts_with("BLE_UPGRADE")
                || reqs_delta > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = session.close().await;
        go.stop();
        return Ok(());
    }

    if role == "test-go-matrix" {
        let custom_ssid = flag_value(args, "--ssid");
        let wait_secs: u64 = flag_value(args, "--wait")
            .and_then(|s| s.parse().ok())
            .unwrap_or(6);
        println!("Starting WinRT concurrent Wi-Fi Direct GO for matrix (listener active)...");
        let mut go = match custom_ssid {
            Some(ssid) => {
                hyperclix_core::proximity::WinDirectGo::start_with_ssid(
                    ssid,
                    Duration::from_secs(10),
                )
                .await?
            }
            None => hyperclix_core::proximity::WinDirectGo::start(Duration::from_secs(10)).await?,
        };
        let local_ip = go.local_ip();
        let udp = tokio::net::UdpSocket::bind((local_ip, 0)).await?;
        let kcp_port = udp.local_addr()?.port();
        println!("GO ready: {local_ip}:{kcp_port} ssid={}", go.ssid());

        let query_frame = pb::LinkUpgradeFrame {
            upgrade_type: Some(2),
            server_query: Some(pb::ServerQuery {
                config: Some(pb::ClientConfig {
                    medium: Some(0x20),
                    address: Some(mac.clone()),
                }),
                can_be_server: Some(1),
                can_be_client: None,
                flag4: None,
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(0x20),
                    entries: vec![pb::P2pRolePairInfo {
                        role_pair_type: Some(2),
                        can_be_server: Some(1),
                        can_be_client: None,
                        c_link_client_type: Some(0x20),
                        c_link_server_type: Some(1),
                        s_link_client_type: Some(0x20),
                        s_link_server_type: Some(1),
                    }],
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec();

        // (name, envelope, rpts_mask, rpt, cbs, cbc, full_links, ch, empty_id)
        // envelope: 0=Upgrade, 1=Ack(status_code=None), 2=Ack(status_code=Some(0)), 3=ServiceResponse(status=None)
        let cases: Vec<(
            &str,
            u8,
            u64,
            u64,
            Option<u64>,
            Option<u64>,
            bool,
            u32,
            bool,
        )> = vec![
            // Primary focus: Ack(status_code=None) + full P2pRolePairInfo links
            ("ack_none_full_t2_cbs1_rpts20", 1, 0x20, 2, Some(1), None, true, 0, false),
            ("ack_none_full_t2_cbs5_rpts20", 1, 0x20, 2, Some(5), None, true, 0, false),
            ("ack_none_full_t1_cbs5_rpts20", 1, 0x20, 1, Some(5), None, true, 0, false),
            ("ack_none_full_t1_cbs1_cbc1_rpts1", 1, 1, 1, Some(1), Some(1), true, 0, false),
            ("ack_none_full_t2_cbs1_rpts2", 1, 2, 2, Some(1), None, true, 0, false),
            ("ack_none_full_t6_cbs5_rpts20", 1, 0x20, 6, Some(5), None, true, 0, false),
            ("ack_none_full_t2_cbs5_ch44", 1, 0x20, 2, Some(5), None, true, 44, false),
            ("ack_none_full_t1_cbs5_ch44", 1, 0x20, 1, Some(5), None, true, 44, false),
            ("ack_none_nolink_t1_cbs5", 1, 0x20, 1, Some(5), None, false, 0, false),
            // Envelope variants with full links
            ("upg_full_t2_cbs1_rpts20", 0, 0x20, 2, Some(1), None, true, 0, false),
            ("upg_full_t1_cbs5_rpts20", 0, 0x20, 1, Some(5), None, true, 0, false),
            ("sr_full_t2_cbs1_rpts20", 3, 0x20, 2, Some(1), None, true, 0, false),
            ("sr_full_t1_cbs5_rpts20", 3, 0x20, 1, Some(5), None, true, 0, false),
            ("ack_zero_full_t2_cbs5_rpts20", 2, 0x20, 2, Some(5), None, true, 0, false),
            ("ack_none_full_t2_nocbs_cbc1", 1, 0x20, 2, None, Some(1), true, 0, false),
            ("ack_none_full_t1_emptyid", 1, 0x20, 1, Some(5), None, true, 0, true),
        ];

        let mut buf = [0u8; 2048];
        for (name, envelope, rpts_mask, rpt, cbs, cbc, full_links, ch, empty_id) in cases {
            let Ok((full, _)) = session
                .probe_link_upgrade_query_open(&query_frame, Duration::from_secs(5), true)
                .await
            else {
                println!("  [QUERY_FAIL] {name}");
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            };
            let sa = pb::LinkUpgradeFrame {
                upgrade_type: Some(1),
                server_available: Some(pb::ServerAvailable {
                    config: Some(pb::MediumConfig {
                        medium: Some(0x20),
                        lan_kcp: None,
                        wifi: Some(pb::WifiGroupConfig {
                            ssid: Some(go.ssid().to_owned()),
                            password: Some(go.password().to_owned()),
                            channel: Some(ch),
                            kcp: Some(pb::KcpEndpoint {
                                ip: Some(local_ip.to_string()),
                                port: Some(u32::from(kcp_port)),
                            }),
                            client_ip: None,
                            server_mac: Some(mac.clone()),
                        }),
                    }),
                    server_id: if empty_id {
                        Some(Vec::new())
                    } else {
                        Some(account.short_id().into_bytes())
                    },
                    roles: Some(pb::P2pRolePairs {
                        medium: Some(0x20),
                        role_pair_types: Some(rpts_mask),
                        entries: vec![pb::P2pRolePairInfo {
                            role_pair_type: Some(rpt),
                            can_be_server: cbs,
                            can_be_client: cbc,
                            c_link_client_type: full_links.then_some(0x20),
                            c_link_server_type: full_links.then_some(1),
                            s_link_client_type: full_links.then_some(0x20),
                            s_link_server_type: full_links.then_some(1),
                        }],
                    }),
                }),
                ..Default::default()
            }
            .encode_to_vec();

            let reqs_before = go.connection_requests();
            let mut events = session.events();
            let t0 = std::time::Instant::now();
            if let Err(e) = session.send_link_upgrade_frame(full, &sa, envelope).await {
                println!("  [SEND_FAIL] {name}: {e:#}");
                let _ = session.cancel_upgrade_logical(full).await;
                continue;
            }
            let deadline = tokio::time::sleep(Duration::from_secs(wait_secs));
            tokio::pin!(deadline);
            let mut outcome = format!("timeout_{wait_secs}s");
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    Ok((n, addr)) = udp.recv_from(&mut buf) => {
                        outcome = format!("UDP_RX!!! {n}B from {addr} in {}ms", t0.elapsed().as_millis());
                        break;
                    }
                    ev = events.recv() => match ev {
                        Ok(SessionEvent::LinkUpgrade { full: ev_f, frame: f, .. }) if ev_f == full => {
                            outcome = format!("BLE_UPGRADE len={} in {}ms", f.len(), t0.elapsed().as_millis());
                            break;
                        }
                        Ok(SessionEvent::LinkUpgradeFailed { full: ev_f, reason }) if ev_f == full => {
                            outcome = format!("BLE_FAIL({reason}) in {}ms", t0.elapsed().as_millis());
                            break;
                        }
                        Ok(SessionEvent::Disconnected(r)) => {
                            outcome = format!("DISC({r})");
                            break;
                        }
                        _ => {}
                    }
                }
            }
            let reqs_delta = go.connection_requests().saturating_sub(reqs_before);
            println!(
                "  [{name}] => {outcome} (wfd_req+={reqs_delta}, connected={})",
                go.connected_devices()
            );
            let _ = session.cancel_upgrade_logical(full).await;
            if outcome.starts_with("UDP_RX")
                || outcome.starts_with("BLE_UPGRADE")
                || reqs_delta > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = session.close().await;
        go.stop();
        return Ok(());
    }

    if role == "test-go" {
        let reply_kind = flag_value(args, "--reply-kind").unwrap_or_else(|| "ack-none".into());
        let channel: u32 = flag_value(args, "--channel")
            .and_then(|s| s.parse().ok())
            .unwrap_or(36);
        let timeout_secs: u64 = flag_value(args, "--timeout")
            .and_then(|s| s.parse().ok())
            .unwrap_or(30);
        let client_ip = flag_value(args, "--client-ip");
        let empty_id = args.iter().any(|a| a == "--empty-id");
        let rpt: u64 = flag_value(args, "--rpt")
            .and_then(|s| s.parse().ok())
            .unwrap_or(2);
        let cbs: u64 = flag_value(args, "--cbs")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let envelope: u8 = match reply_kind.as_str() {
            "ack-none" => 1,
            "ack" | "ack-zero" => 2,
            "sr" | "service-response" => 3,
            "sr-v1" => 4,
            _ => 0,
        };
        let custom_ssid = flag_value(args, "--ssid");
        let go_mode = flag_value(args, "--go-mode").unwrap_or_else(|| "wfd-intensive".into());

        println!(
            "Starting WinRT concurrent GO (go_mode={go_mode}, ch={channel}, timeout={timeout_secs}s, rpt={rpt}, cbs={cbs}, empty_id={empty_id}, client_ip={client_ip:?})..."
        );
        let mut go = hyperclix_core::proximity::WinDirectGo::start_with_mode(
            &go_mode,
            custom_ssid,
            Duration::from_secs(10),
        )
        .await?;
        let local_ip = go.local_ip();
        let effective_channel = go.operating_channel().map(u32::from).unwrap_or(channel);
        let udp = tokio::net::UdpSocket::bind((local_ip, 0)).await?;
        let kcp_port = udp.local_addr()?.port();
        println!(
            "GO ready: local={local_ip}:{kcp_port} ssid={} channel={effective_channel} (requested={channel}) mac={mac}",
            go.ssid()
        );

        let query_frame = pb::LinkUpgradeFrame {
            upgrade_type: Some(2),
            server_query: Some(pb::ServerQuery {
                config: Some(pb::ClientConfig {
                    medium: Some(0x20),
                    address: Some(mac.clone()),
                }),
                can_be_server: Some(1),
                can_be_client: None,
                flag4: None,
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(0x20),
                    entries: vec![pb::P2pRolePairInfo {
                        role_pair_type: Some(2),
                        can_be_server: Some(1),
                        can_be_client: None,
                        c_link_client_type: Some(0x20),
                        c_link_server_type: Some(1),
                        s_link_client_type: Some(0x20),
                        s_link_server_type: Some(1),
                    }],
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec();

        let (full, reply) = session
            .probe_link_upgrade_query_open(
                &query_frame,
                Duration::from_secs(timeout_secs),
                true,
            )
            .await?;
        println!("Phone replied to GO query (full={full}, {} bytes)", reply.len());

        let sa = pb::LinkUpgradeFrame {
            upgrade_type: Some(1),
            server_available: Some(pb::ServerAvailable {
                config: Some(pb::MediumConfig {
                    medium: Some(0x20),
                    lan_kcp: None,
                    wifi: Some(pb::WifiGroupConfig {
                        ssid: Some(go.ssid().to_owned()),
                        password: Some(go.password().to_owned()),
                        channel: Some(effective_channel),
                        kcp: Some(pb::KcpEndpoint {
                            ip: Some(local_ip.to_string()),
                            port: Some(u32::from(kcp_port)),
                        }),
                        client_ip,
                        server_mac: Some(mac.clone()),
                    }),
                }),
                server_id: if empty_id {
                    Some(Vec::new())
                } else {
                    Some(account.short_id().into_bytes())
                },
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(0x20),
                    entries: vec![pb::P2pRolePairInfo {
                        role_pair_type: Some(rpt),
                        can_be_server: Some(cbs),
                        can_be_client: None,
                        c_link_client_type: Some(0x20),
                        c_link_server_type: Some(1),
                        s_link_client_type: Some(0x20),
                        s_link_server_type: Some(1),
                    }],
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec();

        let mut events = session.events();
        let t0 = std::time::Instant::now();
        println!("Sending ServerAvailable (envelope={envelope}/{reply_kind}) on full={full}...");
        session.send_link_upgrade_frame(full, &sa, envelope).await?;

        let mut buf = [0u8; 2048];
        let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs + 3));
        tokio::pin!(deadline);
        let mut got_udp = false;
        let mut last_reqs = 0usize;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    println!("Finished {}s wait (got_udp={got_udp}, wfd_reqs={})", timeout_secs + 3, go.connection_requests());
                    break;
                }
                _ = tick.tick() => {
                    let reqs = go.connection_requests();
                    if reqs != last_reqs {
                        println!("  [{}ms] WFD ConnectionRequested={reqs} connected={}", t0.elapsed().as_millis(), go.connected_devices());
                        last_reqs = reqs;
                    }
                }
                res = udp.recv_from(&mut buf) => match res {
                    Ok((n, addr)) => {
                        got_udp = true;
                        println!("  [UDP RX!!!] {}ms {n} bytes from {addr}", t0.elapsed().as_millis());
                        if n >= 8 {
                            println!("  hdr={:02x?}", &buf[..n.min(32)]);
                        }
                    }
                    Err(e) => {
                        println!("  [UDP ERR] {e}");
                        break;
                    }
                },
                ev = events.recv() => match ev {
                    Ok(SessionEvent::LinkUpgrade { full: ev_f, frame: f, .. }) if ev_f == full => {
                        println!("  [BLE LinkUpgrade] {}ms full={ev_f} len={}", t0.elapsed().as_millis(), f.len());
                    }
                    Ok(SessionEvent::LinkUpgradeFailed { full: ev_f, reason }) if ev_f == full => {
                        println!("  [BLE LinkUpgradeFailed] {}ms {reason}", t0.elapsed().as_millis());
                        break;
                    }
                    Ok(SessionEvent::Disconnected(r)) => {
                        println!("  [BLE Disconnected] {r}");
                        break;
                    }
                    _ => {}
                }
            }
        }
        let _ = session.cancel_upgrade_logical(full).await;
        let _ = session.close().await;
        go.stop();
        return Ok(());
    }

    if role == "matrix" {
        let mk_query = |cbs: Option<u64>, cbc: Option<u64>, flag4: Option<u64>, roles: Option<pb::P2pRolePairs>| {
            pb::LinkUpgradeFrame {
                upgrade_type: Some(2),
                server_query: Some(pb::ServerQuery {
                    config: Some(pb::ClientConfig {
                        medium: Some(0x20),
                        address: Some(mac.clone()),
                    }),
                    can_be_server: cbs,
                    can_be_client: cbc,
                    flag4,
                    roles,
                }),
                ..Default::default()
            }
            .encode_to_vec()
        };
        let mk_role = |t: u64, cbs: Option<u64>, cbc: Option<u64>, full_links: bool| pb::P2pRolePairInfo {
            role_pair_type: Some(t),
            can_be_server: cbs,
            can_be_client: cbc,
            c_link_client_type: full_links.then_some(0x20),
            c_link_server_type: full_links.then_some(1),
            s_link_client_type: full_links.then_some(0x20),
            s_link_server_type: full_links.then_some(1),
        };
        let mk_roles = |types: u64, entries: Vec<pb::P2pRolePairInfo>| pb::P2pRolePairs {
            medium: Some(0x20),
            role_pair_types: Some(types),
            entries,
        };
        let mk_sa = |roles: Option<pb::P2pRolePairs>| {
            pb::LinkUpgradeFrame {
                upgrade_type: Some(1),
                server_available: Some(pb::ServerAvailable {
                    config: Some(pb::MediumConfig {
                        medium: Some(0x20),
                        lan_kcp: None,
                        wifi: Some(pb::WifiGroupConfig {
                            ssid: Some("DIRECT-HC-Test".into()),
                            password: Some("HyperClix1".into()),
                            channel: Some(44),
                            kcp: Some(pb::KcpEndpoint {
                                ip: Some("192.168.137.1".into()),
                                port: Some(55852),
                            }),
                            client_ip: None,
                            server_mac: Some(mac.clone()),
                        }),
                    }),
                    server_id: Some(account.short_id().into_bytes()),
                    roles,
                }),
                ..Default::default()
            }
            .encode_to_vec()
        };

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("f_none_t2_cbs1_full_m20", mk_query(Some(1), None, None, Some(mk_roles(0x20, vec![mk_role(2, Some(1), None, true)])))),
            ("f_none_no_roles", mk_query(Some(1), None, None, None)),
        ];

        println!("=== Running {} P2P matrix probes ===", cases.len());
        for (name, frame) in cases {
            match session.probe_link_upgrade_query(&frame, Duration::from_secs(4)).await {
                Ok((_, reply)) => match pb::LinkUpgradeFrame::decode(reply.as_slice()) {
                    Ok(p) => {
                        let role_s = p.server_available.as_ref().and_then(|a| a.roles.as_ref()).map(|r| format!("{r:?}")).unwrap_or_default();
                        let ch_s = p.server_available.as_ref().and_then(|a| a.config.as_ref()).and_then(|c| c.wifi.as_ref()).map(|w| format!("ch={:?} ip={:?} mac={:?}", w.channel, w.kcp, w.server_mac)).unwrap_or_default();
                        println!("  [OK] {name}: type={:?} {role_s} {ch_s} sq={:?}", p.upgrade_type, p.server_query);
                    }
                    Err(e) => println!("  [DEC_ERR] {name}: {e}"),
                },
                Err(e) => println!("  [FAIL] {name}: {e:#}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let _ = session.close().await;
        return Ok(());
    }

    let frame = if role == "server-go" {
        pb::LinkUpgradeFrame {
            upgrade_type: Some(1),
            server_available: Some(pb::ServerAvailable {
                config: Some(pb::MediumConfig {
                    medium: Some(0x20),
                    lan_kcp: None,
                    wifi: Some(pb::WifiGroupConfig {
                        ssid: Some("DIRECT-HC-Test".into()),
                        password: Some("HyperClix1".into()),
                        channel: Some(44),
                        kcp: Some(pb::KcpEndpoint {
                            ip: Some("192.168.137.1".into()),
                            port: Some(55852),
                        }),
                        client_ip: None,
                        server_mac: Some(mac),
                    }),
                }),
                server_id: Some(account.short_id().into_bytes()),
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(1),
                    entries: vec![pb::P2pRolePairInfo {
                        role_pair_type: Some(1),
                        can_be_server: Some(5),
                        can_be_client: None,
                        c_link_client_type: None,
                        c_link_server_type: None,
                        s_link_client_type: None,
                        s_link_server_type: None,
                    }],
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec()
    } else {
        pb::LinkUpgradeFrame {
            upgrade_type: Some(2),
            server_query: Some(pb::ServerQuery {
                config: Some(pb::ClientConfig {
                    medium: Some(0x20),
                    address: Some(mac),
                }),
                can_be_server,
                can_be_client,
                flag4: Some(1),
                roles: Some(pb::P2pRolePairs {
                    medium: Some(0x20),
                    role_pair_types: Some(role_mask),
                    entries: role_entries,
                }),
            }),
            ..Default::default()
        }
        .encode_to_vec()
    };

    match session
        .probe_link_upgrade_query(&frame, Duration::from_secs(12))
        .await
    {
        Ok((full, reply)) => {
            println!("=== Received LinkUpgrade frame (full={full}, {} bytes) ===", reply.len());
            match pb::LinkUpgradeFrame::decode(reply.as_slice()) {
                Ok(parsed) => {
                    println!("  upgrade_type: {:?}", parsed.upgrade_type);
                    if let Some(av) = parsed.server_available {
                        println!("  server_id len: {}", av.server_id.as_ref().map(|v| v.len()).unwrap_or(0));
                        if let Some(roles) = av.roles {
                            println!("  roles: medium={:?} types={:?} entries={:?}", roles.medium, roles.role_pair_types, roles.entries);
                        }
                        if let Some(cfg) = av.config {
                            println!("  medium: {:?}", cfg.medium);
                            if let Some(w) = cfg.wifi {
                                println!(
                                    "  wifi: ssid_len={} pass_len={} channel={:?} client_ip={:?} server_mac={:?} kcp={:?}",
                                    w.ssid.as_ref().map(|s| s.len()).unwrap_or(0),
                                    w.password.as_ref().map(|s| s.len()).unwrap_or(0),
                                    w.channel,
                                    w.client_ip,
                                    w.server_mac,
                                    w.kcp
                                );
                            }
                            if let Some(lan) = cfg.lan_kcp {
                                println!("  lan_kcp: {:?}", lan);
                            }
                        }
                    }
                    if let Some(sq) = parsed.server_query {
                        println!("  server_query: {:?}", sq);
                    }
                }
                Err(err) => println!("  decode error: {err}"),
            }
        }
        Err(err) => println!("PROBE RESULT: {err:#}"),
    }
    let _ = session.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_help();
        return Ok(());
    };
    if has_flag(&args, "-h") || has_flag(&args, "--help") || cmd == "help" {
        print_help();
        return Ok(());
    }

    let filter = tracing_subscriber::EnvFilter::try_from_env("HYPERCLIX_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,mdns_sd=warn,hyper_util=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let rest = &args[1..];
    match cmd {
        "status" => cmd_status().await,
        "login" => cmd_login(rest).await,
        "scan" => cmd_scan(rest).await,
        "mdns" => cmd_mdns(rest).await,
        "connect-ble" => cmd_connect_ble(rest).await,
        "connect-lan" => cmd_connect_lan(rest).await,
        "connect-p2p" => cmd_connect_p2p(rest).await,
        "dump-services" => cmd_dump_services(rest).await,
        "hotspot-status" => cmd_hotspot_status(rest).await,
        "start-hotspot" => cmd_start_hotspot(rest).await,
        "probe-p2p" => cmd_probe_p2p(rest).await,
        "clipboard" => cmd_clipboard(rest).await,
        "send-file" => cmd_send_file(rest).await,
        "recv-file" => cmd_recv_file(rest).await,
        other => {
            print_help();
            bail!("Unknown command: {other}");
        }
    }
}
