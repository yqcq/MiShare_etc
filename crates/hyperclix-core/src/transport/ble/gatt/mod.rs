//! Direct unprivileged L2CAP ATT (`CID=4`) BLE GATT client for Lyra.
//!
//! Bypasses `org.bluez.Device1.Connect()` completely so BlueZ never probes
//! unrelated protected Android GATT profiles or triggers Bluetooth SMP pairing.
//! The Lyra GATT write characteristic and CCCD do not require link-layer
//! encryption or bonding, and expect ATT Exchange MTU *before* enabling the
//! notification CCCD.

#[cfg(target_os = "linux")]
mod att;
#[cfg(target_os = "linux")]
mod channel;
#[cfg(target_os = "linux")]
mod l2cap;
#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "linux")]
pub(crate) use channel::BleChannel;
#[cfg(target_os = "linux")]
pub use l2cap::is_ble_unreachable;
#[cfg(target_os = "windows")]
pub(crate) use win::BleChannel;
#[cfg(target_os = "windows")]
pub use win::is_ble_unreachable;
