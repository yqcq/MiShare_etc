//! Best-effort Intel PIE (`MurocApi.dll`) preferred channel helper for Windows
//! concurrent Wi-Fi Direct Group Owner sessions.
//!
//! Mirrors official Xiaomi PC Manager's behavior on Intel Wi-Fi adapters:
//! loads the already-installed WHQL-signed `MurocApi.dll` from the DriverStore
//! path recorded in `PiePathHint`, calls `WifiPanSetPreferredChannelSettings`
//! before starting `WiFiDirectAdvertisementPublisher`, and resets it on drop.
//!
//! On non-Intel adapters or if the Intel PIE service is unavailable, all calls
//! fail softly and return `None` without affecting standard WinRT WFD startup.

#![cfg(target_os = "windows")]

use std::{
    ffi::c_void,
    path::{Path, PathBuf},
    sync::OnceLock,
};

const MUROC_VERSION: u32 = 0x9C;
const ADAPTER_LIST_SIZE: usize = 0xC124;
const ADAPTER_ENTRY_STRIDE: usize = 0x9A8;
const ADAPTER_VALID_OFFSET: usize = 0x98C;
const PREF_CHAN_CFG_SIZE: usize = 0x210;
const PREF_CHAN_HDR_SIZE: u32 = 0x214;
const QUERY_CHAN_HDR_SIZE: u32 = 0x10;
const MAX_ADAPTERS: usize = 20;

#[repr(C)]
#[derive(Clone, Copy)]
struct MurocHeader {
    version: u32,
    size: u32,
}

type WifiGetAdapterListFn = unsafe extern "system" fn(*const MurocHeader, *mut *const u8) -> u32;
type WifiPanSetPreferredChannelSettingsFn =
    unsafe extern "system" fn(u32, *const MurocHeader, *const u8, *mut u32) -> u32;
type WifiPanQueryPreferredChannelSettingFn =
    unsafe extern "system" fn(u32, *const MurocHeader, *mut u8) -> u32;
type WifiPanResetPreferredChannelSettingsFn =
    unsafe extern "system" fn(u32, *const MurocHeader) -> u32;

struct MurocApi {
    get_adapter_list: WifiGetAdapterListFn,
    set_preferred_channel: WifiPanSetPreferredChannelSettingsFn,
    query_preferred_channel: WifiPanQueryPreferredChannelSettingFn,
    reset_preferred_channel: WifiPanResetPreferredChannelSettingsFn,
}

// Function pointers live inside a permanently-loaded system DLL.
unsafe impl Send for MurocApi {}
unsafe impl Sync for MurocApi {}

static MUROC_API: OnceLock<Option<MurocApi>> = OnceLock::new();

fn api() -> Option<&'static MurocApi> {
    MUROC_API.get_or_init(load_muroc_api).as_ref()
}

fn find_pie_dir_in_key(key_path: &str, depth: u8) -> Option<PathBuf> {
    use windows::{
        Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
            RegGetValueW, RegOpenKeyExW,
        },
        core::PCWSTR,
    };

    let wide: Vec<u16> = key_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status.0 != 0 {
        return None;
    }

    let hint_name: Vec<u16> = "PiePathHint"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = vec![0u16; 512];
    let mut byte_len = (buf.len() * 2) as u32;
    let get_status = unsafe {
        RegGetValueW(
            hkey,
            PCWSTR::null(),
            PCWSTR(hint_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut byte_len),
        )
    };
    let found = if get_status.0 == 0 && byte_len >= 2 {
        let len = (byte_len as usize / 2).saturating_sub(1);
        let dir = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        if dir.join("MurocApi.dll").is_file() {
            Some(dir)
        } else {
            None
        }
    } else {
        None
    };

    if found.is_some() || depth >= 2 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return found;
    }

    let mut subkeys = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let enum_status = unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                windows::core::PWSTR::null(),
                None,
                None,
            )
        };
        if enum_status.0 != 0 {
            break;
        }
        subkeys.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
        idx += 1;
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    for sub in subkeys {
        let child = format!("{key_path}\\{sub}");
        if let Some(dir) = find_pie_dir_in_key(&child, depth + 1) {
            return Some(dir);
        }
    }
    None
}

fn load_muroc_api() -> Option<MurocApi> {
    use windows::{
        Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
        },
        core::{PCSTR, PCWSTR},
    };

    let pie_dir = find_pie_dir_in_key(r"SYSTEM\CurrentControlSet\Control\Class", 0)?;
    let dll_path: PathBuf = Path::new(&pie_dir).join("MurocApi.dll");
    let wide: Vec<u16> = dll_path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // Intentionally keep the DLL mapped for the lifetime of the process so
    // Intel PIE RPC worker threads are never torn down mid-flight.
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    }
    .ok()?;

    macro_rules! resolve {
        ($name:literal, $ty:ty) => {{
            let sym = unsafe { GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr())) }?;
            unsafe { std::mem::transmute::<_, $ty>(sym) }
        }};
    }

    tracing::info!(
        target: "direct",
        "[direct] Loaded Intel PIE MurocApi.dll from {}",
        dll_path.display()
    );
    Some(MurocApi {
        get_adapter_list: resolve!("WifiGetAdapterList", WifiGetAdapterListFn),
        set_preferred_channel: resolve!(
            "WifiPanSetPreferredChannelSettings",
            WifiPanSetPreferredChannelSettingsFn
        ),
        query_preferred_channel: resolve!(
            "WifiPanQueryPreferredChannelSetting",
            WifiPanQueryPreferredChannelSettingFn
        ),
        reset_preferred_channel: resolve!(
            "WifiPanResetPreferredChannelSettings",
            WifiPanResetPreferredChannelSettingsFn
        ),
    })
}

