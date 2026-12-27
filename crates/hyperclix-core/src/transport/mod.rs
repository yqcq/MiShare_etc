//! Byte transports, account authentication and near-field link setup.
pub(crate) mod auth;
pub(crate) mod ble;
pub mod discovery;
pub(crate) mod kcp;
pub(crate) mod lan;
pub(crate) mod link;
#[cfg(target_os = "linux")]
pub mod nl80211;
#[cfg(not(target_os = "linux"))]
#[path = "nl80211_stub.rs"]
pub mod nl80211;
#[cfg(target_os = "linux")]
pub(crate) mod upgrade;
#[cfg(not(target_os = "linux"))]
#[path = "upgrade_win.rs"]
pub(crate) mod upgrade;
