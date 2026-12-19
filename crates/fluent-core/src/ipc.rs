//! IPC 协议（hook DLL ↔ daemon）
//!
//! Explorer 热路径使用带协议版本和当前会话的独立命名管道，避免旧 daemon
//! 或其他登录会话争抢同一个端点。`PIPE_NAME` 仅保留给旧 CLI/daemon 协议。
//! 序列化格式：JSON（保守起见，后续可换 postcard）
//!
//! 协议：
//! 1. hook DLL 接收到 explorer 的复制操作
//! 2. hook 通过命名管道向 daemon 发送 IpcRequest::CopyOp
//! 3. daemon 根据配置决定是否用 FastCopy
//! 4. daemon 返回 IpcResponse::CopyOpResult
//!    - Handled = 已用 FastCopy 处理，hook 返回成功
//!    - Forward = 未处理，hook 调用原生 API

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::fastcopy::FastCopyCmd;

/// Explorer IFileOperation 在 PerformOperations 阶段提交的一项文件操作。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellFileOperation {
    pub cmd: FastCopyCmd,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    #[serde(default)]
    pub target_name: Option<String>,
}

/// 命名管道名称（Windows）
pub const PIPE_NAME: &str = r"\\.\pipe\fluentcopy";
/// Explorer 热路径只接受有界帧，避免异常客户端迫使服务分配超大缓冲区。
pub const MAX_IPC_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Hook asks the service to take ownership only after it has accepted the offer.
pub const SHELL_COMMIT_REQUEST: u8 = 1;
/// A service-created kernel event capability is sent as this fixed-width value.
pub const SHELL_OWNERSHIP_CAPABILITY_BYTES: usize = 16;

/// 桌面应用与 Explorer hook 的专用端点。
///
/// session id 由双方在同一用户会话中独立取得；将其作为名称的一部分，可把
/// Windows 快速用户切换/RDP 会话和仍在运行的旧版 daemon 隔离开。
pub fn shell_pipe_name(session_id: u32) -> String {
    format!(
        r"\\.\pipe\fluentcopy-shell-{}-{session_id}",
        env!("CARGO_PKG_VERSION")
    )
}

/// 当前进程所属的 Windows 登录会话。
pub fn current_session_id() -> u32 {
    let mut session_id = 0u32;
    let process_id = std::process::id();
    if unsafe {
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(process_id, &mut session_id)
    }
    .is_ok()
    {
        session_id
    } else {
        0
    }
}

pub fn current_shell_pipe_name() -> String {
    shell_pipe_name(current_session_id())
}

/// Unpredictable, per-request ownership event. Merely receiving the name never
/// transfers ownership; Explorer suppresses its native queue only after SetEvent
/// succeeds, and the service launches only after observing that same signal.
pub fn shell_ownership_event_name(capability: u128) -> String {
    format!(
        "Local\\FluentCopyOwnership-{}-{capability:032x}",
        env!("CARGO_PKG_VERSION")
    )
}

/// One-shot kernel claim token paired with the ownership event. The Hook and
/// service race to consume this semaphore exactly once: if the Hook wins, the
/// service must execute even when that Hook thread is descheduled before it can
/// signal the event; if the service wins at its deadline, a late Hook cannot
/// suppress Explorer after the request has already been revoked.
pub fn shell_ownership_claim_name(capability: u128) -> String {
    format!(
        "Local\\FluentCopyOwnershipClaim-{}-{capability:032x}",
        env!("CARGO_PKG_VERSION")
    )
}

pub fn service_ready_event_name() -> String {
    format!(
        "Local\\FluentCopyServiceReady-{}",
        env!("CARGO_PKG_VERSION")
    )
}

/// Explorer bridge installation authorization owned by the lifecycle manager.
/// The manager resets this event before disabling the bridge, so a remote
/// LoadLibrary that finishes after its injector timed out cannot install hooks.
pub fn hook_authorization_event_name() -> String {
    format!("Local\\FluentCopyHookAuthorized-{}", hook_build_id())
}

