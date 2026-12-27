//! Native Win32 multi-select file picker (GetOpenFileNameW, zero extra crates).

use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
            OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
    },
    core::{PCWSTR, PWSTR},
};

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Parses the double-null-terminated UTF-16 buffer returned by `GetOpenFileNameW`.
pub fn parse_multi_select_buffer(buf: &[u16]) -> Vec<PathBuf> {
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0;
    for (idx, &ch) in buf.iter().enumerate() {
        if ch == 0 {
            if idx == start {
                break;
            }
            parts.push(String::from_utf16_lossy(&buf[start..idx]));
            start = idx + 1;
        }
    }
    match parts.as_slice() {
        [] => Vec::new(),
        [single] => vec![PathBuf::from(single)],
        [dir, names @ ..] => {
            let base = Path::new(dir);
            names.iter().map(|n| base.join(n)).collect()
        }
    }
}

pub fn pick_files(title: &str) -> Vec<PathBuf> {
    let mut file_buf = vec![0u16; 32 * 1024];
    let title_w = to_wide_z(title);
    let filter_w: Vec<u16> = "All Files (*.*)\0*.*\0\0".encode_utf16().collect();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND::default(),
        lpstrFilter: PCWSTR(filter_w.as_ptr()),
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title_w.as_ptr()),
        Flags: OFN_EXPLORER
            | OFN_ALLOWMULTISELECT
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok.as_bool() {
        parse_multi_select_buffer(&file_buf)
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::parse_multi_select_buffer;
    use std::path::PathBuf;

    #[test]
    fn parses_single_and_multiple_selected_files() {
        let single: Vec<u16> = "C:\\tmp\\a.txt\0\0".encode_utf16().collect();
        assert_eq!(
            parse_multi_select_buffer(&single),
            vec![PathBuf::from(r"C:\tmp\a.txt")]
        );

        let multi: Vec<u16> = "C:\\tmp\0a.txt\0b.png\0\0".encode_utf16().collect();
        assert_eq!(
            parse_multi_select_buffer(&multi),
            vec![
                PathBuf::from(r"C:\tmp\a.txt"),
                PathBuf::from(r"C:\tmp\b.png"),
            ]
        );
    }
}
