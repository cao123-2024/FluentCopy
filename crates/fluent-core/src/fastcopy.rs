//! FastCopy CLI wrapper
//!
//! 封装 FastCopy 命令行调用，支持 copy/move/delete/sync/verify
//! 异步执行，可获取进度（通过窗口标题或日志文件）

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::watch;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BUSY, ERROR_LOCK_VIOLATION, ERROR_RETRY, ERROR_SHARING_VIOLATION, HANDLE,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject,
    CREATE_NO_WINDOW as WIN_CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_UPDATEDIR, SHCNF_PATHW};

use crate::error::{Error, Result};

#[cfg(test)]
mod contracts;
mod process_group;
mod verify;
use process_group::ProcessGroup;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
// CreateProcessW counts UTF-16 code units, including the final NUL.
const MAX_COMMAND_UNITS: usize = 32_767;
const CANCEL_POLL_MS: u32 = 250;

fn temporary_io_failure(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| WIN32_ERROR(code as u32)),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_BUSY | ERROR_RETRY)
    ) || matches!(
        error.kind(),
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
    )
}

// Only for our own files, after ownership. Briefly tolerate another reader
// closing a handle. Never use this to repeat a copy or publication.
fn retry_job_file_io<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for delay in [10, 25] {
        match action() {
            Err(error) if temporary_io_failure(&error) => {
                std::thread::sleep(Duration::from_millis(delay))
            }
            result => return result,
        }
    }
    action()
}

/// Only for errors returned by spawn_background_job, never after it returned a job.
/// Do not retry invalid paths/options, bad images, permission failures, or
/// ambiguous errors after a suspended process has already been created.
pub fn is_retryable_fastcopy_launch_error(error: &Error) -> bool {
    matches!(error, Error::Io(error) if temporary_io_failure(error))
}

fn process_creation_error(error: windows::core::Error) -> Error {
    // Preserve transient Win32 codes across the existing Error boundary.
    let hr = error.code().0 as u32;
    if hr & 0xffff_0000 == 0x8007_0000 {
        let io = std::io::Error::from_raw_os_error((hr & 0xffff) as i32);
        if temporary_io_failure(&io) {
            return Error::Io(io);
        }
    }
    Error::ProcessError(format!("prepare FastCopy process failed: {error}"))
}
// Drop is only a last-line safety net, but the child must be observed exiting
// before a caller can remove its private staging directory.
const DROP_TERMINATION_WAIT_MS: u32 = 750;

fn background_command(executable: impl AsRef<OsStr>) -> StdCommand {
    let mut command = StdCommand::new(executable);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

fn terminate_process_and_wait(process: HANDLE, timeout_ms: u32, context: &str) -> bool {
    unsafe {
        // The child may have exited between the last state check and this
        // fallback. The process handle's signalled state is authoritative.
        if let Err(error) = TerminateProcess(process, 1) {
            log::debug!("{context}: TerminateProcess returned {error}");
        }
        let wait = WaitForSingleObject(process, timeout_ms);
        if wait == WAIT_OBJECT_0 {
            true
        } else {
            log::error!(
                "{context}: child did not terminate within {timeout_ms} ms ({wait:?}); private staging must be retained"
            );
            false
        }
    }
}

/// 目标目录接管所需的权限级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationHandoffAccess {
    /// 当前进程可直接在目标目录创建对应的顶层项目。
    Direct,
    /// 本地盘目标存在且仅被权限阻止；应由 FluentCopy 托管文件 API 请求 UAC。
    RequiresElevation,
}

const HRESULT_ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;
const HRESULT_PRIVILEGE_NOT_HELD: i32 = 0x8007_0522_u32 as i32;

fn destination_access_error_requires_elevation(destination: &Path, hresult: i32) -> bool {
    let is_drive_letter_path = matches!(
        destination.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    is_drive_letter_path && matches!(hresult, HRESULT_ACCESS_DENIED | HRESULT_PRIVILEGE_NOT_HELD)
}

fn drive_letter(path: &Path) -> Option<u8> {
    let mut components = path.components();
    match components.next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

fn drive_root_letter(path: &Path) -> Option<u8> {
    let mut components = path.components();
    let letter = drive_letter(path)?;
    // Consume the prefix already inspected by `drive_letter`; Path components
    // are cheap, value-only parsing and never touch the file system.
    let _ = components.next()?;
    matches!(components.next(), Some(Component::RootDir))
        .then_some(())
        .filter(|_| components.next().is_none())?;
    Some(letter)
}

fn is_system_drive_root(destination: &Path, system_drive: &Path) -> bool {
    matches!(
        (drive_root_letter(destination), drive_letter(system_drive)),
        (Some(destination), Some(system)) if destination == system
    )
}

fn system_drive_root_requires_elevation(destination: &Path) -> bool {
    // Services launched by a scheduled task or a stripped-down shell can omit
    // `SystemDrive` even though `SystemRoot` is still present.  Do not let that
    // environment difference turn `C:\` into a silent, unelevated FastCopy
    // attempt: derive the drive from the Windows root as a conservative fallback.
    let system_drive = std::env::var_os("SystemDrive")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("SystemRoot").map(PathBuf::from));
    system_drive
        .as_deref()
        .is_some_and(|system_drive| is_system_drive_root(destination, system_drive))
}

fn current_process_is_elevated() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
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
    result.is_ok() && elevation.TokenIsElevated != 0
}

/// 确认当前用户能在目标目录内创建 FluentCopy 事务所需的项目。
///
/// 这里不读取任何源元数据，也不递归扫描目录。FastCopy 安全事务无论传输
/// 文件还是文件夹，都要先在目标中建立一个私有暂存目录，因此一次有界的
/// 目标句柄权限检查即可覆盖整批操作。对于本地盘上单纯的访问拒绝，不把
/// 任务退回 Explorer，而是要求调用方通过托管 IFileOperation 请求 UAC；
/// UNC 及其他 I/O 错误仍然失败开放给 Explorer。
pub fn destination_handoff_access(
    destination: &Path,
    sources: &[PathBuf],
) -> std::result::Result<DestinationHandoffAccess, String> {
    if !destination.is_dir() {
        return Err(format!("目标目录不存在：{}", destination.display()));
    }
    if sources.is_empty() {
        return Err("没有可检查的源路径".to_string());
    }

    // Writing directly into the root of the Windows system volume is normally
    // protected even when a directory-handle probe happens to succeed. Route
    // it through our managed IFileOperation path up front so Windows shows only
    // the UAC consent prompt; Explorer never resumes a second native copy.
    if system_drive_root_requires_elevation(destination) && !current_process_is_elevated() {
        return Ok(DestinationHandoffAccess::RequiresElevation);
    }

    // The private same-volume staging directory always needs ADD_SUBDIRECTORY;
    // managed Windows fallback may need ADD_FILE as well. Asking for both avoids
    // O(source-count) metadata calls inside Explorer's bounded handshake.
    let desired_access = FILE_ADD_SUBDIRECTORY.0 | FILE_ADD_FILE.0;

    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(destination_wide.as_ptr()),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    } {
        Ok(handle) => handle,
        Err(error) if destination_access_error_requires_elevation(destination, error.code().0) => {
            return Ok(DestinationHandoffAccess::RequiresElevation);
        }
        Err(error) => {
            return Err(format!(
                "目标目录 {} 不允许当前用户创建文件和文件夹，且无法安全请求本机授权，已交回 Windows 处理：{error}",
                destination.display()
            ));
        }
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    Ok(DestinationHandoffAccess::Direct)
}

/// 通知 Explorer 目标目录已由外部复制引擎修改，使视图和路径状态立即刷新。
pub fn notify_shell_directory_changed(destination: &Path) {
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEDIR,
            SHCNF_PATHW,
            Some(destination_wide.as_ptr().cast()),
            None,
        );
    }
}

/// 同时核对进程状态、FastCopy 日志和实际目标，避免把“进程退出”误报成“传输成功”。
pub fn validate_fastcopy_completion(
    command: FastCopyCmd,
    sources: &[PathBuf],
    destination: &Path,
    exit_success: bool,
    operation_log: &str,
) -> std::result::Result<(), String> {
    validate_fastcopy_completion_with_bytes(
        command,
        sources,
        destination,
        exit_success,
        operation_log,
        true,
        None,
    )
    .map(|_| ())
}