/// Process-lifetime guard owned by the Explorer bridge manager thread.
///
/// Every injected hook waits on this mutex in addition to its cooperative
/// shutdown event. If FluentCopy is terminated without running `Drop`, Windows
/// abandons the mutex and Explorer can stop capture without polling or
/// launching an injector from the shutdown path.
pub fn hook_host_liveness_mutex_name() -> String {
    format!("Local\\FluentCopyHookHostAlive-{}", hook_build_id())
}

pub fn hook_ready_event_name(process_id: u32) -> String {
    format!(
        "Local\\FluentCopyHookReady-{}-{process_id}",
        hook_build_id()
    )
}

/// The release packager passes one ID to every native build and to the app.
pub fn hook_build_id() -> &'static str {
    option_env!("FLUENTCOPY_BRIDGE_BUILD_ID")
        .unwrap_or(concat!(env!("CARGO_PKG_VERSION"), "-resident-dev"))
}

pub fn hook_resume_event_name(process_id: u32) -> String {
    format!(
        "Local\\FluentCopyHookResume-{}-{process_id}",
        hook_build_id()
    )
}

pub fn hook_resident_event_name(process_id: u32) -> String {
    format!("Local\\FluentCopyHookResident-{process_id}")
}

pub fn hook_parked_event_name(process_id: u32) -> String {
    format!("Local\\FluentCopyHookParked-{process_id}")
}

pub fn hook_shutdown_event_name(process_id: u32) -> String {
    format!("Local\\FluentCopyHookShutdown-{process_id}")
}

/// IPC 请求（hook → daemon）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    /// 文件操作请求（hook 拦截到的复制/移动/删除）
    CopyOp {
        cmd: FastCopyCmd,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
    },

    /// Explorer Shell 层的批量文件操作。
    /// hook 仅在整个批次被接受时跳过 Windows 原生队列。
    ShellFileOperationBatch { operations: Vec<ShellFileOperation> },

    /// 心跳
    Ping,

    /// 请求当前引擎模式
    GetEngineMode,

    /// 请求切换引擎模式
    ToggleEngine,

    /// 请求设置引擎模式
    SetEngineMode { mode: String },

    /// 请求退出 daemon
    Shutdown,
}

/// IPC 响应（daemon → hook）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    /// 复制操作结果
    CopyOpResult {
        /// true = 已由 FastCopy 处理，hook 应返回成功
        /// false = 未处理，hook 应调用原生 API
        handled: bool,
        error: Option<String>,
    },

    /// Shell 批次是否已经完整交给 FastCopy。
    ShellFileOperationResult {
        handled: bool,
        error: Option<String>,
    },

    /// 心跳响应
    Pong,

    /// 当前引擎模式
    EngineMode { mode: String },

    /// 通用成功
    Ok,

    /// 通用错误
    Error { message: String },
}

/// 统一消息类型（用于日志）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcMessage {
    pub id: u64,
    pub timestamp_ms: u64,
    pub payload: IpcMessagePayload,
}

/// 消息载荷：外层用默认 externally tagged 表示，
/// 避免与内层 IpcRequest/IpcResponse 的 `type` tag 冲突。
/// 序列化形如：{"Request": {"type": "ping", ...}}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcMessagePayload {
    Request(IpcRequest),
    Response(IpcResponse),
}

/// IPC 消息编码（长度前缀 + JSON）
/// 帧格式：[4字节大端长度][JSON 字节]
pub fn encode(msg: &IpcMessage) -> anyhow::Result<Vec<u8>> {
    let json = serde_json::to_vec(msg)?;
    let len = json.len() as u32;
    let mut buf = Vec::with_capacity(4 + json.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&json);
    Ok(buf)
}

