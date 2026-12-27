# HyperClix Windows Release Notes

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