fn validate_fastcopy_completion_with_bytes(
    command: FastCopyCmd,
    sources: &[PathBuf],
    destination: &Path,
    exit_success: bool,
    operation_log: &str,
    reparse: bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> std::result::Result<FastCopyCompletion, String> {
    if !exit_success {
        return Err(fastcopy_error_summary(operation_log)
            .unwrap_or_else(|| "FastCopy 进程返回失败状态".to_string()));
    }
    let logged_files = validate_operation_log(operation_log, command == FastCopyCmd::Copy)?;
    if sources.is_empty() {
        return Err("FastCopy 操作没有源项目".to_string());
    }

    if command == FastCopyCmd::Copy {
        let completion = verify::copy(sources, destination, reparse, cancelled)?;
        if let Some((logged, actual)) = logged_files.zip(completion.verified_files) {
            if logged != actual {
                return Err(format!(
                    "FastCopy 日志显示 {logged} 个文件，核验时为 {actual} 个文件"
                ));
            }
        }
        return Ok(completion);
    }

    // Process I/O includes logs/metadata and is never authoritative payload size.
    let mut payload_bytes = Some(0_u64);
    for source in sources {
        if cancelled.is_some_and(|check| check()) {
            return Err("已取消 FastCopy 结果核验".into());
        }
        if matches!(command, FastCopyCmd::Move | FastCopyCmd::Delete) {
            // exists() also returns false for a broken link or access denied.
            match std::fs::symlink_metadata(source) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "无法确认源项目已移除 {}：{error}",
                        source.display()
                    ))
                }
                Ok(_) => return Err(format!("操作结束后源项目仍然存在：{}", source.display())),
            }
            if command == FastCopyCmd::Delete {
                payload_bytes = None;
                continue;
            }
        }
        let name = source
            .file_name()
            .ok_or_else(|| format!("无法确定源项目名称：{}", source.display()))?;
        let expected = destination.join(name);
        let target = std::fs::symlink_metadata(&expected)
            .map_err(|error| format!("无法核对目标项目 {}：{error}", expected.display()))?;
        payload_bytes = if target.is_file() {
            payload_bytes.and_then(|total| total.checked_add(target.len()))
        } else {
            None
        };
    }
    Ok(FastCopyCompletion {
        written_bytes: payload_bytes,
        verified_files: None,
    })
}

fn read_operation_log(path: &Path) -> std::result::Result<String, String> {
    // The result and skip counters are in the footer. A giant source line
    // or thousands of earlier errors must not allocate an entire log twice.
    const FOOTER_BYTES: u64 = 256 * 1024;
    let (bytes, truncated_start) = retry_job_file_io(|| {
        // Do not accept a footer while another handle can still append or
        // replace the log, even if the tracked process already signalled.
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(path)?;
        let length = file.metadata()?.len();
        let mut bytes = Vec::with_capacity(length.min(FOOTER_BYTES) as usize);
        if length > FOOTER_BYTES {
            let mut signature = [0; 2];
            file.read_exact(&mut signature)?;
            if matches!(signature, [0xff, 0xfe] | [0xfe, 0xff]) {
                bytes.extend_from_slice(&signature);
            }
            // Preserve UTF-16 alignment. Ignore a partial first line below.
            file.seek(SeekFrom::Start((length - FOOTER_BYTES) & !1))?;
        }
        file.take(FOOTER_BYTES + 1).read_to_end(&mut bytes)?;
        Ok((bytes, length > FOOTER_BYTES))
    })
    .map_err(|error| format!("读取 FastCopy 结果日志失败：{error}"))?;
    let mut text = decode_operation_log(&bytes)?;
    if truncated_start {
        let Some(first_line) = text.find('\n') else {
            return Err("FastCopy 日志末尾没有完整的结果行".into());
        };
        text.drain(..=first_line);
    }
    Ok(text)
}

fn decode_operation_log(bytes: &[u8]) -> std::result::Result<String, String> {
    let utf16 = match bytes {
        [0xff, 0xfe, rest @ ..] => Some((rest, u16::from_le_bytes as fn([u8; 2]) -> u16)),
        [0xfe, 0xff, rest @ ..] => Some((rest, u16::from_be_bytes as fn([u8; 2]) -> u16)),
        _ => None,
    };
    if let Some((rest, decode)) = utf16 {
        if rest.len() % 2 != 0 {
            return Err("FastCopy 结果日志已截断".into());
        }
        let words = rest
            .chunks_exact(2)
            .map(|pair| decode([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return Ok(String::from_utf16_lossy(&words));
    }
    // Older ANSI logs can contain non-UTF-8 paths. The result fields are ASCII.
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn parse_log_counts(value: &str) -> Option<(u64, u64)> {
    fn count(field: &str) -> Option<u64> {
        let mut groups = field.trim().split(',');
        let first = groups.next()?;
        if first.is_empty() || !first.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut number = first.parse::<u64>().ok()?;
        for group in groups {
            if first.len() > 3 || group.len() != 3 || !group.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            number = number.checked_mul(1000)?.checked_add(group.parse().ok()?)?;
        }
        Some(number)
    }
    match value.trim().split_once('(') {
        Some((files, dirs)) => Some((count(files)?, count(dirs.strip_suffix(')')?)?)),
        None => Some((count(value)?, 0)),
    }
}

fn validate_operation_log(
    log: &str,
    reject_skips: bool,
) -> std::result::Result<Option<u64>, String> {
    // Each tracked job has a fresh /logfile. Missing or truncated counters
    // cannot certify a partially populated directory even with exit code 0.
    let mut found = false;
    let mut total_files = None;
    for line in log
        .lines()
        .map(|line| line.trim_start_matches('\u{feff}').trim())
    {
        if line.is_empty() {
            continue;
        }
        if found {
            return Err("FastCopy 完成结果后仍有日志内容，无法确认归属".into());
        }
        // A tracked copy is expected to populate the entire destination.
        // SkipFiles reports files and (in parentheses) directories, and can
        // be nonzero even when the two error counters are both zero.
        if reject_skips {
            let key = line.split([' ', '\t', '=', ':']).next().unwrap_or_default();
            if key.eq_ignore_ascii_case("SkipFiles")
                || key.eq_ignore_ascii_case("SkipDirs")
                || key.eq_ignore_ascii_case("TotalFiles")
            {
                let counts = line[key.len()..]
                    .trim_start()
                    .strip_prefix(['=', ':'])
                    .and_then(parse_log_counts)
                    .ok_or_else(|| format!("FastCopy 计数不完整：{line}"))?;
                if key.eq_ignore_ascii_case("TotalFiles") {
                    if total_files.replace(counts.0).is_some() {
                        return Err("FastCopy 日志含重复的文件总数".into());
                    }
                } else if counts != (0, 0) {
                    return Err(format!("FastCopy 跳过了部分源项目：{line}"));
                }
                continue;
            }
        }
        let Some((label, result)) = line.split_once(':') else {
            continue;
        };
        if !label.trim_end().eq_ignore_ascii_case("Result") {
            continue;
        }
        let counters = result
            .trim_start()
            .strip_prefix('(')
            .and_then(|text| text.split_once(')'))
            .filter(|(_, suffix)| suffix.trim().is_empty() || suffix.trim().starts_with("at "))
            .and_then(|(fields, _)| fields.split_once('/'));
        let Some((files, dirs)) = counters else {
            return Err(format!("FastCopy 结果日志不完整：{line}"));
        };
        let zero = |field: &str, name: &str| {
            field.split_once(':').is_some_and(|(key, count)| {
                key.trim().eq_ignore_ascii_case(name) && count.trim() == "0"
            })
        };
        if !zero(files, "ErrFiles") || !zero(dirs, "ErrDirs") {
            return Err(format!("FastCopy 未确认全部成功：{line}"));
        }
        found = true;
    }
    if !found {
        return Err("FastCopy 日志缺少完成结果，无法确认传输完整".into());
    }
    Ok(total_files)
}

fn fastcopy_error_summary(log: &str) -> Option<String> {
    log.lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && (line.contains("拒绝访问")
                    || line.contains("Access is denied")
                    || line.starts_with("Result :"))
        })
        .map(ToOwned::to_owned)
}

/// FastCopy 操作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FastCopyCmd {
    Copy,
    Move,
    Delete,
    Sync,
    Verify,
}

impl FastCopyCmd {
    pub fn as_str(&self) -> &'static str {
        match self {
            FastCopyCmd::Copy => "force_copy",
            FastCopyCmd::Move => "move",
            FastCopyCmd::Delete => "delete",
            FastCopyCmd::Sync => "sync",
            FastCopyCmd::Verify => "verify",
        }
    }
}

/// 覆盖模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverwriteMode {
    /// 总是覆盖
    True,
    /// 从不覆盖
    False,
    /// 仅覆盖较新的文件
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiskMode {
    #[default]
    Auto,
    Same,
    Different,
}

impl DiskMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Same => "same",
            Self::Different => "diff",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpeedMode {
    #[default]
    Full,
    AutoSlow,
}

impl SpeedMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::AutoSlow => "autoslow",
        }
    }
}

impl OverwriteMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            OverwriteMode::True => "true",
            OverwriteMode::False => "false",
            OverwriteMode::Latest => "latest",
        }
    }
}

