//! Windows WinRT BLE GATT byte channel (`BleChannel` / `BleSender`) for Lyra.
//!
//! Uses `BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync` with
//! `GattSession::SetMaintainConnection(true)` to connect without triggering Bluetooth
//! pairing popups, negotiates up to 517-byte ATT PDU, and carries `0x55 0xAA` frames.

use crate::{
    Result,
    transport::ble::{BleDevice, frame as ble_frame, scan_win::parse_mac},
};
use anyhow::{Context, bail, ensure};
use std::{
    fmt, io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use windows::{
    Devices::Bluetooth::{
        BluetoothAddressType, BluetoothCacheMode, BluetoothLEDevice,
        GenericAttributeProfile::{
            GattCharacteristic, GattCharacteristicProperties,
            GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
            GattDeviceService, GattSession, GattValueChangedEventArgs, GattWriteOption,
        },
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
    core::GUID,
};

const LYRA_SERVICE_BASE: GUID = GUID::from_u128(0x0000_fcc0_0000_1000_8000_0080_5f9b_34fb);
const LYRA_SERVICE_ALT: GUID = GUID::from_u128(0x0000_fcc0_36a2_11ea_8467_484d_7e99_a198);
const LYRA_WRITE_UUID: GUID = GUID::from_u128(0x0000_0001_09da_4bed_9652_f507_366f_cfc5);
const LYRA_NOTIFY_UUID: GUID = GUID::from_u128(0x0000_0002_09da_4bed_9652_f507_366f_cfc5);

#[derive(Debug)]
struct BleUnreachableError {
    address: String,
    address_type: String,
    message: String,
}

impl fmt::Display for BleUnreachableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BLE device {} ({}) unreachable: {}",
            self.address, self.address_type, self.message
        )
    }
}

impl std::error::Error for BleUnreachableError {}

pub fn is_ble_unreachable(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<BleUnreachableError>())
}

enum WorkerCommand {
    Write {
        packets: Vec<Vec<u8>>,
        reply: oneshot::Sender<Result<()>>,
    },
    Close,
}

struct Lease {
    cmd_tx: mpsc::UnboundedSender<WorkerCommand>,
    closed: AtomicBool,
}

impl Lease {
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.cmd_tx.send(WorkerCommand::Close);
            tracing::info!("[nearby] Windows WinRT BLE GATT transport closed");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct BleChannel {
    sender: BleSender,
    incoming: mpsc::UnboundedReceiver<Result<Vec<u8>>>,
}

#[derive(Clone)]
pub struct BleSender {
    lease: Arc<Lease>,
    packet_size: usize,
    index: Arc<AsyncMutex<u16>>,
}

struct OpenOutcome {
    packet_size: usize,
    cmd_tx: mpsc::UnboundedSender<WorkerCommand>,
    incoming_rx: mpsc::UnboundedReceiver<Result<Vec<u8>>>,
}

fn is_lyra_service(g: &GUID) -> bool {
    *g == LYRA_SERVICE_BASE || *g == LYRA_SERVICE_ALT
}

fn is_standard_sig_uuid(g: &GUID) -> bool {
    g.data2 == 0x0000
        && g.data3 == 0x1000
        && g.data4 == [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB]
}

fn read_ibuffer(buffer: &windows::Storage::Streams::IBuffer) -> windows::core::Result<Vec<u8>> {
    let len = buffer.Length()? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    let reader = DataReader::FromBuffer(buffer)?;
    let mut bytes = vec![0u8; len];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn bytes_to_ibuffer(bytes: &[u8]) -> windows::core::Result<windows::Storage::Streams::IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    writer.DetachBuffer()
}

fn find_lyra_chars(svc: &GattDeviceService) -> Result<Option<(GattCharacteristic, GattCharacteristic)>> {
    let svc_uuid = svc.Uuid().ok();
    let chars_res = svc
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)?
        .get()?;
    let status = chars_res.Status()?;
    if status != GattCommunicationStatus::Success {
        tracing::warn!(
            "[nearby] GetCharacteristics failed for service {svc_uuid:?}: status={status:?}"
        );
        return Ok(None);
    }
    let chars = chars_res.Characteristics()?;
    let mut write_char = None;
    let mut notify_char = None;
    for j in 0..chars.Size()? {
        let ch = chars.GetAt(j)?;
        let uuid = ch.Uuid()?;
        if uuid == LYRA_WRITE_UUID {
            write_char = Some(ch);
        } else if uuid == LYRA_NOTIFY_UUID {
            notify_char = Some(ch);
        }
    }
    Ok(match (write_char, notify_char) {
        (Some(w), Some(n)) => Some((w, n)),
        _ => None,
    })
}

