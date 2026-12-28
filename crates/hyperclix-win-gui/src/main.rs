#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod backend;
mod clipboard_win;
mod file_dialog;
mod settings;
mod tray;

slint::include_modules!();

use backend::{BackendConfig, BackendEvent, UiCommand};
use slint::{CloseRequestResponse, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn make_qr_image(data: backend::QrImageData) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(data.width, data.height);
    buf.make_mut_bytes().copy_from_slice(&data.rgba);
    Image::from_rgba8(buf)
}

fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HYPERCLIX_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,mdns_sd=warn,hyper_util=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let launched_minimized = std::env::args().any(|a| a == "--minimized");
    let gui_settings = Rc::new(RefCell::new(settings::load()));
    let minimize_to_tray_flag = Arc::new(AtomicBool::new(gui_settings.borrow().minimize_to_tray));
    let clipboard_on_flag = Arc::new(AtomicBool::new(false));
    let quitting_flag = Arc::new(AtomicBool::new(false));

    let app = AppWindow::new()?;
    app.set_app_version(env!("CARGO_PKG_VERSION").into());
    app.set_devices(ModelRc::new(VecModel::<DeviceItem>::default()));
    app.set_clipboard_history(ModelRc::new(VecModel::<ClipboardEntry>::default()));
    app.set_transfer_history(ModelRc::new(VecModel::<TransferEntry>::default()));

    // Apply initial settings & autostart state
    {
        let s = gui_settings.borrow();
        app.set_autostart_enabled(autostart::is_enabled());
        app.set_start_minimized(s.start_minimized);
        app.set_minimize_to_tray(s.minimize_to_tray);
        app.set_auto_clipboard(s.auto_clipboard);
        app.set_always_receive_mishare(s.always_receive_mishare);
        app.set_auto_connect(s.auto_connect);
        app.set_connection_policy_index(s.connection_policy.to_index());
        app.set_p2p_idle_timeout_index(settings::idle_timeout_to_index(s.p2p_idle_timeout_secs));
        app.set_preferred_device_label(
            if s.preferred_device_addr.is_empty() {
                String::new()
            } else if s.preferred_device_name.is_empty() {
                s.preferred_device_addr.clone()
            } else {
                format!("{} ({})", s.preferred_device_name, s.preferred_device_addr)
            }
            .into(),
        );
        app.set_hotspot_ssid(s.hotspot_ssid.clone().into());
        app.set_device_name(s.device_name.clone().into());
        app.set_download_dir(s.download_dir.clone().into());
        app.set_data_dir(settings::data_dir().to_string_lossy().into_owned().into());
        app.set_accounts_dir(
            hyperclix_core::paths::accounts_dir()
                .to_string_lossy()
                .into_owned()
                .into(),
        );
    }

    let tray_holder: Rc<RefCell<Option<tray::TrayHandle>>> = Rc::new(RefCell::new(None));
    let app_weak = app.as_weak();
    let clip_flag_ev = clipboard_on_flag.clone();

    let init_cfg = {
        let s = gui_settings.borrow();
        BackendConfig {
            device_name: s.device_name.clone(),
            auto_clipboard: s.auto_clipboard,
            always_receive_mishare: s.always_receive_mishare,
            auto_connect: s.auto_connect,
            connection_policy: s.connection_policy,
            p2p_idle_timeout_secs: s.p2p_idle_timeout_secs,
            preferred_device_addr: s.preferred_device_addr.clone(),
            preferred_device_name: s.preferred_device_name.clone(),
            hotspot_ssid: s.hotspot_ssid.clone(),
            download_dir: PathBuf::from(&s.download_dir),
        }
    };

    let cmd_tx = backend::spawn_backend(
        init_cfg,
        Arc::new(move |event| {
            let weak = app_weak.clone();
            let clip_flag = clip_flag_ev.clone();
            if let BackendEvent::ClipboardState(on) = &event {
                tray::set_clipboard_checked(*on);
                clip_flag.store(*on, Ordering::Relaxed);
            }
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                match event {
                    BackendEvent::Status { level, text } => {
                        ui.set_status_level(level);
                        ui.set_status_text(text.into());
                    }
                    BackendEvent::Account(acc) => {
                        ui.set_logged_in(acc.logged_in);
                        ui.set_account_id(acc.account_id.into());
                        ui.set_account_uid(acc.uid.into());
                        ui.set_account_short_id(acc.short_id.into());
                        ui.set_account_profile(acc.profile.into());
                        ui.set_account_region(acc.region.into());
                        ui.set_accounts_dir(acc.accounts_dir.into());
                    }
                    BackendEvent::Interfaces(text) => {
                        ui.set_local_interfaces(text.into());
                    }
                    BackendEvent::Scanning(on) => ui.set_scanning(on),
                    BackendEvent::Busy(on) => ui.set_busy(on),
                    BackendEvent::Devices(list) => {
                        let mapped: Vec<DeviceItem> = list
                            .into_iter()
                            .map(|d| DeviceItem {
                                name: d.name.into(),
                                address: d.address.into(),
                                source: d.source.into(),
                                rssi_text: d.rssi_text.into(),
                                same_account: d.same_account,
                                device_type: d.device_type.into(),
                                endpoint_ip: d.endpoint_ip.into(),
                                endpoint_port: d.endpoint_port,
                                local_ip: d.local_ip.into(),
                                address_type: d.address_type.into(),
                            })
                            .collect();
                        ui.set_devices(ModelRc::new(VecModel::from(mapped)));
                    }
                    BackendEvent::Connected {
                        peer_name,
                        peer_id,
                        link_kind,
                        endpoint,
                    } => {
                        ui.set_connected(true);
                        ui.set_peer_name(peer_name.into());
                        ui.set_peer_id(peer_id.into());
                        ui.set_link_kind(link_kind.into());
                        ui.set_peer_endpoint(endpoint.into());
                    }
                    BackendEvent::Disconnected => {
                        ui.set_connected(false);
                        ui.set_peer_name(SharedString::default());
                        ui.set_peer_id(SharedString::default());
                        ui.set_link_kind(SharedString::default());
                        ui.set_peer_endpoint(SharedString::default());
                    }
                    BackendEvent::ClipboardState(on) => {
                        ui.set_clipboard_enabled(on);
                    }
                    BackendEvent::PreferredDevice { name, address } => {
                        let label = if address.is_empty() {
                            String::new()
                        } else if name.is_empty() {
                            address
                        } else {
                            format!("{name} ({address})")
                        };
                        ui.set_preferred_device_label(label.into());
                    }
                    BackendEvent::ClipboardLog(entry) => {
                        let model = ui.get_clipboard_history();
                        if let Some(vec_m) = model.as_any().downcast_ref::<VecModel<ClipboardEntry>>() {
                            vec_m.insert(
                                0,
                                ClipboardEntry {
                                    direction: entry.direction.into(),
                                    is_outgoing: entry.is_outgoing,
                                    kind: entry.kind.into(),
                                    timestamp: entry.timestamp.into(),
                                    preview: entry.preview.into(),
                                    copy_value: entry.copy_value.into(),
                                    open_path: entry.open_path.into(),
                                },
                            );
                            while vec_m.row_count() > 60 {
                                vec_m.remove(vec_m.row_count() - 1);
                            }
                        }
                    }
                    BackendEvent::TransferState {
                        active,
                        receiving_waiting,
                        progress,
                        title,
                        detail,
                    } => {
                        ui.set_transfer_active(active);
                        ui.set_receiving_waiting(receiving_waiting);
                        ui.set_transfer_progress(progress);
                        ui.set_transfer_title(title.into());
                        ui.set_transfer_detail(detail.into());
                    }
                    BackendEvent::TransferLog(entry) => {
                        let model = ui.get_transfer_history();
                        if let Some(vec_m) = model.as_any().downcast_ref::<VecModel<TransferEntry>>() {
                            vec_m.insert(
                                0,
                                TransferEntry {
                                    direction: entry.direction.into(),
                                    title: entry.title.into(),
                                    detail: entry.detail.into(),
                                    open_path: entry.open_path.into(),
                                    is_error: entry.is_error,
                                },
                            );
                            while vec_m.row_count() > 40 {
                                vec_m.remove(vec_m.row_count() - 1);
                            }
                        }
                    }
                    BackendEvent::QrState {
                        active,
                        status,
                        image,
                    } => {
                        ui.set_qr_active(active);
                        ui.set_qr_status(status.into());
                        if let Some(img) = image {
                            ui.set_qr_image(make_qr_image(img));
                        }
                    }
                }
            });
        }),
    );

    // Tray icon
    {
        let weak = app.as_weak();
        let tx = cmd_tx.clone();
        let clip_flag = clipboard_on_flag.clone();
        let quit_flag = quitting_flag.clone();
        let handle = tray::spawn_tray("HyperClix", move |action| match action {
            tray::TrayAction::Show => {
                let w = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        let _ = ui.show();
                        ui.window().set_minimized(false);
                    }
                });
            }
            tray::TrayAction::ToggleClipboard => {
                let next = !clip_flag.load(Ordering::Relaxed);
                let _ = tx.send(UiCommand::ToggleClipboard(next));
            }
            tray::TrayAction::Exit => {
                quit_flag.store(true, Ordering::Relaxed);
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
        });
        *tray_holder.borrow_mut() = Some(handle);
    }

    // Close button -> hide to tray when enabled
    {
        let weak = app.as_weak();
        let min_flag = minimize_to_tray_flag.clone();
        let quit_flag = quitting_flag.clone();
        app.window().on_close_requested(move || {
            if !quit_flag.load(Ordering::Relaxed) && min_flag.load(Ordering::Relaxed) {
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
                CloseRequestResponse::KeepWindowShown
            } else {
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        });
    }

    // Wire UI callbacks
    {
        let tx = cmd_tx.clone();
        app.on_scan_ble(move || {
            let _ = tx.send(UiCommand::ScanBle);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_scan_mdns(move || {
            let _ = tx.send(UiCommand::ScanMdns);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_connect_hotspot(move || {
            let _ = tx.send(UiCommand::ConnectHotspot);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_connect_device(move |idx, mode| {
            let _ = tx.send(UiCommand::ConnectDevice {
                index: idx.max(0) as usize,
                mode: mode.into(),
            });
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_connect_manual_lan(move |ip, port| {
            let _ = tx.send(UiCommand::ConnectManualLan {
                ip: ip.into(),
                port: port.into(),
            });
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_disconnect(move || {
            let _ = tx.send(UiCommand::Disconnect);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_toggle_clipboard(move |enabled| {
            let _ = tx.send(UiCommand::ToggleClipboard(enabled));
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_send_clipboard_text(move |text| {
            let _ = tx.send(UiCommand::SendClipboardText(text.into()));
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_send_clipboard_file(move || {
            let files = file_dialog::pick_files("选择要发送到剪贴板的文件");
            if !files.is_empty() {
                let _ = tx.send(UiCommand::SendClipboardFiles(files));
            }
        });
    }
    {
        let weak = app.as_weak();
        app.on_copy_text(move |text| {
            if let Err(err) = clipboard_win::write_text(&text) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_level(3);
                    ui.set_status_text(format!("复制失败: {err:#}").into());
                }
            } else if let Some(ui) = weak.upgrade() {
                ui.set_status_level(1);
                ui.set_status_text("已复制到 Windows 剪贴板".into());
            }
        });
    }
    {
        app.on_open_path(move |path| {
            let p = PathBuf::from(path.as_str());
            let target = if p.exists() {
                p
            } else {
                p.parent().map(PathBuf::from).unwrap_or(p)
            };
            let _ = open::that(target);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_send_mishare_files(move || {
            let files = file_dialog::pick_files("选择要通过 MiShare 发送的文件");
            if !files.is_empty() {
                let _ = tx.send(UiCommand::SendMiShareFiles(files));
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        let cfg = gui_settings.clone();
        app.on_start_receive_mishare(move || {
            let dest = PathBuf::from(cfg.borrow().download_dir.clone());
            let _ = std::fs::create_dir_all(&dest);
            let _ = tx.send(UiCommand::StartReceiveMiShare(dest));
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_toggle_always_receive(move |enabled| {
            {
                let mut s = cfg.borrow_mut();
                s.always_receive_mishare = enabled;
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::ToggleAlwaysReceive(enabled));
            if let Some(ui) = weak.upgrade() {
                ui.set_always_receive_mishare(enabled);
            }
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_cancel_transfer(move || {
            let _ = tx.send(UiCommand::CancelTransfer);
        });
    }
    {
        let cfg = gui_settings.clone();
        app.on_open_download_dir(move || {
            let dest = PathBuf::from(cfg.borrow().download_dir.clone());
            let _ = std::fs::create_dir_all(&dest);
            let _ = open::that(dest);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_start_qr_login(move |region_idx, profile_idx| {
            let _ = tx.send(UiCommand::StartQrLogin {
                region_index: region_idx,
                profile_index: profile_idx,
            });
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_cancel_qr_login(move || {
            let _ = tx.send(UiCommand::CancelQrLogin);
        });
    }

    // Settings callbacks
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        app.on_toggle_autostart(move |enabled| {
            let start_min = cfg.borrow().start_minimized;
            match autostart::set_enabled(enabled, start_min) {
                Ok(()) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_autostart_enabled(enabled);
                        ui.set_status_level(1);
                        ui.set_status_text(
                            if enabled {
                                "已开启开机自启动"
                            } else {
                                "已关闭开机自启动"
                            }
                            .into(),
                        );
                    }
                }
                Err(err) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_autostart_enabled(!enabled);
                        ui.set_status_level(3);
                        ui.set_status_text(format!("设置开机自启动失败: {err:#}").into());
                    }
                }
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        app.on_toggle_start_minimized(move |enabled| {
            {
                let mut s = cfg.borrow_mut();
                s.start_minimized = enabled;
                let _ = settings::save(&s);
            }
            if autostart::is_enabled() {
                let _ = autostart::set_enabled(true, enabled);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_start_minimized(enabled);
                ui.set_status_level(1);
                ui.set_status_text(
                    if enabled {
                        "已开启：开机启动时静默最小化到托盘"
                    } else {
                        "已关闭：开机启动时显示主窗口"
                    }
                    .into(),
                );
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let min_flag = minimize_to_tray_flag.clone();
        app.on_toggle_minimize_to_tray(move |enabled| {
            min_flag.store(enabled, Ordering::Relaxed);
            {
                let mut s = cfg.borrow_mut();
                s.minimize_to_tray = enabled;
                let _ = settings::save(&s);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_minimize_to_tray(enabled);
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_toggle_auto_clipboard(move |enabled| {
            let device_name = {
                let mut s = cfg.borrow_mut();
                s.auto_clipboard = enabled;
                let _ = settings::save(&s);
                s.device_name.clone()
            };
            let _ = tx.send(UiCommand::UpdateConfig {
                device_name,
                auto_clipboard: enabled,
            });
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_clipboard(enabled);
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_toggle_auto_connect(move |enabled| {
            {
                let mut s = cfg.borrow_mut();
                s.auto_connect = enabled;
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::SetAutoConnect(enabled));
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_connect(enabled);
                ui.set_status_level(1);
                ui.set_status_text(
                    if enabled {
                        "已开启：启动软件时自动连接手机"
                    } else {
                        "已关闭：启动软件时自动连接手机"
                    }
                    .into(),
                );
            }
        });
    }
    {
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_clear_preferred_device(move || {
            {
                let mut s = cfg.borrow_mut();
                s.preferred_device_addr.clear();
                s.preferred_device_name.clear();
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::ClearPreferredDevice);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_upgrade_to_direct(move || {
            let _ = tx.send(UiCommand::UpgradeToDirect);
        });
    }
    {
        let tx = cmd_tx.clone();
        app.on_downgrade_to_ble(move || {
            let _ = tx.send(UiCommand::DowngradeToBle);
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_change_connection_policy(move |idx| {
            let policy = settings::ConnectionPolicy::from_index(idx);
            {
                let mut s = cfg.borrow_mut();
                s.connection_policy = policy;
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::SetConnectionPolicy(policy));
            if let Some(ui) = weak.upgrade() {
                ui.set_connection_policy_index(policy.to_index());
                ui.set_status_level(1);
                let label = match policy {
                    settings::ConnectionPolicy::SmartPower => "智能省电（按需直连）",
                    settings::ConnectionPolicy::PreferDirect => "高速直连优先",
                    settings::ConnectionPolicy::BleOnly => "仅 BLE（极低功耗）",
                };
                ui.set_status_text(format!("已切换连接策略：{label}").into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_change_p2p_idle_timeout(move |idx| {
            let secs = settings::idle_timeout_from_index(idx);
            {
                let mut s = cfg.borrow_mut();
                s.p2p_idle_timeout_secs = secs;
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::SetP2pIdleTimeout(secs));
            if let Some(ui) = weak.upgrade() {
                ui.set_p2p_idle_timeout_index(settings::idle_timeout_to_index(secs));
                ui.set_status_level(1);
                let msg = if secs == 0 {
                    "已关闭 Wi-Fi Direct 空闲自动降级".to_owned()
                } else {
                    format!("已设置 Wi-Fi Direct 空闲 {} 分钟后自动降回 BLE", secs / 60)
                };
                ui.set_status_text(msg.into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_save_hotspot_ssid(move |ssid| {
            let trimmed = ssid.trim();
            {
                let mut s = cfg.borrow_mut();
                s.hotspot_ssid = trimmed.to_owned();
                let _ = settings::save(&s);
            }
            let _ = tx.send(UiCommand::UpdateHotspotSsid(trimmed.to_owned()));
            if let Some(ui) = weak.upgrade() {
                ui.set_hotspot_ssid(trimmed.into());
                ui.set_status_level(1);
                ui.set_status_text(
                    if trimmed.is_empty() {
                        "已清除手机热点 Wi-Fi 名称".into()
                    } else {
                        format!("已保存手机热点名称：{trimmed}")
                    }
                    .into(),
                );
            }
        });
    }
    {
        let weak = app.as_weak();
        let cfg = gui_settings.clone();
        let tx = cmd_tx.clone();
        app.on_save_device_name(move |name| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let auto_clip = {
                let mut s = cfg.borrow_mut();
                s.device_name = trimmed.to_owned();
                let _ = settings::save(&s);
                s.auto_clipboard
            };
            let _ = tx.send(UiCommand::UpdateConfig {
                device_name: trimmed.to_owned(),
                auto_clipboard: auto_clip,
            });
            if let Some(ui) = weak.upgrade() {
                ui.set_status_level(1);
                ui.set_status_text(format!("已保存设备名称：{trimmed}").into());
            }
        });
    }

    let _ = cmd_tx.send(UiCommand::Init);

    if launched_minimized {
        // Stay hidden in system tray until user clicks tray icon.
        slint::run_event_loop_until_quit()?;
    } else {
        app.show()?;
        slint::run_event_loop_until_quit()?;
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let _ = cmd_tx.send(UiCommand::Shutdown(done_tx));
    let _ = done_rx.recv_timeout(std::time::Duration::from_secs(4));
    drop(tray_holder);
    Ok(())
}
