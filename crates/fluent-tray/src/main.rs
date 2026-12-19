//! fluent-tray: 系统托盘 + 一键切换 FastCopy/原生引擎
//!
//! 职责：
//! 1. 系统托盘图标，显示当前引擎模式（FastCopy / Native）
//! 2. 右键菜单：切换 FastCopy / 切换 Native / 状态 / 退出
//! 3. 通过命名管道 IPC 与 fluent-daemon 通信
//! 4. 双击托盘：打开控制面板（fluent-app.exe）

#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoop};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
};

use fluent_core::config::EngineMode;
use fluent_core::ipc::{self, IpcMessage, IpcMessagePayload, IpcRequest, IpcResponse};

#[derive(Parser, Debug)]
#[command(
    name = "fluent-tray",
    about = "FluentCopy system tray - toggle engine & show status"
)]
struct Args {
    #[arg(short, long)]
    verbose: bool,
}

const PIPE_CONNECT_TIMEOUT_MS: u32 = 2000;

/// Win11 Blue (#0078d4)
const WIN11_BLUE: (u8, u8, u8) = (0, 120, 212);
/// 中性灰
const NEUTRAL_GRAY: (u8, u8, u8) = (120, 120, 120);

fn main() -> Result<()> {
    let args = Args::parse();
    let log_level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level)).init();

    log::info!("=== FluentCopy tray starting ===");

    let event_loop = EventLoop::new();

    let menu = Menu::new();
    let item_fastcopy = MenuItem::new("切换到 FastCopy 引擎", true, None);
    let item_native = MenuItem::new("切换到 Windows 原生复制", true, None);
    let item_status = MenuItem::new("状态：未知", false, None);
    let item_sep1 = PredefinedMenuItem::separator();
    let item_panel = MenuItem::new("打开控制面板", true, None);
    let item_sep2 = PredefinedMenuItem::separator();
    let item_quit = MenuItem::new("退出 FluentCopy", true, None);

    menu.append(&item_fastcopy)?;
    menu.append(&item_native)?;
    menu.append(&item_status)?;
    menu.append(&item_sep1)?;
    menu.append(&item_panel)?;
    menu.append(&item_sep2)?;
    menu.append(&item_quit)?;

    let icon_fastcopy = make_icon(WIN11_BLUE.0, WIN11_BLUE.1, WIN11_BLUE.2);
    let icon_native = make_icon(NEUTRAL_GRAY.0, NEUTRAL_GRAY.1, NEUTRAL_GRAY.2);

    let initial_mode = query_engine_mode().unwrap_or(EngineMode::FastCopy);
    let (initial_icon, initial_tooltip) = match initial_mode {
        EngineMode::FastCopy => (icon_fastcopy.clone(), "FluentCopy - FastCopy 引擎"),
        EngineMode::WindowsNative => (icon_native.clone(), "FluentCopy - Windows 原生"),
    };

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(initial_tooltip)
        .with_icon(initial_icon)
        .build()?;

    update_menu_state(&item_fastcopy, &item_native, &item_status, initial_mode);

    log::info!("Tray icon created, initial mode: {:?}", initial_mode);

    let item_fastcopy_id = item_fastcopy.id().clone();
    let item_native_id = item_native.id().clone();
    let item_panel_id = item_panel.id().clone();
    let item_quit_id = item_quit.id().clone();

    let icon_fastcopy = std::rc::Rc::new(icon_fastcopy);
    let icon_native = std::rc::Rc::new(icon_native);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        if let Event::NewEvents(StartCause::Init) = &event {
            log::debug!("Event loop initialized");
        }

        while let Ok(menu_event) = MenuEvent::receiver().try_recv() {
            let id = menu_event.id();
            if id == &item_fastcopy_id {
                log::info!("Menu: switch to FastCopy");
                if let Some(mode) = set_engine_mode(EngineMode::FastCopy) {
                    let _ = tray.set_icon(Some(icon_fastcopy.as_ref().clone()));
                    let _ = tray.set_tooltip(Some("FluentCopy - FastCopy 引擎"));
                    update_menu_state(&item_fastcopy, &item_native, &item_status, mode);
                }
            } else if id == &item_native_id {
                log::info!("Menu: switch to Native");
                if let Some(mode) = set_engine_mode(EngineMode::WindowsNative) {
                    let _ = tray.set_icon(Some(icon_native.as_ref().clone()));
                    let _ = tray.set_tooltip(Some("FluentCopy - Windows 原生"));
                    update_menu_state(&item_fastcopy, &item_native, &item_status, mode);
                }
            } else if id == &item_panel_id {
                log::info!("Menu: open control panel");
                spawn_panel();
            } else if id == &item_quit_id {
                log::info!("Menu: quit");
                *control_flow = ControlFlow::Exit;
            }
        }
    });
}