/// FastCopy 执行选项
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FastCopyOptions {
    /// 缓冲区大小（MB），0 表示使用 FastCopy 默认
    pub bufsize: u32,
    /// 自动调整缓冲区
    pub autosize: bool,
    /// FastCopy 自己在传输前估算文件树。默认关闭，避免二次扫描。
    #[serde(default)]
    pub estimate: bool,
    /// 读写磁盘关系。Auto 由 FastCopy 自动判断同盘/跨盘策略。
    #[serde(default)]
    pub disk_mode: DiskMode,
    /// Full 为最高吞吐；AutoSlow 会在用户活动时主动降速。
    #[serde(default)]
    pub speed_mode: SpeedMode,
    /// 低 I/O 优先级，减少前台影响但会降低传输速度。
    #[serde(default)]
    pub low_io: bool,
    /// 复制后验证
    pub verify: bool,
    /// 不显示 FastCopy UI（后台运行）
    pub no_ui: bool,
    /// 完成后关闭窗口
    pub close: bool,
    /// 强制关闭（不弹确认停止对话框）
    pub force_close: bool,
    /// 覆盖模式
    pub overwrite: OverwriteMode,
    /// 复制 ACL
    pub acl: bool,
    /// 复制备用数据流
    pub stream: bool,
    /// 复制重解析点
    pub reparse: bool,
    /// 错误日志文件路径（可选）
    pub errlog: Option<PathBuf>,
    /// 操作日志文件路径（可选）
    pub filelog: Option<PathBuf>,
}

impl Default for FastCopyOptions {
    fn default() -> Self {
        Self {
            bufsize: 0,
            autosize: true,
            estimate: false,
            disk_mode: DiskMode::Auto,
            speed_mode: SpeedMode::Full,
            low_io: false,
            verify: false,
            no_ui: false,
            close: true,
            force_close: false,
            overwrite: OverwriteMode::True,
            acl: false,
            stream: true,
            reparse: true,
            errlog: None,
            filelog: None,
        }
    }
}

/// FastCopy 执行进度
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FastCopyProgress {
    /// 当前已处理字节数（估算）
    pub processed_bytes: u64,
    /// 总字节数
    pub total_bytes: u64,
    /// 当前文件路径
    pub current_file: String,
    /// 已处理文件数
    pub processed_files: u64,
    /// 总文件数
    pub total_files: u64,
    /// 传输速率（字节/秒）
    pub rate: u64,
    /// 是否正在运行
    pub running: bool,
}

/// FastCopy 执行结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FastCopyResult {
    pub exit_code: i32,
    pub success: bool,
    pub duration: Duration,
    pub stdout: String,
    pub stderr: String,
}

/// 由 FluentCopy 跟踪并在结束时核验实际文件结果的后台 FastCopy 任务。
pub struct FastCopyJob {
    process_handle: Option<HANDLE>,
    group: Option<ProcessGroup>,
    launch_failure: Option<String>,
    process_id: u32,
    command: FastCopyCmd,
    sources: Vec<PathBuf>,
    destination: PathBuf,
    reparse: bool,
    operation_log: JobFile,
    source_list: Option<JobFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCopyCompletion {
    /// Verified payload bytes, not process I/O. None means not calculated.
    pub written_bytes: Option<u64>,
    verified_files: Option<u64>,
}

impl FastCopyCompletion {
    /// File count and bytes observed together before publication, if known.
    pub fn verified_totals(&self) -> Option<(u64, u64)> {
        self.verified_files.zip(self.written_bytes)
    }
}

// PROCESS_INFORMATION 返回的 HANDLE 由本类型独占，并只在线程间转移所有权。
unsafe impl Send for FastCopyJob {}

impl FastCopyJob {
    fn retain_files(&mut self) {
        self.operation_log.retain = true;
        if let Some(list) = &mut self.source_list {
            list.retain = true;
        }
    }

    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    pub fn process_handle(&self) -> HANDLE {
        self.process_handle.unwrap_or_default()
    }

    /// Stop an owned FastCopy process and wait until it can no longer write into its stage.
    /// This is used on recovery-journal or task-registration failures before the private stage
    /// is removed. Merely closing the handle would leave a race where the child recreates files.
    pub fn abort(mut self) -> std::result::Result<(), String> {
        let result = self.stop(5_000);
        if result.is_err() {
            self.retain_files();
        }
        result
    }

    fn stop(&mut self, timeout_ms: u32) -> std::result::Result<(), String> {
        let Some(process) = self.process_handle else {
            return Ok(());
        };
        let start = std::time::Instant::now();
        if let Some(group) = &self.group {
            group.terminate();
        }
        if !terminate_process_and_wait(process, timeout_ms, "abort FastCopy") {
            return Err("终止 FastCopy 后等待进程退出超时或失败".to_string());
        }
        if let Some(group) = &self.group {
            let budget = Duration::from_millis(timeout_ms.into()).saturating_sub(start.elapsed());
            group.wait_empty(budget, None)?;
        }
        self.close_stopped_process();
        Ok(())
    }

    fn close_stopped_process(&mut self) {
        if let Some(process) = self.process_handle.take() {
            unsafe {
                let _ = CloseHandle(process);
            }
        }
        self.group.take();
    }

    // Err from spawn authorizes the caller to remove its stage and switch
    // engines. If exit is uncertain, return ownership to the normal wait/abort
    // path instead. Never publish results from a failed suspension handshake.
    fn failed_launch(mut self, detail: String) -> Result<Self> {
        match self.stop(DROP_TERMINATION_WAIT_MS) {
            Ok(()) => Err(Error::ProcessError(detail)),
            Err(error) => {
                let detail = format!("{detail}；尚未确认 FastCopy 停止：{error}");
                log::error!("{detail}");
                self.launch_failure = Some(detail);
                Ok(self)
            }
        }
    }

    // Keep ownership on errors so the caller can explicitly abort and confirm
    // termination before touching its staging area. Drop's bounded wait cannot
    // communicate a timeout to a caller that is about to roll back files.
    pub fn wait(&mut self) -> std::result::Result<FastCopyCompletion, String> {
        self.wait_inner(None, || Ok(()))
    }

    /// Callers MUST abort on error before touching staging. A cancellation
    /// request is not proof of process exit. If Windows still has outstanding
    /// I/O after TerminateProcess, let the caller use abort's bounded wait.
    pub fn wait_with_cancel(
        &mut self,
        cancelled: impl Fn() -> bool,
    ) -> std::result::Result<FastCopyCompletion, String> {
        self.wait_inner(Some(&cancelled), || Ok(()))
    }

    /// Switch the task clock only once the last writer has exited, before
    /// reading the footer or walking directories. Same abort contract as wait_with_cancel.
    pub fn wait_with_verification(
        &mut self,
        cancelled: impl Fn() -> bool,
        begin_verification: impl FnOnce() -> std::result::Result<(), String>,
    ) -> std::result::Result<FastCopyCompletion, String> {
        self.wait_inner(Some(&cancelled), begin_verification)
    }

    fn wait_inner(
        &mut self,
        cancelled: Option<&dyn Fn() -> bool>,
        begin_verification: impl FnOnce() -> std::result::Result<(), String>,
    ) -> std::result::Result<FastCopyCompletion, String> {
        if let Some(detail) = &self.launch_failure {
            return Err(detail.clone());
        }
        let process = self
            .process_handle
            .ok_or_else(|| "FastCopy 进程句柄不可用".to_string())?;
        let interval = if cancelled.is_some() {
            CANCEL_POLL_MS
        } else {
            u32::MAX
        };
        loop {
            match unsafe { WaitForSingleObject(process, interval) } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT if cancelled.is_some() => {
                    if cancelled.is_some_and(|check| check()) {
                        return Err("已请求取消，正在确认 FastCopy 已退出".into());
                    }
                }
                wait => return Err(format!("等待 FastCopy 结束失败：{wait:?}")),
            }
        }
        let mut exit_code = 1u32;
        unsafe { GetExitCodeProcess(process, &mut exit_code) }
            .map_err(|error| format!("读取 FastCopy 退出状态失败：{error}"))?;
        // The task registry can terminate the launcher directly. Keep the
        // handle and list alive until all workers have also left the job.
        let group = self.group.as_ref().ok_or("FastCopy 进程组不可用")?;
        let drain = if exit_code == 0 {
            Duration::from_secs(5)
        } else {
            Duration::ZERO
        };
        group.wait_empty(drain, cancelled)?;
        self.close_stopped_process();
        self.source_list.take();
        if cancelled.is_some_and(|check| check()) {
            return Err("已请求取消，FastCopy 已退出".into());
        }
        if exit_code == 0 {
            begin_verification()?;
        }
        let result = read_operation_log(&self.operation_log.path)
            .and_then(|log| {
                validate_fastcopy_completion_with_bytes(
                    self.command,
                    &self.sources,
                    &self.destination,
                    exit_code == 0,
                    &log,
                    self.reparse,
                    cancelled,
                )
            })
            .map_err(|error| {
                format!(
                    "{error}（退出码 {exit_code}，日志：{}）",
                    self.operation_log.path.display()
                )
            });
        if result.is_err() && !cancelled.is_some_and(|check| check()) {
            self.operation_log.retain = true;
        } else {
            self.operation_log.cleanup();
        }
        result
    }
}

