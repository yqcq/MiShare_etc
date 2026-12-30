# HyperClix Windows Release Notes

## v1.1.0-win.4 (2026-12-30)

### Added
- **Pure-BLE phone → PC short clipboard text reception (`0x038F` / `0xA2` encrypted extended advertisements)**:
  - Added `optional bytes adv_key = 13;` to `NetworkDevice` in `crates/hyperclix-proto/proto/lyra.proto`, `adv_key_bytes()` helper, and `Session::peer_adv_key()`.
  - Added `crates/hyperclix-core/src/transport/ble/adv_msg.rs` implementing Xiaomi `0x038F` / `0xA2` extended-advertising parsing, AES-256-GCM decryption via OpenSSL `CipherCtx` (direct 32-byte `adv_key`, 2-byte `iv_short` nonce, 4-byte truncated tag, empty AAD), `AdvMessageDedup`, `AdvKeyStore` (`data_dir()/adv_keys.json`), and unit tests using synthetic vectors.
  - Reused MessageCenter topic TLV decoding by extracting `RawTopicItem` / `decode_raw_topics()` / `TopicAdvertisement::from_raw_topic()` in `crates/hyperclix-proto/src/messages/clipboard.rs`.
  - Added low-power passive WinRT extended-advertising listener `watch_adv_clipboard()` (`BluetoothLEScanningMode::Passive`) in `crates/hyperclix-core/src/transport/ble/scan_win.rs` (verified on real hardware with instant clipboard delivery).
  - Wired `AdvKeyStore` + `watch_adv_clipboard()` into `hyperclix-win-gui` (logs as `文本 · BLE` with 3-second dedup against LAN, and surfaces a hint for non-inline/large items) and `hyperclix-win-cli` (`clipboard` subcommand).

## v1.1.0-win.3 (2026-12-29)

### Added
- **Concurrent 5 GHz Wi-Fi Direct (`PC = GO`, `Phone = GC`) without disconnecting PC/phone from existing Wi-Fi**:
  - Added WinRT `WiFiDirectAdvertisementPublisher` (`LegacySettings` + `WiFiDirectConnectionListener` + vendor IE) and RAII `IntelPieChannelGuard` (`crates/hyperclix-core/src/transport/intel_pie_win.rs`) to steer Intel Wi-Fi Direct GO onto preferred 5 GHz channel **149** via `MurocApi.dll` (no admin privileges or extra drivers).
  - Added dynamic Windows P2P virtual adapter MAC detection (`detect_windows_p2p_mac`) via `GetAdaptersInfo`, replacing the hardcoded `00:00:00:00:00:00` placeholder.
  - Added server-side physical/logical upgrade flow (`upgrade_as_go`, `PhysicalBody::SyncRequest` / `sync_reply`, `ClientIntroduction` → `ClientIntroductionAck`, `LanLink::with_medium_and_initial`, and `Command::RetireSecondary` / `downgrade_to_primary`).
  - Added `connect-p2p` (and diagnostic `probe-p2p`) CLI commands in `hyperclix-win-cli`.
- **Smart Power & Connection UX (`智能省电` + 3-minute auto-downgrade)**:
  - Replaced the old double BLE handshake with a single-handshake flow (`scan_ble_fast` early exit + 2s `probe_lan_fast` keeping BLE open + in-memory `isolated_nets` negative cache for AP-isolated networks).
  - Added `ConnectionPolicy` (`SmartPower` default / `PreferDirect` / `BleOnly`) and configurable `p2p_idle_timeout_secs` (default `180s`) in `hyperclix-win-gui` settings.
  - Added one-click `升为高速直连` / `降回 BLE 省电` controls, live mode indicators (`BLE 省电待机` / `低功耗 LAN` / `5G 并发直连`), on-demand auto-upgrade when sending MiShare files, and idle auto-downgrade back to BLE.
  - Added graceful backend `UiCommand::Shutdown` handling on exit so active P2P links retire cleanly.
