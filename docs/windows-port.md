# HyperClix Windows Port — Development Notes & Context

- **Base upstream commit**: `f9e1dc6` (HyperClix `v1.1.0`, branch `windows-port`)
- **Windows release version**: `v1.1.0-win.2` (`hyperclix-win-gui` & `hyperclix-win-cli`)
- **Edition / MSRV**: Rust `edition = "2024"`, `rust-version = "1.100"`

This document captures the full engineering context, build environment, hardware verification results, protocol discoveries, and next-step roadmap for continuing Windows development on HyperClix.

---

## 1. Release Summary (`v1.1.0-win.1`)

### Added Crates
- **`crates/hyperclix-win-gui`**: Lightweight native Windows GUI built with **Slint 1.19.1** (`backend-winit` + `renderer-femtovg`), light Fluent theme, inline SVG `VectorIcon`s, app icon (`assets/icon.png`), system tray, autostart (`HKCU\...\Run`, `--minimized`), Win32 clipboard polling, and native file dialog.
  - `src/main.rs` — Slint window setup, tray wiring, autostart callbacks, UI event dispatch
  - `src/backend.rs` — 2-worker Tokio background runtime owning sessions, discovery, clipboard, MiShare send & always-on receive loop, auto-connect, hotspot Wi-Fi switching, QR login
  - `src/settings.rs` — JSON persistence in `%APPDATA%\zeroform\hyperclix\data\win-gui-settings.json` (backward-compatible `#[serde(default)]`)
  - `src/autostart.rs` — HKCU Run registry helper with `--minimized` support
  - `src/tray.rs` — Windows system tray icon and context menu (show / toggle clipboard / exit)
  - `src/clipboard_win.rs` — Win32 clipboard sequence number + Unicode text read/write
  - `src/file_dialog.rs` — Native Windows multi-file open dialog
  - `ui/app.slint` — Full UI (Devices / Clipboard / MiShare / Account / Settings)
  - `assets/icon.png` — 128×128 anti-aliased app icon
- **`crates/hyperclix-win-cli`**: Standalone Windows CLI exposing the ported Lyra protocol stack:
  - `status`, `login`, `scan`, `mdns`, `connect-ble`, `connect-lan`, `dump-services`, `hotspot-status`, `start-hotspot`, `clipboard`, `send-file`, `recv-file`

### Core Platform Porting & Fixes
New Windows modules added in `crates/hyperclix-core/src/transport/`:
- `ble/scan_win.rs` — WinRT BLE extended advertisement scanner (`0xFCC0` Lyra UUID + account hash matching)
- `ble/gatt/win.rs` — Pairing-free WinRT GATT transport (MTU/packet sizing, 3-attempt service/characteristic discovery retry with 350ms gap, awaited CCCD unsubscribe before `SetMaintainConnection(false)`)
- `nl80211_stub.rs` — Non-Linux stub
- `upgrade_win.rs` — Non-Linux link-upgrade stub (Wi-Fi Direct GC client not yet ported on Windows)