fn run_gatt_worker(
    device_addr: u64,
    address_label: String,
    address_type_label: String,
    ready_tx: oneshot::Sender<Result<OpenOutcome>>,
) {
    let addr_type = match address_type_label.as_str() {
        "public" => BluetoothAddressType::Public,
        "random" => BluetoothAddressType::Random,
        _ => BluetoothAddressType::Random,
    };

    let setup = (|| -> Result<(
        BluetoothLEDevice,
        Option<GattSession>,
        GattDeviceService,
        GattCharacteristic,
        GattCharacteristic,
        GattWriteOption,
        usize,
        windows::Foundation::EventRegistrationToken,
        mpsc::UnboundedSender<WorkerCommand>,
        mpsc::UnboundedReceiver<WorkerCommand>,
        mpsc::UnboundedReceiver<Result<Vec<u8>>>,
    )> {
        let device =
            BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(device_addr, addr_type)?
                .get()
                .map_err(|err| BleUnreachableError {
                    address: address_label.clone(),
                    address_type: address_type_label.clone(),
                    message: err.to_string(),
                })?;

        let dev_id = device.BluetoothDeviceId()?;
        let session = GattSession::FromDeviceIdAsync(&dev_id)
            .and_then(|op| op.get())
            .ok();
        if let Some(ref s) = session {
            let _ = s.SetMaintainConnection(true);
        }

        let mut matched: Option<(GattDeviceService, GattCharacteristic, GattCharacteristic)> = None;
        let mut last_service_count = 0usize;
        let mut last_service_uuids: Vec<String> = Vec::new();
        for attempt in 0..3 {
            let services_res = device
                .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)?
                .get()
                .map_err(|err| BleUnreachableError {
                    address: address_label.clone(),
                    address_type: address_type_label.clone(),
                    message: err.to_string(),
                })?;
            let status = services_res.Status()?;
            if status != GattCommunicationStatus::Success {
                if attempt < 2 {
                    tracing::warn!(
                        "[nearby] GetGattServices status={status:?} (attempt {}/3), retrying...",
                        attempt + 1
                    );
                    std::thread::sleep(Duration::from_millis(350));
                    continue;
                }
                if let Some(ref s) = session {
                    let _ = s.SetMaintainConnection(false);
                }
                return Err(BleUnreachableError {
                    address: address_label.clone(),
                    address_type: address_type_label.clone(),
                    message: format!("GetGattServices status={status:?}"),
                }
                .into());
            }

            let services = services_res.Services()?;
            let mut all_services = Vec::new();
            for i in 0..services.Size()? {
                let svc = services.GetAt(i)?;
                let uuid = svc.Uuid()?;
                all_services.push((uuid, svc));
            }
            last_service_count = all_services.len();
            last_service_uuids = all_services
                .iter()
                .map(|(u, _)| format!("{u:?}"))
                .collect();

            for (uuid, svc) in &all_services {
                if is_lyra_service(uuid)
                    && let Some((w, n)) = find_lyra_chars(svc)?
                {
                    matched = Some((svc.clone(), w, n));
                    break;
                }
            }
            if matched.is_none() {
                for (uuid, svc) in &all_services {
                    if !is_lyra_service(uuid)
                        && !is_standard_sig_uuid(uuid)
                        && let Some((w, n)) = find_lyra_chars(svc)?
                    {
                        matched = Some((svc.clone(), w, n));
                        break;
                    }
                }
            }
            if matched.is_some() {
                break;
            }
            if attempt < 2 {
                tracing::warn!(
                    "[nearby] Lyra GATT chars not found yet (services={last_service_count}, attempt {}/3), retrying...",
                    attempt + 1
                );
                std::thread::sleep(Duration::from_millis(350));
            }
        }
        if matched.is_none() {
            tracing::warn!(
                "[nearby] Lyra GATT chars missing after 3 attempts: services={last_service_count} uuids={last_service_uuids:?}"
            );
        }
        let (service, write_char, notify_char) =
            matched.context("phone did not expose Lyra BLE write/notify characteristics")?;

        let write_props = write_char.CharacteristicProperties()?.0;
        let write_option = if write_props & GattCharacteristicProperties::Write.0 != 0 {
            GattWriteOption::WriteWithResponse
        } else if write_props & GattCharacteristicProperties::WriteWithoutResponse.0 != 0 {
            GattWriteOption::WriteWithoutResponse
        } else {
            bail!("Lyra BLE write characteristic does not support write (props=0x{write_props:08x})");
        };

        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Result<Vec<u8>>>();
        let assembler = Arc::new(std::sync::Mutex::new(ble_frame::Assembler::default()));
        let assembler_cb = Arc::clone(&assembler);
        let incoming_cb = incoming_tx.clone();

        let value_token = notify_char.ValueChanged(&TypedEventHandler::<
            GattCharacteristic,
            GattValueChangedEventArgs,
        >::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let buf = args.CharacteristicValue()?;
            let bytes = read_ibuffer(&buf)?;
            match assembler_cb.lock().unwrap().feed(&bytes) {
                Ok(Some(payload)) => {
                    tracing::info!("[nearby] WinRT BLE message received: bytes={}", payload.len());
                    let _ = incoming_cb.send(Ok(payload));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = incoming_cb.send(Err(error));
                }
            }
            Ok(())
        }))?;

        let cccd_status = notify_char
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )?
            .get()
            .context("failed to subscribe to phone Lyra BLE notify characteristic")?;
        if cccd_status != GattCommunicationStatus::Success {
            let _ = notify_char.RemoveValueChanged(value_token);
            bail!("Lyra BLE CCCD subscribe returned {cccd_status:?}");
        }

        let mtu = session
            .as_ref()
            .and_then(|s| s.MaxPduSize().ok())
            .unwrap_or(23);
        let packet_size = usize::from(mtu.min(483)).saturating_sub(3);
        ensure!(packet_size > 8, "negotiated ATT MTU ({mtu}) is too small");

        tracing::info!(
            "[nearby] Lyra Windows WinRT GATT ready (no pairing): addr={address_label} mtu={mtu} packet_size={packet_size} mode={write_option:?}"
        );

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        Ok((
            device,
            session,
            service,
            write_char,
            notify_char,
            write_option,
            packet_size,
            value_token,
            cmd_tx,
            cmd_rx,
            incoming_rx,
        ))
    })();

    let (
        _device,
        session,
        _service,
        write_char,
        notify_char,
        write_option,
        packet_size,
        value_token,
        cmd_tx,
        mut cmd_rx,
        incoming_rx,
    ) = match setup {
        Ok(parts) => parts,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    if ready_tx
        .send(Ok(OpenOutcome {
            packet_size,
            cmd_tx,
            incoming_rx,
        }))
        .is_err()
    {
        let _ = notify_char.RemoveValueChanged(value_token);
        if let Some(ref s) = session {
            let _ = s.SetMaintainConnection(false);
        }
        return;
    }

    while let Some(cmd) = cmd_rx.blocking_recv() {
        match cmd {
            WorkerCommand::Write { packets, reply } => {
                let mut write_res: Result<()> = Ok(());
                for frag in &packets {
                    let result = (|| -> Result<()> {
                        let buf = bytes_to_ibuffer(frag)?;
                        let status = write_char
                            .WriteValueWithOptionAsync(&buf, write_option)?
                            .get()?;
                        ensure!(
                            status == GattCommunicationStatus::Success,
                            "WinRT BLE write failed with status {status:?}"
                        );
                        Ok(())
                    })();
                    if let Err(err) = result {
                        write_res = Err(err);
                        break;
                    }
                }
                let _ = reply.send(write_res);
            }
            WorkerCommand::Close => break,
        }
    }

    let _ = notify_char.RemoveValueChanged(value_token);
    if let Ok(op) = notify_char.WriteClientCharacteristicConfigurationDescriptorAsync(
        GattClientCharacteristicConfigurationDescriptorValue::None,
    ) {
        let _ = op.get();
    }
    drop(notify_char);
    drop(write_char);
    drop(_service);
    if let Some(ref s) = session {
        let _ = s.SetMaintainConnection(false);
    }
}

