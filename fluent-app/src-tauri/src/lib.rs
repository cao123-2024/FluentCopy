use std::ffi::OsString;
mod rehearsal;
mod panel_transfer;
mod runtime_activation;
mod runtime_log;
mod updates;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluent_core::config::{
    Config, ConflictPolicy, EngineMode, GlassMaterialMode, PerformanceProfile,
    ProgressCompletionPolicy, ThemeMode,
};
use fluent_core::explorer_paste::ExplorerPasteBroker;
use fluent_core::fastcopy::{DiskMode, FastCopy, SpeedMode};
use fluent_core::ipc;
use fluent_core::journal::{
    ExecutionInfo, HistoryDirection, HistoryRow, OperationJournal, RecoveryItem,
    RetentionPeriod, UndoPlan,
};
use fluent_core::recycle_bin::{RecycleBinItem, RecycleBinManager, RecycleBinMutation};
use fluent_core::service::{
    start_confirmed_undo_task, AppConflictDecision, AppConflictRequest, ConflictDecisionRegistry,
    LocalService,
};
use fluent_core::shell_hook::{ExplorerShellHookManager, ShutdownCoordinator};
use fluent_core::startup;
use fluent_core::storage::{disk_activity_percent, disk_usage, DiskUsage};
use fluent_core::tasks::{
    CopyPreference, CopyRouting, CopyTask, CopyTaskStatus, RoutingScope, TaskRegistry,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::Serialize;
use tauri::menu::MenuBuilder;
use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
use tauri::window::{Color, Effect, EffectsBuilder};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0,
    WPARAM,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateMutexExW, GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDRETRY, MB_ICONWARNING, MB_RETRYCANCEL, MB_SETFOREGROUND, SW_SHOWNORMAL,
    WM_ENDSESSION, WM_QUERYENDSESSION,
};

const DEVELOPER_NAME: &str = "cao12";
const DEVELOPER_EMAIL: &str = "cao123_2024@qq.com";
const ENABLE_LEGACY_KEYBOARD_PASTE_BROKER: bool = false;
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const SHUTDOWN_WINDOW_SUBCLASS_ID: usize = 0x4643_5344;

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// Store the opaque HANDLE value as an integer so Tauri can keep the guard in its
// Send + Sync managed state. The handle is only closed once during AppState drop.
struct NativeInstanceGuard(usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingInstanceDisposition {
    ActivateExisting,
    WaitForPreviousVersion,
}

impl Drop for NativeInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut std::ffi::c_void));
        }
    }
}

/// Tauri 2.11's Windows backend explicitly does not surface
/// `WM_QUERYENDSESSION` as `RunEvent::ExitRequested`. Attach a tiny native
/// subclass to the existing panel window so the core shutdown gate closes at
/// the earliest system message as well. The callback closes an atomic gate and
/// revokes authorization; it never waits for a loader/worker or creates a process.
struct ShutdownWindowMessageHook {
    hwnd: isize,
    _coordinator: Arc<ShutdownCoordinator>,
}

impl Drop for ShutdownWindowMessageHook {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveWindowSubclass(
                HWND(self.hwnd as _),
                Some(shutdown_window_subclass_proc),
                SHUTDOWN_WINDOW_SUBCLASS_ID,
            );
        }
    }
}

unsafe extern "system" fn shutdown_window_subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    reference_data: usize,
) -> LRESULT {
    if message == WM_ENDSESSION && wparam.0 == 0 && reference_data != 0 {
        let coordinator = &*(reference_data as *const ShutdownCoordinator);
        coordinator.cancel_pending_shutdown();
    } else if session_message_starts_shutdown(message, wparam.0) && reference_data != 0 {
        // `reference_data` is borrowed from AppState's Arc and is valid until
        // this subclass is removed by ShutdownWindowMessageHook::drop.
        let coordinator = &*(reference_data as *const ShutdownCoordinator);
        coordinator.begin_shutdown();
        log::info!(
            target: "fluentcopy.shutdown",
            "event=windows_session_message message={message} action=shutdown_gate_closed"
        );
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

fn session_message_starts_shutdown(message: u32, wparam: usize) -> bool {
    message == WM_QUERYENDSESSION || (message == WM_ENDSESSION && wparam != 0)
}

fn install_shutdown_window_message_hook(
    window: &WebviewWindow,
    coordinator: Arc<ShutdownCoordinator>,
) -> Result<ShutdownWindowMessageHook, String> {
    let handle = window
        .window_handle()
        .map_err(|error| format!("读取 FluentCopy 主窗口句柄失败：{error}"))?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err("当前窗口不是 Win32 窗口，未安装 Windows 关机会话钩子".to_string());
    };
    let hwnd = HWND(handle.hwnd.get() as _);
    let installed = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(shutdown_window_subclass_proc),
            SHUTDOWN_WINDOW_SUBCLASS_ID,
            Arc::as_ptr(&coordinator) as usize,
        )
    };
    if !installed.as_bool() {
        return Err("安装 Windows 关机会话钩子失败".to_string());
    }
    Ok(ShutdownWindowMessageHook {
        hwnd: hwnd.0 as isize,
        _coordinator: coordinator,
    })
}

fn acquire_native_instance_guard() -> Result<NativeInstanceGuard, String> {
    let security = fluent_core::ipc_security::LogonIpcSecurity::new(
        fluent_core::ipc_security::MUTEX_CLIENT_ACCESS,
    )
    .map_err(|error| error.to_string())?;
    let attributes = security.attributes();
    let name = format!(
        "Local\\FluentCopyNativeRuntime-{}",
        ipc::current_session_id()
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect::<Vec<_>>();
    let handle = unsafe {
        CreateMutexExW(
            Some(&attributes),
            PCWSTR(name.as_ptr()),
            1,
            fluent_core::ipc_security::MUTEX_CLIENT_ACCESS,
        )
    }
    .map_err(|error| format!("create native runtime guard: {error}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err("secondary_instance".to_string());
    }
    Ok(NativeInstanceGuard(handle.0 as usize))
}

fn wait_for_existing_activation(
    background_launch: bool,
) -> Result<Option<NativeInstanceGuard>, String> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if runtime_activation::signal_existing(false, background_launch) {
            return Ok(None);
        }

        // The original process may have exited before it could publish its
        // activation event. Continue startup only after acquiring its guard.
        match acquire_native_instance_guard() {
            Ok(guard) => return Ok(Some(guard)),
            Err(error) if error == "secondary_instance" => {}
            Err(error) => return Err(error),
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("FluentCopy 正在启动或退出，请稍后再打开。".to_string());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(60)));
    }
}

fn normalized_executable_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn classify_existing_instance(
    current_executable: &Path,
    existing_executable: Option<&Path>,
) -> ExistingInstanceDisposition {
    match existing_executable {
        Some(existing)
            if normalized_executable_path(existing)
                != normalized_executable_path(current_executable) =>
        {
            ExistingInstanceDisposition::WaitForPreviousVersion
        }
        Some(_) => ExistingInstanceDisposition::ActivateExisting,
        // If Windows does not let the new process inspect the existing image path
        // (for example an elevated old build), it is unsafe to assume it is the
        // same binary and silently hand activation to it.
        None => ExistingInstanceDisposition::WaitForPreviousVersion,
    }
}

fn replacement_parent_pid(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Option<u32>, String> {
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument != "--replace-instance" {
            continue;
        }
        let value = arguments
            .next()
            .ok_or_else(|| "--replace-instance 缺少父进程 PID".to_string())?;
        let pid = value
            .to_string_lossy()
            .parse::<u32>()
            .map_err(|_| "--replace-instance 的父进程 PID 无效".to_string())?;
        if pid == 0 || pid == std::process::id() {
            return Err("--replace-instance 的父进程 PID 不安全".to_string());
        }
        return Ok(Some(pid));
    }
    Ok(None)
}

fn secondary_instance_requests_shutdown(arguments: &[String]) -> bool {
    arguments
        .iter()
        .any(|argument| argument == "--shutdown-existing")
}

fn handle_secondary_instance(
    app: &tauri::AppHandle,
    arguments: Vec<String>,
    _working_directory: String,
) {
    if secondary_instance_requests_shutdown(&arguments) {
        log::info!(
            target: "fluentcopy.shutdown",
            "event=secondary_shutdown_requested action=graceful_exit"
        );
        app.exit(0);
    } else {
        show_control_panel(app);
    }
}

fn wait_for_replaced_instance(process_id: u32) -> Result<(), String> {
    let process = match unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process_id,
        )
    } {
        Ok(process) => process,
        // The old process can finish before the elevated replacement reaches this point.
        Err(_) => return Ok(()),
    };
    let result = unsafe { WaitForSingleObject(process, 30_000) };
    unsafe {
        let _ = CloseHandle(process);
    }
    if result == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(format!(
            "等待旧 FluentCopy 进程 {process_id} 安全退出超时；没有启动第二套 Explorer 桥接"
        ))
    }
}

fn current_process_is_elevated() -> Result<bool, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|error| format!("读取当前权限令牌失败：{error}"))?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result
        .map(|_| elevation.TokenIsElevated != 0)
        .map_err(|error| format!("读取当前管理员状态失败：{error}"))
}

fn process_image_path(process_id: u32) -> Option<PathBuf> {
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    unsafe {
        let _ = CloseHandle(process);
    }
    result.ok()?;
    buffer.truncate(length as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&buffer)))
}

fn existing_fluentcopy_executable() -> Option<PathBuf> {
    let current_process = std::process::id();
    let current_session = ipc::current_session_id();
    let current_name = std::env::current_exe()
        .ok()?
        .file_name()?
        .to_string_lossy()
        .into_owned();
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = None;
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            if entry.th32ProcessID != current_process {
                let name = String::from_utf16_lossy(
                    &entry
                        .szExeFile
                        .iter()
                        .take_while(|value| **value != 0)
                        .copied()
                        .collect::<Vec<_>>(),
                );
                let mut session_id = u32::MAX;
                let same_session =
                    unsafe { ProcessIdToSessionId(entry.th32ProcessID, &mut session_id).is_ok() }
                        && session_id == current_session;
                if same_session && name.eq_ignore_ascii_case(&current_name) {
                    found = process_image_path(entry.th32ProcessID);
                    if found.is_some() {
                        break;
                    }
                }
            }
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    found
}

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn prompt_previous_version(existing: Option<&Path>) -> bool {
    let path = existing
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "另一个目录中的 FluentCopy".to_string());
    let text = wide(format!(
        "检测到旧版或另一份 FluentCopy 正在后台运行：\n\n{path}\n\n请先从系统托盘选择‘退出并交还 Windows’，确认旧版结束后再点击‘重试’。FluentCopy 不会同时启动两套 Explorer 桥接。"
    ));
    let title = wide(format!(
        "FluentCopy {} · 版本占用",
        env!("CARGO_PKG_VERSION")
    ));
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_RETRYCANCEL | MB_ICONWARNING | MB_SETFOREGROUND,
        ) == IDRETRY
    }
}

pub struct AppState {
    _native_instance_guard: NativeInstanceGuard,
    runtime_activation: Mutex<Option<runtime_activation::RuntimeActivation>>,
    shutdown: Arc<ShutdownCoordinator>,
    config: Arc<RwLock<Config>>,
    service: Mutex<Option<LocalService>>,
    service_start_error: Option<String>,
    tasks: TaskRegistry,
    journal: Option<OperationJournal>,
    conflict_decisions: ConflictDecisionRegistry,
    recycle_bin: Arc<RecycleBinManager>,
    _explorer_paste: Option<ExplorerPasteBroker>,
    explorer_shell_hook: Mutex<Option<ExplorerShellHookManager>>,
    shutdown_window_message_hook: Mutex<Option<ShutdownWindowMessageHook>>,
    startup_settings: Mutex<()>,
    undo_history_settings: Mutex<()>,
    config_restore_pending_restart: AtomicBool,
    startup_warning: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartupSettings {
    autostart: bool,
    start_minimized: bool,
}

impl StartupSettings {
    fn from_config(config: &Config) -> Self {
        Self {
            autostart: config.autostart,
            start_minimized: config.start_minimized,
        }
    }

    fn apply(self, config: &mut Config) {
        config.autostart = self.autostart;
        config.start_minimized = self.start_minimized;
    }
}

#[derive(Clone, Serialize)]
struct ConfigResponse {
    app_enabled: bool,
    engine_mode: String,
    performance_profile: String,
    conflict_policy: String,
    intercept_copy_enabled: bool,
    intercept_move_enabled: bool,
    explorer_paste_enabled: bool,
    explorer_shell_hook_enabled: bool,
    destination_preflight_enabled: bool,
    shell_refresh_enabled: bool,
    exact_progress_enabled: bool,
    autostart: bool,
    start_minimized: bool,
    close_to_tray: bool,
    show_progress_window: bool,
    progress_completion_policy: String,
    progress_window_min_bytes: u64,
    progress_window_grace_ms: u16,
    progress_completion_delay_seconds: u16,
    show_speed_graph: bool,
    show_eta: bool,
    show_speed_delta: bool,
    show_file_rate: bool,
    show_current_item: bool,
    remember_progress_details: bool,
    cancel_confirmation: bool,
    safe_undo_enabled: bool,
    undo_retention_days: u16,
    undo_history_limit: u32,
    progress_graph_window_seconds: u16,
    theme_mode: String,
    accent_color: String,
    glass_material: String,
    glass_frost_percent: u8,
    glass_opacity_percent: u8,
    transfer_appearance: fluent_core::config::WindowAppearance,
    jelly_stretch_percent: u8,
    liquid_glass_experimental: bool,
    jelly_interactions_enabled: bool,
    jelly_elasticity_percent: u8,
    fastcopy_options: FastCopyOptionsResponse,
    path_rules: PathRulesResponse,
}

#[derive(Clone, Serialize)]
struct FastCopyOptionsResponse {
    bufsize: u32,
    verify: bool,
    disk_mode: &'static str,
    speed_mode: &'static str,
    low_io: bool,
    acl: bool,
    stream: bool,
    reparse: bool,
}

#[derive(Clone, Serialize)]
struct PathRulesResponse {
    blacklist: Vec<String>,
    whitelist: Vec<String>,
    small_file_threshold: u64,
}

#[derive(Clone, Serialize)]
struct RuntimeStatus {
    running_version: &'static str,
    running_build_id: &'static str,
    running_executable: Option<String>,
    process_elevated: bool,
    process_elevation_error: Option<String>,
    service_ready: bool,
    service_error: Option<String>,
    app_enabled: bool,
    engine_mode: String,
    fastcopy_available: bool,
    fastcopy_path: Option<String>,
    fastcopy_configured_path: Option<String>,
    fastcopy_error: Option<String>,
    explorer_paste_ready: bool,
    explorer_shell_hook_ready: bool,
    explorer_bridge_coverage: Option<ExplorerBridgeCoverage>,
    explorer_bridge_stop_confirmed: bool,
    explorer_shell_hook_error: Option<String>,
    explorer_pause_message: Option<&'static str>,
    startup_warning: Option<String>,
    config_restore_pending_restart: bool,
    autostart_blocked_by_windows: bool,
    active_tasks: usize,
    #[serde(flatten)]
    controls: RuntimeControlStatus,
    detail: String,
}

#[derive(Clone, Copy, Serialize)]
struct ExplorerBridgeCoverage {
    ready: usize,
    total: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RuntimeControlStatus {
    autostart_enabled: bool,
    start_minimized: bool,
    explorer_shell_hook_enabled: bool,
    copy_interception_enabled: bool,
    move_interception_enabled: bool,
    paste_interception_enabled: bool,
    fail_open_to_windows: bool,
}

#[derive(Clone, Serialize)]
struct AppInfo {
    product_name: &'static str,
    version: &'static str,
    developer: &'static str,
    email: &'static str,
    update_channel: &'static str,
    changelog: Vec<ReleaseNote>,
}

#[derive(Clone, Serialize)]
struct ReleaseNote {
    version: &'static str,
    date: &'static str,
    title: &'static str,
    changes: Vec<&'static str>,
}

fn runtime_control_status(config: &Config, fail_open_to_windows: bool) -> RuntimeControlStatus {
    RuntimeControlStatus {
        autostart_enabled: config.autostart,
        start_minimized: config.start_minimized,
        explorer_shell_hook_enabled: config.explorer_shell_hook_enabled,
        copy_interception_enabled: config.intercept_copy_enabled,
        move_interception_enabled: config.intercept_move_enabled,
        paste_interception_enabled: config.explorer_paste_enabled,
        fail_open_to_windows,
    }
}

fn appearance_change_events() -> &'static [&'static str] {
    &["appearance-changed", "config-changed"]
}

fn performance_profile_change_events() -> &'static [&'static str] {
    &["progress-behavior-changed", "config-changed"]
}

