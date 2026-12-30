//! BLE scan and direct GATT byte channel (BlueZ L2CAP ATT on Linux, WinRT on Windows).
pub mod adv_msg;
pub(crate) mod frame;
pub(crate) mod gatt;
pub(crate) mod link;
#[cfg(target_os = "linux")]
pub(crate) mod scan;
#[cfg(target_os = "windows")]
pub(crate) mod scan_win;

pub(crate) use gatt::BleChannel;
pub use gatt::is_ble_unreachable;
pub use link::BleLink;
#[cfg(target_os = "linux")]
pub use scan::{Advertisement, BleDevice, NearbyOptions, NearbyScanner};
#[cfg(target_os = "windows")]
pub use scan_win::{
    Advertisement, BleDevice, NearbyOptions, NearbyScanner, watch_adv_clipboard,
};