impl BleChannel {
    pub async fn open(device: &BleDevice, timeout: Duration) -> Result<Self> {
        let raw_addr = parse_mac(&device.address)?;
        let addr_label = device.address.clone();
        let addr_type_label = device.address_type.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("hyperclix-win-gatt".into())
            .spawn(move || run_gatt_worker(raw_addr, addr_label, addr_type_label, ready_tx))
            .context("spawn WinRT GATT worker thread")?;

        let outcome = tokio::time::timeout(timeout, ready_rx)
            .await
            .map_err(|_| BleUnreachableError {
                address: device.address.clone(),
                address_type: device.address_type.clone(),
                message: "WinRT BLE GATT setup timed out".into(),
            })?
            .context("WinRT GATT worker terminated before becoming ready")??;

        let lease = Arc::new(Lease {
            cmd_tx: outcome.cmd_tx,
            closed: AtomicBool::new(false),
        });
        Ok(Self {
            sender: BleSender {
                lease,
                packet_size: outcome.packet_size,
                index: Arc::new(AsyncMutex::new(u16::MAX)),
            },
            incoming: outcome.incoming_rx,
        })
    }

    pub fn sender(&self) -> BleSender {
        self.sender.clone()
    }

    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        match self.incoming.recv().await {
            Some(result) => result,
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "WinRT BLE GATT stream closed",
            )
            .into()),
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.sender.lease.close();
        Ok(())
    }
}

impl BleSender {
    pub async fn send(&self, payload: &[u8]) -> Result<()> {
        ensure!(
            !self.lease.closed.load(Ordering::Acquire),
            "BLE transport is closed"
        );
        let mut index = self.index.lock().await;
        *index = index.wrapping_add(1);
        let packets = ble_frame::pack(payload, *index, self.packet_size)?;
        tracing::info!(
            "[nearby] WinRT BLE message send: bytes={} index={} fragments={}",
            payload.len(),
            *index,
            packets.len()
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        self.lease
            .cmd_tx
            .send(WorkerCommand::Write {
                packets,
                reply: reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("WinRT BLE transport is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("WinRT BLE transport closed during write"))?
    }
}
