# MiShare_etc

[简体中文](README.md) | **English**

A lightweight, native **Windows** cross-device interconnect client built with **Rust** and **Slint**. It implements Xiaomi HyperConnect / Lyra-compatible device discovery, encrypted transport, bidirectional clipboard sync, file transfer, remote phone hotspot activation, and concurrent 5 GHz Wi-Fi Direct.

> [!NOTE]
> This is an independent open-source implementation with no official affiliation with Xiaomi Inc. Hardware verification has primarily been performed on China ROM (`cn` account) devices; feedback from Global / EEA ROM users is welcome.

---

## Features

| Module | Description |
| :--- | :--- |
| **Pairing-Free BLE Discovery & Auth** | Scans nearby Xiaomi devices via WinRT extended advertisements (`0xFCC0`) and establishes certificate-authenticated encrypted sessions **without OS Bluetooth pairing** (`other-pc` / `pc` device profiles). |
| **LAN mDNS Discovery & `BLE → LAN` Bootstrap** | Supports mDNS discovery and single-handshake `BLE → LAN` upgrades with early-exit scanning, 2-second fast LAN probing, automatic virtual-adapter filtering (VMware / VirtualBox / Hyper-V / WSL / VPN / TUN), and hotspot default-gateway detection. |
| **Concurrent 5 GHz Wi-Fi Direct** | Runs PC as GO and phone as GC using WinRT `WiFiDirectAdvertisementPublisher` + Intel PIE (`MurocApi.dll`) steering toward 5 GHz **Ch 149** **without disconnecting either device from existing Wi-Fi** — no admin privileges or extra drivers required. |
| **Smart Power Policy & Auto-Downgrade** | Defaults to `SmartPower`: connects directly over low-power LAN on shared networks, idles on BLE on AP-isolated networks (e.g., campus Wi-Fi) with an in-memory isolation cache, automatically upgrades to 5 GHz Direct on demand when sending files, and downgrades back to BLE after idle timeout (default `180s`). |
| **Remote Phone Hotspot Activation** | Queries phone cellular/network status and remotely starts the hotspot over pure BLE (`LyraAccountApService`); imports a temporary WLAN XML profile (deleted immediately after import), waits for the default gateway, and connects directly to LAN KCP (with fallback to a saved hotspot SSID). |
| **Bidirectional Universal Clipboard** | Supports text, HTML fallback, desktop-extension `BOTH` TLV decoding, file publishing, and history log with automatic session sync. *(Note: phone → PC pull requires LAN / hotspot / Wi-Fi Direct; BLE-only supports PC → phone.)* |
| **MiShare File Transfer** | Bidirectional MiExpress (TCP + AES-128-GCM) transfer over LAN, hotspot, and Wi-Fi Direct. **Always-on receive mode** is enabled by default, automatically re-arming after each transfer without blocking outgoing sends. |
| **Lightweight Native Windows GUI** | Built with **Slint 1.19.1** (light Fluent theme, inline SVG icons) featuring 5 tabs (**Devices / Clipboard / MiShare / Account / Settings**), system tray integration, HKCU Run autostart (`--minimized`), startup auto-connect, dynamic version display, and graceful shutdown. |
| **Full CLI Tool** | Exposes scanning, QR login, BLE/LAN/P2P connections, service dumping, hotspot status/activation, clipboard sync, and file transfer for scripting and protocol debugging. |

---

## Connection Modes & Power Policies

The GUI **Settings** tab provides three connection policies to balance speed, throughput, and battery usage:

| Policy | Shared LAN (Non-Isolated) | AP-Isolated Network (e.g., Campus Wi-Fi) | Power Profile |
| :--- | :--- | :--- | :--- |
| **`SmartPower` (Default)** | Connects immediately over low-power LAN | Idles on BLE; auto-upgrades to 5 GHz Direct for file transfers, then auto-downgrades after idle timeout | Lowest everyday drain (recommended) |
| **`PreferDirect`** | Connects immediately over low-power LAN | Immediately upgrades to 5 GHz Direct in a single BLE handshake | Lowest latency; higher cross-channel standby drain |
| **`BleOnly`** | Stays on BLE | Stays on BLE (manual upgrade only) | Minimal drain; no phone → PC clipboard pull or high-speed file transfer |

- **Idle auto-downgrade timeout** (applies to active concurrent Direct links): `60s` / `180s` (default 3 min) / `300s` / `600s` / `Never`.
- **Manual switching**: One-click **Upgrade to Direct** / **Downgrade to BLE** buttons on the active connection card, showing live mode status (`BLE standby` / `low-power LAN` / `5G concurrent Direct`).

---

## Quick Start

### 1. Download & Verify

Grab the latest Windows binaries from the [Releases](../../releases) page:

- `hyperclix-win-gui.exe` — Native GUI client (no console window)
- `hyperclix-win-cli.exe` — Command-line client
- `SHA256SUMS.txt` — SHA-256 checksums

```powershell
Get-FileHash .\hyperclix-win-gui.exe -Algorithm SHA256
Get-FileHash .\hyperclix-win-cli.exe -Algorithm SHA256
```

### 2. Sign In

Launch `hyperclix-win-gui.exe` and open the **Account** tab:

- Select region: `cn` / `sg` / `de` / `ru` / `i2` / `us` (default `cn`)
- Select device profile: `other-pc` (default) / `pc`
- Generate the QR code and scan/confirm with your Xiaomi phone

