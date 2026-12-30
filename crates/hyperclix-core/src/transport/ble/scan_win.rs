//! WinRT BLE advertisement scanner for Xiaomi / Lyra (`0xFCC0` / `0xFC66`).
//!
//! Enables `AllowExtendedAdvertisements(true)` because HyperOS devices transmit
//! `0xFCC0` Lyra advertisements as BLE 5.0 Extended Advertising sets.

use crate::{Result, identity::Account};
use anyhow::{Context, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};
use windows::{
    Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
        BluetoothLEScanningMode,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::DataReader,
};

const UUID_FCC0: u16 = 0xFCC0;
const UUID_FC66: u16 = 0xFC66;
const AD_TYPE_SHORT_LOCAL_NAME: u8 = 0x08;
const AD_TYPE_COMPLETE_LOCAL_NAME: u8 = 0x09;
const AD_TYPE_SERVICE_DATA_16: u8 = 0x16;
const AD_TYPE_MANUFACTURER_DATA: u8 = 0xFF;

#[derive(Clone, Debug)]
pub struct NearbyOptions {
    /// Unused on Windows (WinRT selects the default Bluetooth radio).
    pub adapter: Option<String>,
    pub duration: Duration,
}

impl Default for NearbyOptions {
    fn default() -> Self {
        Self {
            adapter: None,
            duration: Duration::from_secs(8),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Advertisement {
    pub flags: u16,
    pub device_type: u8,
    pub advertising_id: u32,
    pub same_account: Option<bool>,
    pub name: Option<String>,
    pub records: Vec<(u8, Vec<u8>)>,
}

impl Advertisement {
    pub(crate) fn empty() -> Self {
        Self {
            flags: 0,
            device_type: 1,
            advertising_id: 0,
            same_account: None,
            name: None,
            records: Vec::new(),
        }
    }

    // Parse Lyra BLE service-data TLV header (flags, account filter, records).
    fn parse(data: &[u8], account_filter: [u8; 2]) -> Result<Self> {
        ensure!(
            data.len() >= 7,
            "Lyra BLE advertisement header is incomplete"
        );
        let flags = u16::from_be_bytes([data[0], data[1]]);
        let mut position = 7;
        let same_account = if flags & 1 != 0 {
            ensure!(
                data.len() >= position + 2,
                "Lyra BLE account filter is incomplete"
            );
            let same = data[position..position + 2] == account_filter;
            position += 2;
            Some(same)
        } else {
            None
        };
        for (flag, length) in [(2, 2), (4, 3)] {
            if flags & flag != 0 {
                position += length;
            }
        }
        ensure!(
            position <= data.len(),
            "Lyra BLE account filters are incomplete"
        );
        let mut records = Vec::new();
        let mut name = None;
        while position < data.len() {
            let head = data[position];
            position += 1;
            let (kind, length) = if head < 0xa0 {
                (head >> 4, usize::from(head & 15))
            } else {
                let length = *data
                    .get(position)
                    .context("Lyra BLE record length is missing")?;
                position += 1;
                (
                    head,
                    usize::from(if flags & 0x100 != 0 {
                        length
                    } else {
                        length >> 4
                    }),
                )
            };
            let end = position
                .checked_add(length)
                .context("Lyra BLE record length overflow")?;
            let value = data
                .get(position..end)
                .context("Lyra BLE record is incomplete")?;
            if kind == 2 {
                name = decode_truncated_utf8(value);
            }
            records.push((kind, value.to_vec()));
            position = end;
        }
        Ok(Self {
            flags,
            device_type: data[2],
            advertising_id: u32::from_be_bytes(data[3..7].try_into().unwrap()),
            same_account,
            name,
            records,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BleDevice {
    pub path: String,
    pub adapter_address: String,
    pub adapter_address_type: String,
    pub address: String,
    pub address_type: String,
    pub paired: bool,
    pub name: String,
    pub rssi: Option<i16>,
    pub advertisement: Advertisement,
}

impl BleDevice {
    pub fn from_address(address: impl Into<String>, address_type: impl Into<String>) -> Self {
        let address = address.into().trim().to_ascii_uppercase();
        let name = address.clone();
        Self {
            path: format!("winble://{address}"),
            adapter_address: String::new(),
            adapter_address_type: "public".into(),
            address,
            address_type: address_type.into(),
            paired: false,
            name,
            rssi: None,
            advertisement: Advertisement::empty(),
        }
    }
}

fn format_mac(addr: u64) -> String {
    let b = addr.to_be_bytes();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[2], b[3], b[4], b[5], b[6], b[7]
    )
}

pub(crate) fn parse_mac(mac: &str) -> Result<u64> {
    let parts: Vec<&str> = mac.trim().split([':', '-']).collect();
    ensure!(parts.len() == 6, "invalid BLE MAC address `{mac}`");
    let mut addr = 0u64;
    for part in parts {
        let byte = u8::from_str_radix(part, 16)
            .with_context(|| format!("invalid BLE MAC address `{mac}`"))?;
        addr = (addr << 8) | u64::from(byte);
    }
    Ok(addr)
}

fn read_buffer(buffer: &windows::Storage::Streams::IBuffer) -> windows::core::Result<Vec<u8>> {
    let len = buffer.Length()? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    let reader = DataReader::FromBuffer(buffer)?;
    let mut bytes = vec![0u8; len];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn decode_truncated_utf8(bytes: &[u8]) -> Option<String> {
    let valid = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    let trimmed = valid.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_mac_like_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split([':', '-']).collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn resolve_ble_device_name(
    adv_name: Option<&str>,
    local_name: Option<&str>,
    fallback: &str,
) -> String {
    let adv = adv_name.map(str::trim).filter(|s| !s.is_empty());
    let local = local_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_mac_like_name(s));
    match (adv, local) {
        (Some(a), Some(b)) if b.starts_with(a) && b.len() > a.len() => b.to_owned(),
        (Some(a), _) => a.to_owned(),
        (None, Some(b)) => b.to_owned(),
        (None, None) => fallback.to_owned(),
    }
}

#[derive(Default)]
struct SeenEntry {
    local_name: Option<String>,
    device: Option<BleDevice>,
}

pub struct NearbyScanner {
    devices: watch::Receiver<Vec<BleDevice>>,
    cached: Arc<Mutex<Vec<BleDevice>>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<()>>>,
}

impl NearbyScanner {
    pub async fn lookup_bluez_device(
        _account: &Account,
        address: &str,
    ) -> Result<Option<BleDevice>> {
        // Windows has no BlueZ ObjectManager cache; caller can fall back to random address connect.
        let trimmed = address.trim();
        if trimmed.is_empty() || parse_mac(trimmed).is_err() {
            return Ok(None);
        }
        Ok(Some(BleDevice::from_address(trimmed, "random")))
    }

    pub async fn start(account: &Account, options: NearbyOptions) -> Result<Self> {
        let account_filter: [u8; 2] = Sha256::digest(account.uid.as_bytes())[..2]
            .try_into()
            .unwrap();
        let (updates, devices) = watch::channel(Vec::new());
        let cached_store = Arc::new(Mutex::new(Vec::new()));
        let cached_sink = Arc::clone(&cached_store);
        let (stop, mut stopped) = watch::channel(false);

        let watcher = BluetoothLEAdvertisementWatcher::new()
            .context("create Windows BluetoothLEAdvertisementWatcher")?;
        let _ = watcher.SetAllowExtendedAdvertisements(true);
        watcher
            .SetScanningMode(BluetoothLEScanningMode::Active)
            .context("set BLE scanning mode to Active")?;

        let seen: Arc<Mutex<BTreeMap<String, SeenEntry>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let seen_cb = Arc::clone(&seen);
        let updates_cb = updates.clone();

        let token = watcher.Received(&TypedEventHandler::<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementReceivedEventArgs,
        >::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let addr = args.BluetoothAddress()?;
            let address = format_mac(addr);
            let address_type = match args.BluetoothAddressType().ok().map(|t| t.0) {
                Some(0) => "public",
                Some(1) => "random",
                _ => "random",
            };
            let rssi = args.RawSignalStrengthInDBm().ok();
            let adv_payload = args.Advertisement()?;

            let mut local_name = adv_payload
                .LocalName()
                .ok()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty());

            let sections = adv_payload.DataSections()?;
            let count = sections.Size()?;
            let mut parsed_adv: Option<Advertisement> = None;

            for i in 0..count {
                let Ok(section) = sections.GetAt(i) else {
                    continue;
                };
                let Ok(data_type) = section.DataType() else {
                    continue;
                };
                let Ok(buffer) = section.Data() else {
                    continue;
                };
                let Ok(bytes) = read_buffer(&buffer) else {
                    continue;
                };
                if data_type == AD_TYPE_COMPLETE_LOCAL_NAME || data_type == AD_TYPE_SHORT_LOCAL_NAME
                {
                    if local_name.is_none() {
                        local_name = decode_truncated_utf8(&bytes);
                    }
                    continue;
                }
                if data_type != AD_TYPE_SERVICE_DATA_16 || bytes.len() < 2 {
                    continue;
                }
                let uuid = u16::from_le_bytes([bytes[0], bytes[1]]);
                if uuid != UUID_FCC0 && uuid != UUID_FC66 {
                    continue;
                }
                if let Ok(adv) = Advertisement::parse(&bytes[2..], account_filter) {
                    // Prefer 0xFCC0 over 0xFC66 when both appear.
                    if parsed_adv.is_none() || uuid == UUID_FCC0 {
                        parsed_adv = Some(adv);
                    }
                }
            }

            let mut map = seen_cb.lock().unwrap();
            let entry = map.entry(address.clone()).or_default();
            if let Some(new_name) = local_name {
                let keep = entry
                    .local_name
                    .as_deref()
                    .is_none_or(|old| new_name.len() > old.len());
                if keep {
                    entry.local_name = Some(new_name);
                }
            }

            let mut changed = false;
            if let Some(adv) = parsed_adv {
                let name = resolve_ble_device_name(
                    adv.name.as_deref(),
                    entry.local_name.as_deref(),
                    "Xiaomi Device",
                );
                entry.device = Some(BleDevice {
                    path: format!("winble://{address}"),
                    adapter_address: String::new(),
                    adapter_address_type: "public".into(),
                    address,
                    address_type: address_type.into(),
                    paired: false,
                    name,
                    rssi,
                    advertisement: adv,
                });
                changed = true;
            } else if let Some(dev) = entry.device.as_mut() {
                if let Some(new_rssi) = rssi {
                    dev.rssi = Some(new_rssi);
                }
                let updated = resolve_ble_device_name(
                    dev.advertisement.name.as_deref(),
                    entry.local_name.as_deref(),
                    "Xiaomi Device",
                );
                if updated != dev.name {
                    dev.name = updated;
                    changed = true;
                }
            }

            if changed {
                let list: Vec<BleDevice> = map
                    .values()
                    .filter_map(|e| e.device.clone())
                    .collect();
                drop(map);
                updates_cb.send_replace(list);
            }
            Ok(())
        }))
        .context("register BLE Received handler")?;

        watcher
            .Start()
            .context("start Windows BLE advertisement watcher")?;
        tracing::info!("[nearby] Windows WinRT Lyra LE discovery started (extended adv enabled)");

        let task = tokio::spawn(async move {
            let deadline = tokio::time::sleep(options.duration);
            tokio::pin!(deadline);
            tokio::select! {
                _ = &mut deadline => {}
                _ = stopped.changed() => {}
            }
            let _ = watcher.Stop();
            let _ = watcher.RemoveReceived(token);
            let snapshot: Vec<BleDevice> = seen
                .lock()
                .unwrap()
                .values()
                .filter_map(|e| e.device.clone())
                .collect();
            *cached_sink.lock().unwrap() = snapshot.clone();
            let same = snapshot
                .iter()
                .filter(|d| d.advertisement.same_account == Some(true))
                .count();
            tracing::info!(
                "[nearby] Windows WinRT BLE discovery finished: devices={}, same_account={same}",
                snapshot.len()
            );
            Ok(())
        });

        Ok(Self {
            devices,
            cached: cached_store,
            stop,
            task: Some(task),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<BleDevice>> {
        self.devices.clone()
    }

    pub fn devices(&self) -> Vec<BleDevice> {
        self.devices.borrow().clone()
    }

    pub fn cached_devices(&self) -> Vec<BleDevice> {
        self.cached.lock().unwrap().clone()
    }

    pub async fn wait(&mut self) -> Result<Vec<BleDevice>> {
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok(self.devices())
    }

    pub async fn close(mut self) -> Result<()> {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok(())
    }
}

impl Drop for NearbyScanner {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// Continuously listen for encrypted Xiaomi/Lyra BLE extended advertisements (`0x038F` / `0xA2`)
/// using Passive scanning (minimal radio power) and deliver decoded `universalClipboard` events.
///
/// Uses `key_store` dynamically so newly learned `adv_key` values take effect immediately without
/// restarting the watcher. Stops cleanly when `stop` becomes `true`.
pub async fn watch_adv_clipboard(
    account_uid: String,
    key_store: super::adv_msg::AdvKeyStore,
    mut stop: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(super::adv_msg::BleAdvClipboardEvent) + Send + Sync>,
) -> Result<()> {
    let filter = super::adv_msg::account_filter(&account_uid);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<super::adv_msg::EncryptedAdvMessage>();

    let watcher = BluetoothLEAdvertisementWatcher::new()
        .context("create Windows BLE passive advertisement watcher")?;
    let _ = watcher.SetAllowExtendedAdvertisements(true);
    // Passive scanning receives extended advertisements without sending active scan requests.
    watcher
        .SetScanningMode(BluetoothLEScanningMode::Passive)
        .context("set BLE scanning mode to Passive")?;

    let token = watcher.Received(&TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementReceivedEventArgs,
    >::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let adv_payload = args.Advertisement()?;
        let sections_raw = adv_payload.DataSections()?;
        let count = sections_raw.Size()?;
        for i in 0..count {
            let Ok(section) = sections_raw.GetAt(i) else {
                continue;
            };
            let Ok(data_type) = section.DataType() else {
                continue;
            };
            if data_type != AD_TYPE_MANUFACTURER_DATA {
                continue;
            }
            let Ok(buffer) = section.Data() else {
                continue;
            };
            let Ok(bytes) = read_buffer(&buffer) else {
                continue;
            };
            if let Some(msg) = super::adv_msg::parse_encrypted_adv(&bytes, Some(filter)) {
                let _ = tx.send(msg);
            }
        }
        Ok(())
    }))?;

    watcher
        .Start()
        .context("start passive BLE clipboard advertisement watcher")?;
    tracing::info!(
        target: "clipboard",
        "[clipboard] passive WinRT BLE extended-adv clipboard watcher started"
    );

    let mut dedup = super::adv_msg::AdvMessageDedup::default();
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            msg = rx.recv() => match msg {
                Some(msg) => {
                    let short_id = msg.short_id();
                    let Some(key) = key_store.get(&short_id) else {
                        tracing::debug!(
                            target: "clipboard",
                            "[clipboard] BLE adv 0xA2 from {short_id} ignored: no cached adv_key"
                        );
                        continue;
                    };
                    match super::adv_msg::decode_clipboard_from_adv(&msg, &key) {
                        Ok(events) => {
                            for ev in events {
                                if dedup.should_deliver(&ev) {
                                    tracing::info!(
                                        target: "clipboard",
                                        "[clipboard] BLE adv clipboard received: device={} msg_seq={} clip_seq={} inline={} len={}",
                                        ev.device_id,
                                        ev.msg_seq,
                                        ev.metadata.sequence,
                                        ev.inline.is_some(),
                                        ev.metadata.extended.len()
                                    );
                                    on_event(ev);
                                }
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                target: "clipboard",
                                "[clipboard] BLE adv 0xA2 decrypt failed for {short_id} (iv_short={}): {err:#}",
                                msg.iv_short()
                            );
                        }
                    }
                }
                None => break,
            }
        }
    }

    let _ = watcher.Stop();
    let _ = watcher.RemoveReceived(token);
    tracing::info!(
        target: "clipboard",
        "[clipboard] passive WinRT BLE extended-adv clipboard watcher stopped"
    );
    Ok(())
}
