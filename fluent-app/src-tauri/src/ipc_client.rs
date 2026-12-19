// IPC client - communicates with fluent-daemon
//
// Protocol:
// - Named pipe: \\\.\pipe\fluentcopy
// - Frame format: [4-byte big-endian length][JSON bytes]
// - Outer IpcMessage: { id, timestamp_ms, payload: { request | response } }
// - Inner uses tag = "type" to distinguish types

use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
};

pub const PIPE_NAME: &str = r"\\.\pipe\fluentcopy";
const CONNECT_TIMEOUT_MS: u32 = 3000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetEngineMode,
    ToggleEngine,
    SetEngineMode { mode: String },
    Shutdown,
    CopyOp {
        cmd: String,
        sources: Vec<String>,
        dest: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong,
    EngineMode { mode: String },
    Ok,
    Error { message: String },
    CopyOpResult { handled: bool, error: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcMessage {
    pub id: u64,
    pub timestamp_ms: u64,
    pub payload: IpcMessagePayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcMessagePayload {
    Request(IpcRequest),
    Response(IpcResponse),
}

#[derive(Clone)]
pub struct ConfigSnapshot {
    pub engine_mode: String,
    pub bufsize: u32,
    pub verify: bool,
    pub autoclose: bool,
    pub blacklist: Vec<String>,
    pub whitelist: Vec<String>,
    pub small_file_threshold: u64,
}

pub async fn send_request(pipe_name: &str, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    let pipe_name = pipe_name.to_string();
    let req = req.clone();
    tokio::task::spawn_blocking(move || send_request_blocking(&pipe_name, &req))
        .await?
}

fn send_request_blocking(pipe_name: &str, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    let handle = open_pipe(pipe_name, CONNECT_TIMEOUT_MS)?;

    let msg = IpcMessage {
        id: next_id(),
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: IpcMessagePayload::Request(req.clone()),
    };

    let json = serde_json::to_vec(&msg)?;
    let len = json.len() as u32;
    let mut buf = Vec::with_capacity(4 + json.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&json);

    let mut written = 0u32;
    let write_ok = unsafe { WriteFile(handle, Some(&buf), Some(&mut written), None) };
    if write_ok.is_err() || written as usize != buf.len() {
        unsafe { let _ = CloseHandle(handle); }
        anyhow::bail!("WriteFile failed");
    }

    let mut len_buf = [0u8; 4];
    let mut bytes_read = 0u32;
    let read_ok = unsafe { ReadFile(handle, Some(&mut len_buf), Some(&mut bytes_read), None) };
    if read_ok.is_err() || bytes_read != 4 {
        unsafe { let _ = CloseHandle(handle); }
        anyhow::bail!("ReadFile length failed (read {} bytes)", bytes_read);
    }

    let resp_len = u32::from_be_bytes(len_buf) as usize;
    if resp_len > 1024 * 1024 {
        unsafe { let _ = CloseHandle(handle); }
        anyhow::bail!("response too large: {} bytes", resp_len);
    }

    let mut resp_buf = vec![0u8; resp_len];
    let mut bytes_read = 0u32;
    let read_ok = unsafe { ReadFile(handle, Some(&mut resp_buf), Some(&mut bytes_read), None) };
    if read_ok.is_err() || bytes_read as usize != resp_len {
        unsafe { let _ = CloseHandle(handle); }
        anyhow::bail!("ReadFile body failed (read {}/{})", bytes_read, resp_len);
    }

    unsafe { let _ = CloseHandle(handle); }

    let resp_msg: IpcMessage = serde_json::from_slice(&resp_buf)?;
    match resp_msg.payload {
        IpcMessagePayload::Response(r) => Ok(r),
        IpcMessagePayload::Request(_) => anyhow::bail!("expected response, got request"),
    }
}

fn open_pipe(pipe_name: &str, timeout_ms: u32) -> anyhow::Result<HANDLE> {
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
            Ok(h) => { unsafe { let _ = CloseHandle(h); } }
            Err(_) => {}
        }

        let err = unsafe { windows::Win32::Foundation::GetLastError() };
        if start.elapsed().as_millis() as u32 > timeout_ms {
            anyhow::bail!("pipe connect timeout ({} ms): last error {}", timeout_ms, err.0);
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

fn next_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let c = COUNTER.fetch_add(1, Ordering::SeqCst);
    ts.wrapping_add(c)
}
