//! Windows per-user startup registration (HKCU\...\Run, no admin needed).

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
            RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
    },
    core::PCWSTR,
};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "HyperClixWin";

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn check_win32(err: WIN32_ERROR, action: &str) -> Result<()> {
    if err == ERROR_SUCCESS {
        Ok(())
    } else {
        bail!("{action} failed with Win32 error {}", err.0);
    }
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn open_run_key(write: bool) -> Result<RegKeyGuard> {
    let subkey = to_wide_z(RUN_SUBKEY);
    let access = if write {
        KEY_SET_VALUE | KEY_QUERY_VALUE
    } else {
        KEY_QUERY_VALUE
    };
    let mut hkey = HKEY::default();
    let err = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()), 0, access, &mut hkey) };
    check_win32(err, "RegOpenKeyExW")?;
    Ok(RegKeyGuard(hkey))
}

pub fn build_command(exe_path: &std::path::Path, start_minimized: bool) -> String {
    let exe = exe_path.to_string_lossy();
    if start_minimized {
        format!("\"{exe}\" --minimized")
    } else {
        format!("\"{exe}\"")
    }
}

pub fn is_enabled() -> bool {
    let Ok(key) = open_run_key(false) else {
        return false;
    };
    let name = to_wide_z(VALUE_NAME);
    let mut size: u32 = 0;
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
    };
    err == ERROR_SUCCESS && size > 0
}

pub fn set_enabled(enabled: bool, start_minimized: bool) -> Result<()> {
    let key = open_run_key(true)?;
    let name = to_wide_z(VALUE_NAME);
    if !enabled {
        let err = unsafe { RegDeleteValueW(key.0, PCWSTR(name.as_ptr())) };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return check_win32(err, "RegDeleteValueW");
    }

    let exe = std::env::current_exe().context("failed to locate current executable")?;
    let cmd = build_command(&exe, start_minimized);
    let wide = to_wide_z(&cmd);
    let bytes = unsafe {
        std::slice::from_raw_parts(
            wide.as_ptr() as *const u8,
            wide.len() * std::mem::size_of::<u16>(),
        )
    };
    let err = unsafe { RegSetValueExW(key.0, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(bytes)) };
    check_win32(err, "RegSetValueExW")
}

#[cfg(test)]
mod tests {
    use super::build_command;
    use std::path::Path;

    #[test]
    fn formats_autostart_command_with_quotes_and_optional_flag() {
        let p = Path::new(r"C:\Program Files\HyperClix\hyperclix-win-gui.exe");
        assert_eq!(
            build_command(p, false),
            r#""C:\Program Files\HyperClix\hyperclix-win-gui.exe""#
        );
        assert_eq!(
            build_command(p, true),
            r#""C:\Program Files\HyperClix\hyperclix-win-gui.exe" --minimized"#
        );
    }
}