- **Virtual Adapter Filtering**:
  - Filtered virtual/VPN/loopback/tunnel adapters (e.g., VMware/VirtualBox/Hyper-V/WSL/TAP/TUN) during LAN discovery and IP selection in `crates/hyperclix-core/src/transport/discovery.rs`.

### Fixed
- Wired `app-version` in `hyperclix-win-gui/ui/app.slint` dynamically to `env!("CARGO_PKG_VERSION")` so the GUI always shows the actual release version.
- Fixed Slint layout warning on the vertical spacer/icon alignment in `app.slint`.
- Removed unused `tx` warning in `on_close_requested` (`hyperclix-win-gui/src/main.rs`).

## v1.1.0-win.2 (2026-12-28)

### Added
- **Remote phone hotspot activation over pure BLE (`com.xiaomi.bluetooth:LyraAccountApService`)**:
  - Added optional `UserInfo.capability` (tag 5) and `encode_user_info_with_capability` in `hyperclix-proto` (no `XiaomiPcManager.exe` spoofing required).
  - Added clean internal encrypted `RtmChannel` in `hyperclix-core::session` (no payload hex logging).
  - Added `hyperclix-core::hotspot` (`query_phone_net_status`, `request_start_hotspot`, `request_start_hotspot_with_options`) with password-redacted `Debug` and unit tests.
  - Wired `hyperclix-win-gui`'s「连手机热点」button to remotely start the phone hotspot over BLE, join via a temporary WLAN XML profile (deleted immediately after `netsh wlan add profile`), wait for the default gateway, and connect directly to LAN KCP (with fallback to saved hotspot SSID).
  - Added `dump-services`, `hotspot-status`, and `start-hotspot` (password redacted unless `--show-password`) commands to `hyperclix-win-cli`.

## v1.1.0-win.1 (2026-12-28)

First tagged Windows release of HyperClix (`windows-port` branch, based on upstream `f9e1dc6` / `v1.1.0`).

### Highlights
- **Native lightweight Windows GUI (`hyperclix-win-gui`)**:
  - Slint 1.19.1 light Fluent UI with custom app icon, crisp inline SVG vector icons, system tray icon/menu, and HKCU Run autostart (`--minimized`).
  - Xiaomi QR login directly in the GUI (`cn`/`sg`/`de`/`ru`/`i2`/`us`, `pc`/`other-pc`).
  - WinRT pairing-free BLE discovery (`0xFCC0` extended advertisements) and LAN mDNS discovery.
  - `BLE → LAN` bootstrap with **automatic Windows hotspot gateway detection** (`route print 0.0.0.0`).
  - **Bidirectional Universal Clipboard** (text, HTML fallback, desktop-extension `BOTH` TLV decoding, file publishing, history log).
  - **MiShare (MiExpress) file transfer** with **always-on receive mode** (enabled by default; re-arms automatically after each transfer without blocking outgoing sends).
  - **Startup auto-connect** (enabled by default; remembers last preferred BLE device, tries `BLE → LAN`/hotspot first, falls back to `BLE`).
  - **「连手机热点」button**: optional saved hotspot SSID (`netsh wlan connect`), gateway wait, and automatic `BLE → LAN` handshake.
- **Windows CLI (`hyperclix-win-cli`)**:
  - `status`, `login`, `scan`, `mdns`, `connect-ble`, `connect-lan`, `clipboard`, `send-file`, `recv-file`.
- **Documentation**:
  - Added `docs/windows-port.md` with full build environment, hardware verification matrix, protocol findings, and `LyraAccountApService` research roadmap.

### Known Limitations
- Phone → PC clipboard pull requires a LAN / hotspot link (not supported on BLE-only sessions yet).
- Remote phone hotspot activation (`com.xiaomi.bluetooth:LyraAccountApService`) is not yet implemented; currently requires turning on the phone hotspot manually.
- Windows Wi-Fi Direct GC client (`upgrade_win.rs`) is not yet ported.
- Hardware verification of the newly added always-on receive, auto-connect, and hotspot button flows is pending user testing on this release build.
