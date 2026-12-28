//! Minimal Win32 clipboard read/write helpers for Unicode text.

use anyhow::{Context, Result, bail};
use std::{thread, time::Duration};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
};

const CF_UNICODETEXT: u32 = 13;

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self> {
        let mut last_err = None;
        for _ in 0..6 {
            match unsafe { OpenClipboard(HWND::default()) } {
                Ok(()) => return Ok(Self),
                Err(err) => {
                    last_err = Some(err);
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
        Err(last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("OpenClipboard failed")))
        .context("failed to open Windows clipboard")
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn decode_utf16_z(units: &[u16]) -> String {
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

pub fn read_text() -> Result<Option<String>> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_err() {
        return Ok(None);
    }
    let _guard = ClipboardGuard::open()?;
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) }?;
    if handle.is_invalid() {
        return Ok(None);
    }
    let hglobal = HGLOBAL(handle.0);
    let ptr = unsafe { GlobalLock(hglobal) } as *const u16;
    if ptr.is_null() {
        return Ok(None);
    }
    let byte_len = unsafe { GlobalSize(hglobal) };
    let unit_len = byte_len / std::mem::size_of::<u16>();
    let text = if unit_len == 0 {
        String::new()
    } else {
        let slice = unsafe { std::slice::from_raw_parts(ptr, unit_len) };
        decode_utf16_z(slice)
    };
    let _ = unsafe { GlobalUnlock(hglobal) };
    Ok(Some(text))
}

pub fn write_text(text: &str) -> Result<()> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .context("clipboard text size overflow")?;

    let _guard = ClipboardGuard::open()?;
    unsafe { EmptyClipboard() }.context("EmptyClipboard failed")?;

    let hglobal =
        unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.context("GlobalAlloc failed")?;
    let dst = unsafe { GlobalLock(hglobal) } as *mut u16;
    if dst.is_null() {
        let _ = unsafe { GlobalFree(hglobal) };
        bail!("GlobalLock failed");
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hglobal);
    }

    if let Err(err) = unsafe { SetClipboardData(CF_UNICODETEXT, HANDLE(hglobal.0)) } {
        let _ = unsafe { GlobalFree(hglobal) };
        return Err(err).context("SetClipboardData failed");
    }
    // Ownership of `hglobal` transferred to the OS upon success.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::decode_utf16_z;

    #[test]
    fn decodes_null_terminated_utf16() {
        let mut units: Vec<u16> = "你好 HyperClix".encode_utf16().collect();
        units.push(0);
        units.push(b'X' as u16);
        assert_eq!(decode_utf16_z(&units), "你好 HyperClix");
    }

    #[test]
    fn decodes_without_trailing_null() {
        let units: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(decode_utf16_z(&units), "abc");
    }
}