/// 生成 32x32 圆角方块图标（纯 RGBA）
fn make_icon(r: u8, g: u8, b: u8) -> Icon {
    let width = 32u32;
    let height = 32u32;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);

    let corner_radius = 6.0f32;
    let half_w = width as f32 / 2.0;
    let half_h = height as f32 / 2.0;

    for y in 0..height {
        for x in 0..width {
            let xf = x as f32 + 0.5;
            let yf = y as f32 + 0.5;

            let dx = (xf - half_w).abs();
            let dy = (yf - half_h).abs();
            let max_dx = half_w - corner_radius;
            let max_dy = half_h - corner_radius;

            let alpha = if dx <= max_dx || dy <= max_dy {
                255u8
            } else {
                let corner_dx = dx - max_dx;
                let corner_dy = dy - max_dy;
                let corner_dist = (corner_dx.powi(2) + corner_dy.powi(2)).sqrt();
                if corner_dist <= corner_radius {
                    255u8
                } else {
                    0u8
                }
            };

            rgba.push(r);
            rgba.push(g);
            rgba.push(b);
            rgba.push(alpha);
        }
    }

    Icon::from_rgba(rgba, width, height).unwrap_or_else(|_| {
        let fallback = [r, g, b, 255];
        Icon::from_rgba(fallback.repeat((width * height) as usize), width, height)
            .expect("fallback icon must succeed")
    })
}

/// 更新菜单项状态
fn update_menu_state(
    item_fastcopy: &MenuItem,
    item_native: &MenuItem,
    item_status: &MenuItem,
    mode: EngineMode,
) {
    match mode {
        EngineMode::FastCopy => {
            item_fastcopy.set_text("✓ 切换到 FastCopy 引擎");
            item_native.set_text("切换到 Windows 原生复制");
            item_status.set_text("状态：FastCopy 引擎（高速）");
        }
        EngineMode::WindowsNative => {
            item_fastcopy.set_text("切换到 FastCopy 引擎");
            item_native.set_text("✓ 切换到 Windows 原生复制");
            item_status.set_text("状态：Windows 原生复制");
        }
    }
}

/// 查询当前引擎模式
fn query_engine_mode() -> Option<EngineMode> {
    match send_ipc_request(&IpcRequest::GetEngineMode) {
        Ok(IpcResponse::EngineMode { mode }) => {
            log::debug!("IPC GetEngineMode: {}", mode);
            parse_engine_mode(&mode)
        }
        Ok(other) => {
            log::warn!("Unexpected IPC response: {:?}", other);
            None
        }
        Err(e) => {
            log::warn!(
                "IPC GetEngineMode failed: {}, falling back to config file",
                e
            );
            fluent_core::config::Config::load()
                .ok()
                .map(|c| c.engine_mode)
        }
    }
}

/// 设置引擎模式（带安全 fallback）
///
/// 策略：
/// 1. 优先用 SetEngineMode 直接设置（原子操作）
/// 2. 失败时先 GetEngineMode 查当前模式，如果与目标不同才用 ToggleEngine
///    （避免盲目 toggle 导致状态反向）
fn set_engine_mode(mode: EngineMode) -> Option<EngineMode> {
    let mode_str = match mode {
        EngineMode::FastCopy => "fastcopy",
        EngineMode::WindowsNative => "native",
    };

    // 1. 直接 SetEngineMode
    let req = IpcRequest::SetEngineMode {
        mode: mode_str.to_string(),
    };
    match send_ipc_request(&req) {
        Ok(IpcResponse::Ok) => {
            log::info!("Engine set to {:?} via SetEngineMode", mode);
            return Some(mode);
        }
        Ok(IpcResponse::EngineMode { mode: returned }) => {
            // 部分实现可能直接返回新状态
            log::info!("SetEngineMode returned mode: {}", returned);
            return parse_engine_mode(&returned);
        }
        Ok(other) => {
            log::warn!("Unexpected SetEngineMode response: {:?}", other);
        }
        Err(e) => {
            log::warn!(
                "IPC SetEngineMode failed: {}, trying safe ToggleEngine fallback",
                e
            );
        }
    }

    // 2. 安全 fallback：先查当前模式，仅在不同时 toggle
    match send_ipc_request(&IpcRequest::GetEngineMode) {
        Ok(IpcResponse::EngineMode { mode: current }) => {
            let current_mode = parse_engine_mode(&current);
            if current_mode == Some(mode) {
                log::info!("Engine already in {:?} mode (no toggle needed)", mode);
                return Some(mode);
            }
            // 当前模式与目标不同，toggle 是安全的
            match send_ipc_request(&IpcRequest::ToggleEngine) {
                Ok(IpcResponse::EngineMode { mode: returned }) => {
                    log::info!("ToggleEngine returned: {}", returned);
                    parse_engine_mode(&returned)
                }
                Ok(other) => {
                    log::warn!("Unexpected ToggleEngine response: {:?}", other);
                    None
                }
                Err(e2) => {
                    log::warn!("ToggleEngine also failed: {}", e2);
                    None
                }
            }
        }
        Ok(other) => {
            log::warn!("GetEngineMode returned unexpected: {:?}", other);
            None
        }
        Err(e2) => {
            log::warn!("GetEngineMode failed: {}, cannot safely toggle", e2);
            None
        }
    }
}