impl Drop for FastCopyJob {
    fn drop(&mut self) {
        if let Err(error) = self.stop(DROP_TERMINATION_WAIT_MS) {
            log::error!("FastCopy exit unconfirmed, retaining job files: {error}");
            self.retain_files();
            if let Some(process) = self.process_handle.take() {
                unsafe {
                    let _ = CloseHandle(process);
                }
            }
        }
    }
}

/// Suspended until commit. The job owns cleanup both before and after resume.
pub struct PreparedFastCopyJob {
    job: FastCopyJob,
    thread: OwnedHandle,
    group: ProcessGroup,
}

impl PreparedFastCopyJob {
    pub fn process_id(&self) -> u32 {
        self.job.process_id
    }

    pub fn commit(mut self) -> Result<FastCopyJob> {
        if let Err(error) = self.group.attach(self.job.process_handle()) {
            return self
                .job
                .failed_launch(format!("无法跟踪 FastCopy 进程组：{error}"));
        }
        self.job.group = Some(self.group);
        let previous = unsafe { ResumeThread(HANDLE(self.thread.as_raw_handle())) };
        if previous == u32::MAX {
            return self.job.failed_launch(format!(
                "resume FastCopy failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if previous != 1 {
            return self
                .job
                .failed_launch(format!("FastCopy 主线程挂起计数异常：{previous}"));
        }
        // Move, don't clone. Dropping the prepared wrapper after resume must
        // never unlink the log (or list) while the child is using it.
        Ok(self.job)
    }
}

/// FastCopy CLI wrapper
#[derive(Debug, Clone)]
pub struct FastCopy {
    /// fastcopy.exe 路径
    exe_path: PathBuf,
}

impl FastCopy {
    /// 创建 FastCopy wrapper，自动查找 fastcopy.exe
    pub fn new() -> Result<Self> {
        Ok(Self {
            exe_path: find_fastcopy_exe()?,
        })
    }

    /// Explicit selections must identify a local FastCopy entry point. Never
    /// turn a stale relative setting into an executable under the current folder.
    pub fn with_exe_path<P: Into<PathBuf>>(exe_path: P) -> Result<Self> {
        let exe_path = exe_path.into();
        validate_engine_image(&exe_path)?;
        Ok(Self { exe_path })
    }

    /// Resolve optional acceleration for status and transfers. A stale setting
    /// can fall through only to a verified, machine-wide installation.
    pub fn resolve_background(configured: Option<&Path>) -> Result<Self> {
        if let Some(path) = configured {
            if let Ok(engine) = Self::with_exe_path(path) {
                if engine.background_command_path().is_ok() {
                    return Ok(engine);
                }
            }
        }
        Self::new()
    }

    /// 获取 exe 路径
    pub fn exe_path(&self) -> &Path {
        &self.exe_path
    }

    /// 异步执行 FastCopy 命令
    ///
    /// # 参数
    /// - `cmd`: 操作类型（copy/move/delete/sync/verify）
    /// - `sources`: 源路径列表
    /// - `dest`: 目标路径（delete 时为 None）
    /// - `options`: 执行选项
    /// - `progress_tx`: 进度通知通道（可选）
    pub async fn run(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        dest: Option<&Path>,
        options: &FastCopyOptions,
        progress_tx: Option<watch::Sender<FastCopyProgress>>,
    ) -> Result<FastCopyResult> {
        let args = self.build_args(cmd, sources, dest, options)?;
        let command_path = self.background_command_path()?;
        check_command_length(&command_path, &args)?;
        log::info!(
            "FastCopy run: {} sources={}",
            command_path.display(),
            sources.len()
        );

        let start = std::time::Instant::now();

        let mut command = TokioCommand::from(background_command(&command_path));
        let mut child = command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::ProcessError(format!("spawn fastcopy failed: {e}")))?;

        let pid = child.id();
        log::info!("FastCopy started, pid={:?}", pid);

        // 通知启动
        if let Some(tx) = &progress_tx {
            let _ = tx.send(FastCopyProgress {
                running: true,
                ..Default::default()
            });
        }

        // 后台任务：解析 stdout 获取进度（FastCopy 输出有限）
        let stdout_task = tokio::spawn(drain_output(child.stdout.take(), progress_tx.clone()));
        let stderr_task = tokio::spawn(drain_output(child.stderr.take(), None));

        let status = child.wait().await;
        if status.is_err() {
            stdout_task.abort();
            stderr_task.abort();
        }
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();

        // A late progress line must never re-enable running after completion.
        if let Some(tx) = &progress_tx {
            let _ = tx.send(FastCopyProgress {
                running: false,
                ..Default::default()
            });
        }

        let status =
            status.map_err(|e| Error::ProcessError(format!("wait fastcopy failed: {e}")))?;

        let exit_code = status.code().unwrap_or(-1);
        let success = status.success();
        let duration = start.elapsed();

        log::info!(
            "FastCopy done: exit_code={}, success={}, duration={:?}",
            exit_code,
            success,
            duration
        );

        Ok(FastCopyResult {
            exit_code,
            success,
            duration,
            stdout,
            stderr,
        })
    }

    /// 启动一个由调用方监控的 FastCopy 进程。
    ///
    /// Shell 接管链路用它在回复 Explorer 之前确认进程已成功创建，避免先返回
    /// handled=true、随后才发现可执行文件无法启动而吞掉原生复制操作。
    pub fn spawn_process(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        dest: Option<&Path>,
        options: &FastCopyOptions,
    ) -> Result<Child> {
        let args = self.build_args(cmd, sources, dest, options)?;
        let command_path = self.background_command_path()?;
        check_command_length(&command_path, &args)?;
        log::info!(
            "FastCopy spawn: {} sources={}",
            command_path.display(),
            sources.len()
        );
        background_command(command_path)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| Error::ProcessError(format!("spawn fastcopy failed: {error}")))
    }

    /// 返回 Err 时未创建进程或已确认其停止。Ok 移交进程所有权，
    /// 调用方仍须等待最终结果，等待失败时必须先 abort 再处理暂存区。
    pub fn spawn_background_job(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        options: &FastCopyOptions,
    ) -> Result<FastCopyJob> {
        self.prepare_background_job(cmd, sources, destination, options)?
            .commit()
    }

    pub fn prepare_background_job(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        options: &FastCopyOptions,
    ) -> Result<PreparedFastCopyJob> {
        // wait() must account for every top-level result. A drive root or
        // share root has no basename, so it cannot satisfy that contract.
        if cmd != FastCopyCmd::Delete && sources.iter().any(|source| source.file_name().is_none()) {
            return Err(Error::InvalidSource("源项目缺少可核验的目标名称".into()));
        }
        let command_path = self.background_command_path()?;
        let operation_log = create_operation_log()?;
        let mut background_options = options.clone();
        background_options.no_ui = true;
        background_options.force_close = true;
        background_options.errlog = Some(operation_log.path.clone());
        let mut args = self.build_args(cmd, sources, Some(destination), &background_options)?;
        let source_list = prepare_large_copy(
            &command_path,
            cmd,
            &mut args,
            sources.len(),
            &operation_log.path,
        )?;
        let group = ProcessGroup::new()
            .map_err(|error| Error::ProcessError(format!("无法建立 FastCopy 进程组：{error}")))?;
        let (process_handle, thread_handle, process_id) =
            create_suspended_process(command_path, &args)?;
        Ok(PreparedFastCopyJob {
            group,
            // CreateProcessW returned a new, exclusively owned handle.
            thread: unsafe { OwnedHandle::from_raw_handle(thread_handle.0) },
            job: FastCopyJob {
                process_handle: Some(process_handle),
                group: None,
                launch_failure: None,
                process_id,
                command: cmd,
                sources: sources.to_vec(),
                destination: destination.to_path_buf(),
                reparse: options.reparse,
                operation_log,
                source_list,
            },
        })
    }