Modified cross-platform crates:
- `Cargo.toml` / `Cargo.lock` — Added `hyperclix-win-cli` and `hyperclix-win-gui` members
- `crates/hyperclix-core/Cargo.toml`, `src/common/mod.rs`, `src/features/desktop/resource.rs`, `src/identity/account.rs`, `src/transport/ble/gatt/mod.rs`, `src/transport/ble/mod.rs`, `src/transport/mod.rs` — Windows `cfg` gating and WinRT dependencies
- `crates/hyperclix-core/src/features/clipboard/fetch.rs` — Added desktop-extension `BOTH` TLV (`[item=0: u32 LE, len: u32 LE, utf8]`) decoding in `inline_content` (+ unit tests)
- `crates/hyperclix-core/src/features/clipboard/mod.rs` & `channel_file.rs` — Improved inbound `module=1` diagnostics and Windows compatibility
- `crates/hyperclix-core/src/transport/discovery.rs` — Windows default gateway lookup (`route print 0.0.0.0`, windowless `CREATE_NO_WINDOW = 0x0800_0000`) sorted by metric (+ unit test)
- `crates/hyperclix-core/src/session/handle.rs` — Enabled `hotspot_endpoint` / `probe_hotspot` on Windows (3s timeout) and integrated fallback probing into `connect_ble_to_lan` when `lan_info` is `None`
- `crates/hyperclix-proto/proto/lyra.proto` & `src/messages/lyra/logical.rs` — Added optional `UserInfo.capability` (tag 5) and `encode_user_info_with_capability` required by `LyraAccountApService` (+ wire-exact unit test)
- `crates/hyperclix-core/src/session/` — Added clean internal encrypted RTM logical channel (`RtmChannel` / `RtmEvent`, `OpenRtm` / `SendRtm` / `CloseRtm`, zero payload hex logging) plus `peer_services()`, `peer_networking_raw()`, and `peer_lan_port()`
- `crates/hyperclix-core/src/features/hotspot.rs` — Implemented `LyraAccountApService` remote phone hotspot activation (`query_phone_net_status`, `request_start_hotspot`, `request_start_hotspot_with_options`, redacted `Debug` for `HotspotCredentials`, and 6 unit tests)

---

## 2. Build Environment (Windows)

### Rust Toolchains
- Do **not** alter the machine's default `stable-x86_64-pc-windows-gnu` (`rustc 1.83.0` — too old for `edition = "2024"`).
- Build explicitly with **`+1.101.0-x86_64-pc-windows-msvc`** (`rustc 1.101.0`).

