//! fluent-daemon: FluentCopy 后台守护进程
//!
//! 职责：
//! 1. 监听命名管道 `\\.\pipe\fluentcopy`，接收 hook DLL 的 IPC 请求
//! 2. 根据配置决定是否用 FastCopy 处理复制/移动操作
//! 3. 异步调度 FastCopy（不阻塞 hook 的复制流程）
//! 4. 维护配置状态（engine_mode、path_rules 等）
//!
//! 性能铁律：
//! - 路径规则检查仅做字符串前缀匹配（O(规则数)，默认 <100 条，<1µs）
//! - FastCopy 在 tokio task 中异步执行，daemon 立即返回 handled=true 给 hook
//! - hook 收到 handled=true 后立即返回成功给 explorer，不阻塞 explorer UI
//! - FastCopy 进度由 fluent-ui 显示（当前阶段先日志，后续加 UI）
//!
//! 用法：
//!   fluent-daemon.exe                  # 前台运行
//!   fluent-daemon.exe --verbose        # 调试日志
//!   fluent-daemon.exe --check          # 检查 FastCopy 是否可用后退出

#![cfg(windows)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use fluent_core::config::{Config, EngineMode};
use fluent_core::fastcopy::{FastCopy, FastCopyCmd};
use fluent_core::ipc::{
    self, IpcMessage, IpcMessagePayload, IpcRequest, IpcResponse, ShellFileOperation,
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Parser, Debug)]
#[command(
    name = "fluent-daemon",
    about = "FluentCopy background daemon - IPC server + FastCopy scheduler"
)]
struct Args {
    #[arg(short, long)]
    verbose: bool,

    #[arg(long)]
    check: bool,

    #[arg(long, default_value = ipc::PIPE_NAME)]
    pipe: String,
}

const PIPE_UNLIMITED_INSTANCES: u32 = 255;

const PIPE_ACCESS_DUPLEX_FLAG: u32 = 0x00000003;

type SharedState = Arc<RwLock<Config>>;

fn main() -> Result<()> {
    let args = Args::parse();

    let log_level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level)).init();

    if args.check {
        return check_fastcopy();
    }

    log::info!("=== FluentCopy daemon starting ===");
    log::info!("Pipe: {}", args.pipe);

    let config = Config::load()
        .context("无法读取 FluentCopy 配置，后台接管未启动。请从控制面板恢复设置后重试")?;
    log::info!("Engine mode: {:?}", config.engine_mode);
    log::info!(
        "Auto-inject: {}, Autostart: {}",
        config.auto_inject,
        config.autostart
    );

    let state: SharedState = Arc::new(RwLock::new(config));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .context("failed to create tokio runtime")?;

    let rt_handle = rt.handle().clone();

    let running = Arc::new(AtomicBool::new(true));
    let pipe_name = args.pipe.clone();
    let state_clone = state.clone();
    let running_clone = running.clone();
    let rt_handle_clone = rt_handle.clone();

    let server_thread = std::thread::Builder::new()
        .name("pipe-server".to_string())
        .spawn(move || {
            if let Err(e) = run_pipe_server(&pipe_name, state_clone, running_clone, rt_handle_clone)
            {
                log::error!("Pipe server error: {}", e);
            }
        })
        .context("failed to spawn pipe server thread")?;

    log::info!("Pipe server started, waiting for hook connections...");
    log::info!("Daemon ready. Hook log: %TEMP%\\fluentcopy-hook.log");

    if let Err(e) = server_thread.join() {
        log::error!("Server thread panicked: {:?}", e);
    }

    running.store(false, Ordering::SeqCst);
    log::info!("=== FluentCopy daemon stopped ===");
    Ok(())
}

fn check_fastcopy() -> Result<()> {
    let config = Config::load().context("无法读取 FluentCopy 配置")?;
    println!("[OK] Windows 文件操作可用，支持普通复制和移动");
    match FastCopy::resolve_background(config.fastcopy_exe.as_deref()) {
        Ok(fc) => println!(
            "FastCopy 加速可用 {}",
            fc.background_command_path()?.display()
        ),
        Err(_) => println!("未启用可选 FastCopy 加速"),
    }
    Ok(())
}

