# MiShare_etc

**简体中文** | [English](README.en.md)

轻量级原生 **Windows** 小米跨设备互联客户端，基于 **Rust** 与 **Slint** 构建，实现与小米澎湃互联 / Lyra 协议兼容的设备发现、加密连接、双向剪贴板、文件互传、远程开热点与 5 GHz 并发 Wi-Fi Direct 直连。

> [!NOTE]
> 本项目为独立开源实现，与小米公司（Xiaomi Inc.）无官方关联，目前主要在中国大陆版 ROM（`cn` 账号）上完成实机验证，欢迎其他地区版本反馈。

---

## 核心功能

| 模块 | 功能说明 |
| :--- | :--- |
| **免配对 BLE 发现与加密会话** | 基于 WinRT 扩展广播扫描附近小米设备（`0xFCC0`），**无需系统蓝牙配对**即可完成证书认证与加密会话建立，支持 `other-pc` / `pc` 设备 Profile。 |
| **局域网 mDNS 发现与 `BLE → LAN` 握手** | 支持 mDNS 局域网发现及 `BLE → LAN` 引导升级；内置早停扫描、单次 BLE 握手与 2 秒快速 LAN 探测，并在连接时自动过滤 VMware / VirtualBox / Hyper-V / WSL / VPN / TUN 等虚拟网卡。 |
| **5 GHz 并发 Wi-Fi Direct 直连** | 电脑作为 GO、手机作为 GC，基于 WinRT `WiFiDirectAdvertisementPublisher` + Intel PIE（`MurocApi.dll`）引导 5 GHz **Ch 149**，**不断开电脑和手机现有 Wi-Fi**，免管理员权限、免额外驱动。 |
| **智能省电与自动降级** | 默认启用 `SmartPower`（智能省电）策略：同局域网直连低功耗 LAN，AP 隔离网络（如校园网）日常待机在 BLE 并自动记住隔离状态；发送文件时按需自动升为 5 GHz 并发直连，空闲超时后自动降回 BLE（默认 `180s`）。 |
| **远程免触控开启手机热点** | 通过纯 BLE 通道（`LyraAccountApService`）查询手机网络状态并远程拉起热点；自动导入临时 WLAN XML 配置连接热点（导入后**立即删除临时文件**）、等待默认网关并直连 LAN KCP，也支持手动保存热点 SSID 作为回退。 |
| **双向跨设备剪贴板** | 兼容 `UniversalClipboard`，支持文本、HTML 回退、桌面端 `BOTH` TLV 解码、文件发布与历史记录；默认随会话自动同步。（说明：手机 → 电脑需 LAN / 热点 / 并发直连链路，纯 BLE 支持电脑 → 手机。） |
| **MiShare 文件互传** | 基于 MiExpress（TCP + AES-128-GCM）实现局域网 / 热点 / Wi-Fi Direct 双向高速传输；**接收模式默认常开**，每次收完自动重新待命且不阻塞发送，支持多文件选择与下载目录配置。 |
| **轻量原生 Windows GUI** | 采用 **Slint 1.19.1**（浅色 Fluent 风格、自定义矢量图标），提供「设备 / 剪贴板 / 文件互传 / 账号 / 设置」5 个页面，支持系统托盘常驻、开机自启动（`--minimized`）、启动自动连接上次设备、动态版本号显示与退出时优雅断链。 |
| **完整命令行工具（CLI）** | 提供扫描、登录、BLE/LAN/P2P 连接、服务枚举、热点状态与远程开启、剪贴板与文件收发等全部子命令，便于脚本化与协议调试。 |

---

## 连接模式与功耗策略

GUI 的「设置」页支持三种连接策略，可在连接速度、吞吐量与功耗之间按需平衡：

| 策略 | 同局域网（非隔离） | AP 隔离网络（如校园网） | 功耗特点 |
| :--- | :--- | :--- | :--- |
| **`SmartPower`（智能省电，默认）** | 立即使用低功耗 LAN | 保持 BLE 待机；发文件时自动升为 5 GHz 并发直连，空闲后自动降回 BLE | 最省电，推荐日常常驻 |
| **`PreferDirect`（直连优先）** | 立即使用低功耗 LAN | 单次 BLE 握手后直接升为 5 GHz 并发直连 | 延迟最低，跨信道待机会增加手机/电脑功耗 |
| **`BleOnly`（仅蓝牙）** | 仅使用 BLE | 仅使用 BLE（需手动点击升级） | 最低功耗，不支持手机 → 电脑剪贴板拉取与大文件高速传输 |

- **空闲自动降级超时**（仅在并发直连激活时生效）：可选 `60s` / `180s`（默认 3 分钟）/ `300s` / `600s` / `从不`。
- **手动切换**：连接卡片提供一键 **「升为高速直连」** / **「降回 BLE 省电」** 按钮，并实时显示当前链路状态（`BLE 省电待机` / `低功耗 LAN` / `5G 并发直连`）。

---

## 快速开始

### 1. 下载与校验

前往仓库 [Releases](../../releases) 页面下载最新 Windows 版本：

- `hyperclix-win-gui.exe` — 原生图形界面客户端（双击即用，无控制台黑窗）
- `hyperclix-win-cli.exe` — 命令行工具
- `SHA256SUMS.txt` — 文件完整性校验值

```powershell
Get-FileHash .\hyperclix-win-gui.exe -Algorithm SHA256
Get-FileHash .\hyperclix-win-cli.exe -Algorithm SHA256
```

### 2. 登录小米账号

打开 `hyperclix-win-gui.exe`，切换到 **「账号」** 页面：

- 选择账号地区：`cn` / `sg` / `de` / `ru` / `i2` / `us`（默认 `cn`）
- 选择设备 Profile：`other-pc`（默认）/ `pc`
- 点击生成二维码，使用小米手机扫码并确认登录