fn first_valid_adapter_handle(api: &MurocApi) -> Option<u32> {
    let hdr = MurocHeader {
        version: MUROC_VERSION,
        size: ADAPTER_LIST_SIZE as u32,
    };
    let mut list_ptr: *const u8 = std::ptr::null();
    let mut ret = 0u32;
    for attempt in 0..3 {
        list_ptr = std::ptr::null();
        ret = unsafe { (api.get_adapter_list)(&hdr, &mut list_ptr) };
        if ret == 0 && !list_ptr.is_null() {
            break;
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
    }
    if ret != 0 || list_ptr.is_null() {
        tracing::warn!(
            target: "direct",
            "[direct] Intel PIE WifiGetAdapterList failed: ret=0x{ret:x}"
        );
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(list_ptr, ADAPTER_LIST_SIZE) };
    let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    for i in 0..count.min(MAX_ADAPTERS) {
        let off = 4 + i * ADAPTER_ENTRY_STRIDE;
        let handle = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
        let valid = u32::from_le_bytes(
            bytes[off + ADAPTER_VALID_OFFSET..off + ADAPTER_VALID_OFFSET + 4]
                .try_into()
                .ok()?,
        );
        if valid != 0 {
            return Some(handle);
        }
    }
    tracing::warn!(
        target: "direct",
        "[direct] Intel PIE returned {count} adapter(s) but none marked valid"
    );
    None
}

/// RAII guard that restores Intel PIE preferred WFD channel settings on drop.
pub struct IntelPieChannelGuard {
    handle: u32,
    reset_done: bool,
}

impl IntelPieChannelGuard {
    /// Requests the Intel Wi-Fi driver to prefer `channel` for subsequent WFD GO
    /// sessions. Returns `None` on non-Intel adapters or on API failure.
    pub fn set_preferred_channel(channel: u8) -> Option<Self> {
        std::thread::spawn(move || Self::set_preferred_channel_inner(channel))
            .join()
            .ok()
            .flatten()
    }

    fn set_preferred_channel_inner(channel: u8) -> Option<Self> {
        let api = api()?;
        let handle = first_valid_adapter_handle(api)?;
        let hdr = MurocHeader {
            version: MUROC_VERSION,
            size: PREF_CHAN_HDR_SIZE,
        };
        let mut cfg = [0u8; PREF_CHAN_CFG_SIZE];
        cfg[0..4].copy_from_slice(&1u32.to_le_bytes());
        let band_off = if channel >= 36 { 0x10C } else { 0x04 };
        cfg[band_off..band_off + 4].copy_from_slice(&1u32.to_le_bytes());
        // Required for 5 GHz (rsp+0x170 in IntelWifiFeature::SetPreferredChannel).
        // Matches band=1 layout: [0x10C]=1 (enabled), [0x110]=1 (count/mode), [0x114]=1, [0x115]=channel.
        if channel >= 36 {
            cfg[band_off + 4..band_off + 8].copy_from_slice(&1u32.to_le_bytes());
        }
        cfg[band_off + 8] = 1;
        cfg[band_off + 9] = channel;

        let mut status: u32 = 0;
        let ret = unsafe { (api.set_preferred_channel)(handle, &hdr, cfg.as_ptr(), &mut status) };
        if ret != 0 {
            tracing::warn!(
                target: "direct",
                "[direct] Intel PIE WifiPanSetPreferredChannelSettings(ch={channel}) failed: ret=0x{ret:x} status=0x{status:x}"
            );
            return None;
        }
        tracing::info!(
            target: "direct",
            "[direct] Intel PIE preferred WFD channel set: handle={handle} ch={channel} status=0x{status:x}"
        );
        Some(Self {
            handle,
            reset_done: false,
        })
    }

    /// Queries the currently active WFD GO operating `(channel, band)` while a
    /// publisher is running.
    pub fn query_operating_channel(&self) -> Option<(u8, u32)> {
        let handle = self.handle;
        std::thread::spawn(move || query_operating_channel_inner(handle))
            .join()
            .ok()
            .flatten()
    }

    pub fn reset(&mut self) {
        if self.reset_done {
            return;
        }
        self.reset_done = true;
        let handle = self.handle;
        let _ = std::thread::spawn(move || {
            if let Some(api) = api() {
                let hdr = MurocHeader {
                    version: MUROC_VERSION,
                    size: 0,
                };
                let ret = unsafe { (api.reset_preferred_channel)(handle, &hdr) };
                tracing::info!(
                    target: "direct",
                    "[direct] Intel PIE preferred WFD channel reset: handle={handle} ret=0x{ret:x}"
                );
            }
        })
        .join();
    }
}

fn query_operating_channel_inner(handle: u32) -> Option<(u8, u32)> {
    let api = api()?;
    let hdr = MurocHeader {
        version: MUROC_VERSION,
        size: QUERY_CHAN_HDR_SIZE,
    };
    let mut out = [0u8; 0x10];
    let ret = unsafe { (api.query_preferred_channel)(handle, &hdr, out.as_mut_ptr()) };
    if ret != 0 {
        tracing::warn!(
            target: "direct",
            "[direct] Intel PIE WifiPanQueryPreferredChannelSetting failed: ret=0x{ret:x}"
        );
        return None;
    }
    let state = u32::from_le_bytes(out[0..4].try_into().ok()?);
    let ch = out[8];
    let band = u32::from_le_bytes(out[12..16].try_into().ok()?);
    tracing::info!(
        target: "direct",
        "[direct] Intel PIE operating WFD channel: state={state} ch={ch} band={band}"
    );
    if ch == 0 {
        None
    } else {
        Some((ch, band))
    }
}

impl Drop for IntelPieChannelGuard {
    fn drop(&mut self) {
        self.reset();
    }
}