    /// 同步执行（阻塞当前线程）
    pub fn run_blocking(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        dest: Option<&Path>,
        options: &FastCopyOptions,
    ) -> Result<FastCopyResult> {
        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| Error::ProcessError(format!("create runtime failed: {e}")))?;
        rt.block_on(self.run(cmd, sources, dest, options, None))
    }

    /// 构建 FastCopy 命令行参数
    fn build_args(
        &self,
        cmd: FastCopyCmd,
        sources: &[PathBuf],
        dest: Option<&Path>,
        options: &FastCopyOptions,
    ) -> Result<Vec<String>> {
        if sources.is_empty() {
            return Err(Error::InvalidSource("no source paths".to_string()));
        }
        if cmd != FastCopyCmd::Delete && dest.is_none() {
            return Err(Error::InvalidDestination(
                "destination required for this command".into(),
            ));
        }
        let mut args = Vec::new();

        // FastCopy 的命令行格式是：选项 + 独立源路径 + 最后的 /to=目标。
        // /src=、/dst= 和 /overwrite= 均不是 FastCopy 官方参数。
        let command = match (cmd, options.overwrite) {
            (FastCopyCmd::Copy, OverwriteMode::True) => "force_copy",
            (FastCopyCmd::Copy, OverwriteMode::False) => "noexist_only",
            (FastCopyCmd::Copy, OverwriteMode::Latest) => "update",
            (FastCopyCmd::Move, OverwriteMode::False) => "move_noexist",
            (FastCopyCmd::Move, OverwriteMode::Latest) => {
                return Err(Error::Config(
                    "FastCopy 不支持仅移动较新的文件，已阻止无条件覆盖".into(),
                ))
            }
            (FastCopyCmd::Sync, OverwriteMode::Latest) => "sync_update",
            (FastCopyCmd::Sync, OverwriteMode::False) => {
                return Err(Error::Config(
                    "FastCopy 同步不支持禁止覆盖，已停止执行".into(),
                ))
            }
            _ => cmd.as_str(),
        };
        args.push(format!("/cmd={command}"));

        // 缓冲区
        if options.bufsize > 0 {
            args.push(format!("/bufsize={}", options.bufsize));
        }
        args.push(format!(
            "/estimate={}",
            if options.estimate { "TRUE" } else { "FALSE" }
        ));
        args.push(format!("/disk_mode={}", options.disk_mode.as_str()));
        args.push(format!("/speed={}", options.speed_mode.as_str()));
        if options.low_io {
            args.push("/low_io".to_string());
        } else {
            args.push("/low_io=FALSE".to_string());
        }
        // 验证
        if options.verify {
            args.push("/verify".to_string());
        } else {
            args.push("/verify=FALSE".to_string());
        }

        // UI 控制
        if options.no_ui {
            args.push("/no_ui".to_string());
        }
        args.push("/balloon=FALSE".to_string());
        if options.force_close {
            args.push("/force_close".to_string());
        } else if options.close {
            args.push("/auto_close".to_string());
        }

        // ACL / 流 / 重解析点
        if options.acl {
            args.push("/acl".to_string());
        } else {
            args.push("/acl=FALSE".to_string());
        }
        if options.stream {
            args.push("/stream".to_string());
        } else {
            args.push("/stream=FALSE".to_string());
        }
        if options.reparse {
            args.push("/reparse".to_string());
        } else {
            args.push("/reparse=FALSE".to_string());
        }

        // 日志
        if let Some(errlog) = &options.errlog {
            args.push("/log".to_string());
            args.push(format!("/logfile={}", path_argument(errlog)?));
        }
        if let Some(filelog) = &options.filelog {
            args.push(format!("/filelog={}", path_argument(filelog)?));
        }

        let mut names = HashSet::new();
        for source in sources {
            let path =
                path_argument(source).map_err(|error| Error::InvalidSource(error.to_string()))?;
            if cmd != FastCopyCmd::Delete {
                if let Some(name) = source.file_name().and_then(OsStr::to_str) {
                    if !names.insert(name.to_lowercase()) {
                        return Err(Error::InvalidSource(format!(
                            "多个源项目的目标名称相同：{name}"
                        )));
                    }
                }
            }
            // A leading slash would be parsed as another FastCopy switch.
            args.push(if path.starts_with('/') {
                path.replace('/', "\\")
            } else {
                path.to_owned()
            });
        }

        // FastCopy 要求 /to= 是最后一个参数。
        if let Some(dest) = dest.filter(|_| cmd != FastCopyCmd::Delete) {
            // A bare drive designator denotes a drive-relative location. Never
            // silently turn it into a volume root, especially for /cmd=sync.
            if drive_letter(dest).is_some() && !dest.has_root() && dest.components().count() == 1 {
                return Err(Error::InvalidDestination(
                    "请指定包含根目录的完整盘符路径".into(),
                ));
            }
            let mut destination = path_argument(dest)
                .map_err(|error| Error::InvalidDestination(error.to_string()))?
                .replace('/', "\\");
            if !destination.ends_with('\\') {
                destination.push('\\');
            }
            args.push(format!("/to={destination}"));
        }

        Ok(args)
    }

    /// A GUI process may forward the operation and exit before it finishes.
    /// Revalidate the console image at the launch boundary after any queue wait.
    pub fn background_command_path(&self) -> Result<PathBuf> {
        let path = if self
            .exe_path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("FastCopy.exe"))
        {
            self.exe_path.with_file_name("fcp.exe")
        } else {
            self.exe_path.clone()
        };
        validate_engine_image(&path)?;
        path_argument(&path)?;
        Ok(path)
    }

    /// 获取版本信息
    pub async fn version(&self) -> Result<String> {
        validate_engine_image(&self.exe_path)?;
        let mut command = TokioCommand::from(background_command(&self.exe_path));
        let output = command
            .arg("/version")
            .output()
            .await
            .map_err(|e| Error::ProcessError(format!("get version failed: {e}")))?;
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

fn path_argument(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|text| !text.is_empty() && !text.contains(['\0', '\r', '\n', '"']))
        .ok_or_else(|| Error::ProcessError("无法将路径无损传给 FastCopy".into()))
}

fn command_units(executable: &Path, args: &[String]) -> Result<usize> {
    // Always quote argv[0], just like std::process::Command. Each argument
    // has one preceding space. Path arguments never contain embedded quotes.
    let mut units = path_argument(executable)?.encode_utf16().count() + 3;
    for arg in args {
        units += 1 + arg.encode_utf16().count();
        if arg.is_empty() || arg.contains(char::is_whitespace) {
            units += 2 + arg.len() - arg.trim_end_matches('\\').len();
        }
        if units > MAX_COMMAND_UNITS {
            break;
        }
    }
    Ok(units)
}

fn check_command_length(executable: &Path, args: &[String]) -> Result<()> {
    if command_units(executable, args)? > MAX_COMMAND_UNITS {
        return Err(Error::ProcessError(
            "FastCopy 命令行过长，请减少源项目或缩短路径".into(),
        ));
    }
    Ok(())
}

// Only the tracked copy path can guarantee that a list remains available to
// the child until exit and independently verify every expected top-level item.
fn prepare_large_copy(
    executable: &Path,
    command: FastCopyCmd,
    args: &mut Vec<String>,
    count: usize,
    log_path: &Path,
) -> Result<Option<JobFile>> {
    if command_units(executable, args)? <= MAX_COMMAND_UNITS {
        return Ok(None);
    }
    if command != FastCopyCmd::Copy {
        return Err(Error::ProcessError(
            "FastCopy 命令行过长，请减少源项目或缩短路径".into(),
        ));
    }
    let path = log_path.with_extension("sources.txt");
    let option = format!("/srcfile={}", path_argument(&path)?);
    let Some((_, options_and_sources)) = args
        .split_last()
        .filter(|(last, _)| last.starts_with("/to="))
    else {
        return Err(Error::InvalidDestination(
            "FastCopy 缺少末尾目标参数".into(),
        ));
    };
    let end = options_and_sources.len();
    let start = end
        .checked_sub(count)
        .ok_or_else(|| Error::InvalidSource("FastCopy 源数量不符".into()))?;
    let mut contents = Vec::new();
    for source in &args[start..end] {
        if source.trim() != source {
            return Err(Error::InvalidSource(
                "源路径首尾含空白，无法安全写入 FastCopy 列表".into(),
            ));
        }
        contents.extend_from_slice(source.as_bytes());
        contents.extend_from_slice(b"\r\n");
    }
    args.splice(start..end, [option]);
    check_command_length(executable, args)?;
    let (mut list, mut file) = JobFile::create(&path)?;
    let written = file.write_all(&contents);
    drop(file);
    written?;
    // Re-open read-only so FastCopy need not share write access. Check for
    // changes during the handoff and deny writes/deletion until process exit.
    let mut reader = retry_job_file_io(|| {
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
    })?;
    let mut actual = Vec::new();
    Read::by_ref(&mut reader)
        .take(contents.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    if actual != contents {
        return Err(Error::ProcessError("FastCopy 源列表回读不一致".into()));
    }
    list.reader = Some(reader);
    Ok(Some(list))
}

fn create_suspended_process(executable: PathBuf, args: &[String]) -> Result<(HANDLE, HANDLE, u32)> {
    let executable_wide = executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut command_line = std::iter::once(format!("\"{}\"", path_argument(&executable)?))
        .chain(args.iter().map(|argument| quote_windows_argument(argument)))
        .collect::<Vec<_>>()
        .join(" ")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    if command_line.len() > MAX_COMMAND_UNITS {
        return Err(Error::ProcessError(
            "FastCopy 命令行超出 Windows 长度限制".into(),
        ));
    }
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(executable_wide.as_ptr()),
            PWSTR(command_line.as_mut_ptr()),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(WIN_CREATE_NO_WINDOW.0 | CREATE_SUSPENDED.0),
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
    }
    .map_err(process_creation_error)?;
    Ok((process.hProcess, process.hThread, process.dwProcessId))
}