/// IPC 消息解码
pub fn decode(data: &[u8]) -> anyhow::Result<IpcMessage> {
    if data.len() < 4 {
        anyhow::bail!("data too short");
    }
    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < 4 + len {
        anyhow::bail!("incomplete frame");
    }
    let msg: IpcMessage = serde_json::from_slice(&data[4..4 + len])?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_roundtrip() {
        let msg = IpcMessage {
            id: 1,
            timestamp_ms: 1234567890,
            payload: IpcMessagePayload::Request(IpcRequest::Ping),
        };
        let encoded = encode(&msg).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.id, 1);
        match decoded.payload {
            IpcMessagePayload::Request(IpcRequest::Ping) => {}
            _ => panic!("wrong payload"),
        }
    }

    #[test]
    fn test_encode_decode_copy_op() {
        let msg = IpcMessage {
            id: 42,
            timestamp_ms: 0,
            payload: IpcMessagePayload::Request(IpcRequest::CopyOp {
                cmd: FastCopyCmd::Copy,
                sources: vec![PathBuf::from("C:\\src")],
                dest: Some(PathBuf::from("D:\\dst")),
            }),
        };
        let encoded = encode(&msg).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.id, 42);
    }

    #[test]
    fn test_shell_file_operation_batch_roundtrip() {
        let operation = ShellFileOperation {
            cmd: FastCopyCmd::Copy,
            sources: vec![PathBuf::from(r"C:\source")],
            dest: PathBuf::from(r"D:\target"),
            target_name: Some("source - 副本".to_string()),
        };
        let msg = IpcMessage {
            id: 7,
            timestamp_ms: 0,
            payload: IpcMessagePayload::Request(IpcRequest::ShellFileOperationBatch {
                operations: vec![operation.clone()],
            }),
        };
        let decoded = decode(&encode(&msg).unwrap()).unwrap();
        match decoded.payload {
            IpcMessagePayload::Request(IpcRequest::ShellFileOperationBatch { operations }) => {
                assert_eq!(operations, vec![operation]);
            }
            _ => panic!("wrong payload"),
        }
    }

    #[test]
    fn ownership_event_and_claim_names_are_versioned_and_request_scoped() {
        let first = 1_u128;
        let second = 2_u128;
        assert_ne!(
            shell_ownership_event_name(first),
            shell_ownership_event_name(second)
        );
        assert_ne!(
            shell_ownership_claim_name(first),
            shell_ownership_claim_name(second)
        );
        assert!(shell_ownership_claim_name(first).contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn hook_shutdown_event_is_scoped_to_one_explorer_process() {
        assert_eq!(
            hook_shutdown_event_name(1234),
            "Local\\FluentCopyHookShutdown-1234"
        );
    }

    #[test]
    fn hook_ready_event_is_versioned_and_process_scoped() {
        assert_eq!(
            hook_ready_event_name(1234),
            format!("Local\\FluentCopyHookReady-{}-1234", hook_build_id())
        );
    }

    #[test]
    fn service_ready_event_is_scoped_to_protocol_version() {
        assert_eq!(
            service_ready_event_name(),
            format!(
                "Local\\FluentCopyServiceReady-{}",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn hook_authorization_event_is_scoped_to_the_build() {
        assert_eq!(
            hook_authorization_event_name(),
            format!("Local\\FluentCopyHookAuthorized-{}", hook_build_id())
        );
    }

    #[test]
    fn hook_host_liveness_mutex_is_scoped_to_the_build() {
        assert_eq!(
            hook_host_liveness_mutex_name(),
            format!("Local\\FluentCopyHookHostAlive-{}", hook_build_id())
        );
    }

    #[test]
    fn shell_pipe_is_versioned_and_session_scoped() {
        assert_eq!(
            shell_pipe_name(17),
            format!(
                r"\\.\pipe\fluentcopy-shell-{}-17",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_ne!(shell_pipe_name(17), PIPE_NAME);
    }

    #[test]
    fn current_shell_pipe_uses_the_current_process_session() {
        assert_eq!(
            current_shell_pipe_name(),
            shell_pipe_name(current_session_id())
        );
    }
}
