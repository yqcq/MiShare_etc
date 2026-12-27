//! Minimal Win32 system tray icon running on a tiny message-only thread.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{CreateBitmap, DeleteObject},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, HICON, ICONINFO,
                IDI_APPLICATION, LoadIconW, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
                MSG, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
                TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage,
                WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY, WM_LBUTTONDBLCLK,
                WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
            },
        },
    },
    core::PCWSTR,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;
const CMD_SHOW: usize = 1001;
const CMD_TOGGLE_CLIPBOARD: usize = 1002;
const CMD_EXIT: usize = 1003;
const TRAY_UID: u32 = 1;

#[derive(Clone, Copy, Debug)]
pub enum TrayAction {
    Show,
    ToggleClipboard,
    Exit,
}

static TRAY_SENDER: OnceLock<mpsc::Sender<TrayAction>> = OnceLock::new();
static CLIPBOARD_ON: AtomicBool = AtomicBool::new(false);

pub struct TrayHandle {
    hwnd_raw: isize,
}

pub fn set_clipboard_checked(checked: bool) {
    CLIPBOARD_ON.store(checked, Ordering::Relaxed);
}

impl TrayHandle {}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(hwnd, WM_TRAY_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_tip(buf: &mut [u16; 128], tip: &str) {
    let wide: Vec<u16> = tip.encode_utf16().take(127).collect();
    buf[..wide.len()].copy_from_slice(&wide);
    buf[wide.len()] = 0;
}

/// Builds a crisp 32x32 Fluent-blue rounded tray icon in memory (no .ico asset needed).
unsafe fn create_fluent_icon() -> Option<HICON> {
    const SIZE: i32 = 32;
    let mut pixels = vec![0u32; (SIZE * SIZE) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            // Rounded square mask (radius ~7)
            let dx = if x < 7 {
                7 - x
            } else if x >= SIZE - 7 {
                x - (SIZE - 8)
            } else {
                0
            };
            let dy = if y < 7 {
                7 - y
            } else if y >= SIZE - 7 {
                y - (SIZE - 8)
            } else {
                0
            };
            let inside = dx * dx + dy * dy <= 49;
            if !inside {
                continue;
            }
            // White "H" glyph centered inside Fluent Blue #0F6CBD
            let left_bar = (8..=12).contains(&x) && (8..=23).contains(&y);
            let right_bar = (19..=23).contains(&x) && (8..=23).contains(&y);
            let mid_bar = (12..=19).contains(&x) && (14..=17).contains(&y);
            let argb = if left_bar || right_bar || mid_bar {
                0xFFFF_FFFF
            } else {
                // Fluent Blue #0F6CBD in BGRA little-endian u32 -> 0xAARRGGBB
                0xFF0F_6CBD
            };
            pixels[(y * SIZE + x) as usize] = argb;
        }
    }

    let color_bmp = unsafe {
        CreateBitmap(
            SIZE,
            SIZE,
            1,
            32,
            Some(pixels.as_ptr() as *const core::ffi::c_void),
        )
    };
    if color_bmp.is_invalid() {
        return None;
    }

    let mask_bytes = vec![0u8; ((SIZE * SIZE) / 8) as usize];
    let mask_bmp = unsafe {
        CreateBitmap(
            SIZE,
            SIZE,
            1,
            1,
            Some(mask_bytes.as_ptr() as *const core::ffi::c_void),
        )
    };
    if mask_bmp.is_invalid() {
        let _ = unsafe { DeleteObject(color_bmp) };
        return None;
    }

    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon = unsafe { CreateIconIndirect(&info) }.ok();
    let _ = unsafe { DeleteObject(color_bmp) };
    let _ = unsafe { DeleteObject(mask_bmp) };
    icon
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let show_w = to_wide_z("打开 HyperClix");
    let clip_checked = CLIPBOARD_ON.load(Ordering::Relaxed);
    let clip_label = if clip_checked {
        "剪贴板双向同步 (已开启)"
    } else {
        "剪贴板双向同步 (已关闭)"
    };
    let clip_w = to_wide_z(clip_label);
    let exit_w = to_wide_z("退出");

    let _ = unsafe { AppendMenuW(menu, MF_STRING, CMD_SHOW, PCWSTR(show_w.as_ptr())) };
    let _ = unsafe {
        AppendMenuW(
            menu,
            MF_STRING | if clip_checked { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_CLIPBOARD,
            PCWSTR(clip_w.as_ptr()),
        )
    };
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
    let _ = unsafe { AppendMenuW(menu, MF_STRING, CMD_EXIT, PCWSTR(exit_w.as_ptr())) };

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let cmd = unsafe {
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | windows::Win32::UI::WindowsAndMessaging::TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
    };
    let _ = unsafe { PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0)) };
    let _ = unsafe { DestroyMenu(menu) };

    if let Some(tx) = TRAY_SENDER.get() {
        match cmd.0 as usize {
            CMD_SHOW => {
                let _ = tx.send(TrayAction::Show);
            }
            CMD_TOGGLE_CLIPBOARD => {
                let _ = tx.send(TrayAction::ToggleClipboard);
            }
            CMD_EXIT => {
                let _ = tx.send(TrayAction::Exit);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                if let Some(tx) = TRAY_SENDER.get() {
                    let _ = tx.send(TrayAction::Show);
                }
            } else if ev == WM_RBUTTONUP {
                unsafe { show_context_menu(hwnd) };
            }
            LRESULT(0)
        }
        WM_TRAY_QUIT => {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn spawn_tray<F>(tooltip: &'static str, on_action: F) -> TrayHandle
where
    F: Fn(TrayAction) + Send + 'static,
{
    let (action_tx, action_rx) = mpsc::channel();
    let _ = TRAY_SENDER.set(action_tx);

    thread::spawn(move || {
        while let Ok(action) = action_rx.recv() {
            on_action(action);
        }
    });

    let (ready_tx, ready_rx) = mpsc::sync_channel::<isize>(1);
    thread::spawn(move || unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let class_name = to_wide_z("HyperClixWinTrayClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(module.0),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND::default(),
            None,
            HINSTANCE(module.0),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };

        let custom_icon = create_fluent_icon();
        let hicon = custom_icon
            .unwrap_or_else(|| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: hicon,
            ..Default::default()
        };
        copy_tip(&mut nid.szTip, tooltip);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let _ = ready_tx.send(hwnd.0 as isize);

        let mut msg = MSG::default();
        while windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, HWND::default(), 0, 0)
            .0
            > 0
        {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if let Some(icon) = custom_icon {
            let _ = DestroyIcon(icon);
        }
    });

    let hwnd_raw = ready_rx.recv().unwrap_or(0);
    TrayHandle { hwnd_raw }
}