fn quote_windows_argument(argument: &str) -> String {
    if !argument.is_empty()
        && !argument
            .chars()
            .any(|character| character.is_whitespace() || character == '"')
    {
        return argument.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for character in argument.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }
        if character == '"' {
            quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
            quoted.push('"');
        } else {
            quoted.push_str(&"\\".repeat(backslashes));
            quoted.push(character);
        }
        backslashes = 0;
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

impl Default for FastCopy {
    fn default() -> Self {
        Self::new().unwrap_or_else(|_| Self {
            exe_path: PathBuf::new(),
        })
    }
}

fn engine_path_shape(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && path.components().skip(1).all(|part| match part {
            Component::RootDir => true,
            Component::Normal(name) => !name.encode_wide().any(|c| c == 0 || c == b':' as u16),
            _ => false,
        })
        && path.file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("fcp.exe") || name.eq_ignore_ascii_case("FastCopy.exe")
        })
}

fn validate_engine_image(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::{
        GetBinaryTypeW, GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let invalid = || Error::FastCopyNotFound(path.display().to_string());
    if !engine_path_shape(path) {
        return Err(invalid());
    }
    let root = path.ancestors().last().ok_or_else(invalid)?;
    let root: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    // DRIVE_FIXED only. Reject junctions and symbolic links before following
    // the next component. GetBinaryTypeW inspects the file without running it.
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
        return Err(invalid());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        let metadata = current.symlink_metadata().map_err(|_| invalid())?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || (current == path && !metadata.is_file())
        {
            return Err(invalid());
        }
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut kind = 0;
    if unsafe { GetBinaryTypeW(PCWSTR(wide.as_ptr()), &mut kind) }.is_err()
        || !matches!(kind, 0 | 6)
    // SCS_32BIT_BINARY / SCS_64BIT_BINARY
    {
        return Err(invalid());
    }
    Ok(())
}

/// No PATH, process directory, removable drive or environment override search.
/// A GUI-only installation must not hide a later working console installation.
pub fn find_fastcopy_exe() -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86,
        SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY,
    };
    let mut checked = HashSet::new();
    for id in [
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_ProgramFilesX64,
    ] {
        let Ok(folder) = (unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY, None) }) else {
            continue;
        };
        let root = PathBuf::from(unsafe { OsString::from_wide(folder.as_wide()) });
        unsafe { CoTaskMemFree(Some(folder.0.cast())) };
        let console = root.join("FastCopy").join("fcp.exe");
        if checked.insert(console.clone()) && validate_engine_image(&console).is_ok() {
            return Ok(console);
        }
    }
    Err(Error::FastCopyNotFound(
        "本机未检测到可用的 FastCopy 控制台程序".into(),
    ))
}

struct JobFile {
    path: PathBuf,
    reader: Option<File>,
    retain: bool,
}

impl JobFile {
    fn create(path: &Path) -> Result<(Self, File)> {
        let file = File::create_new(path)?;
        Ok((
            Self {
                path: path.to_owned(),
                reader: None,
                retain: false,
            },
            file,
        ))
    }

    fn cleanup(&mut self) {
        self.reader.take();
        if !self.retain {
            self.retain = true;
            if let Err(error) = retry_job_file_io(|| std::fs::remove_file(&self.path)) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::warn!(
                        "FastCopy temporary file cleanup failed for {:?}: {error}",
                        self.path.file_name()
                    );
                }
            }
        }
    }
}

impl Drop for JobFile {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn create_operation_log() -> Result<JobFile> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_LOG: AtomicU64 = AtomicU64::new(1);

    let preferred_root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("FluentCopy")
        .join("logs");
    let root = ensure_log_root(preferred_root)?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!(
        "fastcopy-{timestamp}-{}-{}.log",
        std::process::id(),
        NEXT_LOG.fetch_add(1, Ordering::Relaxed)
    );
    // create_dir_all can succeed for an existing but read-only directory.
    let (log, _) = match JobFile::create(&root.join(&name)) {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let fallback = std::env::temp_dir().join("FluentCopy").join("logs");
            std::fs::create_dir_all(&fallback)?;
            JobFile::create(&fallback.join(name))?
        }
        result => result?,
    };
    Ok(log)
}

fn ensure_log_root(preferred_root: PathBuf) -> Result<PathBuf> {
    match std::fs::create_dir_all(&preferred_root) {
        Ok(()) => Ok(preferred_root),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
            ) =>
        {
            let fallback = std::env::temp_dir().join("FluentCopy").join("logs");
            std::fs::create_dir_all(&fallback)?;
            Ok(fallback)
        }
        Err(error) => Err(error.into()),
    }
}