完成一次登录后，账号凭证与设备证书会保存在本地，后续启动自动加载。

### 3. 连接与使用

- **自动连接**：默认开启；重启程序后会优先尝试连接上次成功的设备。
- **同 Wi-Fi / 热点场景**：点击设备即可快速建立 `BLE → LAN` 加密连接，支持双向剪贴板和 MiShare 文件互传。
- **校园网等隔离网络**：默认保持 BLE 省电待机；发送文件会自动触发 5 GHz 并发 Wi-Fi Direct 直连，或点击 **「升为高速直连」** 手动切换；也可以点击 **「连手机热点」** 远程开启手机热点并直连。

---

## 命令行工具（`hyperclix-win-cli.exe`）

```text
hyperclix-win-cli <COMMAND> [OPTIONS]
```

| 命令 | 说明 |
| :--- | :--- |
| `status` | 查看已保存的小米账号与本机局域网网卡信息 |
| `login [--region cn\|sg\|de\|ru\|i2\|us] [--profile pc\|other-pc]` | 启动扫码登录（自动打开 `qr.png`）并签发设备证书 |
| `scan [-d <secs>]` | 通过 WinRT BLE 扫描附近小米设备 |
| `mdns [-d <secs>]` | 通过 mDNS 扫描局域网内的小米设备 |
| `connect-ble [--match <str>] [-d <secs>] [--listen <secs>]` | 建立免配对加密 BLE 会话 |
| `connect-lan [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>] [--listen <secs>]` | 通过 `BLE → LAN` 引导或直接指定 LAN KCP 地址连接 |
| `connect-p2p [--match <str>] [-d <secs>] [--timeout <secs>] [--listen <secs>]` | 建立 BLE 会话并升级到 5 GHz 并发 Wi-Fi Direct（PC = GO，Ch 149） |
| `dump-services [--mode ble\|lan] [--match <str>] [--out <file>] [--raw-hex]` | 导出对端 `DeviceInfo` 与全部已广播服务列表 |
| `hotspot-status [--mode ble\|lan] [--match <str>] [-d <secs>]` | 查询手机蜂窝 / 网络状态（`LyraAccountApService`） |
| `start-hotspot [--mode ble\|lan] [--match <str>] [-d <secs>] [--timeout <secs>] [--show-password]` | 远程开启手机热点（默认隐藏密码，加 `--show-password` 可显示） |
| `clipboard [--mode ble\|lan] [--text <str>] [--file <path>...] [--no-system] [--listen <secs>]` | 跨设备剪贴板同步（`--listen 0` 持续监听直到 `Ctrl+C`） |
| `send-file <file>... [--match <str>] [--ip <ip> --port <port>] [--local-ip <ip>]` | 通过 MiShare 发送一个或多个文件 |
| `recv-file [--out <dir>] [--flat] [--match <str>] [--ip <ip> --port <port>]` | 通过 MiShare 接收文件 |

---

## 本地数据目录与隐私

- **账号与证书**：`%APPDATA%\zeroform\hyperclix\data\accounts\`
- **GUI 配置**：`%APPDATA%\zeroform\hyperclix\data\win-gui-settings.json`
- **剪贴板缓存**：`%APPDATA%\zeroform\hyperclix\data\clipboard-cache\`
- **默认下载目录**：`%USERPROFILE%\Downloads\HyperClix`
- **隐私保护**：
  - 远程开启热点时，临时 WLAN XML 配置在 `netsh wlan add profile` 后**立即删除**。
  - `HotspotCredentials` 的调试输出与 CLI `start-hotspot` 默认对热点密码脱敏。

---

## 已知限制

- **纯 BLE 模式下不支持手机 → 电脑剪贴板拉取**；切换到 LAN、手机热点或 5 GHz 并发直连后双向剪贴板均正常。
- **并发 Wi-Fi Direct 5 GHz 信道引导**：Ch 149 优先引导依赖 Intel 无线网卡的 PIE（`MurocApi.dll`）组件；非 Intel 网卡或驱动未提供该组件时，会回退到系统默认信道选择。
- **平板远程开热点**：部分小米平板（如测试中的 Pad 型号）不广播 `LyraAccountApService`，不支持远程拉起热点。
- **功能范围**：当前 Windows 客户端聚焦跨设备发现、连接、剪贴板、文件互传与热点控制，暂不包含投屏、独立应用窗口与跨端通话。

---

## 从源码构建（Windows）

### 环境依赖

- Rust **MSVC 工具链**（`edition = "2024"`，仓库 MSRV `1.100+`，实测 `1.101.0-x86_64-pc-windows-msvc`）
- `protoc`（Protobuf 编译器，`prost-build` 需要）
- `nasm`（`openssl-sys` `vendored` 编译需要）
- **Strawberry Perl**（必须优先于 Git/MSYS Perl，供 OpenSSL Windows 构建脚本使用）

### 编译与测试

```powershell
# 如工具为便携版，先设置环境变量
$env:PROTOC = "C:\path\to\protoc\bin\protoc.exe"
$env:PATH = "C:\Strawberry\perl\bin;C:\path\to\nasm;$env:PATH"

# 运行 GUI 单元测试
cargo test -p hyperclix-win-gui --locked

# 构建 Release 版本
cargo build --release -p hyperclix-win-gui -p hyperclix-win-cli --locked
```

产物位于 `target\release\hyperclix-win-gui.exe` 与 `target\release\hyperclix-win-cli.exe`。

> 详细架构、协议笔记与实机验证记录见 [docs/windows-port.md](docs/windows-port.md)；版本变更见 [docs/windows-changelog.md](docs/windows-changelog.md)。

---

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
