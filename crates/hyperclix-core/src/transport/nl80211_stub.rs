//! Non-Linux fallback for Wi-Fi concurrency diagnostics.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiConcurrencyInfo {
    pub max_managed_concurrent: u32,
    pub max_channels: u32,
    pub supports_concurrent_p2p: bool,
    pub detail: String,
}

pub fn probe_wifi_concurrency(wifi_interfaces: &[String]) -> WifiConcurrencyInfo {
    if wifi_interfaces.is_empty() {
        return WifiConcurrencyInfo {
            max_managed_concurrent: 0,
            max_channels: 0,
            supports_concurrent_p2p: false,
            detail: "No wireless adapter passed; LAN or BLE probe only".into(),
        };
    }
    let ifaces = wifi_interfaces.join(", ");
    WifiConcurrencyInfo {
        max_managed_concurrent: 1,
        max_channels: 1,
        supports_concurrent_p2p: false,
        detail: format!(
            "{ifaces} · Windows WinRT Wi-Fi Direct probe not yet integrated into hyperclix-core (LAN upgrade supported)"
        ),
    }
}