Account credentials and device certificates are saved locally and loaded automatically on subsequent launches.

### 3. Connect & Use

- **Auto-connect** (enabled by default) reconnects to your last successful device on startup.
- **Same Wi-Fi / Hotspot**: Click a device to establish a fast `BLE → LAN` encrypted session for bidirectional clipboard and MiShare transfers.
- **AP-isolated Wi-Fi**: Idles on BLE by default; sending a file automatically triggers concurrent 5 GHz Wi-Fi Direct, or click **Upgrade to Direct** manually. You can also click **Connect Phone Hotspot** to remotely enable the phone hotspot and join it.

---

## CLI Usage (`hyperclix-win-cli.exe`)

```text
hyperclix-win-cli <COMMAND> [OPTIONS]
```

| Command | Description |
| :--- | :--- |
| `status` | Show saved Xiaomi accounts and local LAN interfaces |
| `login [--region cn\|sg\|de\|ru\|i2\|us] [--profile pc\|other-pc]` | Start QR login (opens `qr.png`) and issue device certificates |
| `scan [-d <secs>]` | Scan nearby Xiaomi devices via WinRT BLE |
| `mdns [-d <secs>]` | Discover nearby Xiaomi devices on LAN via mDNS |
| `connect-ble [--match <str>] [-d <secs>] [--listen <secs>]` | Authenticate an encrypted pairing-free BLE session |
| `connect-lan [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>] [--listen <secs>]` | Connect via `BLE → LAN` bootstrap or direct LAN KCP endpoint |
| `connect-p2p [--match <str>] [-d <secs>] [--timeout <secs>] [--listen <secs>]` | Connect over BLE and upgrade to concurrent Wi-Fi Direct (PC = GO, 5 GHz Ch 149) |
| `dump-services [--mode ble\|lan] [--match <str>] [--out <file>] [--raw-hex]` | Dump peer `DeviceInfo` and advertised services |
| `hotspot-status [--mode ble\|lan] [--match <str>] [-d <secs>]` | Query peer phone network status (`LyraAccountApService`) |
| `start-hotspot [--mode ble\|lan] [--match <str>] [-d <secs>] [--timeout <secs>] [--show-password]` | Remotely enable the phone hotspot (password redacted unless `--show-password`) |
| `clipboard [--mode ble\|lan] [--text <str>] [--file <path>...] [--no-system] [--listen <secs>]` | Sync Universal Clipboard (`--listen 0` stays connected until `Ctrl+C`) |
| `send-file <file>... [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>]` | Send file(s) over LAN/Direct via MiShare |
| `recv-file [--out <dir>] [--flat] [--match <str>] [--ip <ip> --port <port>]` | Receive file(s) over LAN/Direct via MiShare |

---

## Local Data & Privacy

- **Accounts & certificates**: `%APPDATA%\zeroform\hyperclix\data\accounts\`
- **GUI settings**: `%APPDATA%\zeroform\hyperclix\data\win-gui-settings.json`
- **Clipboard cache**: `%APPDATA%\zeroform\hyperclix\data\clipboard-cache\`
- **Default download folder**: `%USERPROFILE%\Downloads\HyperClix`
- **Privacy notes**:
  - Temporary WLAN XML profiles created for remote hotspot joining are **deleted immediately** after `netsh wlan add profile`.
  - Hotspot passwords are redacted in `HotspotCredentials`'s `Debug` output and by default in `start-hotspot`.

---

## Known Limitations

- **Phone → PC clipboard pull over BLE-only** is not supported by the current protocol negotiation; switch to LAN, phone hotspot, or concurrent 5 GHz Direct for full bidirectional sync.
- **5 GHz Ch 149 steering** relies on Intel PIE (`MurocApi.dll`); non-Intel adapters or drivers without that component fall back to the OS default channel.
- **Tablet remote hotspot**: Tested Xiaomi tablets (e.g., Pad models) do not advertise `LyraAccountApService`.
- **Scope**: Currently focuses on discovery, connectivity, clipboard sync, MiShare file transfer, and hotspot control (no screen mirroring, standalone app windows, or cross-device calling on Windows yet).

---

## Building from Source (Windows)

### Prerequisites

- Rust **MSVC toolchain** (`edition = "2024"`, MSRV `1.100+`, verified with `1.101.0-x86_64-pc-windows-msvc`)
- `protoc` (Protobuf compiler, required by `prost-build`)
- `nasm` (required by vendored `openssl-sys`)
- **Strawberry Perl** (must precede Git/MSYS Perl on `PATH` for OpenSSL Windows builds)

### Test & Build

```powershell
# If using portable build tools, set paths first
$env:PROTOC = "C:\path\to\protoc\bin\protoc.exe"
$env:PATH = "C:\Strawberry\perl\bin;C:\path\to\nasm;$env:PATH"

# Run GUI unit tests
cargo test -p hyperclix-win-gui --locked

# Build release binaries
cargo build --release -p hyperclix-win-gui -p hyperclix-win-cli --locked
```

Outputs are written to `target\release\hyperclix-win-gui.exe` and `target\release\hyperclix-win-cli.exe`.

> See [docs/windows-port.md](docs/windows-port.md) for architecture/protocol notes and [docs/windows-changelog.md](docs/windows-changelog.md) for release history.

---

## License

Licensed under the [MIT License](LICENSE).