### Portable Build Tools
Expected at `<TOOLS_DIR>` (for example `C:\path\to\tools\`):
- `protoc\bin\protoc.exe`
- `nasm\nasm-2.16.03\nasm.exe`
- `perl\perl\bin\perl.exe`

### PowerShell Build Commands
```powershell
$tools = "<TOOLS_DIR>"
$env:PROTOC = "$tools\protoc\bin\protoc.exe"
$env:PATH = "$tools\nasm\nasm-2.16.03;$tools\perl\perl\bin;$env:PATH"
$env:CARGO_HTTP_MULTIPLEXING = "false"
Set-Location "<REPO_DIR>"

# Unit tests
cargo +1.101.0-x86_64-pc-windows-msvc test -p hyperclix-win-gui --offline
cargo +1.101.0-x86_64-pc-windows-msvc test -p hyperclix-core --lib --offline

# Debug build (keeps console window for live tracing logs)
cargo +1.101.0-x86_64-pc-windows-msvc build -p hyperclix-win-gui --offline

# Release build (hides console window via windows_subsystem = "windows")
cargo +1.101.0-x86_64-pc-windows-msvc build --release -p hyperclix-win-gui --offline
```

> **Note**: Make sure `hyperclix-win-gui.exe` is exited from the system tray before rebuilding; otherwise MSVC linker fails with `os error 5` (file in use).
> `HYPERCLIX_LOG=debug` can be set in debug builds (or CLI) for verbose protocol logs.

### Runtime Data Locations
- **Accounts & certs**: `%APPDATA%\zeroform\hyperclix\data\accounts\`
- **GUI settings**: `%APPDATA%\zeroform\hyperclix\data\win-gui-settings.json`
- **Clipboard cache**: `%APPDATA%\zeroform\hyperclix\data\clipboard-cache\`
- **Default MiShare download dir**: `%USERPROFILE%\Downloads\HyperClix`

---

## 3. Real Hardware Verification Matrix

Account tested: `<ACCOUNT_ID>` (`profile=OTHER_PC (21)`, `region=cn`).

| Feature | Device | Link | Status |
|---|---|---|---|
| Xiaomi QR login & cert registration | `OTHER_PC (21)` | HTTPS (`cn`) | Verified |
| WinRT BLE discovery (extended adv, no pairing) | `Xiaomi 17 Ultra`, `Xiaomi Pad 7S Pro 12.5` | BLE (`0xFCC0`) | Verified |
| Encrypted Lyra BLE auth & Networking sync | `Xiaomi 17 Ultra`, `Xiaomi Pad 7S Pro 12.5` | WinRT GATT | Verified |
| LAN KCP connection (same Wi-Fi / hotspot) | `Xiaomi 17 Ultra` (`192.168.43.1:55852`) | Hotspot LAN | Verified |
| Clipboard PC → Phone | `Xiaomi 17 Ultra` | BLE & LAN | Verified |
| Clipboard Phone → PC | `Xiaomi 17 Ultra` | LAN / Hotspot | Verified |
| Clipboard Phone → PC | `Xiaomi 17 Ultra` | BLE-only | **Blocked by protocol** (see §4) |
| MiShare file transfer (send & receive) | `Xiaomi 17 Ultra` | LAN / Hotspot | Verified |
| GUI icons, light theme, tray, autostart | Windows | Local | Verified |
| Always-on MiShare receive (`always_receive_mishare`) | Unit tested + built | LAN / Hotspot | Ready for hardware re-test |
| Startup auto-connect (`auto_connect`) | Unit tested + built | BLE → LAN / BLE | Ready for hardware re-test |
| 「连手机热点」button (BLE remote start hotspot + temp XML profile + LAN KCP) | `Xiaomi 17 Ultra` | BLE → Hotspot LAN | Implemented & built (live BLE `RequestStartHotspot` verified) |
| Remote phone hotspot activation (`LyraAccountApService`) | `Xiaomi 17 Ultra` | BLE-only | **Verified** (`2201` + `230k` received in ~1.9s) |

Observed device details:
- **`Xiaomi 17 Ultra`** (`AA:BB:CC:DD:EE:01`, redacted, `peer_type=1`, random addr): in personal hotspot mode, BLE `Networking` reports `ip=None port=Some(55852) ssid=None` while PC gets e.g. `192.168.43.10` with default gateway `192.168.43.1` (the phone's KCP IP).
- **`Xiaomi Pad 7S Pro 12.5`** (`AA:BB:CC:DD:EE:02`, redacted, `peer_type=2`, `OS4.0`, `lyra_version=6.0.510.10.fullCnRelease.1120193`): reported `ip=192.168.1.20 port=56029 ssid=Some("<WIFI_SSID>")`. Did **not** advertise `LyraAccountApService`.

---

## 4. Key Technical Findings & Gotchas

1. **Phone → PC clipboard over BLE-only**:
   - Live WinRT GATT traces proved RX was healthy (keepalives `22`/`23` every 10s), PC pushed `module=1` inline text cleanly, and the phone sent **0 clipboard bytes** back over BLE.
   - PC's `NetworkDevice.supported_medium` (`crates/hyperclix-core/src/session/device.rs`) currently advertises only `MEDIUM_LAN | MEDIUM_LAN1` (not `MEDIUM_BLE`), and `SessionActor::open_logical` blocks non-inline pulls on BLE-only sessions.
   - Over LAN / phone hotspot, bidirectional clipboard and MiShare both work immediately.
2. **Hotspot mode incomplete `Networking` LAN info**:
   - When the phone acts as a personal hotspot, it omits `ip` and `ssid` (`ip=None port=Some(55852) ssid=None`).
   - Fix: `find_default_gateway_for_lan` parses `route print 0.0.0.0` (sorted by metric) on Windows, and `connect_ble_to_lan` probes that gateway IP with the advertised KCP port (`probe_hotspot`, 3s timeout).
3. **WinRT BLE reconnect collision**:
   - Opening a second WinRT GATT connection while the first session still held the handle caused `phone did not expose Lyra BLE write/notify characteristics`.
   - Fix: `handle_connect_device` closes any active session first (+ 450ms wait when switching from BLE), and `win.rs` retries service/characteristic discovery up to 3× and awaits CCCD unsubscribe `.get()`.
4. **Always-on MiShare receive & concurrent send**:
   - `MiShare::receive_files` waits via `accept_channel(PC_TRANSFER_SERVICE | TRANSFER_SERVICE)` (inbound) and binds ephemeral TCP ports, while `send_files` uses `open_channel_with_data` (outbound).
   - Running the receive loop independently in `backend.rs` (`recv_loop_stop`) keeps incoming file reception permanently armed on `LAN`/`Direct` without disabling the send button.
5. **Harmless existing warnings**:
   - `hyperclix-media`: 17 `dead_code` warnings on Windows (camera/WFD paths not yet ported).
   - `hyperclix-core`: 3 `dead_code` warnings on Linux-only route parser helpers in `discovery.rs`.
   - MSVC linker: `LNK4099` missing `ossl_static.pdb`.

---

## 5. Next Steps & Research Roadmap

### A. Remote Phone Hotspot Activation (`LyraAccountApService`) — Verified & Implemented
Remote activation over pure BLE without touching the phone or spoofing `XiaomiPcManager.exe` is now implemented in `crates/hyperclix-core/src/features/hotspot.rs` and wired into `hyperclix-win-gui`'s「连手机热点」button and `hyperclix-win-cli` (`hotspot-status`, `start-hotspot`).

Verified 5-layer wire stack (`org.xconnect.lab`):
```text
Logical Open:
  service = "com.xiaomi.bluetooth:LyraAccountApService", trust = 16
  UserInfo (private_data):
    field 1: platform = 2 (Windows)
    field 2: package_name = "org.xconnect.lab"
    field 5: 29-byte capability descriptor (required; omitting it triggers close 52011)
    field 6: version = 1

Layer 0/1: DataFrame { kind: Networking (mesh=4), slot: peer_local, encrypted: true }
Layer 2:   micont_rtm 16B header: [0x10, 0x00, msg_type, 0x10, l2_len_be, 0*10]
           - msg_type=5 (CreateChannelCmd): protobuf { f1: local_ch(1), f2: full as i32, f3: 1 }
           - msg_type=6 (CreateChannelResp): protobuf { f2: peer_channel_id }
           - msg_type=1 (Data)
Layer 3:   4B peer_channel_id BE
Layer 4:   TransHeaderV2 8B header: [0x82, 0x18, (8 + app.len())_be, 0x00, 0x00, 0x00, 0x01]
Layer 5:   NCMessageManager payload:
           - RequestPhoneNetStatus (4B): 00060000 -> 02070003020001 ("2703", status = raw + 1)
           - RequestStartHotspot   (7B): 00010003<auto_hs>00<band>
                                         -> 02020001<status> ("2201" opening ack)
                                         -> 0203<len><status><flags:3><ssid_len><ssid><pwd_len><pwd>... ("230k")
```
- `HotspotCredentials`'s `Debug` impl always redacts the password.
- `hyperclix-win-gui` writes a temporary WLAN XML profile, imports it with `netsh wlan add profile` (`CREATE_NO_WINDOW`), **deletes the XML file immediately**, connects, waits for the default gateway, and directly connects LAN KCP using the peer's advertised `peer_lan_port` (falling back to `BLE → LAN` or a manually saved hotspot SSID if unsupported).
- Tablets (`Xiaomi Pad 7S Pro 12.5`) do not advertise `LyraAccountApService`.

### B. Other Improvements
- **Windows Wi-Fi Direct GC client** (`upgrade_win.rs`) to achieve direct P2P links without a shared router or manual hotspot.
- **Download folder picker** in GUI Settings tab (`file_dialog.rs` currently handles multi-file open only).
- **Clipboard image/file UX** and optional BLE-only `MEDIUM_BLE` advertising experiment.
- **Installer / portable bundle** (zip or MSI/Inno Setup) + optional code signing.
- **Clean up `cfg(target_os = "linux")`** guards on Linux-only route helpers in `discovery.rs` to eliminate the 3 dead-code warnings.
- **Optional upstream PRs**: keep clean core fixes (`fetch.rs` desktop TLV, Windows `discovery.rs`, `handle.rs` hotspot probing, `win.rs` retry/CCCD cleanup) tidy and well-tested.