fn run_pipe_server(
    pipe_name: &str,
    state: SharedState,
    running: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Result<()> {
    let pipe_name_w: Vec<u16> = std::ffi::OsStr::new(pipe_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut instance_id: u32 = 0;

    while running.load(Ordering::SeqCst) {
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_name_w.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_DUPLEX_FLAG),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                None,
            )
        };

        if handle == INVALID_HANDLE_VALUE {
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            log::error!("CreateNamedPipeW failed: error code {}", err.0);
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }

        instance_id += 1;
        let id = instance_id;
        log::debug!("Pipe instance #{} created, waiting for connection...", id);

        let connect_result = unsafe { ConnectNamedPipe(handle, None) };
        if connect_result.is_err() {
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            if err != windows::Win32::Foundation::ERROR_PIPE_CONNECTED {
                log::warn!(
                    "ConnectNamedPipe instance #{} failed: error code {}",
                    id,
                    err.0
                );
                unsafe {
                    let _ = CloseHandle(handle);
                }
                continue;
            }
        }

        log::debug!("Pipe instance #{} connected", id);

        let handle_raw = handle.0 as isize;

        let state_clone = state.clone();
        let rt_handle_clone = rt_handle.clone();
        std::thread::Builder::new()
            .name(format!("pipe-worker-{}", id))
            .spawn(move || {
                let handle = HANDLE(handle_raw as *mut c_void);
                if let Err(e) = handle_connection(handle, id, state_clone, rt_handle_clone) {
                    log::warn!("Connection #{} error: {}", id, e);
                }
            })?;
    }

    Ok(())
}

fn handle_connection(
    handle: HANDLE,
    id: u32,
    state: SharedState,
    rt_handle: tokio::runtime::Handle,
) -> Result<()> {
    let start = Instant::now();

    let mut len_buf = [0u8; 4];
    if !read_exact(handle, &mut len_buf) {
        log::debug!("#{} read length failed", id);
        unsafe {
            let _ = DisconnectNamedPipe(handle);
            let _ = CloseHandle(handle);
        }
        return Ok(());
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        log::warn!("#{} request too large: {} bytes", id, len);
        unsafe {
            let _ = DisconnectNamedPipe(handle);
            let _ = CloseHandle(handle);
        }
        return Ok(());
    }

    let mut req_buf = vec![0u8; len];
    if !read_exact(handle, &mut req_buf) {
        log::debug!("#{} read body failed (expected {})", id, len);
        unsafe {
            let _ = DisconnectNamedPipe(handle);
            let _ = CloseHandle(handle);
        }
        return Ok(());
    }

    let msg: IpcMessage = match serde_json::from_slice(&req_buf) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("#{} decode failed: {}", id, e);
            unsafe {
                let _ = DisconnectNamedPipe(handle);
                let _ = CloseHandle(handle);
            }
            return Ok(());
        }
    };

    log::debug!("#{} received: {:?}", id, msg.payload);

    let response = process_request(&msg, &state, &rt_handle, id);

    let resp_msg = IpcMessage {
        id: msg.id,
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: IpcMessagePayload::Response(response),
    };

    let resp_json = serde_json::to_vec(&resp_msg).context("serialize response failed")?;
    let resp_len = resp_json.len() as u32;

    let mut resp_buf = Vec::with_capacity(4 + resp_json.len());
    resp_buf.extend_from_slice(&resp_len.to_be_bytes());
    resp_buf.extend_from_slice(&resp_json);

    if !write_all(handle, &resp_buf) {
        log::warn!(
            "#{} write response failed (expected {})",
            id,
            resp_buf.len()
        );
    }

    let _ = unsafe { FlushFileBuffers(handle) };

    unsafe {
        let _ = DisconnectNamedPipe(handle);
        let _ = CloseHandle(handle);
    }

    log::debug!("#{} done in {}ms", id, start.elapsed().as_millis());
    Ok(())
}

fn read_exact(handle: HANDLE, buffer: &mut [u8]) -> bool {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let mut read = 0u32;
        if unsafe { ReadFile(handle, Some(&mut buffer[offset..]), Some(&mut read), None) }.is_err()
            || read == 0
        {
            return false;
        }
        offset += read as usize;
    }
    true
}

fn write_all(handle: HANDLE, buffer: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let mut written = 0u32;
        if unsafe { WriteFile(handle, Some(&buffer[offset..]), Some(&mut written), None) }.is_err()
            || written == 0
        {
            return false;
        }
        offset += written as usize;
    }
    true
}