fn startup_change_events() -> &'static [&'static str] {
    &["startup-settings-changed", "config-changed"]
}

fn emit_settings_events(app: &tauri::AppHandle, events: &[&str]) {
    for event in events {
        if let Err(error) = app.emit(event, ()) {
            log::warn!("Settings were saved but runtime event {event} failed: {error}");
        }
    }
}

async fn run_blocking_command<T, E, F>(label: &'static str, operation: F) -> Result<T, String>
where
    T: Send + 'static,
    E: ToString + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| format!("{label}后台任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

fn hidden_child_creation_flags() -> u32 {
    CREATE_NO_WINDOW_FLAG
}

#[tauri::command]
async fn get_config(state: tauri::State<'_, AppState>) -> Result<ConfigResponse, String> {
    let config = state.config.read().map_err(|error| error.to_string())?;
    Ok(config_to_response(&config))
}

fn fastcopy_status(configured: Option<&Path>) -> (bool, Option<String>, Option<String>) {
    match FastCopy::resolve_background(configured).and_then(|engine| engine.background_command_path()) {
        Ok(command) => (true, Some(command.display().to_string()), None),
        Err(_) if configured.is_some() => (
            false,
            None,
            Some("指定位置的 FastCopy 不可用，可恢复自动查找。内置传输仍可使用。".into()),
        ),
        Err(_) => (false, None, None),
    }
}

#[tauri::command]
async fn reset_fastcopy_path(
    window: WebviewWindow,
    state: tauri::State<'_, AppState>,
    expected: String,
) -> Result<(), String> {
    if window.label() != "panel" || state.startup_warning.is_some()
        || state.config_restore_pending_restart.load(Ordering::Acquire) {
        return Err("请先恢复设置并重新启动 FluentCopy。".into());
    }
    update_config_checked(&state.config, |config| {
        if !config.fastcopy_exe.as_ref().is_some_and(|p| p.to_string_lossy() == expected) {
            return Err("指定路径已发生变化，请重新检测后确认。".into());
        }
        config.fastcopy_exe = None;
        Ok(())
    })
}

fn local_service_status(state: &AppState) -> (bool, Option<String>) {
    match state.service.lock() {
        Ok(service) => match service.as_ref() {
            Some(service) => (service.is_ready(), service.last_error()),
            None => (false, state.service_start_error.clone()),
        },
        Err(error) => (false, Some(format!("本地服务状态锁异常：{error}"))),
    }
}

fn service_failure_notice(error: &str) -> String {
    format!(
        "本地服务不可用，新操作由 Windows 处理。{error}\n请先从托盘退出，另存 %APPDATA%\\FluentCopy\\operations.jsonl（如存在），不要删除或改写原件。再查看同目录下的 logs\\runtime-{}.log。",
        std::process::id()
    )
}

#[tauri::command]
async fn get_runtime_status(state: tauri::State<'_, AppState>) -> Result<RuntimeStatus, String> {
    let (process_elevated, process_elevation_error) = match current_process_is_elevated() {
        Ok(elevated) => (elevated, None),
        Err(error) => (false, Some(error)),
    };
    let running_executable = std::env::current_exe()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let config = state.config.read().map_err(|error| error.to_string())?.clone();
    let (fastcopy_available, fastcopy_path, fastcopy_error) =
        fastcopy_status(config.fastcopy_exe.as_deref());
    let (service_ready, service_error) = local_service_status(&state);
    let service_error = service_error.as_deref().map(service_failure_notice);
    let (
        explorer_shell_hook_ready,
        explorer_bridge_coverage,
        explorer_bridge_stop_confirmed,
        explorer_shell_hook_error,
        explorer_pause_message,
    ) = match state.explorer_shell_hook.lock() {
        Ok(hook) => match hook.as_ref() {
            Some(manager) => {
                let (ready, total) = manager.process_coverage();
                (
                    manager.is_ready(),
                    Some(ExplorerBridgeCoverage { ready, total }),
                    manager.is_stop_confirmed(),
                    manager.last_error(),
                    manager.pause_reason().map(|reason| reason.message()),
                )
            }
            None => (false, None, false, None, None),
        },
        Err(error) => (
            false,
            None,
            false,
            Some(format!("Explorer 桥接状态锁异常：{error}")),
            None,
        ),
    };
    let explorer_paste_ready = explorer_shell_hook_ready;
    let any_bridge_ready = explorer_bridge_coverage
        .map(|coverage| coverage.ready > 0)
        .unwrap_or(explorer_shell_hook_ready);
    let active_tasks = state.tasks.active_count();

    let capture_requested = config.app_enabled
        && config.engine_mode != EngineMode::WindowsNative
        && config.explorer_shell_hook_enabled;
    // This flag describes full fallback. Partial or pending coverage is exposed separately.
    let fail_open_to_windows = if capture_requested {
        !service_ready
            || explorer_bridge_coverage.is_some_and(|coverage| coverage.total > 0 && coverage.ready == 0)
    } else {
        explorer_bridge_stop_confirmed && !any_bridge_ready
    };
    let config_restore_pending_restart =
        state.config_restore_pending_restart.load(Ordering::Acquire);
    let detail = if config_restore_pending_restart {
        "上次设置已恢复。请从托盘退出并重新打开 FluentCopy，当前接管仍暂停。".to_string()
    } else if let Some(error) = &service_error {
        error.clone()
    } else if let Some(warning) = &state.startup_warning {
        format!("配置读取失败，已为安全起见暂停接管：{warning}")
    } else if !capture_requested && !explorer_bridge_stop_confirmed {
        "正在确认所有 Explorer 实例已停止接管".to_string()
    } else if !config.app_enabled {
        "后台服务仍在运行，所有文件操作已交还 Windows".to_string()
    } else if !service_ready {
        "本地服务正在初始化".to_string()
    } else if config.engine_mode == EngineMode::WindowsNative {
        "Windows 原生引擎已启用，Explorer 文件操作由 Windows 处理".to_string()
    } else if !config.explorer_shell_hook_enabled {
        "Explorer 桥接已按设置关闭，文件操作由 Windows 原生处理".to_string()
    } else if let Some(message) = explorer_pause_message {
        message.to_string()
    } else if let Some(coverage) = explorer_bridge_coverage
        .filter(|coverage| coverage.ready > 0 && coverage.ready < coverage.total)
    {
        format!("Explorer 桥接部分就绪（{}/{}）", coverage.ready, coverage.total)
    } else if !explorer_shell_hook_ready {
        "内置传输可用，正在接入 Explorer".to_string()
    } else if !fastcopy_available {
        "内置传输与 Explorer 接管均已就绪".to_string()
    } else {
        "后台服务、复制引擎与 Explorer 接管均已就绪".to_string()
    };

    Ok(RuntimeStatus {
        running_version: env!("CARGO_PKG_VERSION"),
        running_build_id: fluent_core::ipc::hook_build_id(),
        running_executable,
        process_elevated,
        process_elevation_error,
        service_ready,
        service_error,
        app_enabled: config.app_enabled,
        engine_mode: engine_mode_name(config.engine_mode).to_string(),
        fastcopy_available,
        fastcopy_path,
        fastcopy_configured_path: config.fastcopy_exe.as_ref().map(|p| p.display().to_string()),
        fastcopy_error,
        explorer_paste_ready,
        explorer_shell_hook_ready,
        explorer_bridge_coverage,
        explorer_bridge_stop_confirmed,
        explorer_shell_hook_error,
        explorer_pause_message,
        startup_warning: state.startup_warning.clone(),
        config_restore_pending_restart,
        autostart_blocked_by_windows: config.autostart && startup::windows_startup_is_disabled(),
        active_tasks,
        controls: runtime_control_status(&config, fail_open_to_windows),
        detail,
    })
}

#[tauri::command]
async fn restore_previous_config(window: WebviewWindow) -> Result<(), String> {
    if window.label() != "panel" {
        return Err("请在控制面板恢复设置".into());
    }
    run_blocking_command("恢复上次设置", move || {
        let state = window.state::<AppState>();
        if state.startup_warning.is_none() {
            return Err("当前设置已正常载入".to_string());
        }
        // Keep the paused in-memory configuration until the next startup.
        // The backup may enable Explorer capture or Windows login startup.
        let _guard = state.config.write().map_err(|error| error.to_string())?;
        if state.config_restore_pending_restart.load(Ordering::Acquire) {
            return Ok(());
        }
        Config::restore_previous_after_load_failure().map_err(|error| error.to_string())?;
        state
            .config_restore_pending_restart
            .store(true, Ordering::Release);
        Ok(())
    })
    .await
}

#[tauri::command]
async fn restart_as_administrator(app: tauri::AppHandle) -> Result<(), String> {
    if current_process_is_elevated()? {
        show_control_panel(&app);
        return Ok(());
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let operation = wide("runas");
    let executable_wide = wide(executable.as_os_str());
    let parameters = wide(format!("--replace-instance {}", std::process::id()));
    let launched = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(operation.as_ptr()),
            PCWSTR(executable_wide.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if launched.0 as isize <= 32 {
        return Err(format!(
            "管理员授权未完成（ShellExecute 状态 {}）；当前普通权限实例继续运行",
            launched.0 as isize
        ));
    }

    // The elevated child waits on this exact PID before acquiring the native guard.
    // This lets normal shutdown revoke Explorer capture before replacement.
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn set_master_enabled(
    enabled: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    update_bridge_config(&state.config, |config| {
        config.app_enabled = enabled;
        Ok(())
    })
}

#[tauri::command]
async fn set_operation_enabled(
    operation: String,
    enabled: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if !matches!(operation.as_str(), "copy" | "move" | "paste") {
        return Err(format!("unknown operation switch: {operation}"));
    }
    update_config(&state.config, |config| match operation.as_str() {
        "copy" => config.intercept_copy_enabled = enabled,
        "move" => config.intercept_move_enabled = enabled,
        "paste" => config.explorer_paste_enabled = enabled,
        _ => unreachable!("operation was validated above"),
    })
}

#[tauri::command]
async fn set_mechanism_enabled(
    mechanism: String,
    enabled: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    update_bridge_config(&state.config, |config| {
        apply_mechanism_switch(config, &mechanism, enabled)
    })
}

#[tauri::command]
async fn set_engine_mode(mode: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mode = parse_engine_mode(&mode).ok_or_else(|| format!("unknown engine mode: {mode}"))?;
    update_bridge_config(&state.config, |config| {
        config.apply_engine_selection(mode);
        Ok(())
    })
}

#[tauri::command]
async fn apply_performance_profile(
    profile: String,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let profile = parse_performance_profile(&profile)
        .ok_or_else(|| format!("unknown performance profile: {profile}"))?;
    update_bridge_config(&state.config, |config| {
        config.apply_performance_profile(profile);
        Ok(())
    })?;
    emit_settings_events(&app, performance_profile_change_events());
    Ok(())
}

#[tauri::command]
async fn set_conflict_policy(
    policy: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let policy = parse_conflict_policy(&policy)
        .ok_or_else(|| format!("unknown conflict policy: {policy}"))?;
    update_config(&state.config, |config| config.conflict_policy = policy)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn save_progress_display_settings(
    show_speed_graph: Option<bool>,
    show_eta: Option<bool>,
    show_speed_delta: Option<bool>,
    show_file_rate: Option<bool>,
    show_current_item: Option<bool>,
    remember_progress_details: Option<bool>,
    cancel_confirmation: Option<bool>,
    safe_undo_enabled: Option<bool>,
    progress_graph_window_seconds: Option<u16>,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    if progress_graph_window_seconds.is_some_and(|seconds| !(10..=300).contains(&seconds)) {
        return Err("速度曲线时间范围必须在 10 到 300 秒之间".to_string());
    }
    update_config(&state.config, |config| {
        config.show_speed_graph = show_speed_graph.unwrap_or(config.show_speed_graph);
        config.show_eta = show_eta.unwrap_or(config.show_eta);
        config.show_speed_delta = show_speed_delta.unwrap_or(config.show_speed_delta);
        config.show_file_rate = show_file_rate.unwrap_or(config.show_file_rate);
        config.show_current_item = show_current_item.unwrap_or(config.show_current_item);
        config.remember_progress_details =
            remember_progress_details.unwrap_or(config.remember_progress_details);
        config.cancel_confirmation = cancel_confirmation.unwrap_or(config.cancel_confirmation);
        config.safe_undo_enabled = safe_undo_enabled.unwrap_or(config.safe_undo_enabled);
        config.progress_graph_window_seconds =
            progress_graph_window_seconds.unwrap_or(config.progress_graph_window_seconds);
    })?;
    // The setting is a command/UI permission gate, not a journal transition.
    // Replaying a cloned journal snapshot into task cards here could overwrite
    // a newer undo/restore state or advertise an old record without a fingerprint.
    emit_settings_events(&app, &["progress-behavior-changed"]);
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn save_fastcopy_options(
    bufsize: Option<u32>,
    verify: Option<bool>,
    disk_mode: Option<String>,
    speed_mode: Option<String>,
    low_io: Option<bool>,
    acl: Option<bool>,
    stream: Option<bool>,
    reparse: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if bufsize.is_some_and(|size| size > 4096) {
        return Err("缓冲区大小必须在 0 到 4096 MB 之间".to_string());
    }
    let disk_mode = disk_mode
        .as_deref()
        .map(|mode| {
            parse_disk_mode(mode).ok_or_else(|| format!("unknown FastCopy disk mode: {mode}"))
        })
        .transpose()?;
    let speed_mode = speed_mode
        .as_deref()
        .map(|mode| {
            parse_speed_mode(mode).ok_or_else(|| format!("unknown FastCopy speed mode: {mode}"))
        })
        .transpose()?;
    update_config(&state.config, |config| {
        let options = &mut config.fastcopy_options;
        options.bufsize = bufsize.unwrap_or(options.bufsize);
        options.verify = verify.unwrap_or(options.verify);
        options.estimate = false;
        options.disk_mode = disk_mode.unwrap_or(options.disk_mode);
        options.speed_mode = speed_mode.unwrap_or(options.speed_mode);
        options.low_io = low_io.unwrap_or(options.low_io);
        options.acl = acl.unwrap_or(options.acl);
        options.stream = stream.unwrap_or(options.stream);
        options.reparse = reparse.unwrap_or(options.reparse);
    })
}

#[tauri::command]
// Tauri exposes these as stable, independently named frontend command arguments. Packing them
// into a Rust-only DTO would be an API change without reducing the user-facing setting surface.
#[allow(clippy::too_many_arguments)]
async fn save_behavior_settings(
    close_to_tray: Option<bool>,
    show_progress_window: Option<bool>,
    progress_completion_policy: Option<String>,
    progress_window_min_bytes: Option<u64>,
    progress_window_grace_ms: Option<u16>,
    progress_completion_delay_seconds: Option<u16>,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let completion_policy = progress_completion_policy
        .as_deref()
        .map(|policy| {
            parse_progress_completion_policy(policy)
                .ok_or_else(|| format!("unknown progress completion policy: {policy}"))
        })
        .transpose()?;
    if progress_completion_delay_seconds.is_some_and(|seconds| !(1..=300).contains(&seconds)) {
        return Err("进度浮窗延时关闭必须在 1 到 300 秒之间".to_string());
    }
    if progress_window_min_bytes.is_some_and(|bytes| bytes > 1_099_511_627_776) {
        return Err("快速任务浮窗门槛不能超过 1 TB".to_string());
    }
    if progress_window_grace_ms.is_some_and(|ms| ms > 2_000) {
        return Err("快速任务浮窗等待不能超过 2000 毫秒".to_string());
    }
    update_config(&state.config, |config| {
        config.close_to_tray = close_to_tray.unwrap_or(config.close_to_tray);
        config.show_progress_window = show_progress_window.unwrap_or(config.show_progress_window);
        config.progress_completion_policy =
            completion_policy.unwrap_or(config.progress_completion_policy);
        config.progress_window_min_bytes =
            progress_window_min_bytes.unwrap_or(config.progress_window_min_bytes);
        config.progress_window_grace_ms =
            progress_window_grace_ms.unwrap_or(config.progress_window_grace_ms);
        config.progress_completion_delay_seconds =
            progress_completion_delay_seconds.unwrap_or(config.progress_completion_delay_seconds);
    })?;
    emit_settings_events(&app, performance_profile_change_events());
    Ok(())
}

#[tauri::command]
async fn set_autostart_enabled(
    enabled: bool,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    commit_startup_config(
        &state.startup_settings,
        &state.config,
        &executable,
        |config| config.autostart = enabled,
    )?;
    emit_settings_events(&app, startup_change_events());
    Ok(())
}

#[tauri::command]
async fn save_startup_settings(
    autostart: Option<bool>,
    start_minimized: Option<bool>,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    commit_startup_config(
        &state.startup_settings,
        &state.config,
        &executable,
        |config| {
            StartupSettings {
                autostart: autostart.unwrap_or(config.autostart),
                start_minimized: start_minimized.unwrap_or(config.start_minimized),
            }
            .apply(config);
        },
    )?;
    emit_settings_events(&app, startup_change_events());
    Ok(())
}

#[tauri::command]
// Tauri exposes this as a stable flat named-argument RPC. Keeping the two new
// motion fields beside the existing appearance fields avoids a breaking nested
// payload migration for already-built control panels.
#[allow(clippy::too_many_arguments)]
async fn save_appearance(
    theme_mode: String,
    accent_color: String,
    glass_material: String,
    glass_frost_percent: u8,
    liquid_glass_experimental: bool,
    jelly_interactions_enabled: bool,
    jelly_elasticity_percent: u8,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let theme =
        parse_theme_mode(&theme_mode).ok_or_else(|| format!("unknown theme mode: {theme_mode}"))?;
    let material = parse_glass_material_mode(&glass_material)
        .ok_or_else(|| format!("unknown glass material: {glass_material}"))?;
    if !is_hex_color(&accent_color) {
        return Err("主题颜色必须使用 #RRGGBB 格式".to_string());
    }
    if glass_frost_percent > 100 {
        return Err("磨砂强度必须在 0 到 100 之间".to_string());
    }
    if jelly_elasticity_percent > 100 {
        return Err("果冻弹性强度必须在 0 到 100 之间".to_string());
    }
    update_config(&state.config, |config| {
        config.theme_mode = theme;
        config.separate_transfer_appearance();
        config.accent_color = accent_color.to_ascii_uppercase();
        config.glass_material = material;
        config.glass_frost_percent = glass_frost_percent;
        config.liquid_glass_experimental = liquid_glass_experimental;
        config.jelly_interactions_enabled = jelly_interactions_enabled;
        config.jelly_elasticity_percent = jelly_elasticity_percent;
    })?;
    for window in app.webview_windows().into_values() {
        apply_configured_native_glass_effect(&app, &window);
    }
    emit_settings_events(&app, appearance_change_events());
    Ok(())
}

#[tauri::command]
async fn save_visual_preferences(
    panel_opacity_percent: u8,
    transfer_appearance: fluent_core::config::WindowAppearance,
    jelly_stretch_percent: u8,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    if [
        panel_opacity_percent,
        transfer_appearance.frost_percent,
        transfer_appearance.opacity_percent,
        jelly_stretch_percent,
    ]
    .iter()
    .any(|v| *v > 100)
    {
        return Err("外观百分比必须在 0 到 100 之间".into());
    }
    update_config(&state.config, |config| {
        config.glass_opacity_percent = panel_opacity_percent;
        config.transfer_appearance = Some(transfer_appearance);
        config.jelly_stretch_percent = jelly_stretch_percent;
    })?;
    for window in app.webview_windows().into_values() {
        apply_configured_native_glass_effect(&app, &window);
    }
    emit_settings_events(&app, appearance_change_events());
    Ok(())
}

#[tauri::command]
async fn add_blacklist(path: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("路径不能为空".to_string());
    }
    let normalized = path.replace('/', "\\");
    if !Path::new(&normalized).is_absolute() {
        return Err("请输入完整的 Windows 绝对路径，例如 C:\\Downloads".to_string());
    }
    let normalized_key = normalized_rule_key(&normalized);
    update_config(&state.config, |config| {
        if !config
            .path_rules
            .blacklist
            .iter()
            .any(|item| normalized_rule_key(item) == normalized_key)
        {
            config.path_rules.blacklist.push(normalized);
        }
    })
}

#[tauri::command]
async fn remove_blacklist(path: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    update_config(&state.config, |config| {
        config
            .path_rules
            .blacklist
            .retain(|item| !item.eq_ignore_ascii_case(&path));
    })
}

#[tauri::command]
async fn get_copy_routing(state: tauri::State<'_, AppState>) -> Result<CopyRouting, String> {
    Ok(state.tasks.copy_routing())
}

#[tauri::command]
async fn set_copy_routing(
    scope: RoutingScope,
    preference: Option<CopyPreference>,
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<CopyRouting, String> {
    let routing = state
        .tasks
        .set_copy_routing(scope, preference)
        .map_err(|error| error.to_string())?;
    let _ = app.emit_to("panel", "copy-routing-changed", routing);
    Ok(routing)
}

#[tauri::command]
async fn set_task_copy_choice(
    task_id: u64,
    preference: CopyPreference,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state
        .tasks
        .set_task_copy_choice(task_id, preference)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_tasks(state: tauri::State<'_, AppState>) -> Result<Vec<CopyTask>, String> {
    Ok(state.tasks.snapshot())
}

#[tauri::command]
async fn get_latest_task(state: tauri::State<'_, AppState>) -> Result<Option<CopyTask>, String> {
    Ok(state.tasks.latest())
}

#[tauri::command]
async fn cancel_task(id: u64, state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.tasks.cancel(id).map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_conflict_requests(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<AppConflictRequest>, String> {
    Ok(state.conflict_decisions.list())
}

#[tauri::command]
async fn resolve_conflict_request(
    id: u64,
    decision: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let decision = parse_app_conflict_decision(&decision)
        .ok_or_else(|| format!("unknown app conflict decision: {decision}"))?;
    state.conflict_decisions.resolve(id, decision)
}

#[tauri::command]
async fn list_operation_history(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<HistoryRow>, String> {
    let journal = state
        .journal
        .as_ref()
        .cloned()
        .ok_or_else(|| "撤销日志不可用；新任务将安全交还 Windows".to_string())?;
    // Snapshotting and resolving all move chains can be expensive for a large
    // journal. Keep the async command executor free for cancellation and status.
    tauri::async_runtime::spawn_blocking(move || journal.history_rows())
        .await
        .map_err(|error| format!("读取历史记录失败：{error}"))
}

fn require_safe_undo_enabled(config: &Arc<RwLock<Config>>) -> Result<(), String> {
    match config.read() {
        Ok(config) if config.safe_undo_enabled => Ok(()),
        Ok(_) => Err("安全撤销已在设置中关闭；恢复中心仍会保留崩溃诊断所需的最小记录".to_string()),
        Err(error) => Err(format!("读取安全撤销设置失败：{error}")),
    }
}

#[tauri::command]
async fn preview_undo(
    record_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<UndoPlan, String> {
    require_safe_undo_enabled(&state.config)?;
    let journal = state
        .journal
        .as_ref()
        .cloned()
        .ok_or_else(|| "撤销日志不可用".to_string())?;
    run_blocking_command("生成撤销预览", move || journal.plan_undo(record_id)).await
}

#[tauri::command]
async fn undo_operation(
    record_id: u64,
    expected_plan: UndoPlan,
    state: tauri::State<'_, AppState>,
) -> Result<u64, String> {
    require_safe_undo_enabled(&state.config)?;
    let journal = state
        .journal
        .as_ref()
        .cloned()
        .ok_or_else(|| "撤销日志不可用".to_string())?;
    let tasks = state.tasks.clone();
    run_blocking_command("启动撤销", move || {
        start_confirmed_undo_task(journal, tasks, record_id, &expected_plan)
    })
    .await
}

#[tauri::command]
async fn list_recovery_items(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecoveryItem>, String> {
    state
        .journal
        .as_ref()
        .map(OperationJournal::recovery_items)
        .ok_or_else(|| "恢复日志不可用；新的 Explorer 操作会交还 Windows".to_string())
}

fn retention_period_from_days(days: u16) -> Option<RetentionPeriod> {
    match days {
        0 => Some(RetentionPeriod::Forever),
        1 => Some(RetentionPeriod::OneDay),
        7 => Some(RetentionPeriod::SevenDays),
        30 => Some(RetentionPeriod::ThirtyDays),
        90 => Some(RetentionPeriod::NinetyDays),
        _ => None,
    }
}

fn undo_history_retention_rule(days: u16, limit: u32) -> Option<(RetentionPeriod, usize)> {
    let retention = retention_period_from_days(days)?;
    (10..=10_000)
        .contains(&limit)
        .then_some((retention, limit as usize))
}

#[tauri::command]
async fn save_undo_history_settings(
    retention_days: Option<u16>,
    history_limit: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    if retention_days.is_none() && history_limit.is_none() {
        return Err("请提供至少一项撤销记录保留规则".to_string());
    }
    if retention_days.is_some_and(|days| retention_period_from_days(days).is_none()) {
        return Err("撤销记录保留时间只能选择 1、7、30、90 天或永久".to_string());
    }
    if history_limit.is_some_and(|limit| !(10..=10_000).contains(&limit)) {
        return Err("撤销记录上限必须在 10 到 10000 项之间".to_string());
    }
    // A second request must not commit a new limit while an older rule is pruning.
    let _transaction = state
        .undo_history_settings
        .lock()
        .map_err(|error| format!("撤销保留规则事务锁异常：{error}"))?;
    let (saved_days, saved_limit) = update_config_checked(&state.config, |config| {
        config.undo_retention_days = retention_days.unwrap_or(config.undo_retention_days);
        config.undo_history_limit = history_limit.unwrap_or(config.undo_history_limit);
        Ok((config.undo_retention_days, config.undo_history_limit))
    })?;
    let Some((retention, limit)) = undo_history_retention_rule(saved_days, saved_limit) else {
        return Ok(Some("现有保留规则中还有无效值，本次未执行清理".to_string()));
    };
    let Some(journal) = state.journal.as_ref() else {
        log::warn!("event=undo_history_cleanup_skipped reason=journal_unavailable");
        return Ok(Some("撤销日志未就绪，本次未执行清理".to_string()));
    };
    let cleanup_warning = journal
        .prune_terminal_records_with_limit(retention, current_time_ms(), limit)
        .err()
        .map(|error| {
            log::warn!("event=undo_history_cleanup_failed error={error}");
            "撤销记录清理失败，可稍后重试".to_string()
        });
    if cleanup_warning.is_none() {
        journal.schedule_compaction();
    }
    Ok(cleanup_warning)
}

#[tauri::command]
async fn list_recycle_bin_items(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecycleBinItem>, String> {
    let manager = Arc::clone(&state.recycle_bin);
    tauri::async_runtime::spawn_blocking(move || manager.list_items())
        .await
        .map_err(|error| format!("回收站枚举任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn restore_recycle_bin_items(
    tokens: Vec<String>,
    state: tauri::State<'_, AppState>,
) -> Result<RecycleBinMutation, String> {
    let manager = Arc::clone(&state.recycle_bin);
    let admission = state.tasks.try_admit_work().map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _admission = admission;
        manager.restore(&tokens)
    })
        .await
        .map_err(|error| format!("回收站恢复任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn permanently_delete_recycle_bin_items(
    tokens: Vec<String>,
    confirmed: bool,
    state: tauri::State<'_, AppState>,
) -> Result<RecycleBinMutation, String> {
    let manager = Arc::clone(&state.recycle_bin);
    let admission = state.tasks.try_admit_work().map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _admission = admission;
        manager.permanently_delete(&tokens, confirmed)
    })
        .await
        .map_err(|error| format!("回收站永久删除任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn empty_recycle_bin(
    confirmed: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let manager = Arc::clone(&state.recycle_bin);
    let admission = state.tasks.try_admit_work().map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _admission = admission;
        manager.empty(confirmed)
    })
        .await
        .map_err(|error| format!("清空回收站任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

fn task_destination_for_open(tasks: &[CopyTask], id: u64) -> Result<String, String> {
    let task = tasks
        .iter()
        .find(|task| task.id == id)
        .ok_or_else(|| format!("找不到任务 {id}"))?;
    if task.status != CopyTaskStatus::Completed {
        return Err("任务尚未完成，暂时不能打开目标位置".to_string());
    }
    if task.skipped_count > 0 && task.skipped_count == task.source_count {
        return Err("已跳过全部项目，本次没有写入目标".to_string());
    }
    Ok(task.destination.clone())
}

#[tauri::command]
async fn open_task_destination(id: u64, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let destination = task_destination_for_open(&state.tasks.snapshot(), id)?;
    if !Path::new(&destination).is_dir() {
        return Err(format!("目标目录已不存在：{destination}"));
    }
    std::process::Command::new("explorer.exe")
        .arg(&destination)
        .creation_flags(hidden_child_creation_flags())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Explorer 无法打开目标目录：{error}"))
}

#[tauri::command]
async fn get_disk_usage() -> Result<Vec<DiskUsage>, String> {
    tauri::async_runtime::spawn_blocking(disk_usage)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_disk_activity() -> Result<Option<f32>, String> {
    run_blocking_command("读取磁盘活动率", disk_activity_percent).await
}

#[tauri::command]
async fn open_progress_window(app: tauri::AppHandle) -> Result<(), String> {
    show_progress_window(&app, true)
}

#[tauri::command]
async fn hide_completed_progress(task_id: u64, window: WebviewWindow) -> Result<bool, String> {
    hide_current_progress(Some(task_id), true, window).await
}

#[tauri::command]
async fn hide_progress_for_task(
    task_id: Option<u64>,
    window: WebviewWindow,
) -> Result<bool, String> {
    hide_current_progress(task_id, false, window).await
}

async fn hide_current_progress(
    task_id: Option<u64>,
    automatic: bool,
    window: WebviewWindow,
) -> Result<bool, String> {
    if window.label() != "progress" {
        return Err("只能从传输浮窗执行此操作".to_string());
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    let progress = window.clone();
    window
        .run_on_main_thread(move || {
            // Recheck on the window thread, where hide and newer show requests are ordered.
            let state = progress.state::<AppState>();
            let latest = state.tasks.latest();
            let same_task = latest.as_ref().map(|task| task.id) == task_id;
            let can_hide = !automatic
                || (latest.as_ref().is_some_and(|task| {
                    task.status == CopyTaskStatus::Completed && task.skipped_count == 0
                }) && state.config.read().is_ok_and(|config| {
                    config.progress_completion_policy != ProgressCompletionPolicy::KeepVisible
                }));
            let result = if same_task && can_hide {
                progress
                    .hide()
                    .map(|_| {
                        if let Some(task) = latest.filter(|task| {
                            task.skipped_count > 0 && task.status == CopyTaskStatus::Completed
                        }) {
                            state.tasks.acknowledge_skipped_result(task.id);
                        }
                        true
                    })
                    .map_err(|error| error.to_string())
            } else {
                Ok(false)
            };
            let _ = send.send(result);
        })
        .map_err(|error| error.to_string())?;
    receive.await.map_err(|error| error.to_string())?
}

#[tauri::command]
async fn show_main_window(app: tauri::AppHandle) -> Result<(), String> {
    ensure_control_panel_visible(&app)
}

#[tauri::command]
async fn open_fastcopy_settings(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let configured_executable = state
        .config
        .read()
        .map_err(|error| error.to_string())?
        .fastcopy_exe
        .clone();
    let fastcopy = FastCopy::resolve_background(configured_executable.as_deref())
        .map_err(|_| "未检测到可用的 FastCopy，内置传输仍可使用。".to_string())?;
    let settings_path = fastcopy.exe_path().with_file_name("FastCopy.exe");
    FastCopy::with_exe_path(&settings_path)
        .map_err(|_| "该目录没有可用的 FastCopy.exe，无法打开扩展设置。".to_string())?;
    std::process::Command::new(settings_path)
        .arg("/no_exec")
        .creation_flags(hidden_child_creation_flags())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("打开 FastCopy 设置失败：{error}"))
}

#[tauri::command]
async fn get_app_info() -> Result<AppInfo, String> {
    Ok(AppInfo {
        product_name: "FluentCopy",
        version: env!("CARGO_PKG_VERSION"),
        developer: DEVELOPER_NAME,
        email: DEVELOPER_EMAIL,
        update_channel: "正式版",
        changelog: vec![
            ReleaseNote {
                version: "1.0.3",
                date: "2026-12-19",
                title: "独立传输和接管诊断",
                changes: vec![
                    "在概览中点击新建传输，或把文件和文件夹拖进控制面板。可以在 Explorer 桥接故障时继续复制或移动。",
                    "传输入口共享排队、进度和操作记录。新建传输遇到同名项目时先询问。",
                    "校验本机组件与构建编号，细分桥接启动异常。新增自动更新、检查后提醒和手动检查。",
                ],
            },
            ReleaseNote {
                version: "1.0.2",
                date: "2026-12-19",
                title: "新电脑直接传输与应用内更新",
                changes: vec![
                    "未安装 FastCopy 时使用内置传输。单独显示可选加速组件和资源管理器接管状态。",
                    "支持检查正式版、下载和校验安装包。传输或任务交接期间禁止应用内安装。",
                    "安装版支持原目录覆盖更新，便携版保留独立下载入口。",
                ],
            },
            ReleaseNote {
                version: "1.0.1",
                date: "2026-12-01",
                title: "传输详情与接管状态",
                changes: vec![
                    "区分文件和文件夹，显示当前文件类型。折叠详情时收起操作栏。",
                    "资源管理器重启时暂停接管，恢复后再继续等待中的任务。",
                ],
            },
            ReleaseNote {
                version: "1.0.0",
                date: "2026-11-29",
                title: "首个正式版",
                changes: vec!["支持同盘直移、紧凑传输浮窗、文件统计和两套主题。"],
            },
            ReleaseNote {
                version: "0.4.0-beta.9",
                date: "2026-09-01",
                title: "OriginOS 7 三档光学与定向弹性",
                changes: vec![
                    "三档材质按 OriginOS 7 公开语义调整为自然、真实和柔和；第三档基础透明度仍等于上一版最通透档",
                    "三档全部使用圆角距离场边缘折射；传输浮窗始终启用，控制面板可通过实验开关选择是否加入",
                    "果冻反馈根据真实按压位置和拖动方向改变形状，短点击保留可见回弹且整体位移严格限制在组件附近",
                    "果冻反馈只在交互和有限回弹期间请求动画帧，失焦、隐藏或系统减少动态效果时立即停止",
                    "材质实现参考 MIT ReGlass 与 Apache-2.0 AndroidLiquidGlass，不使用 OriginOS 7 保密测试代码",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.8",
                date: "2026-08-30",
                title: "Windows 关机安全退出",
                changes: vec![
                    "Windows 开始注销或关机时立即撤销 Explorer 桥接授权，并向已加载 hook 广播协作退出事件",
                    "关机期间禁止启动 fluent-injector.exe；协作卸载短暂超时后直接失败开放，不弹窗、不重试",
                    "ExitRequested、Exit 和 manager Drop 共享一次性清理协调，manager 等待上限为 750 ms",
                    "正常运行时的 injector 依赖检查与关机阶段的 loader 创建失败被明确分开诊断",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.7",
                date: "2026-08-26",
                title: "事务安全与三档玻璃材质",
                changes: vec![
                    "Explorer 交付所有权后，日志或界面状态异常不会再让文件操作消失；可恢复故障改走托管 Windows 文件事务",
                    "移动操作增加执行层独立保护，不会误用 FastCopy 暂存而危及唯一源文件",
                    "回收站批量操作拒绝全无效令牌，避免空选择误触发 Windows Shell",
                    "新增液态玻璃、液态轻磨砂和完整磨砂三档材质，以及可调磨砂强度",
                    "窗口只保留一个事件驱动光场和最多五个折射表面，修复鼠标移动触发全页面重扫的性能问题",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.5",
                date: "2026-08-23",
                title: "受保护目录保持接管",
                changes: vec![
                    "复制文件到 C 盘根目录等受保护本地位置时不再直接回放 Explorer 原生复制窗口",
                    "需要管理员权限的任务继续显示为 FluentCopy 任务，只在必要时显示 Windows UAC 安全确认",
                    "托管 Windows 文件 API 强制静默系统进度窗，授权取消或执行失败会留在 FluentCopy 中明确报告",
                    "Explorer 所有权握手从过紧的 8 ms 调整为严格共享的 20 ms 总上限，降低正常调度抖动造成的误回退",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.4",
                date: "2026-08-23",
                title: "可靠常驻与逐表面透明折射",
                changes: vec![
                    "新安装默认随 Windows 启动并最小化常驻，避免后台未运行时误以为 Explorer 接管失效",
                    "托盘退出明确提示会把文件操作交还 Windows；原有用户关闭自启的选择仍被保留",
                    "删除全窗口程序化渐变背景，根窗口保持透明，不再把磨砂背景冒充液态玻璃",
                    "每块玻璃表面使用边缘位移、RGB 色散和局部高光折射背后内容，并限制最多五块活跃表面",
                    "减少透明、高对比度及不支持 SVG backdrop 时自动退回清晰的原生半透明材质",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.3",
                date: "2026-08-22",
                title: "液态玻璃、稳定设置与完整撤销链",
                changes: vec![
                    "快速重复粘贴的目标预留纳入自动命名，不再因内部命名竞争回放 Explorer 冲突窗口",
                    "引擎选择、桥接偏好和设置回读保持同步，所有应用确认改为 FluentCopy 内嵌对话框",
                    "多段移动撤回后可从链中任意记录直接由链首恢复到链尾，跳过已消失的中间目录",
                    "回收站全选永久删除使用 Windows 聚合清空并在报告成功前重新枚举核验",
                    "快速任务浮窗门槛避免完成后闪现；保持显示模式始终立即展示并等待用户确认",
                    "控制面板、传输浮窗和实时外观预览升级为 ReGlass 光学 shader 与 Windows Mica 液态玻璃",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.2",
                date: "2026-08-22",
                title: "可核验的往返撤销与紧凑任务界面",
                changes: vec![
                    "撤销成功必须逐项通过真实磁盘后置核验，不再只相信 Windows Shell 的批次返回值",
                    "完成记录可在撤销与恢复传输之间反复切换，每次执行前确认目标并重新检查身份和同名冲突",
                    "任务与持久化历史默认简略显示，路径、引擎和诊断信息改为按需展开",
                    "完成态未知大小与速度统一显示未计算，停止并回滚按钮彻底禁用且不再保留点击动效",
                    "传输浮窗缩小并移除未知底部提示；关机退出先撤销 Explorer 桥接授权，再卸载运行时",
                ],
            },
            ReleaseNote {
                version: "0.4.0-beta.1",
                date: "2026-08-22",
                title: "首个公开测试版",
                changes: vec![
                    "传输浮窗在接管确认后立即显示，详细信息默认收起，完成后默认等待用户确认",
                    "新增实时速度曲线、百分比、速度环比、预计时间和完成窗口策略",
                    "新增持久化撤销链、A→B→C 直接回到 A、执行前 File ID 与内容指纹双重核验",
                    "新增逐项 Windows Shell 结果跟踪；同名自动改名、部分完成与取消不再盲猜目标路径",
                    "新增回收站管理、多选恢复，以及五档性能预设、极速模式和高级解释",
                    "Explorer 热路径采用限时非阻塞握手；异常时在接管前立即交还 Windows",
                ],
            },
            ReleaseNote {
                version: "0.3.3",
                date: "2026-08-20",
                title: "跨盘文件夹接管修复",
                changes: vec![
                    "修复普通用户把 G 盘文件夹复制到 C 盘根目录时被权限预检误判并回退 Explorer",
                    "目标权限按顶层源类型检查：文件夹只要求创建目录，文件仍保留 Windows 权限回退",
                    "预检只读取顶层元数据，不递归扫描文件夹内容",
                    "增加 C 盘根目录文件夹接管与直接文件安全回退的回归测试",
                ],
            },
            ReleaseNote {
                version: "0.3.2",
                date: "2026-08-20",
                title: "引擎状态同步与故障回退",
                changes: vec![
                    "统一控制面板引擎协议，修复 FastCopy/Windows 错误高亮与点击无响应",
                    "Windows 模式保留桥接偏好，重新选择 FastCopy 自动恢复 Explorer 桥接",
                    "切换期间最后一次选择生效，并显示所选引擎、实际执行与桥接状态",
                    "新增永久开启的 8ms Windows 故障回退说明和一键安全切换",
                    "重做引擎卡片、状态摘要、按钮反馈和动作专属提示文案",
                ],
            },
            ReleaseNote {
                version: "0.3.1",
                date: "2026-08-20",
                title: "Explorer 稳定性与交互修复",
                changes: vec![
                    "修复重注入、残留 DLL、异步 I/O 生命周期和在途卸载风险",
                    "命名管道改为固定并发池，并隔离会话、版本和单实例运行时",
                    "开关等待真实桥接状态，设置失败回读，浮窗完成策略可配置",
                    "FastCopy 启动移出 Explorer 热路径，失败自动降级 Windows 执行",
                    "原生模式确认卸载 Hook，目标冲突原子回退，并修复自动启动显示策略",
                    "新增设置搜索自动补全，删除实际无效的表面开关",
                    "修复 Explorer 常规进度注册导致复制误回退；移动改为后台安全语义以兼容 FastCopy 普通版",
                    "修复引擎配置值与运行状态值混用造成的错误高亮和开关结果判断",
                ],
            },
            ReleaseNote {
                version: "0.3.0",
                date: "2026-08-13",
                title: "Explorer 安全边界重构",
                changes: vec![
                    "8ms 硬超时、内核就绪事件和双阶段提交，失联立即原生回退",
                    "可靠自卸载、在途调用排空，并删除 200ms 旧兼容 Hook",
                    "默认无预扫描直传，新增磁盘策略、优先级与性能开销说明",
                    "重做传输浮窗，加入安全诊断、一键关闭桥接和真实写入统计",
                ],
            },
            ReleaseNote {
                version: "0.2.2",
                date: "2026-08-11",
                title: "Explorer 完整接管与实时监控",
                changes: vec![
                    "修复 Explorer 常用标志导致的错误原生回放",
                    "同名冲突由 FluentCopy 静默处理并保留原文件",
                    "升级时校验 DLL 版本并强制刷新 Explorer 注入",
                    "新增详细任务指标、实时磁盘活动率与容量占用",
                ],
            },
            ReleaseNote {
                version: "0.2.1",
                date: "2026-08-11",
                title: "窗口与传输可靠性修复",
                changes: vec![
                    "修复自绘标题栏拖动、最小化与关闭权限",
                    "彻底隐藏 FastCopy、where 与注入器控制台窗口",
                    "权限不足时交还 Windows，完成状态核对日志与真实目标文件",
                    "补充目标权限预检、Shell 桥接和 Explorer 刷新机制开关",
                ],
            },
            ReleaseNote {
                version: "0.2.0",
                date: "2026-08-11",
                title: "原生接管正式版",
                changes: vec![
                    "Explorer 拖拽、菜单、工具栏与 Ctrl+V 文件操作接管",
                    "复制、移动/剪切、粘贴三路独立开关",
                    "后台托盘、开机启动、主题颜色与独立任务中心",
                    "安装版与便携版统一运行体验",
                ],
            },
            ReleaseNote {
                version: "0.1.0",
                date: "2026-08-09",
                title: "首个原型",
                changes: vec!["FastCopy 引擎配置与基础控制面板"],
            },
        ],
    })
}

fn update_config(
    target: &Arc<RwLock<Config>>,
    update: impl FnOnce(&mut Config),
) -> Result<(), String> {
    update_config_checked(target, |config| {
        update(config);
        Ok(())
    })
}

fn commit_config_with_startup_side_effects_with<Rollback>(
    gate: &Mutex<()>,
    target: &Arc<RwLock<Config>>,
    update: impl FnOnce(&mut Config),
    apply_startup: impl FnOnce(StartupSettings) -> Result<Rollback, String>,
    save: impl FnOnce(&Config) -> Result<(), String>,
) -> Result<(), String>
where
    Rollback: FnOnce() -> Result<(), String>,
{
    let _transaction = gate
        .lock()
        .map_err(|error| format!("启动设置事务锁异常：{error}"))?;
    // Keep the config write lock for the complete two-resource transaction. Otherwise a
    // non-startup setting could be saved between the snapshot and commit and then be lost.
    let mut current = target.write().map_err(|error| error.to_string())?;
    let previous_startup = StartupSettings::from_config(&current);
    let mut candidate = current.clone();
    update(&mut candidate);
    let desired_startup = StartupSettings::from_config(&candidate);
    let external_change_required = desired_startup.autostart != previous_startup.autostart
        || (desired_startup.autostart
            && desired_startup.start_minimized != previous_startup.start_minimized);

    let rollback = external_change_required
        .then(|| apply_startup(desired_startup))
        .transpose()?;
    if let Err(save_error) = save(&candidate) {
        if let Some(rollback) = rollback {
            return match rollback() {
                Ok(()) => Err(save_error),
                Err(rollback_error) => Err(format!(
                    "{save_error}; restoring the Windows startup entry also failed: {rollback_error}"
                )),
            };
        }
        return Err(save_error);
    }

    *current = candidate;
    Ok(())
}

fn commit_startup_config(
    gate: &Mutex<()>,
    target: &Arc<RwLock<Config>>,
    executable: &Path,
    update: impl FnOnce(&mut Config),
) -> Result<(), String> {
    commit_config_with_startup_side_effects_with(
        gate,
        target,
        update,
        |settings| {
            let rollback = startup::apply_autostart_change(
                settings.autostart,
                executable,
                settings.start_minimized,
            )
            .map_err(|error| error.to_string())?;
            Ok(move || rollback.restore().map_err(|error| error.to_string()))
        },
        |candidate| candidate.save().map_err(|error| error.to_string()),
    )
}

fn update_config_checked<T>(
    target: &Arc<RwLock<Config>>,
    update: impl FnOnce(&mut Config) -> Result<T, String>,
) -> Result<T, String> {
    update_config_checked_with(target, update, |candidate| {
        candidate.save().map_err(|error| error.to_string())
    })
}

fn update_bridge_config<T>(
    target: &Arc<RwLock<Config>>,
    update: impl FnOnce(&mut Config) -> Result<T, String>,
) -> Result<T, String> {
    update_config_checked_with(target, update, |candidate| {
        candidate.save().map_err(|error| error.to_string())?;
        if !candidate.app_enabled
            || !candidate.explorer_shell_hook_enabled
            || candidate.engine_mode != EngineMode::FastCopy
        {
            ExplorerShellHookManager::revoke_capture_authorization();
        }
        Ok(())
    })
}

fn update_config_checked_with<T>(
    target: &Arc<RwLock<Config>>,
    update: impl FnOnce(&mut Config) -> Result<T, String>,
    save: impl FnOnce(&Config) -> Result<(), String>,
) -> Result<T, String> {
    let mut current = target.write().map_err(|error| error.to_string())?;
    let mut candidate = current.clone();
    let result = update(&mut candidate)?;
    save(&candidate)?;
    *current = candidate;
    Ok(result)
}

fn apply_mechanism_switch(
    config: &mut Config,
    mechanism: &str,
    enabled: bool,
) -> Result<(), String> {
    match mechanism {
        "shell_hook" => config.explorer_shell_hook_enabled = enabled,
        "destination_preflight" => config.destination_preflight_enabled = enabled,
        "shell_refresh" => config.shell_refresh_enabled = enabled,
        "exact_progress" => config.exact_progress_enabled = enabled,
        _ => {
            return Err(format!(
                "unknown Windows compatibility mechanism: {mechanism}"
            ))
        }
    }
    Ok(())
}

fn config_to_response(config: &Config) -> ConfigResponse {
    ConfigResponse {
        app_enabled: config.app_enabled,
        engine_mode: engine_mode_name(config.engine_mode).to_string(),
        performance_profile: performance_profile_name(config.performance_profile).to_string(),
        conflict_policy: conflict_policy_name(config.conflict_policy).to_string(),
        intercept_copy_enabled: config.intercept_copy_enabled,
        intercept_move_enabled: config.intercept_move_enabled,
        explorer_paste_enabled: config.explorer_paste_enabled,
        explorer_shell_hook_enabled: config.explorer_shell_hook_enabled,
        destination_preflight_enabled: config.destination_preflight_enabled,
        shell_refresh_enabled: config.shell_refresh_enabled,
        exact_progress_enabled: config.exact_progress_enabled,
        autostart: config.autostart,
        start_minimized: config.start_minimized,
        close_to_tray: config.close_to_tray,
        show_progress_window: config.show_progress_window,
        progress_completion_policy: progress_completion_policy_name(
            config.progress_completion_policy,
        )
        .to_string(),
        progress_window_min_bytes: config.progress_window_min_bytes,
        progress_window_grace_ms: config.progress_window_grace_ms,
        progress_completion_delay_seconds: config.progress_completion_delay_seconds,
        show_speed_graph: config.show_speed_graph,
        show_eta: config.show_eta,
        show_speed_delta: config.show_speed_delta,
        show_file_rate: config.show_file_rate,
        show_current_item: config.show_current_item,
        remember_progress_details: config.remember_progress_details,
        cancel_confirmation: config.cancel_confirmation,
        safe_undo_enabled: config.safe_undo_enabled,
        undo_retention_days: config.undo_retention_days,
        undo_history_limit: config.undo_history_limit,
        progress_graph_window_seconds: config.progress_graph_window_seconds,
        theme_mode: theme_mode_name(config.theme_mode).to_string(),
        accent_color: config.accent_color.clone(),
        glass_material: glass_material_mode_name(config.glass_material).to_string(),
        glass_frost_percent: config.glass_frost_percent,
        glass_opacity_percent: config.glass_opacity_percent,
        transfer_appearance: config.transfer_window_appearance(),
        jelly_stretch_percent: config.jelly_stretch_percent,
        liquid_glass_experimental: config.liquid_glass_experimental,
        jelly_interactions_enabled: config.jelly_interactions_enabled,
        jelly_elasticity_percent: config.jelly_elasticity_percent,
        fastcopy_options: FastCopyOptionsResponse {
            bufsize: config.fastcopy_options.bufsize,
            verify: config.fastcopy_options.verify,
            disk_mode: disk_mode_name(config.fastcopy_options.disk_mode),
            speed_mode: speed_mode_name(config.fastcopy_options.speed_mode),
            low_io: config.fastcopy_options.low_io,
            acl: config.fastcopy_options.acl,
            stream: config.fastcopy_options.stream,
            reparse: config.fastcopy_options.reparse,
        },
        path_rules: PathRulesResponse {
            blacklist: config.path_rules.blacklist.clone(),
            whitelist: config.path_rules.whitelist.clone(),
            small_file_threshold: config.path_rules.small_file_threshold,
        },
    }
}

fn engine_mode_name(mode: EngineMode) -> &'static str {
    match mode {
        EngineMode::FastCopy => "fastcopy",
        EngineMode::WindowsNative => "native",
    }
}

fn parse_engine_mode(mode: &str) -> Option<EngineMode> {
    match mode.to_ascii_lowercase().as_str() {
        "fastcopy" => Some(EngineMode::FastCopy),
        "native" | "windows_native" | "windowsnative" => Some(EngineMode::WindowsNative),
        _ => None,
    }
}

fn performance_profile_name(profile: PerformanceProfile) -> &'static str {
    match profile {
        PerformanceProfile::MaximumSpeed => "maximum_speed",
        PerformanceProfile::SpeedPriority => "speed_priority",
        PerformanceProfile::Balanced => "balanced",
        PerformanceProfile::Responsiveness => "responsiveness",
        PerformanceProfile::Integrity => "integrity",
    }
}

fn parse_performance_profile(profile: &str) -> Option<PerformanceProfile> {
    match profile {
        "maximum_speed" => Some(PerformanceProfile::MaximumSpeed),
        "speed_priority" => Some(PerformanceProfile::SpeedPriority),
        "balanced" => Some(PerformanceProfile::Balanced),
        "responsiveness" => Some(PerformanceProfile::Responsiveness),
        "integrity" => Some(PerformanceProfile::Integrity),
        _ => None,
    }
}

fn conflict_policy_name(policy: ConflictPolicy) -> &'static str {
    match policy {
        ConflictPolicy::Auto => "auto",
        ConflictPolicy::KeepBoth => "keep_both",
        ConflictPolicy::AskApp => "ask_app",
        ConflictPolicy::Replace => "replace",
        ConflictPolicy::Skip => "skip",
    }
}

fn parse_conflict_policy(policy: &str) -> Option<ConflictPolicy> {
    match policy {
        "auto" => Some(ConflictPolicy::Auto),
        "keep_both" => Some(ConflictPolicy::KeepBoth),
        "ask_app" | "ask_windows" => Some(ConflictPolicy::AskApp),
        "replace" => Some(ConflictPolicy::Replace),
        "skip" => Some(ConflictPolicy::Skip),
        _ => None,
    }
}

fn parse_app_conflict_decision(decision: &str) -> Option<AppConflictDecision> {
    match decision {
        "auto" => Some(AppConflictDecision::Auto),
        "keep_both" => Some(AppConflictDecision::KeepBoth),
        "replace" => Some(AppConflictDecision::Replace),
        "skip" => Some(AppConflictDecision::Skip),
        _ => None,
    }
}

fn disk_mode_name(mode: DiskMode) -> &'static str {
    match mode {
        DiskMode::Auto => "auto",
        DiskMode::Same => "same",
        DiskMode::Different => "different",
    }
}

fn parse_disk_mode(mode: &str) -> Option<DiskMode> {
    match mode {
        "auto" => Some(DiskMode::Auto),
        "same" => Some(DiskMode::Same),
        "different" => Some(DiskMode::Different),
        _ => None,
    }
}

fn speed_mode_name(mode: SpeedMode) -> &'static str {
    match mode {
        SpeedMode::Full => "full",
        SpeedMode::AutoSlow => "autoslow",
    }
}

fn parse_speed_mode(mode: &str) -> Option<SpeedMode> {
    match mode {
        "full" => Some(SpeedMode::Full),
        "autoslow" => Some(SpeedMode::AutoSlow),
        _ => None,
    }
}

fn theme_mode_name(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::System => "system",
        ThemeMode::Light => "light",
        ThemeMode::Dark => "dark",
    }
}

fn parse_theme_mode(mode: &str) -> Option<ThemeMode> {
    match mode.to_ascii_lowercase().as_str() {
        "system" => Some(ThemeMode::System),
        "light" => Some(ThemeMode::Light),
        "dark" => Some(ThemeMode::Dark),
        _ => None,
    }
}

fn glass_material_mode_name(mode: GlassMaterialMode) -> &'static str {
    match mode {
        GlassMaterialMode::Liquid => "liquid",
        GlassMaterialMode::LiquidFrosted => "liquid_frosted",
        GlassMaterialMode::Frosted => "frosted",
    }
}

fn parse_glass_material_mode(mode: &str) -> Option<GlassMaterialMode> {
    match mode.to_ascii_lowercase().as_str() {
        "liquid" => Some(GlassMaterialMode::Liquid),
        "liquid_frosted" => Some(GlassMaterialMode::LiquidFrosted),
        "frosted" => Some(GlassMaterialMode::Frosted),
        _ => None,
    }
}

fn effective_glass_settings(
    material: GlassMaterialMode,
    frost_percent: u8,
    _liquid_glass_experimental: bool,
) -> (GlassMaterialMode, u8) {
    // The experimental switch now controls whether the control panel joins the
    // transfer window's edge-refraction path. It must never overwrite the user's
    // selected material or make the three material cards appear non-functional.
    (material, frost_percent)
}

fn progress_completion_policy_name(policy: ProgressCompletionPolicy) -> &'static str {
    match policy {
        ProgressCompletionPolicy::Immediate => "immediate",
        ProgressCompletionPolicy::Delayed => "delayed",
        ProgressCompletionPolicy::KeepVisible => "keep_visible",
    }
}

fn parse_progress_completion_policy(policy: &str) -> Option<ProgressCompletionPolicy> {
    match policy.to_ascii_lowercase().as_str() {
        "immediate" => Some(ProgressCompletionPolicy::Immediate),
        "delayed" => Some(ProgressCompletionPolicy::Delayed),
        "keep_visible" => Some(ProgressCompletionPolicy::KeepVisible),
        _ => None,
    }
}

fn is_hex_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..]
            .chars()
            .all(|character| character.is_ascii_hexdigit())
}

fn normalized_rule_key(value: &str) -> String {
    value
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn native_glass_tint(material: GlassMaterialMode, frost_percent: u8, dark: bool) -> Color {
    let frost = u16::from(frost_percent.min(100));
    let alpha = match material {
        GlassMaterialMode::Liquid => 0,
        GlassMaterialMode::LiquidFrosted => frost / 10,
        GlassMaterialMode::Frosted => frost * 24 / 100,
    }
    .min(56) as u8;
    if dark {
        Color(10, 18, 30, alpha)
    } else {
        Color(247, 250, 255, alpha)
    }
}

fn native_glass_effect(material: GlassMaterialMode, frost_percent: u8) -> Option<Effect> {
    if material != GlassMaterialMode::Frosted || frost_percent == 0 {
        None
    } else {
        // The legacy ACCENT_ENABLE_BLURBEHIND path renders an opaque black
        // plane on the acceptance host. Keep both clear presets genuinely
        // transparent and apply their small readability veil in CSS only.
        // Explicit frosted mode uses the supported Windows system backdrop;
        // its blur radius is OS-controlled, not a fake CSS desktop blur.
        Some(Effect::Acrylic)
    }
}

fn apply_native_glass_effect(
    window: &WebviewWindow,
    material: GlassMaterialMode,
    frost_percent: u8,
    theme: ThemeMode,
) {
    // A zero CSS blur cannot undo DWM Acrylic. Explicitly remove the native
    // backdrop for clear mode, including a transition from a frosted mode.
    // SVG can refract WebView content, not sample other applications' pixels.
    let dark = match theme {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => window
            .theme()
            .is_ok_and(|resolved| resolved == tauri::Theme::Dark),
    };
    let effects = native_glass_effect(material, frost_percent).map(|effect| {
        EffectsBuilder::new()
            .effect(effect)
            .color(native_glass_tint(material, frost_percent, dark))
            .build()
    });
    if let Err(error) = window.set_effects(effects) {
        log::warn!(
            "event=native_glass_update_failed window={} error={error:?}",
            window.label()
        );
    }
}

fn apply_configured_native_glass_effect(app: &tauri::AppHandle, window: &WebviewWindow) {
    let state = app.state::<AppState>();
    let (material, frost_percent, theme) = state
        .config
        .read()
        .map(|config| {
            let appearance = if window.label() == "progress" {
                config.transfer_window_appearance()
            } else {
                config.panel_appearance()
            };
            let (material, frost_percent) = effective_glass_settings(
                appearance.material,
                ((u16::from(appearance.frost_percent.min(100))
                    * u16::from(appearance.opacity_percent.min(100)))
                    / 100) as u8,
                config.liquid_glass_experimental,
            );
            (material, frost_percent, config.theme_mode)
        })
        .unwrap_or((GlassMaterialMode::LiquidFrosted, 34, ThemeMode::System));
    apply_native_glass_effect(window, material, frost_percent, theme);
}

fn ensure_control_panel_visible(app: &tauri::AppHandle) -> Result<(), String> {
    let (window, created) = match app.get_webview_window("panel") {
        Some(window) => (window, false),
        None => (
            WebviewWindowBuilder::new(app, "panel", WebviewUrl::App("index.html".into()))
                .title("FluentCopy Control Panel")
                .inner_size(1040.0, 720.0)
                .min_inner_size(880.0, 620.0)
                .resizable(true)
                .decorations(false)
                .transparent(true)
                .shadow(true)
                .always_on_top(false)
                .focused(false)
                .visible(false)
                .center()
                .build()
                .map_err(|error| format!("recreate control panel: {error}"))?,
            true,
        ),
    };
    if created {
        apply_configured_native_glass_effect(app, &window);
    }
    window.unminimize().map_err(|error| error.to_string())?;
    window.show().map_err(|error| error.to_string())?;
    window.set_focus().map_err(|error| error.to_string())?;
    Ok(())
}

fn show_control_panel(app: &tauri::AppHandle) {
    if let Err(error) = ensure_control_panel_visible(app) {
        log::error!("Failed to show FluentCopy control panel: {error}");
    }
}

fn show_progress_window(app: &tauri::AppHandle, focus: bool) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("progress") {
        window.show().map_err(|error| error.to_string())?;
        if focus {
            window.unminimize().map_err(|error| error.to_string())?;
            window.set_focus().map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    let window =
        WebviewWindowBuilder::new(app, "progress", WebviewUrl::App("progress.html".into()))
            .title("文件传输")
            // The webview fits the window to the visible content after layout.
            .inner_size(500.0, 270.0)
            .min_inner_size(430.0, 160.0)
            .resizable(true)
            .decorations(false)
            .transparent(true)
            .shadow(true)
            .always_on_top(false)
            .focused(focus)
            .visible(true)
            .center()
            .build()
            .map_err(|error| error.to_string())?;
    apply_configured_native_glass_effect(app, &window);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskWatcherAction {
    EmitOnly,
    EmitAndShow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressShowTiming {
    Now,
    After(Duration),
    Hidden,
}

fn progress_show_timing(config: &Config, task: &CopyTask) -> ProgressShowTiming {
    if !config.show_progress_window || task.skipped_acknowledged {
        return ProgressShowTiming::Hidden;
    }
    if task.skipped_count > 0 {
        return ProgressShowTiming::Now;
    }
    if task.status == CopyTaskStatus::Completed
        && config.progress_completion_policy == ProgressCompletionPolicy::Immediate
    {
        return ProgressShowTiming::Hidden;
    }
    // "Keep visible" is an explicit request to see even an instant task and
    // acknowledge it manually, so it always wins over the fast-task guard.
    if config.progress_completion_policy == ProgressCompletionPolicy::KeepVisible
        || matches!(task.status, CopyTaskStatus::Failed | CopyTaskStatus::Cancelled)
    {
        return ProgressShowTiming::Now;
    }
    let waiting_for_size = !task.total_bytes_known && task.source_kind.is_none();
    let below_threshold = task.total_bytes_known && task.total_bytes < config.progress_window_min_bytes;
    if config.progress_window_grace_ms > 0 && config.progress_window_min_bytes > 0
        && (waiting_for_size || below_threshold)
    {
        ProgressShowTiming::After(Duration::from_millis(u64::from(
            config.progress_window_grace_ms,
        )))
    } else {
        ProgressShowTiming::Now
    }
}

fn task_watcher_action(
    previous: Option<(u64, CopyTaskStatus)>,
    current: (u64, CopyTaskStatus),
) -> TaskWatcherAction {
    let new_task = previous.map(|value| value.0) != Some(current.0);
    if new_task {
        TaskWatcherAction::EmitAndShow
    } else {
        TaskWatcherAction::EmitOnly
    }
}

// Progress samples are polled by the transfer window. This fingerprint contains
// the lower-frequency state consumed by task cards so a terminal task can still
// emit its later undo-availability update without emitting on every byte sample.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskWatcherSnapshot {
    id: u64,
    file_profile: Option<fluent_core::tasks::FileProfile>,
    verified_totals: bool,
    execution: Option<ExecutionInfo>,
    copy_choice: Option<CopyPreference>,
    replacement_risk: bool,
    skipped_count: usize,
    status: CopyTaskStatus,
    title: String,
    journal_record_id: Option<u64>,
    can_undo: bool,
    history_direction: Option<HistoryDirection>,
    undo_reason: Option<String>,
    finished_at_ms: Option<u64>,
    status_detail: Option<String>,
    error: Option<String>,
    completed_metrics: Option<CompletedTaskMetrics>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedTaskMetrics {
    file_count: u64,
    completed_target_stats: bool,
    total_bytes: Option<u64>,
    transferred_bytes: u64,
    speed_bytes_per_second: u64,
}

impl TaskWatcherSnapshot {
    fn from_task(task: &CopyTask) -> Self {
        Self {
            id: task.id,
            file_profile: task.file_profile,
            verified_totals: task.verified_totals,
            execution: task.execution.clone(),
            copy_choice: task.copy_choice,
            replacement_risk: task.replacement_risk,
            skipped_count: task.skipped_count,
            status: task.status,
            title: task.title.clone(),
            journal_record_id: task.journal_record_id,
            can_undo: task.can_undo,
            history_direction: task.history_direction,
            undo_reason: task.undo_reason.clone(),
            finished_at_ms: task.finished_at_ms,
            status_detail: task.status_detail.clone(),
            error: task.error.clone(),
            completed_metrics: (task.status == CopyTaskStatus::Completed).then_some(
                CompletedTaskMetrics {
                    file_count: task.file_count,
                    completed_target_stats: task.completed_target_stats,
                    total_bytes: (task.total_bytes_known || task.total_bytes > 0)
                        .then_some(task.total_bytes),
                    transferred_bytes: task.transferred_bytes,
                    speed_bytes_per_second: task.speed_bytes_per_second,
                },
            ),
        }
    }
}

fn task_watcher_notice_changed(
    previous: Option<&TaskWatcherSnapshot>,
    current: &TaskWatcherSnapshot,
) -> bool {
    previous != Some(current)
}

fn task_watcher_secondary_updates<'a>(
    previous: &HashMap<u64, TaskWatcherSnapshot>,
    current: &'a [CopyTask],
    latest_id: Option<u64>,
) -> Vec<&'a CopyTask> {
    // The initial panel load already fetches all records. Avoid a startup burst
    // of one event per historical card while still notifying later changes.
    if previous.is_empty() {
        return Vec::new();
    }
    current
        .iter()
        .filter(|task| {
            Some(task.id) != latest_id
                && task_watcher_notice_changed(
                    previous.get(&task.id),
                    &TaskWatcherSnapshot::from_task(task),
                )
        })
        .collect()
}

fn start_task_watcher(app: tauri::AppHandle, tasks: TaskRegistry, config: Arc<RwLock<Config>>) {
    std::thread::spawn(move || {
        let watcher_timeout = Duration::from_millis(200);
        let item_refresh_interval = Duration::from_millis(250);
        let mut previous_latest: Option<TaskWatcherSnapshot> = None;
        let mut previous_routing = tasks.copy_routing();
        let mut previous_all: HashMap<u64, TaskWatcherSnapshot> = HashMap::new();
        let mut last_progress_item = None;
        let mut last_progress_source_kind = None;
        let mut last_progress_refresh = Instant::now();
        let mut previous_explorer_pause = None;
        let mut snapshot_revision = None;
        let mut item_update_pending = false;
        let mut revision = tasks.revision();
        // LocalService::start returns before the pipe thread is ready. Neither
        // a journal-open failure nor a failed listener may initiate a bridge.
        let mut bridge_pending = true;
        loop {
            if bridge_pending {
                let state = app.state::<AppState>();
                let (ready, error) = local_service_status(&state);
                if state.shutdown.is_shutting_down() {
                    // A cancelled Windows shutdown can re-open the gate.
                } else if let Some(error) = error {
                    bridge_pending = false;
                    log::error!("Local service unavailable, Explorer bridge not started: {error}");
                    show_control_panel(&app);
                    let _ = app.emit_to("panel", "service-status-changed", ());
                } else if ready {
                    bridge_pending = false;
                    if let Ok(mut hook) = state.explorer_shell_hook.lock() {
                        if !state.shutdown.is_shutting_down() {
                            match ExplorerShellHookManager::start(Arc::clone(&config), Arc::clone(&state.shutdown)) {
                                Ok(manager) => *hook = Some(manager),
                                Err(error) => log::error!("Failed to start Explorer Shell hook manager: {error}"),
                            }
                        }
                    }
                    let _ = app.emit_to("panel", "service-status-changed", ());
                }
            }
            let explorer_pause = app.state::<AppState>().explorer_shell_hook.lock().ok()
                .and_then(|hook| hook.as_ref().and_then(ExplorerShellHookManager::pause_reason));
            if explorer_pause != previous_explorer_pause {
                if previous_explorer_pause.is_none() && explorer_pause.is_some()
                    && !app.get_webview_window("panel").is_some_and(|window| window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false))
                {
                    show_control_panel(&app);
                }
                let notice = if previous_explorer_pause.is_none() {
                    explorer_pause.map(|reason| reason.message())
                } else {
                    None
                };
                let _ = app.emit_to("panel", "explorer-pause-changed", notice);
                previous_explorer_pause = explorer_pause;
            }
            // The timeout still checks Explorer, but idle wake-ups need no task
            // allocation or I/O samples. A coalesced file change gets its own retry.
            if snapshot_revision == Some(revision)
                && (!item_update_pending || last_progress_refresh.elapsed() < item_refresh_interval)
            {
                revision = tasks.wait_for_change(revision, watcher_timeout);
                continue;
            }
            snapshot_revision = Some(revision);
            let routing = tasks.copy_routing();
            if routing != previous_routing {
                previous_routing = routing;
                let _ = app.emit_to("panel", "copy-routing-changed", routing);
            }
            item_update_pending = false;
            let snapshot = tasks.snapshot();
            let latest = TaskRegistry::latest_from_snapshot(&snapshot);
            for task in task_watcher_secondary_updates(
                &previous_all,
                &snapshot,
                latest.map(|task| task.id),
            ) {
                // The progress window renders task-update payloads directly and
                // must never switch to an older card while a transfer is active.
                let _ = app.emit_to("panel", "task-update", task);
            }
            if let Some(task) = latest {
                let current = TaskWatcherSnapshot::from_task(&task);
                if task_watcher_notice_changed(previous_latest.as_ref(), &current) {
                    let action = task_watcher_action(
                        previous_latest.as_ref().map(|value| (value.id, value.status)),
                        (current.id, current.status),
                    );
                    let _ = app.emit("task-update", &task);
                    last_progress_item = task.current_item.clone();
                    last_progress_source_kind = task.source_kind;
                    last_progress_refresh = Instant::now();
                    let skipped_result = task.status == CopyTaskStatus::Completed
                        && task.skipped_count > 0
                        && previous_latest
                            .as_ref()
                            .is_some_and(|previous| previous.status != task.status);
                    if action == TaskWatcherAction::EmitAndShow || skipped_result {
                        let timing = config
                            .read()
                            .map(|value| progress_show_timing(&value, &task))
                            .unwrap_or(ProgressShowTiming::Hidden);
                        match timing {
                            ProgressShowTiming::Now => {
                                let _ = show_progress_window(&app, false);
                            }
                            ProgressShowTiming::After(delay) => {
                                let delayed_app = app.clone();
                                let delayed_tasks = tasks.clone();
                                let delayed_config = Arc::clone(&config);
                                let task_id = task.id;
                                let waiting_for_size = !task.total_bytes_known;
                                std::thread::spawn(move || {
                                    let first_check = if waiting_for_size { delay.min(Duration::from_millis(50)) } else { delay };
                                    std::thread::sleep(first_check);
                                    if first_check < delay {
                                        let latest = delayed_tasks.latest().filter(|candidate| candidate.id == task_id);
                                        let is_small = latest.as_ref().is_some_and(|task| task.total_bytes_known &&
                                            delayed_config.read().is_ok_and(|config| matches!(progress_show_timing(&config, task), ProgressShowTiming::After(_))));
                                        if is_small {
                                            std::thread::sleep(delay - first_check);
                                        }
                                    }
                                    let Some(current_task) = delayed_tasks
                                        .latest()
                                        .filter(|candidate| candidate.id == task_id)
                                    else {
                                        return;
                                    };
                                    let should_show = delayed_config
                                        .read()
                                        .map(|value| {
                                            value.show_progress_window
                                                && !current_task.skipped_acknowledged
                                                && (matches!(
                                                    current_task.status,
                                                    CopyTaskStatus::Preparing
                                                        | CopyTaskStatus::Running
                                                        | CopyTaskStatus::Verifying
                                                        | CopyTaskStatus::RollingBack
                                                        | CopyTaskStatus::Failed
                                                        | CopyTaskStatus::Cancelled
                                                ) || current_task.skipped_count > 0
                                                    || value.progress_completion_policy
                                                    == ProgressCompletionPolicy::KeepVisible)
                                        })
                                        .unwrap_or(false);
                                    if should_show {
                                        let _ = show_progress_window(&delayed_app, false);
                                    }
                                });
                            }
                            ProgressShowTiming::Hidden => {}
                        }
                    }
                } else if last_progress_item != task.current_item
                    || last_progress_source_kind != task.source_kind
                {
                    // File changes only affect the popup. Coalesce short-lived
                    // callbacks and avoid waking the panel or a hidden WebView.
                    if last_progress_refresh.elapsed() < item_refresh_interval {
                        item_update_pending = true;
                    } else {
                        if app
                            .get_webview_window("progress")
                            .is_some_and(|window| window.is_visible().unwrap_or(false))
                        {
                            let _ = app.emit_to("progress", "task-update", task);
                        }
                        last_progress_item = task.current_item.clone();
                        last_progress_source_kind = task.source_kind;
                        last_progress_refresh = Instant::now();
                    }
                }
                previous_latest = Some(current);
            } else {
                previous_latest = None;
            }
            previous_all = snapshot
                .iter()
                .map(|task| (task.id, TaskWatcherSnapshot::from_task(task)))
                .collect();
            revision = tasks.wait_for_change(revision, watcher_timeout);
        }
    });
}

fn toggle_background_service(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let enabled = state
        .config
        .read()
        .map(|config| !config.app_enabled)
        .unwrap_or(false);
    match update_config(&state.config, |config| config.app_enabled = enabled) {
        Ok(()) => {
            let _ = app.emit("config-changed", enabled);
        }
        Err(error) => log::error!("Tray main switch was not saved: {error}"),
    }
}

fn shutdown_managed_runtime(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    state.shutdown.begin_shutdown();
    if !state.shutdown.claim_runtime_cleanup() {
        log::debug!(target: "fluentcopy.shutdown", "event=runtime_cleanup_skipped reason=already_claimed");
        return;
    }
    log::info!(target: "fluentcopy.shutdown", "event=runtime_cleanup_started");
    // Release the worker's AppHandle before dropping managed state. Otherwise
    // AppState -> activation worker -> AppHandle retains a shutdown-time cycle.
    if let Ok(mut activation) = state.runtime_activation.lock() {
        activation.take();
    }
    // Revoke Explorer capture while the local service can still answer any
    // already-owned request. The manager observes the coordinator and therefore
    // signals cooperative stop only; it cannot create fluent-injector.exe.
    if let Ok(mut hook) = state.explorer_shell_hook.lock() {
        if let Some(manager) = hook.as_ref() {
            manager.begin_shutdown();
        }
        hook.take();
    };
    if let Ok(mut service) = state.service.lock() {
        service.take();
    };
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    runtime_log::init();

    let arguments = std::env::args_os().collect::<Vec<_>>();
    let shutdown_request = arguments
        .iter()
        .any(|argument| argument == "--shutdown-existing");
    if shutdown_request {
        // This is a control command, never a request to start another runtime.
        // A different path/build has a different activation endpoint. Report
        // that miss without displaying a version dialog or changing autostart.
        let signaled = runtime_activation::signal_existing(true, false);
        log::info!(target: "fluentcopy.shutdown",
            "event=shutdown_command signaled={signaled} action=exit_command_process");
        std::process::exit(if signaled { 0 } else { 3 });
    }
    match replacement_parent_pid(arguments.iter().cloned()) {
        Ok(Some(process_id)) => {
            if let Err(error) = wait_for_replaced_instance(process_id) {
                log::error!("Administrator replacement was aborted: {error}");
                let text = wide(error);
                let title = wide("FluentCopy · 管理员重启失败");
                unsafe {
                    MessageBoxW(
                        HWND::default(),
                        PCWSTR(text.as_ptr()),
                        PCWSTR(title.as_ptr()),
                        MB_ICONWARNING | MB_SETFOREGROUND,
                    );
                }
                return;
            }
        }
        Ok(None) => {}
        Err(error) => {
            log::error!("Invalid replacement launch arguments: {error}");
            return;
        }
    }
    let background_launch = arguments.iter().any(|argument| argument == "--background");
    if runtime_activation::signal_existing(false, background_launch) {
        return;
    }
    let native_instance_guard = loop {
        match acquire_native_instance_guard() {
            Ok(guard) => break guard,
            Err(error) if error == "secondary_instance" => {
                let current_executable = std::env::current_exe().unwrap_or_default();
                let existing_executable = existing_fluentcopy_executable();
                if classify_existing_instance(&current_executable, existing_executable.as_deref())
                    == ExistingInstanceDisposition::WaitForPreviousVersion
                {
                    if prompt_previous_version(existing_executable.as_deref()) {
                        continue;
                    }
                    return;
                }

                // The native guard is acquired before the primary constructs
                // Tauri. Starting Tauri here could claim its plugin's mutex first.
                match wait_for_existing_activation(background_launch) {
                    Ok(Some(guard)) => break guard,
                    Ok(None) => return,
                    Err(error) => {
                        log::warn!("event=existing_activation_failed error={error}");
                        if !background_launch {
                            let text = wide(error);
                            let title = wide("FluentCopy · 启动");
                            unsafe {
                                MessageBoxW(
                                    HWND::default(),
                                    PCWSTR(text.as_ptr()),
                                    PCWSTR(title.as_ptr()),
                                    MB_ICONWARNING | MB_SETFOREGROUND,
                                );
                            }
                        }
                        return;
                    }
                }
            }
            Err(error) => {
                log::error!("Failed to acquire native runtime guard: {error}");
                return;
            }
        }
    };
    let (initial_config, startup_warning) = match Config::load() {
        Ok(config) => (config, None),
        Err(error) => {
            log::error!(
                "Failed to load config: {error}; Shell interception is disabled for safety"
            );
            let safe = Config {
                app_enabled: false,
                explorer_shell_hook_enabled: false,
                ..Config::default()
            };
            (safe, Some(error.to_string()))
        }
    };
    // Auto-discovery belongs to the local machine. Persist only explicit
    // user selections, never an auto-discovered path from this computer.
    // In-memory recovery defaults are only for running the panel and service.
    let startup_config = startup_warning.is_none().then_some(&initial_config);
    let startup_retention = startup_config.and_then(|config| {
        undo_history_retention_rule(config.undo_retention_days, config.undo_history_limit)
    });
    if let Some(config) = startup_config.filter(|config| config.autostart) {
        if let Ok(executable) = std::env::current_exe() {
            if let Err(error) = startup::register_autostart_if_missing(&executable, config.start_minimized) {
                log::warn!("Failed to initialize Windows startup entry: {error}");
            }
        }
    }

    let (service, service_start_error) = match LocalService::start(initial_config.clone(), ipc::current_shell_pipe_name())
    {
        Ok(service) => (Some(service), None),
        Err(error) => {
            log::error!("Failed to start embedded local service: {error:#}");
            (None, Some(format!("{error:#}")))
        }
    };
    let config = service
        .as_ref()
        .map(LocalService::config)
        .unwrap_or_else(|| Arc::new(RwLock::new(initial_config)));
    let tasks = service
        .as_ref()
        .map(LocalService::tasks)
        .unwrap_or_default();
    let journal = service.as_ref().map(LocalService::journal);
    let conflict_decisions = service
        .as_ref()
        .map(LocalService::conflict_decisions)
        .unwrap_or_default();
    if let (Some(journal), Some((retention, limit))) = (journal.as_ref(), startup_retention) {
        if let Err(error) =
            journal.prune_terminal_records_with_limit(retention, current_time_ms(), limit)
        {
            log::warn!("Failed to prune operation history at startup: {error}");
        } else {
            journal.schedule_compaction();
        }
    }
    let explorer_paste = if ENABLE_LEGACY_KEYBOARD_PASTE_BROKER
        && service.as_ref().is_some_and(LocalService::is_ready)
    {
        match ExplorerPasteBroker::start(Arc::clone(&config), tasks.clone()) {
            Ok(broker) => Some(broker),
            Err(error) => {
                log::error!("Failed to start legacy Explorer paste integration: {error}");
                None
            }
        }
    } else {
        None
    };
    let shutdown = Arc::new(ShutdownCoordinator::default());

    let watcher_tasks = tasks.clone();
    let watcher_config = Arc::clone(&config);
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(
            handle_secondary_instance,
        ))
        .plugin(tauri_plugin_shell::init())
        .manage(AppState {
            _native_instance_guard: native_instance_guard,
            runtime_activation: Mutex::new(None),
            shutdown,
            config,
            service: Mutex::new(service),
            service_start_error,
            tasks,
            journal,
            conflict_decisions,
            recycle_bin: Arc::new(RecycleBinManager::default()),
            _explorer_paste: explorer_paste,
            explorer_shell_hook: Mutex::new(None),
            shutdown_window_message_hook: Mutex::new(None),
            startup_settings: Mutex::new(()),
            undo_history_settings: Mutex::new(()),
            config_restore_pending_restart: AtomicBool::new(false),
            startup_warning,
        })
        .manage(updates::Updater::default())
        .invoke_handler(tauri::generate_handler![
            updates::check_for_update,
            updates::download_update,
            updates::install_update,
            updates::open_update_page,
            get_config,
            get_runtime_status,
            restore_previous_config,
            restart_as_administrator,
            set_master_enabled,
            set_operation_enabled,
            set_mechanism_enabled,
            set_engine_mode,
            apply_performance_profile,
            set_conflict_policy,
            save_fastcopy_options,
            save_behavior_settings,
            save_progress_display_settings,
            set_autostart_enabled,
            save_startup_settings,
            save_appearance,
            save_visual_preferences,
            add_blacklist,
            remove_blacklist,
            list_tasks,
            get_copy_routing,
            set_copy_routing,
            set_task_copy_choice,
            get_latest_task,
            cancel_task,
            list_conflict_requests,
            resolve_conflict_request,
            list_operation_history,
            preview_undo,
            undo_operation,
            list_recovery_items,
            save_undo_history_settings,
            list_recycle_bin_items,
            restore_recycle_bin_items,
            permanently_delete_recycle_bin_items,
            empty_recycle_bin,
            open_task_destination,
            rehearsal::choose_rehearsal_directory,
            panel_transfer::choose_transfer_items,
            panel_transfer::submit_panel_transfer,
            rehearsal::preview_transfer_rehearsal,
            rehearsal::cancel_transfer_rehearsal,
            get_disk_usage,
            get_disk_activity,
            open_progress_window,
            hide_completed_progress,
            hide_progress_for_task,
            show_main_window,
            open_fastcopy_settings,
            reset_fastcopy_path,
            get_app_info,
        ])
        .setup(move |app| {
            let activation = runtime_activation::RuntimeActivation::start(app.handle().clone())?;
            *app.state::<AppState>().runtime_activation.lock().map_err(|e| e.to_string())? = Some(activation);
            if let Some(window) = app.get_webview_window("panel") {
                let coordinator = Arc::clone(&app.state::<AppState>().shutdown);
                match install_shutdown_window_message_hook(&window, coordinator) {
                    Ok(hook) => {
                        if let Ok(mut slot) = app
                            .state::<AppState>()
                            .shutdown_window_message_hook
                            .lock()
                        {
                            *slot = Some(hook);
                        }
                    }
                    Err(error) => log::warn!(
                        target: "fluentcopy.shutdown",
                        "event=windows_session_hook_unavailable error={error} fallback=RunEvent::ExitRequested"
                    ),
                }
                apply_configured_native_glass_effect(app.handle(), &window);
            }
            let tray_menu = MenuBuilder::new(app)
                .text("show-panel", "打开控制面板")
                .text("show-tasks", "查看复制任务")
                .text("toggle-service", "暂停 / 恢复接管")
                .separator()
                .text("quit", "退出并交还 Windows")
                .build()?;
            let mut tray = TrayIconBuilder::with_id("fluentcopy")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .tooltip("FluentCopy - Windows 文件传输中枢")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show-panel" => show_control_panel(app),
                    "show-tasks" => {
                        show_control_panel(app);
                        let _ = app.emit("navigate", "tasks");
                    }
                    "toggle-service" => toggle_background_service(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } = event
                    {
                        show_control_panel(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.build(app)?;
            if !background_launch {
                show_control_panel(app.handle());
            }
            start_task_watcher(
                app.handle().clone(),
                watcher_tasks.clone(),
                Arc::clone(&watcher_config),
            );
            log::info!("FluentCopy {} started", env!("CARGO_PKG_VERSION"));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "panel" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    let close_to_tray = window
                        .app_handle()
                        .state::<AppState>()
                        .config
                        .read()
                        .map(|config| config.close_to_tray)
                        .unwrap_or(true);
                    api.prevent_close();
                    if close_to_tray {
                        let _ = window.hide();
                    } else {
                        window.app_handle().exit(0);
                    }
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            match event {
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
                    shutdown_managed_runtime(app)
                }
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_confirmed_end_session_close_the_shutdown_gate() {
        assert!(session_message_starts_shutdown(WM_QUERYENDSESSION, 0));
        assert!(session_message_starts_shutdown(WM_ENDSESSION, 1));
        assert!(!session_message_starts_shutdown(WM_ENDSESSION, 0));
        assert!(!session_message_starts_shutdown(0, 1));
    }

    #[test]
    fn validates_accent_colors() {
        assert!(is_hex_color("#0078D4"));
        assert!(is_hex_color("#2B88D8"));
        assert!(!is_hex_color("0078D4"));
        assert!(!is_hex_color("#GG78D4"));
    }

    #[test]
    fn normalizes_windows_rule_keys_without_case_or_trailing_separator_noise() {
        assert_eq!(
            normalized_rule_key(r"C:\Users\Example\"),
            normalized_rule_key(r"c:/users/example")
        );
    }

    #[test]
    fn parses_all_progress_completion_policies() {
        for (name, expected) in [
            ("immediate", ProgressCompletionPolicy::Immediate),
            ("delayed", ProgressCompletionPolicy::Delayed),
            ("keep_visible", ProgressCompletionPolicy::KeepVisible),
        ] {
            assert_eq!(parse_progress_completion_policy(name), Some(expected));
            assert_eq!(progress_completion_policy_name(expected), name);
        }
        assert_eq!(parse_progress_completion_policy("unknown"), None);
    }

    #[test]
    fn parses_and_names_every_glass_material_without_silent_fallbacks() {
        for (name, expected) in [
            ("liquid", GlassMaterialMode::Liquid),
            ("liquid_frosted", GlassMaterialMode::LiquidFrosted),
            ("frosted", GlassMaterialMode::Frosted),
        ] {
            assert_eq!(parse_glass_material_mode(name), Some(expected));
            assert_eq!(glass_material_mode_name(expected), name);
        }
        assert_eq!(parse_glass_material_mode("plain_blur"), None);
    }

    #[test]
    fn experimental_liquid_glass_changes_refraction_scope_without_overwriting_material() {
        assert_eq!(
            effective_glass_settings(GlassMaterialMode::Frosted, 82, true),
            (GlassMaterialMode::Frosted, 82)
        );
        assert_eq!(
            effective_glass_settings(GlassMaterialMode::LiquidFrosted, 37, false),
            (GlassMaterialMode::LiquidFrosted, 37)
        );
    }

    #[test]
    fn zero_frost_never_leaves_native_tint_behind() {
        for mode in [
            GlassMaterialMode::Liquid,
            GlassMaterialMode::LiquidFrosted,
            GlassMaterialMode::Frosted,
        ] {
            assert_eq!(native_glass_tint(mode, 0, true).3, 0);
            assert_eq!(native_glass_effect(mode, 0), None);
        }
        assert_eq!(native_glass_effect(GlassMaterialMode::Liquid, 100), None);
        assert_eq!(
            native_glass_effect(GlassMaterialMode::LiquidFrosted, 34),
            None
        );
        assert_eq!(
            native_glass_effect(GlassMaterialMode::Frosted, 34),
            Some(Effect::Acrylic)
        );
    }

    #[test]
    fn native_glass_tint_keeps_all_three_modes_more_transparent_than_beta9_frosted() {
        let liquid_low = native_glass_tint(GlassMaterialMode::Liquid, 0, true);
        let liquid_high = native_glass_tint(GlassMaterialMode::Liquid, 100, true);
        let hybrid_low = native_glass_tint(GlassMaterialMode::LiquidFrosted, 34, true);
        let hybrid_high = native_glass_tint(GlassMaterialMode::LiquidFrosted, 100, true);
        let frosted_low = native_glass_tint(GlassMaterialMode::Frosted, 34, true);
        let frosted_high = native_glass_tint(GlassMaterialMode::Frosted, 100, true);

        assert_eq!(liquid_low.3, liquid_high.3);
        assert!(liquid_high.3 < hybrid_low.3);
        assert!(hybrid_low.3 < hybrid_high.3);
        assert!(hybrid_low.3 < frosted_low.3);
        assert!(hybrid_high.3 < frosted_high.3);
        assert!(frosted_low.3 < frosted_high.3);
        assert!(frosted_high.3 <= 56);
        assert_eq!(
            native_glass_tint(GlassMaterialMode::Liquid, 0, false).0,
            247
        );
    }

    #[test]
    fn desktop_capability_allows_custom_titlebar_controls() {
        let capability_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("capabilities")
            .join("desktop.json");
        let content = std::fs::read_to_string(capability_path)
            .expect("the desktop capability must be shipped with the application");
        let capability: serde_json::Value =
            serde_json::from_str(&content).expect("desktop capability must be valid JSON");
        let permissions = capability["permissions"]
            .as_array()
            .expect("desktop capability must list permissions");

        for required in [
            "core:event:default",
            "core:window:allow-minimize",
            "core:window:allow-close",
            "core:window:allow-hide",
            "core:window:allow-start-dragging",
        ] {
            assert!(
                permissions.iter().any(|value| value == required),
                "missing required titlebar permission: {required}"
            );
        }
    }

    #[test]
    fn windows_compatibility_mechanisms_are_independently_switchable() {
        let mut config = Config::default();
        apply_mechanism_switch(&mut config, "shell_hook", false).unwrap();
        apply_mechanism_switch(&mut config, "destination_preflight", false).unwrap();
        apply_mechanism_switch(&mut config, "shell_refresh", false).unwrap();
        assert!(!config.explorer_shell_hook_enabled);
        assert!(!config.destination_preflight_enabled);
        assert!(!config.shell_refresh_enabled);
        assert!(apply_mechanism_switch(&mut config, "unknown", true).is_err());
    }

    #[test]
    fn config_and_runtime_use_one_public_engine_mode_vocabulary() {
        let mut config = Config::default();
        assert_eq!(
            serde_json::to_value(&config).unwrap()["engine_mode"],
            "fast_copy"
        );
        assert_eq!(config_to_response(&config).engine_mode, "fastcopy");
        assert_eq!(engine_mode_name(config.engine_mode), "fastcopy");

        config.apply_engine_selection(EngineMode::WindowsNative);
        assert_eq!(config_to_response(&config).engine_mode, "native");
        assert_eq!(engine_mode_name(config.engine_mode), "native");
        assert_eq!(parse_engine_mode("fastcopy"), Some(EngineMode::FastCopy));
        assert_eq!(parse_engine_mode("native"), Some(EngineMode::WindowsNative));
    }

    #[test]
    fn conflict_policy_vocabulary_migrates_legacy_ask_windows_to_the_app_dialog() {
        assert_eq!(conflict_policy_name(ConflictPolicy::AskApp), "ask_app");
        assert_eq!(
            parse_conflict_policy("ask_app"),
            Some(ConflictPolicy::AskApp)
        );
        assert_eq!(
            parse_conflict_policy("ask_windows"),
            Some(ConflictPolicy::AskApp)
        );
        assert_eq!(
            parse_app_conflict_decision("replace"),
            Some(AppConflictDecision::Replace)
        );
        assert_eq!(parse_app_conflict_decision("ask_app"), None);
    }

    #[test]
    fn progress_window_receives_every_public_beta_display_control() {
        let response = config_to_response(&Config::default());
        assert!(response.show_speed_graph);
        assert!(response.show_eta);
        assert!(!response.show_speed_delta);
        assert!(response.show_file_rate);
        assert!(response.show_current_item);
        assert!(!response.remember_progress_details);
        assert!(response.cancel_confirmation);
        assert!(!response.safe_undo_enabled);
        assert_eq!(response.progress_graph_window_seconds, 60);
    }

    #[test]
    fn target_location_opens_only_for_a_completed_known_task() {
        let tasks = TaskRegistry::default();
        let id = tasks.prepare_shell_task(
            fluent_core::fastcopy::FastCopyCmd::Copy,
            &[std::path::PathBuf::from(r"C:\source.txt")],
            Path::new(r"D:\target"),
            fluent_core::tasks::CopyTaskEngine::FastCopy,
            fluent_core::tasks::TaskDetailMode::Immediate,
        );
        assert!(task_destination_for_open(&tasks.snapshot(), id).is_err());
        tasks.mark_verifying(id).unwrap();
        tasks.complete(id);
        assert_eq!(
            task_destination_for_open(&tasks.snapshot(), id).unwrap(),
            r"D:\target"
        );
        assert!(task_destination_for_open(&tasks.snapshot(), id + 1).is_err());
    }

    #[test]
    fn explorer_uses_one_authoritative_interception_path() {
        const {
            assert!(!ENABLE_LEGACY_KEYBOARD_PASTE_BROKER);
        }
    }

    #[test]
    fn failed_config_save_never_changes_the_live_switch_state() {
        let config = Arc::new(RwLock::new(Config::default()));
        assert!(update_config_checked_with(
            &config,
            |candidate| {
                candidate.explorer_shell_hook_enabled = false;
                Ok(())
            },
            |_| Err("simulated disk failure".to_string()),
        )
        .is_err());

        assert!(config.read().unwrap().explorer_shell_hook_enabled);
    }

    #[test]
    fn undo_history_cleanup_uses_committed_settings_and_rejects_invalid_limits() {
        let config = Arc::new(RwLock::new(Config::default()));
        let rejected = update_config_checked_with(
            &config,
            |candidate| {
                candidate.undo_retention_days = 1;
                Ok((candidate.undo_retention_days, candidate.undo_history_limit))
            },
            |_| Err("simulated disk failure".to_string()),
        );
        assert!(rejected.is_err());

        let (days, limit) = update_config_checked_with(
            &config,
            |candidate| {
                candidate.undo_history_limit = 800;
                Ok((candidate.undo_retention_days, candidate.undo_history_limit))
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!((days, limit), (30, 800));
        assert!(undo_history_retention_rule(days, limit).is_some());
        assert!(undo_history_retention_rule(30, 0).is_none());
        assert!(undo_history_retention_rule(30, 10_001).is_none());
        assert!(undo_history_retention_rule(2, 800).is_none());
    }

    #[test]
    fn safe_undo_command_gate_tracks_the_persisted_master_switch() {
        let config = Arc::new(RwLock::new(Config::default()));
        config.write().unwrap().safe_undo_enabled = true;
        assert!(require_safe_undo_enabled(&config).is_ok());
        config.write().unwrap().safe_undo_enabled = false;
        let error = require_safe_undo_enabled(&config).unwrap_err();
        assert!(error.contains("安全撤销已在设置中关闭"));
    }

    #[test]
    fn progress_window_is_requested_as_soon_as_a_committed_task_is_preparing() {
        assert_eq!(
            task_watcher_action(None, (41, CopyTaskStatus::Preparing)),
            TaskWatcherAction::EmitAndShow
        );
        assert_eq!(
            task_watcher_action(
                Some((41, CopyTaskStatus::Preparing)),
                (41, CopyTaskStatus::Running)
            ),
            TaskWatcherAction::EmitOnly
        );
        assert_eq!(
            task_watcher_action(None, (41, CopyTaskStatus::Completed)),
            TaskWatcherAction::EmitAndShow
        );
    }

    #[test]
    fn delayed_native_hide_cannot_close_a_newer_transfer() {
        let tasks = TaskRegistry::default();
        let prepare = || {
            tasks.prepare_shell_task(
                fluent_core::fastcopy::FastCopyCmd::Copy,
                &[PathBuf::from(r"C:\source.txt")],
                Path::new(r"D:\target"),
                fluent_core::tasks::CopyTaskEngine::FastCopy,
                fluent_core::tasks::TaskDetailMode::Immediate,
            )
        };
        let first = prepare();
        tasks.complete(first);
        assert!(tasks.is_latest_completed(first));
        let second = prepare();
        assert!(!tasks.is_latest_completed(first));
        assert!(!tasks.is_latest_completed(second));
        tasks.complete(second);
        assert!(tasks.is_latest_completed(second));
    }

    #[test]
    fn watcher_emits_when_completed_task_becomes_undoable_without_status_change() {
        let pending = TaskWatcherSnapshot {
            id: 41,
            file_profile: None,
            verified_totals: false,
            execution: None,
            copy_choice: None,
            replacement_risk: false,
            skipped_count: 0,
            status: CopyTaskStatus::Completed,
            title: "复制 probe.txt".to_string(),
            journal_record_id: Some(115),
            can_undo: false,
            history_direction: None,
            undo_reason: Some("完成核验后即可使用".to_string()),
            finished_at_ms: Some(10),
            status_detail: None,
            error: None,
            completed_metrics: None,
        };
        let ready = TaskWatcherSnapshot {
            can_undo: true,
            history_direction: Some(HistoryDirection::Undo),
            undo_reason: Some("可撤销：只移除本次创建且未改变的副本".to_string()),
            ..pending.clone()
        };
        assert!(task_watcher_notice_changed(Some(&pending), &ready));
        assert_eq!(
            task_watcher_action(Some((pending.id, pending.status)), (ready.id, ready.status)),
            TaskWatcherAction::EmitOnly
        );
        assert!(!task_watcher_notice_changed(Some(&ready), &ready));
    }

    #[test]
    fn watcher_publishes_late_completed_metrics_without_reopening_the_popup() {
        let tasks = TaskRegistry::default();
        let id = tasks.prepare_shell_task(
            fluent_core::fastcopy::FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.txt")],
            Path::new(r"D:\target"),
            fluent_core::tasks::CopyTaskEngine::FastCopy,
            fluent_core::tasks::TaskDetailMode::Immediate,
        );
        let mut task = tasks.latest().unwrap();
        task.status = CopyTaskStatus::Running;
        let running = TaskWatcherSnapshot::from_task(&task);
        task.transferred_bytes = 1024;
        task.speed_bytes_per_second = 512;
        assert!(!task_watcher_notice_changed(
            Some(&running),
            &TaskWatcherSnapshot::from_task(&task)
        ));

        tasks.complete(id);
        let mut task = tasks.latest().unwrap();
        let before_stats = TaskWatcherSnapshot::from_task(&task);
        task.file_count = 2;
        task.total_bytes_known = true;
        task.total_bytes = 2048;
        task.transferred_bytes = 2048;
        task.speed_bytes_per_second = 1024;
        let after_stats = TaskWatcherSnapshot::from_task(&task);
        assert!(task_watcher_notice_changed(
            Some(&before_stats),
            &after_stats
        ));
        assert_eq!(
            task_watcher_action(Some((id, before_stats.status)), (id, after_stats.status)),
            TaskWatcherAction::EmitOnly
        );
    }

    #[test]
    fn watcher_notices_undo_change_on_older_task_without_replacing_live_progress() {
        let tasks = TaskRegistry::default();
        let older = tasks.prepare_shell_task(
            fluent_core::fastcopy::FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\older.txt")],
            Path::new(r"D:\target"),
            fluent_core::tasks::CopyTaskEngine::FastCopy,
            fluent_core::tasks::TaskDetailMode::Immediate,
        );
        tasks.attach_journal_record(older, 115).unwrap();
        tasks.mark_verifying(older).unwrap();
        tasks.complete(older);
        let latest = tasks.prepare_shell_task(
            fluent_core::fastcopy::FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\latest.txt")],
            Path::new(r"D:\target"),
            fluent_core::tasks::CopyTaskEngine::FastCopy,
            fluent_core::tasks::TaskDetailMode::Immediate,
        );
        let before = tasks.snapshot();
        let prior = before
            .iter()
            .map(|task| (task.id, TaskWatcherSnapshot::from_task(task)))
            .collect();

        tasks
            .set_undo_availability(older, true, Some("可撤销".to_string()))
            .unwrap();
        let after = tasks.snapshot();
        let changed = task_watcher_secondary_updates(&prior, &after, Some(latest));
        assert_eq!(changed.iter().map(|task| task.id).collect::<Vec<_>>(), vec![older]);
        assert!(task_watcher_secondary_updates(
            &after
                .iter()
                .map(|task| (task.id, TaskWatcherSnapshot::from_task(task)))
                .collect(),
            &after,
            Some(latest),
        )
        .is_empty());
    }

    #[test]
    fn a_secondary_launch_from_the_same_binary_activates_the_existing_panel() {
        assert_eq!(
            classify_existing_instance(
                Path::new(r"C:\Apps\FluentCopy\FluentCopy.exe"),
                Some(Path::new(r"c:/apps/fluentcopy/FluentCopy.exe")),
            ),
            ExistingInstanceDisposition::ActivateExisting,
        );
    }

    #[test]
    fn a_secondary_shutdown_request_is_explicit_and_cannot_match_background_startup() {
        assert!(secondary_instance_requests_shutdown(&[
            "FluentCopy.exe".to_string(),
            "--shutdown-existing".to_string(),
        ]));
        assert!(!secondary_instance_requests_shutdown(&[
            "FluentCopy.exe".to_string(),
            "--background".to_string(),
        ]));
    }

    #[test]
    fn a_secondary_launch_from_a_new_portable_build_never_silently_opens_the_old_build() {
        assert_eq!(
            classify_existing_instance(
                Path::new(r"G:\FluentCopy\beta.6\FluentCopy.exe"),
                Some(Path::new(r"G:\FluentCopy\beta.4\FluentCopy.exe")),
            ),
            ExistingInstanceDisposition::WaitForPreviousVersion,
        );
    }

    #[test]
    fn an_uninspectable_existing_instance_is_treated_as_a_version_conflict() {
        assert_eq!(
            classify_existing_instance(Path::new(r"G:\FluentCopy\beta.6\FluentCopy.exe"), None),
            ExistingInstanceDisposition::WaitForPreviousVersion,
        );
    }

    #[test]
    fn administrator_relaunch_parent_pid_is_parsed_without_accepting_invalid_values() {
        assert_eq!(
            replacement_parent_pid([
                std::ffi::OsString::from("FluentCopy.exe"),
                std::ffi::OsString::from("--replace-instance"),
                std::ffi::OsString::from("42"),
            ]),
            Ok(Some(42)),
        );
        assert!(replacement_parent_pid([
            std::ffi::OsString::from("FluentCopy.exe"),
            std::ffi::OsString::from("--replace-instance"),
            std::ffi::OsString::from("not-a-pid"),
        ])
        .is_err());
    }

    #[test]
    fn startup_setting_transactions_are_serialized_and_leave_one_consistent_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let gate = Arc::new(Mutex::new(()));
        let config = Arc::new(RwLock::new(Config::default()));
        let external = Arc::new(Mutex::new(StartupSettings::from_config(
            &config.read().unwrap(),
        )));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(3));

        let run = |desired: StartupSettings| {
            let gate = Arc::clone(&gate);
            let config = Arc::clone(&config);
            let external = Arc::clone(&external);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                commit_config_with_startup_side_effects_with(
                    &gate,
                    &config,
                    |candidate| desired.apply(candidate),
                    |settings| {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                        let previous = std::mem::replace(&mut *external.lock().unwrap(), settings);
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(move || {
                            *external.lock().unwrap() = previous;
                            Ok(())
                        })
                    },
                    |_| Ok(()),
                )
                .unwrap();
            })
        };

        let first = run(StartupSettings {
            autostart: true,
            start_minimized: true,
        });
        let second = run(StartupSettings {
            autostart: false,
            start_minimized: false,
        });
        barrier.wait();
        first.join().unwrap();
        second.join().unwrap();

        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(
            *external.lock().unwrap(),
            StartupSettings::from_config(&config.read().unwrap())
        );
    }

    #[test]
    fn failed_startup_config_persistence_restores_the_external_state_and_live_config() {
        let gate = Mutex::new(());
        let config = Arc::new(RwLock::new(Config::default()));
        let original = StartupSettings::from_config(&config.read().unwrap());
        let external = Mutex::new(original);

        let error = commit_config_with_startup_side_effects_with(
            &gate,
            &config,
            |candidate| {
                candidate.autostart = !original.autostart;
                candidate.start_minimized = !original.start_minimized;
            },
            |settings| {
                let external = &external;
                let previous = std::mem::replace(&mut *external.lock().unwrap(), settings);
                Ok(move || {
                    *external.lock().unwrap() = previous;
                    Ok(())
                })
            },
            |_| Err("simulated config persistence failure".to_string()),
        )
        .unwrap_err();

        assert!(error.contains("simulated config persistence failure"));
        assert_eq!(*external.lock().unwrap(), original);
        assert_eq!(
            StartupSettings::from_config(&config.read().unwrap()),
            original
        );
    }

    #[test]
    fn failed_startup_save_leaves_a_previously_missing_run_entry_missing() {
        let gate = Mutex::new(());
        let config = Arc::new(RwLock::new(Config {
            autostart: true,
            start_minimized: true,
            ..Config::default()
        }));
        let external = Mutex::new(None);

        let result = commit_config_with_startup_side_effects_with(
            &gate,
            &config,
            |candidate| candidate.start_minimized = false,
            |settings| {
                let external = &external;
                let previous = std::mem::replace(
                    &mut *external.lock().unwrap(),
                    settings.autostart.then_some(settings.start_minimized),
                );
                Ok(move || {
                    *external.lock().unwrap() = previous;
                    Ok(())
                })
            },
            |_| Err("simulated config persistence failure".to_string()),
        );

        assert!(result.is_err());
        assert!(config.read().unwrap().start_minimized);
        assert_eq!(*external.lock().unwrap(), None);
    }

    #[test]
    fn minimized_preference_does_not_touch_windows_startup_while_autostart_is_disabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = Mutex::new(());
        let config = Arc::new(RwLock::new(Config {
            autostart: false,
            start_minimized: false,
            ..Config::default()
        }));
        let external_writes = AtomicUsize::new(0);

        commit_config_with_startup_side_effects_with(
            &gate,
            &config,
            |candidate| candidate.start_minimized = true,
            |_| {
                external_writes.fetch_add(1, Ordering::SeqCst);
                Ok(|| Ok(()))
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(external_writes.load(Ordering::SeqCst), 0);
        assert!(config.read().unwrap().start_minimized);
    }

    #[test]
    fn appearance_and_profile_changes_publish_their_runtime_refresh_events() {
        assert_eq!(
            appearance_change_events(),
            &["appearance-changed", "config-changed"]
        );
        assert_eq!(
            performance_profile_change_events(),
            &["progress-behavior-changed", "config-changed"]
        );
        assert_eq!(
            startup_change_events(),
            &["startup-settings-changed", "config-changed"]
        );
    }

    #[test]
    fn runtime_status_exposes_switches_as_typed_fields_instead_of_detail_text() {
        let config = Config {
            autostart: true,
            start_minimized: true,
            explorer_shell_hook_enabled: false,
            intercept_copy_enabled: false,
            intercept_move_enabled: true,
            explorer_paste_enabled: false,
            ..Config::default()
        };

        let value = serde_json::to_value(runtime_control_status(&config, true)).unwrap();
        assert_eq!(value["autostart_enabled"], true);
        assert_eq!(value["start_minimized"], true);
        assert_eq!(value["explorer_shell_hook_enabled"], false);
        assert_eq!(value["copy_interception_enabled"], false);
        assert_eq!(value["move_interception_enabled"], true);
        assert_eq!(value["paste_interception_enabled"], false);
        assert_eq!(value["fail_open_to_windows"], true);
    }

    #[test]
    fn blocking_command_helper_moves_work_off_the_async_caller_and_preserves_errors() {
        let caller = std::thread::current().id();
        let worker = tauri::async_runtime::block_on(run_blocking_command("test", move || {
            Ok::<_, String>(std::thread::current().id())
        }))
        .unwrap();
        assert_ne!(worker, caller);

        let error = tauri::async_runtime::block_on(run_blocking_command("test", || {
            Err::<(), _>("inner failure".to_string())
        }))
        .unwrap_err();
        assert_eq!(error, "inner failure");
    }

    #[test]
    fn every_detached_windows_child_uses_create_no_window() {
        assert_eq!(hidden_child_creation_flags(), 0x0800_0000);
    }
}