fn parse_engine_mode(s: &str) -> Option<EngineMode> {
    match s.to_lowercase().as_str() {
        "fastcopy" => Some(EngineMode::FastCopy),
        "windowsnative" | "windows_native" | "native" => Some(EngineMode::WindowsNative),
        _ => None,
    }
}

/// 启动控制面板（fluent-app.exe）
fn spawn_panel() {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let panel_exe = exe_dir.join("fluent-app.exe");
    if panel_exe.exists() {
        match std::process::Command::new(&panel_exe).spawn() {
            Ok(_) => log::info!("Control panel spawned: {}", panel_exe.display()),
            Err(e) => log::warn!("Failed to spawn panel: {}", e),
        }
    } else {
        log::warn!("fluent-app.exe not found at {}", panel_exe.display());
    }
}

/// 发送 IPC 请求到 daemon
fn send_ipc_request(req: &IpcRequest) -> Result<IpcResponse> {
    let pipe_name = ipc::PIPE_NAME;
    let handle = open_pipe(pipe_name, PIPE_CONNECT_TIMEOUT_MS)?;

    let msg = IpcMessage {
        id: rand_id(),
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: IpcMessagePayload::Request(req.clone()),
    };

    let json = serde_json::to_vec(&msg).context("encode request failed")?;
    let mut buf = Vec::with_capacity(4 + json.len());
    buf.extend_from_slice(&(json.len() as u32).to_be_bytes());
    buf.extend_from_slice(&json);

    let mut written = 0u32;
    let write_ok = unsafe { WriteFile(handle, Some(&buf), Some(&mut written), None) };
    if write_ok.is_err() {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(anyhow!("WriteFile failed"));
    }

    let mut len_buf = [0u8; 4];
    let mut bytes_read = 0u32;
    let read_ok = unsafe { ReadFile(handle, Some(&mut len_buf), Some(&mut bytes_read), None) };
    if read_ok.is_err() || bytes_read != 4 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(anyhow!(
            "ReadFile length failed (read {} bytes)",
            bytes_read
        ));
    }

    let resp_len = u32::from_be_bytes(len_buf) as usize;
    if resp_len > 1024 * 1024 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(anyhow!("response too large: {} bytes", resp_len));
    }

    let mut resp_buf = vec![0u8; resp_len];
    let mut bytes_read = 0u32;
    let read_ok = unsafe { ReadFile(handle, Some(&mut resp_buf), Some(&mut bytes_read), None) };
    if read_ok.is_err() || bytes_read as usize != resp_len {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(anyhow!(
            "ReadFile body failed (read {}/{})",
            bytes_read,
            resp_len
        ));
    }

    unsafe {
        let _ = CloseHandle(handle);
    }

    let resp_msg: IpcMessage =
        serde_json::from_slice(&resp_buf).context("decode response failed")?;
    match resp_msg.payload {
        IpcMessagePayload::Response(r) => Ok(r),
        IpcMessagePayload::Request(_) => Err(anyhow!("expected response, got request")),
    }
}

/// 打开命名管道客户端句柄（带超时）
fn open_pipe(pipe_name: &str, timeout_ms: u32) -> Result<HANDLE> {
    let name_w: Vec<u16> = std::ffi::OsStr::new(pipe_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let start = std::time::Instant::now();
    let desired_access = FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0;

    loop {
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name_w.as_ptr()),
                desired_access,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
                None,
            )
        };

        match handle {
            Ok(h) if h != INVALID_HANDLE_VALUE => return Ok(h),
            Ok(h) => unsafe {
                let _ = CloseHandle(h);
            },
            Err(_) => {}
        }

        let err = unsafe { windows::Win32::Foundation::GetLastError() };
        if start.elapsed().as_millis() as u32 > timeout_ms {
            return Err(anyhow!(
                "pipe connect timeout ({} ms): last error {}",
                timeout_ms,
                err.0
            ));
        }

        if err == windows::Win32::Foundation::ERROR_PIPE_BUSY {
            unsafe {
                let _ = windows::Win32::System::Pipes::WaitNamedPipeW(
                    PCWSTR(name_w.as_ptr()),
                    timeout_ms,
                );
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 生成简单 ID
fn rand_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let c = COUNTER.fetch_add(1, Ordering::SeqCst);
    (ts << 16) | (c & 0xFFFF)
}