fn process_request(
    msg: &IpcMessage,
    state: &SharedState,
    rt_handle: &tokio::runtime::Handle,
    conn_id: u32,
) -> IpcResponse {
    let IpcMessagePayload::Request(req) = &msg.payload else {
        return IpcResponse::Error {
            message: "expected request, got response".to_string(),
        };
    };

    match req {
        IpcRequest::Ping => IpcResponse::Pong,

        IpcRequest::GetEngineMode => {
            let mode = state.read().map(|c| c.engine_mode).unwrap_or_default();
            IpcResponse::EngineMode {
                mode: format!("{:?}", mode).to_lowercase(),
            }
        }

        IpcRequest::ToggleEngine => {
            let result = state.write().map(|mut c| c.toggle_engine());
            match result {
                Ok(Ok(m)) => {
                    log::info!("#{} engine toggled to {:?}", conn_id, m);
                    IpcResponse::EngineMode {
                        mode: format!("{:?}", m).to_lowercase(),
                    }
                }
                Ok(Err(e)) => IpcResponse::Error {
                    message: format!("failed to save config: {}", e),
                },
                Err(e) => IpcResponse::Error {
                    message: format!("failed to acquire write lock: {}", e),
                },
            }
        }

        IpcRequest::SetEngineMode { mode } => {
            let new_mode = match mode.to_lowercase().as_str() {
                "fastcopy" => EngineMode::FastCopy,
                "windowsnative" | "windows_native" | "native" => EngineMode::WindowsNative,
                _ => {
                    return IpcResponse::Error {
                        message: format!("unknown engine mode: {}", mode),
                    };
                }
            };
            let result = {
                match state.write() {
                    Ok(mut c) => c.set_engine(new_mode),
                    Err(e) => Err(fluent_core::Error::Other(format!("lock poisoned: {}", e))),
                }
            };
            match result {
                Ok(_) => {
                    log::info!("#{} engine set to {:?}", conn_id, new_mode);
                    IpcResponse::Ok
                }
                Err(e) => IpcResponse::Error {
                    message: format!("failed to save config: {}", e),
                },
            }
        }

        IpcRequest::Shutdown => {
            log::info!("#{} shutdown requested", conn_id);
            IpcResponse::Ok
        }

        IpcRequest::CopyOp { cmd, sources, dest } => handle_copy_op(
            *cmd,
            sources.clone(),
            dest.clone(),
            state,
            rt_handle,
            conn_id,
        ),
        IpcRequest::ShellFileOperationBatch { operations } => {
            handle_shell_file_operations(operations.clone(), state, rt_handle, conn_id)
        }
    }
}

fn handle_shell_file_operations(
    _operations: Vec<ShellFileOperation>,
    _state: &SharedState,
    _rt_handle: &tokio::runtime::Handle,
    _conn_id: u32,
) -> IpcResponse {
    // This legacy server has no ownership capability handshake. Starting
    // work here would race Explorer's native replay after pipe closure.
    IpcResponse::ShellFileOperationResult {
        handled: false,
        error: None,
    }
}

fn handle_copy_op(
    cmd: FastCopyCmd,
    sources: Vec<PathBuf>,
    dest: Option<PathBuf>,
    state: &SharedState,
    rt_handle: &tokio::runtime::Handle,
    conn_id: u32,
) -> IpcResponse {
    let (engine_mode, legacy_hook_enabled, should_use, fastcopy_exe, fastcopy_options) = {
        let cfg = match state.read() {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                    "#{} config lock poisoned: {}, forwarding to native",
                    conn_id,
                    e
                );
                return IpcResponse::CopyOpResult {
                    handled: false,
                    error: Some(format!("config lock poisoned: {}", e)),
                };
            }
        };
        let src_strings: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        (
            cfg.engine_mode,
            cfg.experimental_legacy_hook,
            cfg.operation_enabled(cmd)
                && match &dest {
                    Some(path) => {
                        cfg.should_use_fastcopy_for_transfer(&src_strings, &path.to_string_lossy())
                    }
                    None => cfg.should_use_fastcopy(&src_strings),
                },
            cfg.fastcopy_exe.clone(),
            cfg.fastcopy_options.clone(),
        )
    };

    if !legacy_hook_enabled || !should_use {
        log::debug!(
            "#{} copy op skipped (engine={:?}, legacy_hook={}, rules), forwarding to native",
            conn_id,
            engine_mode,
            legacy_hook_enabled
        );
        return IpcResponse::CopyOpResult {
            handled: false,
            error: None,
        };
    }

    let Ok(fastcopy) = FastCopy::resolve_background(fastcopy_exe.as_deref()) else {
        return IpcResponse::CopyOpResult {
            handled: false,
            error: None,
        };
    };

    let conn_id_str = conn_id.to_string();
    rt_handle.spawn(async move {
        log::info!(
            "#{} FastCopy task started: {} sources, dest={:?}",
            conn_id_str,
            sources.len(),
            dest
        );

        let _start = Instant::now();
        let result = fastcopy
            .run(cmd, &sources, dest.as_deref(), &fastcopy_options, None)
            .await;

        match result {
            Ok(r) => {
                log::info!(
                    "#{} FastCopy done: exit={}, success={}, duration={:?}",
                    conn_id_str,
                    r.exit_code,
                    r.success,
                    r.duration
                );
                if !r.success {
                    log::warn!("#{} FastCopy stderr: {}", conn_id_str, r.stderr);
                }
            }
            Err(e) => {
                log::error!("#{} FastCopy failed: {}", conn_id_str, e);
            }
        }
    });

    log::debug!(
        "#{} copy op dispatched to FastCopy, returning handled=true",
        conn_id
    );
    IpcResponse::CopyOpResult {
        handled: true,
        error: None,
    }
}