async fn drain_output(
    stream: Option<impl AsyncRead + Unpin>,
    progress: Option<watch::Sender<FastCopyProgress>>,
) -> String {
    let Some(stream) = stream else {
        return String::new();
    };
    let mut reader = BufReader::new(stream);
    let mut output = Vec::new();
    // lines() stops at the first non-UTF-8 filename in a legacy console
    // code page. Keep draining the pipe even if a display line is lossy.
    loop {
        let start = output.len();
        match reader.read_until(b'\n', &mut output).await {
            Ok(0) => break,
            Err(error) => {
                log::warn!("FastCopy output read failed: {error}");
                break;
            }
            Ok(_) => {}
        }
        if let Some(tx) = &progress {
            let line = String::from_utf8_lossy(&output[start..]);
            if let Some(value) = parse_progress_line(line.trim_end_matches(['\r', '\n'])) {
                let _ = tx.send(value);
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 解析 FastCopy 输出行获取进度（FastCopy 输出有限，主要是错误信息）
fn parse_progress_line(line: &str) -> Option<FastCopyProgress> {
    // FastCopy stdout 输出格式：
    // "FastCopy x.y.z" (启动信息)
    // "Source : ..." (源路径信息)
    // "Dest : ..." (目标路径信息)
    // "Total read  : NNN bytes" (总读取)
    // "Total write : NNN bytes" (总写入)
    // "Current : path" (当前文件)
    // "Error  : ..." (错误)
    // 这里只做简单解析，实际进度可能需要从窗口标题或日志文件获取

    if let Some(rest) = line.strip_prefix("Current : ") {
        return Some(FastCopyProgress {
            current_file: rest.to_string(),
            running: true,
            ..Default::default()
        });
    }

    if let Some(rest) = line.strip_prefix("Total read  : ") {
        if let Some(bytes) = parse_bytes(rest) {
            return Some(FastCopyProgress {
                processed_bytes: bytes,
                running: true,
                ..Default::default()
            });
        }
    }

    if let Some(rest) = line.strip_prefix("Total write : ") {
        if let Some(bytes) = parse_bytes(rest) {
            return Some(FastCopyProgress {
                total_bytes: bytes,
                running: true,
                ..Default::default()
            });
        }
    }

    None
}

fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let s = s.trim_end_matches("bytes").trim();
    // FastCopy 输出 "1,234,567" 这样带逗号的数字
    let s: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_retry_requires_a_transient_os_error() {
        for (code, retry) in [
            (32, true),
            (33, true),
            (170, true),
            (1237, true),
            (5, false),
            (193, false),
            (206, false),
        ] {
            let error =
                windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(code));
            assert_eq!(
                is_retryable_fastcopy_launch_error(&process_creation_error(error)),
                retry
            );
        }
        assert!(!is_retryable_fastcopy_launch_error(&Error::InvalidSource(
            "busy".into()
        )));
        assert!(!is_retryable_fastcopy_launch_error(&Error::ProcessError(
            "32".into()
        )));
    }

    #[test]
    fn cancellation_stops_verification_before_querying_next_source() {
        let result = validate_fastcopy_completion_with_bytes(
            FastCopyCmd::Copy,
            &[PathBuf::from("unread")],
            Path::new("unused"),
            true,
            "Result : (ErrFiles : 0 / ErrDirs : 0)",
            true,
            Some(&|| true),
        );
        assert!(result.unwrap_err().contains("已取消"));
    }

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy 参数 🚀-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn discovery_rejects_ambiguous_and_non_executable_paths() {
        for path in [
            r"fcp.exe",
            r".\FastCopy.exe",
            r"C:fcp.exe",
            r"C:\old\..\fcp.exe",
            r"\\host\app\fcp.exe",
            r"C:\dir\custom.exe",
            r"C:\dir:stream\fcp.exe",
        ] {
            assert!(!engine_path_shape(Path::new(path)), "{path}");
        }
        assert!(engine_path_shape(Path::new(r"C:\工具\FCP.EXE")));
        let root = fixture();
        let gui = root.join("FastCopy.exe");
        let console = root.join("fcp.exe");
        let engine = FastCopy {
            exe_path: gui.clone(),
        };
        File::create_new(&gui).unwrap();
        assert!(engine.background_command_path().is_err());
        File::create_new(&console).unwrap();
        assert!(FastCopy::with_exe_path(&gui).is_err());
        assert!(engine.background_command_path().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paths_keep_unicode_and_unc_but_never_silently_change_names() {
        use std::os::windows::ffi::OsStringExt;
        let engine = FastCopy {
            exe_path: r"C:\app\fcp.exe".into(),
        };
        let options = FastCopyOptions::default();
        let dest = Path::new(r"\\?\UNC\server\share\新 目录");
        let build = |sources: &[PathBuf]| {
            engine.build_args(FastCopyCmd::Copy, sources, Some(dest), &options)
        };
        let src = PathBuf::from(r"\\?\C:\路径 🚀\图像;2.jpg");
        let args = build(std::slice::from_ref(&src)).unwrap();
        assert_eq!(args[args.len() - 2], src.to_str().unwrap());
        assert_eq!(args.last().unwrap(), r"/to=\\?\UNC\server\share\新 目录\");
        assert!(build(&[PathBuf::from(std::ffi::OsString::from_wide(&[0xd800]))]).is_err());
        assert!(build(&["C:\\x\0y".into()]).is_err());
        assert!(build(&["C:\\x\r\ny".into()]).is_err());
        assert!(build(&[r"C:\a\item.txt".into(), r"D:\b\ITEM.TXT".into()]).is_err());
        assert!(build(&[]).is_err());
        let args = build(&["//server/share/ok.txt".into()]).unwrap();
        assert_eq!(args[args.len() - 2], r"\\server\share\ok.txt");
    }

    #[test]
    fn unsupported_overwrite_requests_cannot_fall_through_to_a_destructive_mode() {
        let engine = FastCopy {
            exe_path: r"C:\app\fcp.exe".into(),
        };
        let build = |cmd, overwrite| {
            engine.build_args(
                cmd,
                &[r"C:\data".into()],
                Some(Path::new(r"D:\dest")),
                &FastCopyOptions {
                    overwrite,
                    ..Default::default()
                },
            )
        };
        assert!(build(FastCopyCmd::Move, OverwriteMode::Latest).is_err());
        assert!(build(FastCopyCmd::Sync, OverwriteMode::False).is_err());
        assert_eq!(
            build(FastCopyCmd::Sync, OverwriteMode::Latest).unwrap()[0],
            "/cmd=sync_update"
        );
        assert_eq!(
            build(FastCopyCmd::Move, OverwriteMode::False).unwrap()[0],
            "/cmd=move_noexist"
        );
        assert!(!build(FastCopyCmd::Delete, OverwriteMode::True)
            .unwrap()
            .iter()
            .any(|arg| arg.starts_with("/to=")));
    }

    #[test]
    fn length_includes_quotes_surrogate_pairs_trailing_slashes_and_terminator() {
        let exe = Path::new(r"C:\程序\fcp.exe");
        let mut args = vec![r"/to=D:\资料 🚀\".to_string()];
        let rendered = format!(
            "\"{}\" {}\0",
            exe.display(),
            quote_windows_argument(&args[0])
        );
        let initial = rendered.encode_utf16().count();
        assert_eq!(command_units(exe, &args).unwrap(), initial);
        args.insert(0, "x".repeat(MAX_COMMAND_UNITS - initial - 1));
        assert!(check_command_length(exe, &args).is_ok());
        args[0].push('x');
        assert!(check_command_length(exe, &args).is_err());
    }

    #[test]
    fn oversized_copy_list_preserves_order_and_cleans_up_before_launch() {
        let root = fixture();
        let log = root.join("operation.log");
        let list = log.with_extension("sources.txt");
        let engine = FastCopy {
            exe_path: root.join("fcp.exe"),
        };
        let sources = (0..1024)
            .map(|n| PathBuf::from(format!(r"\\server\share\测试 目录\图片 🚀 {n:05}.png")))
            .collect::<Vec<_>>();
        let build = |paths: &[PathBuf]| {
            engine
                .build_args(
                    FastCopyCmd::Copy,
                    paths,
                    Some(Path::new(r"D:\目标")),
                    &FastCopyOptions::default(),
                )
                .unwrap()
        };
        let mut small = build(&sources[..1]);
        assert!(
            prepare_large_copy(&engine.exe_path, FastCopyCmd::Copy, &mut small, 1, &log)
                .unwrap()
                .is_none()
        );
        assert!(!list.exists());
        let mut args = build(&sources);
        let (owned_log, handle) = JobFile::create(&log).unwrap();
        drop(handle);
        assert!(JobFile::create(&log).is_err());
        let owned_list = prepare_large_copy(
            &engine.exe_path,
            FastCopyCmd::Copy,
            &mut args,
            sources.len(),
            &log,
        )
        .unwrap()
        .unwrap();
        assert_eq!(args[args.len() - 2], format!("/srcfile={}", list.display()));
        assert_eq!(args.last().unwrap(), r"/to=D:\目标\");
        assert_eq!(
            std::fs::read_to_string(&list)
                .unwrap()
                .lines()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            sources
        );
        assert!(OpenOptions::new().write(true).open(&list).is_err());
        // Simulate an early return on CreateProcessW failure. No child is started.
        drop((owned_list, owned_log));
        assert!(!list.exists() && !log.exists());
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn incomplete_or_skipped_directory_results_are_not_success() {
        let ok = "Result : (ErrFiles : 0 / ErrDirs : 0) at 2026/12/12";
        assert!(validate_operation_log(ok, true).is_ok());
        for line in [
            "",
            "No Errors",
            "Result : (ErrFiles : 0 / ErrDirs : 0",
            "Result: (ErrFiles:0 / ErrDirs:1)",
            "Result : (ErrFiles : ? / ErrDirs : 0)",
        ] {
            assert!(validate_operation_log(line, true).is_err());
        }
        assert!(validate_operation_log(&format!("SkipFiles = 0 (1)\n{ok}"), true).is_err());
        assert!(validate_operation_log(&format!("{ok}\n{ok}"), true).is_err());
        let root = fixture();
        let log = root.join("result.log");
        assert!(read_operation_log(&log).is_err());
        std::fs::write(&log, [b"\xff\r\n".as_slice(), ok.as_bytes()].concat()).unwrap();
        assert!(validate_operation_log(&read_operation_log(&log).unwrap(), true).is_ok());
        std::fs::write(
            &log,
            format!("\u{feff}{ok}")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(validate_operation_log(&read_operation_log(&log).unwrap(), true).is_ok());
        let source = root.join("src").join("folder");
        let dest = root.join("dest");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("folder"), b"").unwrap();
        let check = || {
            validate_fastcopy_completion(
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &dest,
                true,
                ok,
            )
        };
        assert!(check().is_err());
        std::fs::create_dir_all(&source).unwrap();
        assert!(check().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_cmd_as_str() {
        assert_eq!(FastCopyCmd::Copy.as_str(), "force_copy");
        assert_eq!(FastCopyCmd::Move.as_str(), "move");
        assert_eq!(FastCopyCmd::Delete.as_str(), "delete");
    }

    #[test]
    fn test_build_args_copy() {
        let fc = FastCopy {
            exe_path: PathBuf::from("fastcopy.exe"),
        };
        let options = FastCopyOptions::default();
        let args = fc
            .build_args(
                FastCopyCmd::Copy,
                &[PathBuf::from("C:\\src")],
                Some(Path::new("D:\\dst")),
                &options,
            )
            .unwrap();

        assert!(args.contains(&"/cmd=force_copy".to_string()));
        assert!(args.contains(&"C:\\src".to_string()));
        assert_eq!(args.last(), Some(&"/to=D:\\dst\\".to_string()));
        assert!(args.contains(&"/auto_close".to_string()));
        assert!(!args.contains(&"/force_close".to_string()));
        assert!(args.contains(&"/verify=FALSE".to_string()));
        assert!(args.contains(&"/estimate=FALSE".to_string()));
        assert!(args.contains(&"/disk_mode=auto".to_string()));
        assert!(args.contains(&"/speed=full".to_string()));
        assert!(args.contains(&"/low_io=FALSE".to_string()));
        assert!(args.contains(&"/balloon=FALSE".to_string()));
        assert!(args.contains(&"/acl=FALSE".to_string()));
    }

    #[test]
    fn test_build_args_delete() {
        let fc = FastCopy {
            exe_path: PathBuf::from("fastcopy.exe"),
        };
        let options = FastCopyOptions::default();
        let args = fc
            .build_args(
                FastCopyCmd::Delete,
                &[PathBuf::from("C:\\to_delete")],
                None,
                &options,
            )
            .unwrap();

        assert!(args.contains(&"/cmd=delete".to_string()));
        assert!(args.contains(&"C:\\to_delete".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("/to=")));
    }

    #[test]
    fn test_parse_bytes() {
        assert_eq!(parse_bytes("1,234,567 bytes"), Some(1234567));
        assert_eq!(parse_bytes("1234"), Some(1234));
        assert_eq!(parse_bytes("0 bytes"), Some(0));
    }

    #[test]
    fn suspended_process_command_line_quotes_spaces_and_trailing_slashes() {
        assert_eq!(quote_windows_argument("plain"), "plain");
        assert_eq!(quote_windows_argument("two words"), "\"two words\"");
        assert_eq!(
            quote_windows_argument("C:\\folder with space\\"),
            "\"C:\\folder with space\\\\\""
        );
    }

    #[test]
    fn inaccessible_preferred_log_location_falls_back_to_temp() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-log-root-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&root, b"not a directory").unwrap();
        let selected = ensure_log_root(root.clone()).unwrap();
        assert!(selected.ends_with(Path::new("FluentCopy").join("logs")));
        assert_ne!(selected, root);
        std::fs::remove_file(root).unwrap();
    }

    #[test]
    fn test_parse_progress_line() {
        let p = parse_progress_line("Current : C:\\test.txt");
        assert_eq!(p.unwrap().current_file, "C:\\test.txt");

        let p = parse_progress_line("Total read  : 1,234,567 bytes");
        assert_eq!(p.unwrap().processed_bytes, 1234567);
    }

    #[tokio::test]
    async fn legacy_output_does_not_hide_later_progress() {
        let (tx, rx) = watch::channel(FastCopyProgress::default());
        let output = drain_output(
            Some(b"file: \x80\r\nCurrent : C:\\ok.txt\r\n".as_slice()),
            Some(tx),
        )
        .await;
        assert!(output.ends_with("Current : C:\\ok.txt\r\n"));
        assert_eq!(rx.borrow().current_file, r"C:\ok.txt");
    }

    #[test]
    fn destination_handoff_requires_create_permission() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-access-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let writable = root.join("destination");
        let source_file = root.join("source.txt");
        let source_directory = root.join("source-folder");
        std::fs::create_dir_all(&writable).unwrap();
        std::fs::create_dir(&source_directory).unwrap();
        std::fs::write(&source_file, b"permission probe").unwrap();

        assert_eq!(
            destination_handoff_access(&writable, std::slice::from_ref(&source_file)),
            Ok(DestinationHandoffAccess::Direct),
        );
        assert_eq!(
            destination_handoff_access(&writable, std::slice::from_ref(&source_directory)),
            Ok(DestinationHandoffAccess::Direct),
        );
        assert_eq!(
            destination_handoff_access(&writable, &[source_file.clone(), source_directory]),
            Ok(DestinationHandoffAccess::Direct),
        );
        std::fs::remove_dir_all(&writable).unwrap();

        assert!(destination_handoff_access(&writable, &[source_file]).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn destination_preflight_never_stats_each_source_on_the_explorer_handshake_path() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-destination-only-preflight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let missing_sources = (0..256)
            .map(|index| root.join("missing").join(format!("item-{index}.bin")))
            .collect::<Vec<_>>();

        assert_eq!(
            destination_handoff_access(&root, &missing_sources).unwrap(),
            DestinationHandoffAccess::Direct,
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_fixed_drive_access_denial_requests_managed_elevation() {
        const HRESULT_ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;
        const HRESULT_PRIVILEGE_NOT_HELD: i32 = 0x8007_0522_u32 as i32;

        assert!(destination_access_error_requires_elevation(
            Path::new(r"C:\"),
            HRESULT_ACCESS_DENIED,
        ));
        assert!(destination_access_error_requires_elevation(
            Path::new(r"D:\protected"),
            HRESULT_PRIVILEGE_NOT_HELD,
        ));
        assert!(!destination_access_error_requires_elevation(
            Path::new(r"\\server\share"),
            HRESULT_ACCESS_DENIED,
        ));
        assert!(!destination_access_error_requires_elevation(
            Path::new(r"C:\"),
            0x8007_0003_u32 as i32,
        ));
    }

    #[test]
    fn completion_requires_the_expected_destination_item() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-outcome-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("item.txt");
        std::fs::write(&source, b"test").unwrap();

        assert!(validate_fastcopy_completion(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
            true,
            "Result : (ErrFiles : 0 / ErrDirs : 0)",
        )
        .is_err());

        std::fs::write(destination.join("item.txt"), b"test").unwrap();
        assert!(validate_fastcopy_completion(
            FastCopyCmd::Copy,
            &[source],
            &destination,
            true,
            "Result : (ErrFiles : 0 / ErrDirs : 0)",
        )
        .is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_rejects_fastcopy_error_log_even_with_zero_exit() {
        assert!(validate_fastcopy_completion(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\rl2.png")],
            Path::new(r"C:\"),
            true,
            "CreateFile(拒绝访问。5) : C:\\rl2.png\nResult : (ErrFiles : 1 / ErrDirs : 0)",
        )
        .is_err());
    }

    #[test]
    fn completion_rejects_a_preexisting_truncated_target_file() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-truncated-outcome-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("payload.bin");
        std::fs::write(&source, b"ten-bytes!").unwrap();
        std::fs::write(destination.join("payload.bin"), b"").unwrap();

        let result = validate_fastcopy_completion(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
            true,
            "Result : (ErrFiles : 0 / ErrDirs : 0)",
        );
        assert!(result.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires FastCopy; only creates an isolated temporary fixture"]
    fn real_tiny_file_completion_reports_payload_not_process_io() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-tiny-metrics-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("tiny.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, [b'x'; 110]).unwrap();
        let mut job = FastCopy::new()
            .unwrap()
            .spawn_background_job(
                FastCopyCmd::Copy,
                &[source],
                &destination,
                &FastCopyOptions::default(),
            )
            .unwrap();
        let completion = job.wait().unwrap();
        assert_eq!(
            std::fs::read(destination.join("tiny.txt")).unwrap(),
            [b'x'; 110]
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(completion.written_bytes, Some(110));
    }

    #[test]
    #[ignore = "requires FastCopy and performs a real G: to C: transfer"]
    fn real_cross_drive_background_job_copies_and_verifies_output() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let source_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("cross-drive-source-{unique}"));
        let destination = std::env::temp_dir().join(format!("cross-drive-destination-{unique}"));
        let source = source_root.join("payload-folder");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let payload = (0..262_147)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(source.join("nested").join("payload.bin"), &payload).unwrap();

        let fastcopy = FastCopy::new().unwrap();
        let mut job = fastcopy
            .spawn_background_job(
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &destination,
                &FastCopyOptions::default(),
            )
            .unwrap();
        job.wait().unwrap();
        assert_eq!(
            std::fs::read(
                destination
                    .join("payload-folder")
                    .join("nested")
                    .join("payload.bin")
            )
            .unwrap(),
            payload
        );

        std::fs::remove_dir_all(source_root).unwrap();
        std::fs::remove_dir_all(destination).unwrap();
    }

    #[test]
    #[ignore = "checks the current standard user's protected drive-root permissions"]
    fn protected_c_drive_root_requires_managed_elevation() {
        assert_eq!(
            destination_handoff_access(Path::new(r"C:\"), &[std::env::current_exe().unwrap()]),
            Ok(DestinationHandoffAccess::RequiresElevation),
        );
    }

    #[test]
    fn system_drive_root_detection_is_case_insensitive_and_does_not_match_children() {
        assert!(is_system_drive_root(Path::new(r"C:\"), Path::new(r"c:")));
        assert!(is_system_drive_root(Path::new(r"c:\"), Path::new(r"C:\")));
        assert!(!is_system_drive_root(
            Path::new(r"C:\Users"),
            Path::new(r"C:\")
        ));
        assert!(!is_system_drive_root(Path::new(r"D:\"), Path::new(r"C:\")));
    }

    #[test]
    fn only_system_root_forces_elevation_before_the_acl_probe() {
        let system = PathBuf::from(std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into()));
        let system_root = PathBuf::from(format!("{}\\", system.display()));
        assert!(system_drive_root_requires_elevation(&system_root));
        let data_root = if drive_letter(&system) == Some(b'G') {
            r"D:\"
        } else {
            r"G:\"
        };
        assert!(!system_drive_root_requires_elevation(Path::new(data_root)));
        assert!(!system_drive_root_requires_elevation(Path::new(
            r"G:\\bench"
        )));
    }

    #[test]
    fn background_console_process_has_no_console_attached() {
        let status = background_command(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "fastcopy::tests::background_console_probe_child",
            ])
            .status()
            .expect("background console probe should start");
        assert!(status.success(), "the child inherited a visible console");
    }

    #[test]
    #[ignore = "launched by background_console_process_has_no_console_attached"]
    fn background_console_probe_child() {
        let window = unsafe { windows::Win32::System::Console::GetConsoleWindow() };
        assert!(
            window.0.is_null(),
            "background child still has a console window"
        );
    }
}
