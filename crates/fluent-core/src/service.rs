//! 本地控制服务。
//!
//! 桌面应用与独立 daemon 共用同一实现，避免控制面板依赖一个必须由用户
//! 手动启动的外部进程。服务只承载配置与 IPC；旧版 Explorer API hook 默认关闭。

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use windows::core::{implement, Error as WindowsError, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED,
};
use windows::Win32::System::Com::{
    CoCreateGuid, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PeekNamedPipe,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateEventExW, CreateEventW, CreateSemaphoreW, OpenProcess, QueryFullProcessImageNameW,
    ResetEvent, WaitForSingleObject, CREATE_EVENT_INITIAL_SET, CREATE_EVENT_MANUAL_RESET,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
    IShellItem, SHCreateItemFromParsingName, FILEOPERATION_FLAGS, FOFX_ADDUNDORECORD,
    FOFX_RECYCLEONDELETE, FOFX_REQUIREELEVATION, FOFX_SHOWELEVATIONPROMPT, FOF_ALLOWUNDO,
    FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT,
    SIGDN_FILESYSPATH,
};

use crate::config::{Config, ConflictPolicy, EngineMode};
use crate::fastcopy::{
    destination_handoff_access, notify_shell_directory_changed, DestinationHandoffAccess, FastCopy,
    FastCopyCmd, FastCopyOptions, OverwriteMode,
};
use crate::ipc::{IpcMessage, IpcMessagePayload, IpcRequest, IpcResponse, ShellFileOperation};
use crate::journal::{
    path_confirmed_missing, ExecutionEngine, ExecutionInfo, FileIdentity, HistoryDirection,
    JournalState, OperationJournal, OperationRecord, UndoAction, UndoPlan, VerifiedTransferTarget,
};
use crate::shell_hook::desktop_shell_process_id;
use crate::tasks::{CopyPreference, CopyTaskEngine, TaskDetailMode, TaskRegistry};

const PIPE_ACCESS_DUPLEX_FLAG: u32 = 0x0000_0003;
// Keep several pipe instances already waiting so rapid Ctrl+V / drag batches do
// not fall back merely because all listeners are between DisconnectNamedPipe
// and ConnectNamedPipe.  The Hook still never waits for a busy pipe, and actual
// transfer work remains separately bounded by OWNED_JOB_CAPACITY.
const PIPE_WORKER_COUNT: usize = 8;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_millis(250);
const RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const SHELL_COMMIT_TIMEOUT: Duration = Duration::from_millis(20);
const SHELL_OWNERSHIP_DECISION_TIMEOUT: Duration = Duration::from_millis(100);
const APP_CONFLICT_DECISION_TIMEOUT: Duration = Duration::from_secs(300);
const OWNED_JOB_CAPACITY: usize = 64;
pub const SERVICE_SHUTDOWN_WAIT_BUDGET: Duration = Duration::from_millis(150);

#[derive(Default)]
struct OwnedJobState {
    accepting: bool,
    in_flight: usize,
    active_task_ids: HashSet<u64>,
}

#[derive(Clone)]
struct OwnedJobLimiter {
    state: Arc<Mutex<OwnedJobState>>,
    capacity: usize,
}

impl OwnedJobLimiter {
    fn new(capacity: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(OwnedJobState {
                accepting: true,
                ..OwnedJobState::default()
            })),
            capacity,
        }
    }

    fn try_reserve(&self) -> Option<OwnedJobPermit> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.accepting || state.in_flight >= self.capacity {
            return None;
        }
        state.in_flight += 1;
        Some(OwnedJobPermit {
            limiter: self.clone(),
            task_id: None,
        })
    }

    fn stop_accepting_and_cancel(&self, tasks: &TaskRegistry) {
        let task_ids = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.accepting = false;
            state.active_task_ids.iter().copied().collect::<Vec<_>>()
        };
        for task_id in task_ids {
            let _ = tasks.cancel(task_id);
        }
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
    }
}

struct OwnedJobPermit {
    limiter: OwnedJobLimiter,
    task_id: Option<u64>,
}

impl OwnedJobPermit {
    fn attach_task(&mut self, task_id: u64) {
        self.task_id = Some(task_id);
        self.limiter
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_task_ids
            .insert(task_id);
    }
}

impl Drop for OwnedJobPermit {
    fn drop(&mut self) {
        let mut state = self
            .limiter
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if let Some(task_id) = self.task_id {
            state.active_task_ids.remove(&task_id);
        }
    }
}

/// A decision the application can apply to one accepted same-name batch.
/// `AskApp` is intentionally absent: resolving a prompt must never create a
/// second prompt or bounce the already-owned operation back into Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppConflictDecision {
    Auto,
    KeepBoth,
    Replace,
    Skip,
}

impl AppConflictDecision {
    fn policy(self) -> ConflictPolicy {
        match self {
            Self::Auto => ConflictPolicy::Auto,
            Self::KeepBoth => ConflictPolicy::KeepBoth,
            Self::Replace => ConflictPolicy::Replace,
            Self::Skip => ConflictPolicy::Skip,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppConflictItem {
    pub source: String,
    pub target: String,
    pub target_exists: bool,
    pub reserved_by_active_task: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppConflictRequest {
    pub id: u64,
    pub task_id: u64,
    pub command: FastCopyCmd,
    pub destination: String,
    pub items: Vec<AppConflictItem>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone)]
struct PendingConflictDecision {
    request: AppConflictRequest,
    decision: Option<AppConflictDecision>,
}

#[derive(Default)]
struct ConflictDecisionState {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingConflictDecision>>,
    changed: Condvar,
}

/// Thread-safe bridge between the independent copy service and the control UI.
/// Registration occurs only after Explorer has committed ownership, and waiting
/// always happens on a background dispatch thread rather than the Hook IPC path.
#[derive(Clone, Default)]
pub struct ConflictDecisionRegistry {
    state: Arc<ConflictDecisionState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictWaitOutcome {
    Decided(AppConflictDecision),
    Cancelled,
    TimedOut,
    Unavailable,
}

impl ConflictDecisionRegistry {
    fn register(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        destination: &Path,
        items: Vec<AppConflictItem>,
    ) -> u64 {
        let id = self
            .state
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let request = AppConflictRequest {
            id,
            task_id,
            command,
            destination: destination.to_string_lossy().into_owned(),
            items,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        };
        let mut pending = self
            .state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.insert(
            id,
            PendingConflictDecision {
                request,
                decision: None,
            },
        );
        self.state.changed.notify_all();
        id
    }

    pub fn list(&self) -> Vec<AppConflictRequest> {
        let mut requests = self
            .state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|pending| pending.decision.is_none())
            .map(|pending| pending.request.clone())
            .collect::<Vec<_>>();
        requests.sort_by_key(|request| request.id);
        requests
    }

    pub fn resolve(
        &self,
        request_id: u64,
        decision: AppConflictDecision,
    ) -> std::result::Result<(), String> {
        let mut pending = self
            .state
            .pending
            .lock()
            .map_err(|error| format!("lock conflict decision registry: {error}"))?;
        let entry = pending
            .get_mut(&request_id)
            .ok_or_else(|| format!("conflict request {request_id} is no longer pending"))?;
        if entry.decision.is_some() {
            return Err(format!(
                "conflict request {request_id} already has a decision"
            ));
        }
        entry.decision = Some(decision);
        self.state.changed.notify_all();
        Ok(())
    }

    fn wait_for_decision(
        &self,
        request_id: u64,
        timeout: Duration,
        is_cancelled: impl Fn() -> bool,
    ) -> ConflictWaitOutcome {
        let deadline = Instant::now() + timeout;
        let mut pending = self
            .state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if is_cancelled() {
                pending.remove(&request_id);
                self.state.changed.notify_all();
                return ConflictWaitOutcome::Cancelled;
            }
            let Some(entry) = pending.get(&request_id) else {
                return ConflictWaitOutcome::Unavailable;
            };
            if let Some(decision) = entry.decision {
                pending.remove(&request_id);
                self.state.changed.notify_all();
                return ConflictWaitOutcome::Decided(decision);
            }
            let now = Instant::now();
            if now >= deadline {
                pending.remove(&request_id);
                self.state.changed.notify_all();
                return ConflictWaitOutcome::TimedOut;
            }
            let remaining = deadline.saturating_duration_since(now);
            let interval = remaining.min(Duration::from_millis(100));
            pending = self
                .state
                .changed
                .wait_timeout(pending, interval)
                .map(|(pending, _)| pending)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellExecutionEngine {
    FastCopy,
    WindowsSemantic,
}

struct PreparedShellTransfer {
    origin: TransferOrigin,
    operations: Vec<ShellFileOperation>,
    command: FastCopyCmd,
    sources: Vec<PathBuf>,
    source_snapshot: source_guard::SourceSnapshot,
    destination: PathBuf,
    shell_refresh_enabled: bool,
    config: SharedConfig,
    detail_mode: TaskDetailMode,
    replace_existing: bool,
    requires_elevation: bool,
    skipped_count: usize,
    max_parallel_transfers: usize,
    scheduler: AdaptiveTransferScheduler,
    execution: PreparedShellExecution,
    fallback_reason: Option<&'static str>,
    copy_preference: CopyPreference,
    _offer_reservation: Option<OfferReservation>,
    _destination_reservation: Option<DestinationReservation>,
}

impl PreparedShellTransfer {
    /// This must run on the owned worker before even the first Explorer
    /// restart wait. Never probe a disk on the synchronous offer path.
    fn bind_sources(&mut self, tasks: &TaskRegistry, task_id: u64) {
        if self.source_snapshot.is_empty()
            && (self.command == FastCopyCmd::Move
                || matches!(
                    &self.execution,
                    PreparedShellExecution::ResolveAfterOwnership {
                        policy: ConflictPolicy::Replace | ConflictPolicy::AskApp,
                        ..
                    }
                ))
        {
            self.source_snapshot = source_guard::SourceSnapshot::capture(&self.sources, || {
                tasks.cancel_requested(task_id)
            });
        }
    }
}

mod pipe_stop;
mod rollback_data;
mod shell_proof;
mod source_guard;
mod stage_directory;

/// FastCopy writes into a private directory on the destination volume. The files become
/// visible at their final names only after the engine reports success, so cancellation or
/// an engine crash can remove the private stage without touching any source or pre-existing
/// destination item. Publishing is a same-volume rename and is therefore normally atomic per
/// top-level item.
struct StagedCopyTransaction {
    directory: stage_directory::StageDirectory,
    stage_root: PathBuf,
    destination: PathBuf,
    entries: Vec<(PathBuf, PathBuf)>,
    sources: Vec<PathBuf>,
    published: Mutex<Vec<PublishedStagedEntry>>,
}

type StagedSnapshot = (FileIdentity, crate::journal::TreeFingerprint);

struct PublishedStagedEntry {
    staged: PathBuf,
    target: PathBuf,
    identity: FileIdentity,
    identity_handle: std::fs::File,
    fingerprint: Option<crate::journal::TreeFingerprint>,
}

#[derive(Debug)]
enum StagedCommitError {
    Cleanable { detail: String },
    PartialNeedsAttention { detail: String },
}

impl StagedCommitError {
    fn cleanable(detail: impl Into<String>) -> Self {
        Self::Cleanable {
            detail: detail.into(),
        }
    }

    fn needs_attention(detail: impl Into<String>) -> Self {
        Self::PartialNeedsAttention {
            detail: detail.into(),
        }
    }

    fn requires_attention(&self) -> bool {
        matches!(self, Self::PartialNeedsAttention { .. })
    }
}

impl std::fmt::Display for StagedCommitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = match self {
            Self::Cleanable { detail } | Self::PartialNeedsAttention { detail } => detail,
        };
        formatter.write_str(detail)
    }
}

impl std::error::Error for StagedCommitError {}

fn staged_commit_failure_state(error: &StagedCommitError) -> JournalState {
    if error.requires_attention() {
        JournalState::NeedsAttention
    } else {
        JournalState::Failed
    }
}

impl StagedCopyTransaction {
    fn planned_path(task_id: u64, destination: &Path) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        destination.join(format!(
            ".fluentcopy-stage-{}-{task_id}-{nonce}",
            std::process::id()
        ))
    }

    #[cfg(test)]
    fn create(task_id: u64, sources: &[PathBuf], destination: &Path) -> Result<Self> {
        Self::create_planned(
            Self::planned_path(task_id, destination),
            sources,
            destination,
        )
    }

    fn create_planned(
        stage_root: PathBuf,
        sources: &[PathBuf],
        destination: &Path,
    ) -> Result<Self> {
        if sources.is_empty() || stage_root.parent() != Some(destination) {
            anyhow::bail!("invalid source or private staging destination");
        }
        let mut names = HashSet::new();
        let entries = sources
            .iter()
            .map(|source| {
                let name = source.file_name().ok_or_else(|| {
                    anyhow::anyhow!("source has no final name: {}", source.display())
                })?;
                let key = name.to_string_lossy().to_lowercase();
                if !names.insert(key) {
                    anyhow::bail!("multiple sources resolve to the same destination name");
                }
                Ok((stage_root.join(name), destination.join(name)))
            })
            .collect::<Result<Vec<_>>>()?;
        let directory = stage_directory::StageDirectory::create(&stage_root)?;
        Ok(Self {
            directory,
            stage_root,
            destination: destination.to_path_buf(),
            entries,
            sources: sources.to_vec(),
            published: Mutex::new(Vec::new()),
        })
    }

    fn stage_root(&self) -> &Path {
        &self.stage_root
    }

    fn verified_targets(&self) -> Vec<VerifiedTransferTarget> {
        self.published
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .map(|entry| VerifiedTransferTarget {
                path: entry.target.clone(),
                identity: entry.identity,
                verified_fingerprint: entry.fingerprint,
            })
            .collect()
    }

    #[cfg(test)]
    fn staged_paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .map(|(staged, _)| staged.clone())
            .collect()
    }

    /// With safe undo enabled, read content once while it is still private.
    /// A failure disables undo for the whole batch. Never reconstruct a
    /// missing baseline from the visible folder after publication.
    fn undo_snapshots(&self, cancelled: &dyn Fn() -> bool) -> Option<Vec<StagedSnapshot>> {
        self.directory.verify(&self.stage_root).ok()?;
        self.entries.iter().map(|(path, _)| {
            let (fingerprint, identity) =
                crate::journal::capture_recorded_object_until(path, cancelled).ok()?;
            Some((identity?, fingerprint))
        }).collect()
    }

    #[cfg(test)]
    fn commit(&self) -> std::result::Result<(), StagedCommitError> {
        self.commit_with_cleanup(None, |path| self.directory.remove_empty(path))
    }

    fn commit_with_cleanup(
        &self,
        snapshots: Option<&[StagedSnapshot]>,
        cleanup_empty_stage: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::result::Result<(), StagedCommitError> {
        self.directory.verify(&self.stage_root).map_err(|error| {
            StagedCommitError::needs_attention(format!("无法核验暂存目录，未发布文件：{error}"))
        })?;
        for (staged, target) in &self.entries {
            let validation_error = if std::fs::symlink_metadata(staged).is_err() {
                Some(format!("staged result is missing: {}", staged.display()))
            } else if !path_confirmed_missing(target) {
                Some(format!(
                    "destination appeared while the transfer was running: {}",
                    target.display()
                ))
            } else {
                None
            };
            if let Some(validation_error) = validation_error {
                return match self.rollback() {
                    Ok(()) => Err(StagedCommitError::cleanable(format!(
                        "{validation_error}; private stage was cleaned before publish"
                    ))),
                    Err(rollback_error) => Err(StagedCommitError::needs_attention(format!(
                        "{validation_error}; private stage cleanup also failed: {rollback_error:#}"
                    ))),
                };
            }
        }

        if snapshots.is_some_and(|values| values.len() != self.entries.len()) {
            return Err(StagedCommitError::needs_attention("暂存摘要数量不一致，已停止发布"));
        }
        for (index, (staged, target)) in self.entries.iter().enumerate() {
            let (identity_handle, rename, identity_before_publish) =
                match stage_directory::publication_handles(staged) {
                    Ok(handles) => handles,
                    Err(error) => {
                        return Err(StagedCommitError::needs_attention(format!(
                            "无法锁定待发布的文件，已保留目标和暂存内容 {}：{error:#}",
                            staged.display()
                        )));
                    }
                };
            let fingerprint = if let Some(values) = snapshots {
                let (identity, digest) = values[index];
                if identity != identity_before_publish {
                    return Err(StagedCommitError::needs_attention(format!(
                        "暂存项目在核验后被替换，已停止发布：{}", staged.display()
                    )));
                }
                Some(digest)
            } else {
                None
            };
            if let Err(error) = rename_open_staged_object(&rename, target) {
                drop((rename, identity_handle));
                return Err(self.recover_after_commit_failure(format!(
                    "无法发布暂存文件 {}：{error:#}",
                    target.display()
                )));
            }
            drop(rename);
            self.published
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(PublishedStagedEntry {
                    staged: staged.clone(),
                    target: target.clone(),
                    identity: identity_before_publish,
                    identity_handle,
                    fingerprint,
                });
            match collect_service_file_identity(target) {
                Ok(Some(path_identity)) if path_identity == identity_before_publish => {}
                Ok(_) => {
                    return Err(self.recover_after_commit_failure(format!(
                    "destination path changed while publishing {}; recovery evidence was retained",
                    target.display()
                )))
                }
                Err(error) => {
                    return Err(self.recover_after_commit_failure(format!(
                        "cannot verify published destination {}: {error}",
                        target.display()
                    )))
                }
            }
        }
        if let Err(error) = cleanup_empty_stage(&self.stage_root) {
            // Every final rename has already succeeded. An antivirus/indexer holding
            // the now-empty private directory must not turn a completed transfer into
            // a false Failed state. Cancellation can still reuse this verified-empty
            // directory in revert_committed; later housekeeping may remove it.
            log::warn!(
                "published transfer but could not remove empty stage {}: {error}",
                self.stage_root.display()
            );
        }
        Ok(())
    }

    fn recover_after_commit_failure(&self, detail: String) -> StagedCommitError {
        let has_published = !self
            .published
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty();
        if has_published {
            if let Err(rollback_error) = self.return_published_to_stage() {
                return StagedCommitError::needs_attention(format!(
                    "{detail}; published objects were not changed because safe partial rollback could not be proven: {rollback_error:#}"
                ));
            }
        }
        match self.rollback() {
            Ok(()) => {
                self.published
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clear();
                StagedCommitError::cleanable(format!(
                    "{detail}; no item remains published and the private stage was cleaned"
                ))
            }
            Err(rollback_error) => StagedCommitError::needs_attention(format!(
                "{detail}; private transaction cleanup failed: {rollback_error:#}"
            )),
        }
    }

    fn return_published_to_stage(&self) -> Result<()> {
        self.directory.verify(&self.stage_root)?;
        let published = self
            .published
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut rename_handles = Vec::with_capacity(published.len());
        for item in published.iter() {
            stage_directory::require_retractable(item)?;
            let handle_identity =
                staged_identity_from_handle(&item.identity_handle).with_context(|| {
                    format!("recheck retained handle for {}", item.target.display())
                })?;
            if handle_identity != item.identity {
                anyhow::bail!(
                    "retained handle identity changed for {}; no automatic rollback was attempted",
                    item.target.display()
                );
            }
            let reopen = open_staged_identity_handle(&item.target)
                .context("无法重新确认目标身份，未撤回文件")?;
            if staged_identity_from_handle(&reopen)? != item.identity {
                anyhow::bail!("已发布的文件身份发生变化，未撤回：{}", item.target.display());
            }
            rename_handles.push(reopen);
            if !path_confirmed_missing(&item.staged) {
                anyhow::bail!(
                    "private stage path unexpectedly appeared before rollback: {}; no existing object was overwritten",
                    item.staged.display()
                );
            }
        }

        for (item, rename) in published.iter().zip(&rename_handles) {
            rename_open_staged_object(rename, &item.staged).with_context(|| {
                format!(
                    "move verified published object {} into retained stage {}",
                    item.target.display(),
                    item.staged.display()
                )
            })?;
            match collect_service_file_identity(&item.staged) {
                Ok(Some(identity)) if identity == item.identity => {}
                Ok(_) => anyhow::bail!(
                    "staged recovery identity changed after moving {}; retained evidence requires manual recovery",
                    item.target.display()
                ),
                Err(error) => anyhow::bail!(
                    "cannot verify staged recovery object for {}: {error}",
                    item.target.display()
                ),
            }
            if !path_confirmed_missing(&item.target) {
                anyhow::bail!(
                    "destination changed during rollback: {}; replacement and staged original were both preserved",
                    item.target.display()
                );
            }
        }
        Ok(())
    }

    fn rollback(&self) -> Result<()> {
        let expected_parent = self
            .stage_root
            .parent()
            .ok_or_else(|| anyhow::anyhow!("private stage has no parent"))?;
        let stage_name = self
            .stage_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if expected_parent != self.destination || !stage_name.starts_with(".fluentcopy-stage-") {
            anyhow::bail!("refused to remove an invalid transfer stage path");
        }
        let mut published = self.published.lock().unwrap_or_else(|error| error.into_inner());
        self.directory
            .rollback(&self.stage_root, &self.entries, &self.sources, &mut published)
            .with_context(|| format!("清理暂存目录 {}", self.stage_root.display()))
    }

    fn revert_committed(&self) -> Result<()> {
        {
            let published = self.published.lock().unwrap_or_else(|error| error.into_inner());
            if published.len() != self.entries.len() {
                anyhow::bail!("已发布的项目身份不完整，已保留现场供核对");
            }
            for item in published.iter() {
                stage_directory::require_retractable(item)?;
            }
        }
        self.directory.prepare_revert(&self.stage_root)?;
        self.return_published_to_stage()?;
        self.rollback()?;
        self.published
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        Ok(())
    }
}

fn open_staged_identity_handle(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    std::fs::OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | DELETE).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .with_context(|| format!("open staged object {}", path.display()))
}

fn staged_identity_from_handle(handle: &std::fs::File) -> Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .context("query staged object identity")?;
    Ok(FileIdentity {
        volume_serial_number: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

fn rename_open_staged_object(handle: &std::fs::File, target: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::BOOLEAN;
    use windows::Win32::Storage::FileSystem::{
        FileRenameInfo, SetFileInformationByHandle, FILE_RENAME_INFO,
    };

    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("rename target has no parent: {}", target.display()))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("rename target has no final name: {}", target.display()))?;
    let absolute_target = std::fs::canonicalize(parent)
        .with_context(|| format!("resolve rename target parent {}", parent.display()))?
        .join(file_name);
    let target_wide: Vec<u16> = absolute_target.as_os_str().encode_wide().collect();
    if target_wide.is_empty() {
        anyhow::bail!("rename target is empty");
    }
    let name_bytes = target_wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| anyhow::anyhow!("rename target is too long: {}", target.display()))?;
    let buffer_bytes = std::mem::size_of::<FILE_RENAME_INFO>()
        .checked_add(
            target_wide
                .len()
                .saturating_sub(1)
                .saturating_mul(std::mem::size_of::<u16>()),
        )
        .ok_or_else(|| anyhow::anyhow!("rename buffer size overflow"))?;
    let storage_units = buffer_bytes.div_ceil(std::mem::size_of::<usize>());
    let mut storage = vec![0usize; storage_units];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.ReplaceIfExists = BOOLEAN(0);
        (*info).RootDirectory = HANDLE::default();
        (*info).FileNameLength = name_bytes;
        std::ptr::copy_nonoverlapping(
            target_wide.as_ptr(),
            (*info).FileName.as_mut_ptr(),
            target_wide.len(),
        );
        SetFileInformationByHandle(
            HANDLE(handle.as_raw_handle()),
            FileRenameInfo,
            info.cast(),
            u32::try_from(buffer_bytes).context("rename buffer exceeds Windows API limit")?,
        )
    }
    .with_context(|| format!("rename open object to {}", absolute_target.display()))
}

enum PreparedShellExecution {
    ResolveAfterOwnership {
        preflight_enabled: bool,
        executable: Option<PathBuf>,
        options: FastCopyOptions,
        policy: ConflictPolicy,
    },
    FastCopy {
        fastcopy: FastCopy,
        options: FastCopyOptions,
    },
    WindowsSemantic,
    Skipped,
}

#[cfg(test)]
type TargetProbeObserver = Arc<dyn Fn(&Path) + Send + Sync>;

#[derive(Clone, Default)]
struct DestinationReservations {
    offered: Arc<Mutex<HashMap<String, usize>>>,
    active: Arc<Mutex<HashMap<String, usize>>>,
    active_revision: Arc<AtomicU64>,
    scheduler: AdaptiveTransferScheduler,
    #[cfg(test)]
    filesystem_probes: Arc<AtomicU64>,
    #[cfg(test)]
    before_target_probe: Option<TargetProbeObserver>,
}

#[derive(Default)]
struct SchedulerState {
    active_count: usize,
    resources: HashSet<String>,
}

#[derive(Clone, Default)]
pub(crate) struct AdaptiveTransferScheduler {
    state: Arc<(Mutex<SchedulerState>, Condvar)>,
}

struct TransferPermit {
    scheduler: AdaptiveTransferScheduler,
    resources: Vec<String>,
}

impl Drop for TransferPermit {
    fn drop(&mut self) {
        let (lock, changed) = self.scheduler.state.as_ref();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_count = state.active_count.saturating_sub(1);
        for resource in &self.resources {
            state.resources.remove(resource);
        }
        changed.notify_all();
    }
}

impl AdaptiveTransferScheduler {
    // Confirmation describes the files as they are now. Do not enqueue it
    // behind a writer that may change those files before it runs.
    fn reserve_history(&self, plan: &UndoPlan) -> Result<TransferPermit> {
        let mut resources = HashSet::new();
        for action in &plan.actions {
            let (source, target) = match action {
                UndoAction::RemoveCopy { path, .. } => (path, None),
                UndoAction::ReapplyCopy { from, to, .. }
                | UndoAction::RestoreMove { from, to, .. }
                | UndoAction::ReapplyMove { from, to, .. } => (from, Some(to)),
            };
            for path in std::iter::once(source).chain(target) {
                resources.insert(
                    volume_resource_key(path)
                        .ok_or_else(|| anyhow::anyhow!("无法确认历史操作所在的磁盘"))?,
                );
            }
        }
        if resources.is_empty() {
            anyhow::bail!("这条记录没有可执行的文件操作");
        }
        let (lock, _) = self.state.as_ref();
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        if !resources.is_disjoint(&state.resources) {
            anyhow::bail!("相关磁盘上还有任务正在运行，请等待完成后重新预览");
        }
        state.active_count += 1;
        state.resources.extend(resources.iter().cloned());
        Ok(TransferPermit {
            scheduler: self.clone(),
            resources: resources.into_iter().collect(),
        })
    }

    fn acquire(
        &self,
        sources: &[PathBuf],
        destination: &Path,
        max_parallel: usize,
        tasks: &TaskRegistry,
        task_id: u64,
    ) -> Option<TransferPermit> {
        let mut resources = sources
            .iter()
            .filter_map(|path| volume_resource_key(path))
            .collect::<HashSet<_>>();
        resources.insert(volume_resource_key(destination)?);
        let resources = resources.into_iter().collect::<Vec<_>>();
        let (lock, changed) = self.state.as_ref();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if tasks.cancel_requested(task_id) {
                return None;
            }
            let disjoint = resources
                .iter()
                .all(|resource| !state.resources.contains(resource));
            if state.active_count < max_parallel.max(1) && disjoint {
                state.active_count += 1;
                state.resources.extend(resources.iter().cloned());
                return Some(TransferPermit {
                    scheduler: self.clone(),
                    resources,
                });
            }
            state = changed
                .wait_timeout(state, Duration::from_millis(100))
                .map(|(state, _)| state)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
    }
}

fn volume_resource_key(path: &Path) -> Option<String> {
    let value = path.to_string_lossy().replace('/', "\\");
    let first = Path::new(&value).components().next()?;
    if let Component::Prefix(prefix) = first {
        match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                return Some(format!("{}:", char::from(letter.to_ascii_uppercase())));
            }
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                return Some(format!(
                    r"\\{}\{}",
                    server.to_string_lossy().to_lowercase(),
                    share.to_string_lossy().to_lowercase()
                ));
            }
            _ => {}
        }
    }
    Some(first.as_os_str().to_string_lossy().to_lowercase())
}

// A Replace choice refers to the objects seen at conflict resolution, not
// every file that happens to have one of those names later in the queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReplacementStamp {
    identity: FileIdentity,
    modified: u64,
    bytes: u64,
    directory: bool,
}

impl ReplacementStamp {
    fn capture(path: &Path) -> Option<Self> {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let handle = open_service_identity(path).ok()?;
        let meta = handle.metadata().ok()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return None;
        }
        Some(Self {
            identity: staged_identity_from_handle(&handle).ok()?,
            modified: meta.last_write_time(),
            bytes: meta.file_size(),
            directory: meta.is_dir(),
        })
    }
}

type ReplacementTargets = HashMap<String, ReplacementStamp>;

struct DestinationReservation {
    replacements: ReplacementTargets,
    active: Arc<Mutex<HashMap<String, usize>>>,
    active_revision: Arc<AtomicU64>,
    keys: Vec<String>,
}

struct OfferReservation {
    offered: Arc<Mutex<HashMap<String, usize>>>,
    keys: Vec<String>,
}

impl Drop for OfferReservation {
    fn drop(&mut self) {
        if let Ok(mut offered) = self.offered.lock() {
            for key in &self.keys {
                if let Some(count) = offered.get_mut(key) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        offered.remove(key);
                    }
                }
            }
        }
    }
}

impl Drop for DestinationReservation {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            for key in &self.keys {
                if let Some(count) = active.get_mut(key) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        active.remove(key);
                    }
                }
            }
            if !self.keys.is_empty() {
                self.active_revision.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn normalized_destination_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn operation_targets(operations: &[ShellFileOperation]) -> Option<Vec<PathBuf>> {
    let mut targets = Vec::new();
    for operation in operations {
        for source in &operation.sources {
            let name = operation
                .target_name
                .as_deref()
                .map(std::ffi::OsStr::new)
                .or_else(|| source.file_name())?;
            targets.push(operation.dest.join(name));
        }
    }
    Some(targets)
}

impl DestinationReservations {
    fn target_exists(&self, path: &Path) -> Option<bool> {
        #[cfg(test)]
        self.filesystem_probes.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(before_probe) = &self.before_target_probe {
            before_probe(path);
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => Some(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }

    /// Reserves only normalized path strings. This is the sole conflict-related
    /// work performed before the Hook receives its handled response: it never
    /// calls metadata, `Path::exists`, COM, or an external executable.
    fn reserve_offer_targets(&self, operations: &[ShellFileOperation]) -> Option<OfferReservation> {
        let keys = operation_targets(operations)?
            .into_iter()
            .map(|target| normalized_destination_key(&target))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut offered = self.offered.lock().ok()?;
        for key in &keys {
            *offered.entry(key.clone()).or_insert(0) += 1;
        }
        Some(OfferReservation {
            offered: self.offered.clone(),
            keys,
        })
    }

    fn conflict_items(
        &self,
        operations: &[ShellFileOperation],
        offer: &OfferReservation,
    ) -> Option<Vec<AppConflictItem>> {
        // Snapshot both in-memory maps and release their locks before any file-system
        // query. A slow/network destination can therefore never delay a new Hook offer.
        let offered = self.offered.lock().ok()?.clone();
        let active = self.active.lock().ok()?.clone();
        let own_keys = offer.keys.iter().cloned().collect::<HashSet<_>>();
        let mut claimed = HashSet::new();
        let mut conflicts = Vec::new();
        for operation in operations {
            for source in &operation.sources {
                let desired_name = operation
                    .target_name
                    .as_deref()
                    .map(std::ffi::OsStr::new)
                    .or_else(|| source.file_name())?;
                let target = operation.dest.join(desired_name);
                let key = normalized_destination_key(&target);
                if operation.cmd == FastCopyCmd::Move && normalized_destination_key(source) == key {
                    // The item already occupies this path; it is not a collision
                    // with another file and must not open a conflict dialog.
                    continue;
                }
                let target_exists = self.target_exists(&target)?;
                let other_offer_count = offered
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
                    .saturating_sub(usize::from(own_keys.contains(&key)));
                let reserved_by_active_task = active.contains_key(&key)
                    || other_offer_count != 0
                    || !claimed.insert(key.clone());
                if target_exists || reserved_by_active_task {
                    conflicts.push(AppConflictItem {
                        source: source.to_string_lossy().into_owned(),
                        target: target.to_string_lossy().into_owned(),
                        target_exists,
                        reserved_by_active_task,
                    });
                }
            }
        }
        Some(conflicts)
    }

    fn resolve_and_reserve(
        &self,
        operations: &[ShellFileOperation],
        policy: ConflictPolicy,
    ) -> Option<(
        Vec<ShellFileOperation>,
        DestinationReservation,
        usize,
        usize,
    )> {
        // Resolve file-system names without the process-wide reservation lock.
        // Revision changes include release as well as claim: a released path may
        // now exist on disk, even when the in-memory map looks unchanged (ABA).
        // Bound contention retries; failure remains within the already-owned
        // task's conservative path rather than blocking Explorer indefinitely.
        for _ in 0..64 {
            let (snapshot, revision) = {
                let active = self.active.lock().ok()?;
                (active.clone(), self.active_revision.load(Ordering::Relaxed))
            };
            let active = &snapshot;
            let mut claimed = HashSet::new();
            let mut resolved = Vec::new();
            let mut replacements = ReplacementTargets::new();
            let mut conflict_count = 0usize;
            let mut skipped_count = 0usize;

            for operation in operations {
                for source in &operation.sources {
                    let desired_name = operation
                        .target_name
                        .as_deref()
                        .map(std::ffi::OsStr::new)
                        .or_else(|| source.file_name())?;
                    let desired = operation.dest.join(desired_name);
                    let desired_key = normalized_destination_key(&desired);
                    let same_move_path = operation.cmd == FastCopyCmd::Move
                        && normalized_destination_key(source) == desired_key;
                    let same_name = operation
                        .target_name
                        .as_deref()
                        .is_none_or(|name| source.file_name() == Some(std::ffi::OsStr::new(name)));
                    if same_move_path && same_name {
                        skipped_count = skipped_count.saturating_add(1);
                        continue;
                    }
                    // A live reservation means another accepted FluentCopy task already owns
                    // this exact final path. It is a real collision, not a reason to replay the
                    // operation through Explorer: replaying rapid Ctrl+V requests lets two
                    // independent naming loops race and can surface a Windows conflict dialog.
                    // The selected FluentCopy conflict policy must remain authoritative.
                    // An explicit case-only rename refers to the source itself;
                    // preserve it for Shell rather than manufacturing a copy name.
                    let collides = !same_move_path
                        && (active.contains_key(&desired_key)
                            || claimed.contains(&desired_key)
                            || self.target_exists(&desired)?);
                    let target = if !collides {
                        desired
                    } else {
                        conflict_count = conflict_count.saturating_add(1);
                        match policy {
                            ConflictPolicy::AskApp => return None,
                            ConflictPolicy::Skip => {
                                skipped_count = skipped_count.saturating_add(1);
                                continue;
                            }
                            ConflictPolicy::Replace => {
                                // Never grant batch-wide overwrite permission on the
                                // basis of another task's reservation or a self-copy.
                                if active.contains_key(&desired_key)
                                    || claimed.contains(&desired_key)
                                    || normalized_destination_key(source) == desired_key
                                {
                                    return None;
                                }
                                let stamp = ReplacementStamp::capture(&desired)?;
                                let source_identity =
                                    collect_service_file_identity(source).ok()??;
                                if source_identity == stamp.identity {
                                    return None;
                                }
                                replacements.insert(desired_key, stamp);
                                desired
                            }
                            ConflictPolicy::Auto | ConflictPolicy::KeepBoth => {
                                unique_keep_both_target(
                                    &desired,
                                    source.is_dir(),
                                    active,
                                    &claimed,
                                    |candidate| self.target_exists(candidate),
                                )?
                            }
                        }
                    };
                    let key = normalized_destination_key(&target);
                    // A batch may legitimately ask for replacement of an existing
                    // target, but it must never contain two *different* sources
                    // resolving to the same final path.  Letting the second item
                    // through under `Replace` would make the last writer win and
                    // would make the result/undo journal ambiguous.  Returning
                    // `None` is intentional: ownership has already been committed,
                    // so the caller enters the conservative Windows semantic path
                    // instead of replaying the batch through Explorer.
                    if !claimed.insert(key) {
                        return None;
                    }
                    let target_name = target.file_name()?.to_string_lossy().into_owned();
                    resolved.push(ShellFileOperation {
                        cmd: operation.cmd,
                        sources: vec![source.clone()],
                        dest: operation.dest.clone(),
                        target_name: (target_name != source.file_name()?.to_string_lossy())
                            .then_some(target_name),
                    });
                }
            }
            let keys = claimed.into_iter().collect::<Vec<_>>();
            let mut active = self.active.lock().ok()?;
            if self.active_revision.load(Ordering::Relaxed) != revision {
                continue;
            }
            for key in &keys {
                *active.entry(key.clone()).or_insert(0) += 1;
            }
            if !keys.is_empty() {
                self.active_revision.fetch_add(1, Ordering::Relaxed);
            }
            return Some((
                resolved,
                DestinationReservation {
                    replacements,
                    active: self.active.clone(),
                    active_revision: self.active_revision.clone(),
                    keys,
                },
                conflict_count,
                skipped_count,
            ));
        }
        None
    }
}

fn unique_keep_both_target(
    desired: &Path,
    is_directory: bool,
    active: &HashMap<String, usize>,
    claimed: &HashSet<String>,
    exists: impl Fn(&Path) -> Option<bool>,
) -> Option<PathBuf> {
    let parent = desired.parent()?;
    let file_name = desired.file_name()?.to_string_lossy();
    let (stem, extension) = if is_directory {
        (file_name.as_ref(), None)
    } else {
        (
            desired.file_stem()?.to_str()?,
            desired.extension().and_then(|value| value.to_str()),
        )
    };
    for copy_index in 1..=10_000u32 {
        let copy_suffix = if copy_index == 1 {
            " - 副本".to_string()
        } else {
            format!(" - 副本 ({copy_index})")
        };
        let name = match extension {
            Some(extension) => format!("{stem}{copy_suffix}.{extension}"),
            None => format!("{stem}{copy_suffix}"),
        };
        let candidate = parent.join(name);
        let key = normalized_destination_key(&candidate);
        if !active.contains_key(&key) && !claimed.contains(&key) && !exists(&candidate)? {
            return Some(candidate);
        }
    }
    None
}

fn choose_shell_execution(operations: &[ShellFileOperation]) -> ShellExecutionEngine {
    let targets = operation_targets(operations);
    let requires_managed_semantics = operations
        .iter()
        .any(|operation| operation.cmd == FastCopyCmd::Move)
        || operations
            .iter()
            .any(|operation| operation.target_name.is_some())
        || targets.as_ref().is_none_or(|targets| {
            let keys = targets
                .iter()
                .map(|target| normalized_destination_key(target))
                .collect::<HashSet<_>>();
            keys.len() != targets.len()
                || targets.iter().any(|target| !path_confirmed_missing(target))
        });
    if requires_managed_semantics {
        ShellExecutionEngine::WindowsSemantic
    } else {
        ShellExecutionEngine::FastCopy
    }
}

fn choose_post_ownership_execution(
    _additional_diagnostics_enabled: bool,
    destination_access: DestinationHandoffAccess,
    replace_existing: bool,
    operations: &[ShellFileOperation],
) -> ShellExecutionEngine {
    if destination_access == DestinationHandoffAccess::RequiresElevation || replace_existing {
        ShellExecutionEngine::WindowsSemantic
    } else {
        choose_shell_execution(operations)
    }
}

const HRESULT_CANCELLED: HRESULT = HRESULT(0x8007_04C7u32 as i32);

#[derive(Clone)]
enum ShellCancellation {
    Never,
    Task { tasks: TaskRegistry, task_id: u64 },
}

impl ShellCancellation {
    fn task(tasks: &TaskRegistry, task_id: u64) -> Self {
        Self::Task {
            tasks: tasks.clone(),
            task_id,
        }
    }

    fn is_cancelled(&self) -> bool {
        match self {
            Self::Never => false,
            Self::Task { tasks, task_id } => tasks.cancel_requested(*task_id),
        }
    }

    fn check(&self) -> windows::core::Result<()> {
        if self.is_cancelled() {
            Err(WindowsError::from_hresult(HRESULT_CANCELLED))
        } else {
            Ok(())
        }
    }

    fn publish_progress(&self, total: u32, completed: u32, current_item: Option<&Path>) {
        match self {
            Self::Task { tasks, task_id } => {
                let _ = tasks.update_windows_semantic_progress(
                    *task_id,
                    total,
                    completed,
                    current_item,
                );
            }
            Self::Never => {}
        }
    }

    fn clear_current_item(&self, expected: Option<&Path>) {
        if let Self::Task { tasks, task_id } = self {
            tasks.clear_windows_semantic_current_item(*task_id, expected);
        }
    }

    fn publish_current_item(&self, path: Option<&Path>) {
        if path.is_some() {
            self.publish_progress(0, 0, path);
        } else {
            self.clear_current_item(None);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ShellItemKind {
    Copy,
    Move,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellItemResult {
    kind: ShellItemKind,
    source_path: Option<PathBuf>,
    hresult: HRESULT,
    actual_path: Option<PathBuf>,
    actual_identity: Option<FileIdentity>,
    recycled_item_from_callback: bool,
}

// A non-failing HRESULT can still be a retry, skip or async notification.
// None of those receipts proves that our operation created the named object.
fn pending_or_skipped_shell_status(status: HRESULT) -> bool {
    use windows::Win32::UI::Shell::{
        COPYENGINE_S_CLOSE_PROGRAM, COPYENGINE_S_NOT_HANDLED, COPYENGINE_S_PENDING,
        COPYENGINE_S_PENDING_DELETE, COPYENGINE_S_PROGRESS_PAUSE, COPYENGINE_S_USER_IGNORED,
        COPYENGINE_S_USER_RETRY,
    };
    matches!(
        status,
        windows::Win32::Foundation::S_FALSE
            | COPYENGINE_S_NOT_HANDLED
            | COPYENGINE_S_USER_IGNORED
            | COPYENGINE_S_USER_RETRY
            | COPYENGINE_S_PENDING
            | COPYENGINE_S_PENDING_DELETE
            | COPYENGINE_S_PROGRESS_PAUSE
            | COPYENGINE_S_CLOSE_PROGRAM
    )
}

impl ShellItemResult {
    #[cfg(test)]
    fn for_test(
        kind: ShellItemKind,
        source_path: PathBuf,
        hresult: HRESULT,
        actual_path: Option<PathBuf>,
        actual_identity: Option<FileIdentity>,
    ) -> Self {
        Self {
            kind,
            source_path: Some(source_path),
            hresult,
            actual_path,
            actual_identity,
            recycled_item_from_callback: false,
        }
    }

    fn is_success(&self) -> bool {
        self.hresult.is_ok() && !pending_or_skipped_shell_status(self.hresult)
    }

    fn has_trusted_created_object(&self) -> bool {
        self.kind == ShellItemKind::Delete
            || (self.actual_path.is_some() && self.actual_identity.is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellBatchDisposition {
    CompleteSuccess,
    Failed,
    Partial,
    Uncertain,
}

#[derive(Debug, Clone)]
struct ShellBatchResult {
    expected_items: usize,
    items: Vec<ShellItemResult>,
    perform_hresult: HRESULT,
    finish_hresult: Option<HRESULT>,
    aborted: bool,
    cancel_observed: bool,
}

impl ShellBatchResult {
    #[cfg(test)]
    fn for_test(expected_items: usize, items: Vec<ShellItemResult>, cancel_observed: bool) -> Self {
        Self {
            expected_items,
            items,
            perform_hresult: HRESULT(0),
            finish_hresult: Some(HRESULT(0)),
            aborted: false,
            cancel_observed,
        }
    }

    fn disposition(&self) -> ShellBatchDisposition {
        if self.items.len() != self.expected_items
            || pending_or_skipped_shell_status(self.perform_hresult)
            || self.finish_hresult.is_some_and(pending_or_skipped_shell_status)
            || self.items.iter().any(|item| {
                pending_or_skipped_shell_status(item.hresult)
                    || (item.is_success() && !item.has_trusted_created_object())
            })
        {
            return ShellBatchDisposition::Uncertain;
        }

        let succeeded = self.items.iter().filter(|item| item.is_success()).count();
        if succeeded > 0 && succeeded < self.expected_items {
            return ShellBatchDisposition::Partial;
        }
        if succeeded == 0 && self.expected_items > 0 {
            return ShellBatchDisposition::Failed;
        }
        if self.aborted
            || self.perform_hresult.is_err()
            || self.finish_hresult.is_none_or(HRESULT::is_err)
        {
            return ShellBatchDisposition::Uncertain;
        }
        ShellBatchDisposition::CompleteSuccess
    }

    fn is_complete_success(&self) -> bool {
        self.disposition() == ShellBatchDisposition::CompleteSuccess
    }

    fn detail(&self) -> String {
        format!(
            "Shell batch {:?}: expected {}, callbacks {}, perform=0x{:08X}, finish={}, aborted={}, cancelled={}",
            self.disposition(),
            self.expected_items,
            self.items.len(),
            self.perform_hresult.0 as u32,
            self.finish_hresult
                .map(|value| format!("0x{:08X}", value.0 as u32))
                .unwrap_or_else(|| "missing".to_string()),
            self.aborted,
            self.cancel_observed,
        )
    }
}

#[derive(Default)]
struct ShellProgressState {
    items: Vec<ShellItemResult>,
    pending_elevation: HashMap<(ShellItemKind, String), usize>,
    finish_hresult: Option<HRESULT>,
    nested_failure: Option<HRESULT>,
    cancel_observed: bool,
}

#[implement(IFileOperationProgressSink)]
struct ShellProgressSink {
    cancellation: ShellCancellation,
    state: Arc<Mutex<ShellProgressState>>,
    protect_history_destination: bool,
    guarded_sources: HashMap<String, FileIdentity>,
    replacements: Option<ReplacementTargets>,
    expected_sources: Option<HashMap<String, usize>>,
}

impl ShellProgressSink {
    fn new(cancellation: ShellCancellation, state: Arc<Mutex<ShellProgressState>>) -> Self {
        Self {
            cancellation,
            state,
            protect_history_destination: false,
            guarded_sources: HashMap::new(),
            replacements: None,
            expected_sources: None,
        }
    }
}

impl ShellProgressSink_Impl {
    fn check_replacement(
        &self,
        source: Option<&IShellItem>,
        destination: Option<&IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        let Some(allowed) = &self.replacements else {
            return Ok(());
        };
        let target = crate::shell_safety::callback_destination(source, destination, name)?;
        if replacement_target_matches(allowed, &target, true) {
            return Ok(());
        }
        Err(windows::core::Error::from_hresult(HRESULT::from_win32(
            windows::Win32::Foundation::ERROR_FILE_INVALID.0,
        )))
    }

    fn check_guarded_source(&self, item: Option<&IShellItem>) -> windows::core::Result<()> {
        if !self.protect_history_destination && self.guarded_sources.is_empty() {
            return Ok(());
        }
        let refused = || {
            windows::core::Error::from_hresult(HRESULT::from_win32(
                windows::Win32::Foundation::ERROR_FILE_INVALID.0,
            ))
        };
        let path = item
            .and_then(shell_item_filesystem_path)
            .ok_or_else(refused)?;
        let key = normalized_destination_key(&path);
        if let Some(expected) = self.guarded_sources.get(&key) {
            if collect_service_file_identity(&path).ok().flatten() == Some(*expected) {
                return Ok(());
            }
        } else if path.ancestors().skip(1).any(|parent| {
            self.guarded_sources
                .contains_key(&normalized_destination_key(parent))
        }) {
            // Shell may report each descendant of a requested directory.
            return Ok(());
        }
        Err(refused())
    }

    fn check_cancelled(&self) -> windows::core::Result<()> {
        let result = self.cancellation.check();
        if result.is_err() {
            if let Ok(mut state) = self.state.lock() {
                state.cancel_observed = true;
            }
        }
        result
    }

    fn record_item(
        &self,
        kind: ShellItemKind,
        source: Option<&IShellItem>,
        hresult: HRESULT,
        newly_created: Option<&IShellItem>,
    ) {
        let source_path = source.and_then(shell_item_filesystem_path);
        if matches!(kind, ShellItemKind::Copy | ShellItemKind::Move) {
            if let Some(path) = source_path.as_deref() {
                self.cancellation.clear_current_item(Some(path));
            }
        }
        if let (Some(expected), Some(source_path)) = (&self.expected_sources, &source_path) {
            if !expected.contains_key(&normalized_destination_key(source_path)) {
                // Shell enumerates folder descendants as separate callbacks.
                // Only top-level requests map to journal entries, but a child
                // failure must still fail the entire batch.
                if hresult.is_err() || pending_or_skipped_shell_status(hresult) {
                    if let Ok(mut state) = self.state.lock() {
                        state.nested_failure = Some(hresult);
                    }
                }
                return;
            }
        }
        let actual_path = newly_created.and_then(shell_item_filesystem_path);
        let actual_identity = actual_path
            .as_deref()
            .and_then(|path| collect_service_file_identity(path).ok().flatten());
        if let Ok(mut state) = self.state.lock() {
            let unique_source = source_path.as_ref().is_some_and(|path| {
                self.expected_sources
                    .as_ref()
                    .and_then(|expected| expected.get(&normalized_destination_key(path)))
                    == Some(&1)
            });
            record_shell_result(
                &mut state,
                ShellItemResult {
                    kind,
                    source_path,
                    hresult,
                    actual_path,
                    actual_identity,
                    // PostDeleteItem's newly-created item is the only Shell
                    // evidence that this deletion went to the Recycle Bin.
                    recycled_item_from_callback: kind == ShellItemKind::Delete
                        && newly_created.is_some(),
                },
                unique_source,
            );
        }
    }
}

fn count_shell_sources(paths: impl Iterator<Item = String>) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for path in paths {
        *counts.entry(path).or_insert(0) += 1;
    }
    counts
}

fn record_shell_result(state: &mut ShellProgressState, item: ShellItemResult, unique_source: bool) {
    // PostCopyItem/PostMoveItem are attempt notifications, not one-to-one
    // completion notifications. C-root elevation produces REQUIRES_ELEVATION
    // (often twice), then the actual terminal result. Retain a denied/cancelled
    // terminal result as a failure; never count elevation requests as files.
    // Only supersede this specific, side-effect-free status for a source queued
    // once. Repeated requests, arbitrary errors and multiple created objects
    // remain visible to the conservative uncertainty/rollback checks.
    const REQUIRES_ELEVATION: HRESULT = HRESULT(0x80270002u32 as i32);
    let pending = item.hresult == REQUIRES_ELEVATION
        && item.actual_path.is_none()
        && item.actual_identity.is_none();
    // Most batches never need elevation. Do not rescan or normalize the
    // preceding N-1 callbacks on every single successful small file.
    if unique_source && (pending || !state.pending_elevation.is_empty()) {
        if let Some(source) = item.source_path.as_ref() {
            let key = (item.kind, normalized_destination_key(source));
            if let Some(index) = state.pending_elevation.remove(&key) {
                if pending {
                    state.pending_elevation.insert(key, index);
                }
                state.items[index] = item;
                return;
            }
            if pending {
                state.pending_elevation.insert(key, state.items.len());
            }
        }
    }
    state.items.push(item);
}

impl IFileOperationProgressSink_Impl for ShellProgressSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        self.check_cancelled()
    }

    fn FinishOperations(&self, hrresult: HRESULT) -> windows::core::Result<()> {
        self.cancellation.clear_current_item(None);
        if let Ok(mut state) = self.state.lock() {
            state.finish_hresult = Some(hrresult);
        }
        Ok(())
    }

    fn PreRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check_cancelled()
    }

    fn PostRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        _hrrename: HRESULT,
        _psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreMoveItem(
        &self,
        dwflags: u32,
        psiitem: Option<&IShellItem>,
        psidestinationfolder: Option<&IShellItem>,
        psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check_cancelled()?;
        self.check_guarded_source(psiitem)?;
        self.check_replacement(psiitem, psidestinationfolder, psznewname)?;
        if self.protect_history_destination {
            crate::shell_safety::guard_history_destination(
                dwflags,
                psiitem,
                psidestinationfolder,
                psznewname,
            )?;
        }
        let current = psiitem.and_then(shell_item_filesystem_path);
        self.cancellation.publish_current_item(current.as_deref());
        Ok(())
    }

    fn PostMoveItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        hrmove: HRESULT,
        psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.record_item(ShellItemKind::Move, psiitem, hrmove, psinewlycreated);
        Ok(())
    }

    fn PreCopyItem(
        &self,
        dwflags: u32,
        psiitem: Option<&IShellItem>,
        psidestinationfolder: Option<&IShellItem>,
        psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check_cancelled()?;
        self.check_guarded_source(psiitem)?;
        self.check_replacement(psiitem, psidestinationfolder, psznewname)?;
        if self.protect_history_destination {
            crate::shell_safety::guard_history_destination(
                dwflags,
                psiitem,
                psidestinationfolder,
                psznewname,
            )?;
        }
        let current = psiitem.and_then(shell_item_filesystem_path);
        self.cancellation.publish_current_item(current.as_deref());
        Ok(())
    }

    fn PostCopyItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        hrcopy: HRESULT,
        psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.record_item(ShellItemKind::Copy, psiitem, hrcopy, psinewlycreated);
        Ok(())
    }

    fn PreDeleteItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.check_cancelled()?;
        self.check_guarded_source(psiitem)
    }

    fn PostDeleteItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
        hrdelete: HRESULT,
        psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.record_item(ShellItemKind::Delete, psiitem, hrdelete, psinewlycreated);
        Ok(())
    }

    fn PreNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check_cancelled()
    }

    fn PostNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        _psztemplatename: &PCWSTR,
        _dwfileattributes: u32,
        _hrnew: HRESULT,
        _psinewitem: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn UpdateProgress(&self, iworktotal: u32, iworksofar: u32) -> windows::core::Result<()> {
        self.cancellation
            .publish_progress(iworktotal, iworksofar, None);
        self.check_cancelled()
    }

    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn snapshot_shell_progress(
    state: &Arc<Mutex<ShellProgressState>>,
    cancellation: &ShellCancellation,
    expected_items: usize,
    perform_hresult: HRESULT,
    aborted: bool,
) -> ShellBatchResult {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    ShellBatchResult {
        expected_items,
        items: std::mem::take(&mut state.items),
        perform_hresult: state.nested_failure.unwrap_or(perform_hresult),
        finish_hresult: state.finish_hresult,
        aborted,
        cancel_observed: state.cancel_observed || cancellation.is_cancelled(),
    }
}

#[derive(Debug, Clone)]
struct VerifiedShellRollbackAction {
    original_source: PathBuf,
    action: UndoAction,
    expected_identity: FileIdentity,
}

#[derive(Debug, Clone)]
struct CancellationRollback {
    record_id: u64,
    actions: Vec<VerifiedShellRollbackAction>,
    uncertainties: Vec<String>,
}

fn expected_shell_items(operations: &[ShellFileOperation]) -> Vec<(ShellItemKind, PathBuf)> {
    operations
        .iter()
        .flat_map(|operation| {
            let kind = match operation.cmd {
                FastCopyCmd::Copy => ShellItemKind::Copy,
                FastCopyCmd::Move => ShellItemKind::Move,
                _ => ShellItemKind::Delete,
            };
            operation
                .sources
                .iter()
                .cloned()
                .map(move |source| (kind, source))
        })
        .collect()
}

/// Correlate out-of-order callbacks once by operation and source. Repeated
/// sources are consumed in request order, as in the original linear scan.
struct ShellResultIndex {
    first: HashMap<(ShellItemKind, String), usize>,
    next: Vec<Option<usize>>,
}

impl ShellResultIndex {
    fn new(expected: &[(ShellItemKind, PathBuf)]) -> Self {
        let mut first = HashMap::with_capacity(expected.len());
        let mut next = vec![None; expected.len()];
        for (index, (kind, path)) in expected.iter().enumerate().rev() {
            next[index] = first.insert((*kind, normalized_destination_key(path)), index);
        }
        Self { first, next }
    }

    fn take(&mut self, result: &ShellItemResult) -> Option<usize> {
        let key = (
            result.kind,
            normalized_destination_key(result.source_path.as_deref()?),
        );
        let index = self.first.remove(&key)?;
        if let Some(next) = self.next[index] {
            self.first.insert(key, next);
        }
        Some(index)
    }
}

fn cancellation_rollback_from_results(
    record_id: u64,
    operations: &[ShellFileOperation],
    batch: &ShellBatchResult,
) -> CancellationRollback {
    let expected = expected_shell_items(operations);
    let mut unmatched = ShellResultIndex::new(&expected);
    let mut actual_paths = HashSet::new();
    let mut actions = Vec::new();
    let mut uncertainties = Vec::new();

    // A nested skip/pending signal cannot be assigned to a particular root.
    // Do not move or recycle roots while part of their tree might still change.
    if pending_or_skipped_shell_status(batch.perform_hresult)
        || batch.finish_hresult.is_some_and(pending_or_skipped_shell_status)
    {
        return CancellationRollback {
            record_id,
            actions,
            uncertainties: vec!["Windows 未确认整批操作已结束，已保留结果，请核对后再操作".into()],
        };
    }
    if batch.items.len() != batch.expected_items || batch.expected_items != expected.len() {
        uncertainties.push(format!(
            "Shell 回调数量不完整：计划 {} 项，收到 {} 项",
            expected.len(),
            batch.items.len()
        ));
    }

    for (callback_index, item) in batch.items.iter().enumerate() {
        if pending_or_skipped_shell_status(item.hresult) {
            uncertainties.push(format!(
                "第 {} 项没有返回最终完成凭据（0x{:08X}），请核对文件",
                callback_index + 1, item.hresult.0 as u32,
            ));
            continue;
        }
        let Some(expected_index) = unmatched.take(item) else {
            if item.is_success() {
                uncertainties.push(format!(
                    "第 {} 个成功回调无法对应到原始文件",
                    callback_index + 1
                ));
            }
            continue;
        };
        if !item.is_success() {
            continue;
        }
        let Some(actual_path) = item.actual_path.clone() else {
            uncertainties.push(format!(
                "{} 已报告成功，但 Windows 未返回实际目标路径",
                expected[expected_index].1.display()
            ));
            continue;
        };
        let Some(actual_identity) = item.actual_identity else {
            uncertainties.push(format!(
                "{} 已报告成功，但无法锁定目标文件身份",
                actual_path.display()
            ));
            continue;
        };
        if !actual_paths.insert(normalized_destination_key(&actual_path)) {
            uncertainties.push(format!(
                "Windows 为多个操作返回了同一个目标：{}",
                actual_path.display()
            ));
            continue;
        }
        let lineage_id = format!("cancel:{record_id}:{expected_index}");
        let action = match item.kind {
            ShellItemKind::Copy => UndoAction::RemoveCopy {
                path: actual_path,
                lineage_id,
            },
            ShellItemKind::Move => UndoAction::RestoreMove {
                from: actual_path,
                to: expected[expected_index].1.clone(),
                lineage_id,
            },
            ShellItemKind::Delete => {
                uncertainties.push("传输回调意外包含删除操作".to_string());
                continue;
            }
        };
        actions.push(VerifiedShellRollbackAction {
            original_source: expected[expected_index].1.clone(),
            action,
            expected_identity: actual_identity,
        });
    }

    CancellationRollback {
        record_id,
        actions,
        uncertainties,
    }
}

fn ordered_resolved_targets(
    operations: &[ShellFileOperation],
    batch: &ShellBatchResult,
) -> Result<Vec<VerifiedTransferTarget>> {
    if !batch.is_complete_success() {
        anyhow::bail!(batch.detail());
    }
    let expected = expected_shell_items(operations);
    let mut unmatched = ShellResultIndex::new(&expected);
    let mut targets = Vec::with_capacity(expected.len());
    targets.resize_with(expected.len(), || None);
    for item in &batch.items {
        let index = unmatched
            .take(item)
            .ok_or_else(|| anyhow::anyhow!("Shell success callback could not be correlated"))?;
        if let (Some(path), Some(identity)) = (&item.actual_path, item.actual_identity) {
            targets[index] = Some(VerifiedTransferTarget {
                path: path.clone(),
                identity,
                verified_fingerprint: None,
            });
        }
    }
    targets
        .into_iter()
        .enumerate()
        .map(|(index, target)| {
            target.ok_or_else(|| {
                anyhow::anyhow!(
                    "Shell did not return a verified target for {}",
                    expected[index].1.display()
                )
            })
        })
        .collect()
}

fn execute_verified_shell_rollback(rollback: &CancellationRollback) -> Result<()> {
    let mut verified_actions = Vec::new();
    let mut unresolved = rollback.uncertainties.clone();
    let mut comparison = rollback_data::Comparison::default();
    let mut read_guards = Vec::new();
    for verified in &rollback.actions {
        let active_path = match &verified.action {
            UndoAction::RemoveCopy { path, .. } => path,
            UndoAction::RestoreMove { from, to, .. }
            | UndoAction::ReapplyCopy { from, to, .. }
            | UndoAction::ReapplyMove { from, to, .. } => {
                if !path_confirmed_missing(to) {
                    unresolved.push(format!("无法确认原位置空闲，未自动覆盖：{}", to.display()));
                    continue;
                }
                from
            }
        };
        // A Shell receipt covers the selected root only. Another program can
        // add children after PostCopyItem without changing that directory ID.
        if matches!(verified.action, UndoAction::RemoveCopy { .. })
            && !std::fs::symlink_metadata(active_path).is_ok_and(|meta| meta.is_file())
        {
            unresolved.push(format!(
                "无法确认目录内所有项目都来自本次复制，已保留供核对：{}",
                active_path.display()
            ));
            continue;
        }
        if matches!(verified.action, UndoAction::RemoveCopy { .. }) {
            match comparison.guard_shell_copy(
                &verified.original_source,
                active_path,
                verified.expected_identity,
            ) {
                Ok(guard) => {
                    read_guards.push(guard);
                    verified_actions.push(verified);
                }
                Err(error) => unresolved.push(format!(
                    "已保留副本 {}，请核对：{error:#}", active_path.display()
                )),
            }
            continue;
        }
        match collect_service_file_identity(active_path) {
            Ok(Some(identity)) if identity == verified.expected_identity => {
                verified_actions.push(verified);
            }
            Ok(_) => unresolved.push(format!(
                "文件身份已变化，未执行可能误删数据的回滚：{}",
                active_path.display()
            )),
            Err(error) => unresolved.push(format!(
                "无法核验回滚对象 {}：{error}",
                active_path.display()
            )),
        }
    }

    if !verified_actions.is_empty() {
        let identities = verified_actions
            .iter()
            .map(|item| item.expected_identity)
            .collect();
        let receipts = run_verified_shell_undo(
            &UndoPlan {
                record_id: rollback.record_id,
                direction: HistoryDirection::Undo,
                actions: verified_actions
                    .iter()
                    .map(|verified| verified.action.clone())
                    .collect(),
                conflicts: Vec::new(),
            },
            identities,
        )?;
        drop(read_guards);
        for (verified, receipt) in verified_actions.into_iter().zip(receipts) {
            match &verified.action {
                UndoAction::RemoveCopy { path, .. } if !path_confirmed_missing(path) => {
                    unresolved.push(format!("无法确认复制结果已撤回：{}", path.display()))
                }
                UndoAction::RestoreMove { from, to, .. }
                    if !path_confirmed_missing(from)
                        || !rollback_move_identity_matches(
                            verified.expected_identity,
                            receipt.actual_identity,
                            collect_service_file_identity(to).ok().flatten(),
                        ) =>
                {
                    unresolved.push(format!("移动结果没有可靠地恢复到原位置：{}", to.display()));
                }
                UndoAction::ReapplyCopy { to, .. } | UndoAction::ReapplyMove { to, .. }
                    if !to.exists() =>
                {
                    unresolved.push(format!("历史操作目标没有出现：{}", to.display()));
                }
                _ => {}
            }
        }
    }

    if unresolved.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(unresolved.join("；"))
    }
}

fn rollback_move_identity_matches(
    before: FileIdentity,
    from_shell: Option<FileIdentity>,
    current: Option<FileIdentity>,
) -> bool {
    // A cross-volume move copies the data into a newly created object. Trust
    // that new ID only if it still agrees with Shell's validated result.
    current.is_some_and(|current| {
        Some(current) == from_shell
            && (current == before || current.volume_serial_number != before.volume_serial_number)
    })
}

fn shell_item_filesystem_path(item: &IShellItem) -> Option<PathBuf> {
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    if raw.is_null() {
        return None;
    }
    let value = unsafe { raw.to_string() }.ok().map(PathBuf::from);
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    value
}

fn open_service_identity(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .with_context(|| format!("open {} for identity check", path.display()))
}

fn collect_service_file_identity(path: &Path) -> Result<Option<FileIdentity>> {
    let handle = open_service_identity(path)?;
    staged_identity_from_handle(&handle)
        .map(Some)
        .with_context(|| format!("query identity for {}", path.display()))
}

fn shell_item_count(operations: &[ShellFileOperation]) -> usize {
    operations.iter().map(|item| item.sources.len()).sum()
}

/// Standalone CLI only. Use the same guarded Shell callbacks and collision-safe
/// flags as desktop transfers, without opening the live desktop journal twice.
pub fn run_builtin_transfer(command: FastCopyCmd, sources: &[PathBuf], destination: &Path) -> Result<()> {
    if !matches!(command, FastCopyCmd::Copy | FastCopyCmd::Move) || sources.is_empty() {
        anyhow::bail!("内置文件操作仅支持复制和移动");
    }
    let sources = sources.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>()?;
    for source in &sources {
        source.symlink_metadata().with_context(|| format!("无法读取源项目 {}", source.display()))?;
    }
    let dest = std::path::absolute(destination)?;
    let operations = [ShellFileOperation { cmd: command, sources, dest, target_name: None }];
    let op = &operations[0];
    let guarded = if command == FastCopyCmd::Move {
        source_guard::SourceSnapshot::capture(&op.sources, || false).selected(&operations)?
    } else {
        HashMap::new()
    };
    std::fs::create_dir_all(&op.dest)?;
    let elevated = matches!(destination_handoff_access(&op.dest, &op.sources),
        Ok(DestinationHandoffAccess::RequiresElevation));
    let result = run_guarded_shell_operations(&operations, None, guarded, elevated, ShellCancellation::Never)?;
    if !result.is_complete_success() {
        anyhow::bail!("Windows 未能确认全部项目完成，请先核对目标目录。{}", result.detail());
    }
    Ok(())
}

#[cfg(test)]
fn run_windows_semantic_operations(
    operations: &[ShellFileOperation],
    replace_existing: bool,
) -> Result<ShellBatchResult> {
    run_windows_semantic_operations_with_cancellation(
        operations,
        replace_existing,
        false,
        ShellCancellation::Never,
    )
}

fn managed_shell_operation_flags(replace_existing: bool, requires_elevation: bool) -> u32 {
    let mut flags = FOF_SILENT.0
        | FOF_NOCONFIRMATION.0
        | FOF_NOCONFIRMMKDIR.0
        | FOF_NOERRORUI.0
        | FOFX_ADDUNDORECORD.0;
    if !replace_existing {
        flags |= FOF_RENAMEONCOLLISION.0;
    }
    if requires_elevation {
        // Explorer's copy-progress UI remains suppressed. This flag only re-enables
        // the security-critical UAC consent prompt hidden by FOF_NOERRORUI.
        // REQUIREELEVATION also removes the redundant intermediate confirmation:
        // the user already initiated a transfer into a protected destination.
        flags |= FOFX_SHOWELEVATIONPROMPT.0 | FOFX_REQUIREELEVATION.0;
    }
    flags
}

enum DirectMoveAttempt {
    Finished(ShellBatchResult),
    SourceUnchanged,
}

fn try_same_volume_move(
    operation: &ShellFileOperation,
    cancellation: &ShellCancellation,
    guarded_sources: &HashMap<String, FileIdentity>,
) -> Option<DirectMoveAttempt> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let [source] = operation.sources.as_slice() else {
        return None;
    };
    if operation.cmd != FastCopyCmd::Move {
        return None;
    }
    let name = operation
        .target_name
        .as_deref()
        .map(std::ffi::OsStr::new)
        .or_else(|| source.file_name())?;
    let target = operation.dest.join(name);
    if normalized_destination_key(source) == normalized_destination_key(&target)
        || !path_confirmed_missing(&target)
    {
        return None;
    }

    let handle = open_staged_identity_handle(source).ok()?;
    if handle.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return None;
    }
    let identity = staged_identity_from_handle(&handle).ok()?;
    // Compare the same open handle that will be renamed. A mismatch goes
    // through the guarded Shell preflight, never an unguarded path retry.
    if guarded_sources.get(&normalized_destination_key(source)) != Some(&identity) {
        return None;
    }
    let directory = collect_service_file_identity(&operation.dest).ok()??;
    if identity.volume_serial_number != directory.volume_serial_number
        || cancellation.is_cancelled()
    {
        return None;
    }

    // Rename the identified object without replacing anything at the target.
    // After an uncertain failure, never replay a move that might have happened.
    if let Err(error) = rename_open_staged_object(&handle, &target) {
        if collect_service_file_identity(source).ok().flatten() == Some(identity) {
            return Some(DirectMoveAttempt::SourceUnchanged);
        }
        log::warn!("same-volume rename could not confirm the source after failure: {error}");
        return Some(DirectMoveAttempt::Finished(ShellBatchResult {
            expected_items: 1,
            items: Vec::new(),
            perform_hresult: HRESULT(0x80004005u32 as i32),
            finish_hresult: None,
            aborted: true,
            cancel_observed: cancellation.is_cancelled(),
        }));
    }

    let actual_identity = collect_service_file_identity(&target)
        .ok()
        .flatten()
        .filter(|actual| *actual == identity);
    Some(DirectMoveAttempt::Finished(ShellBatchResult {
        expected_items: 1,
        items: vec![ShellItemResult {
            kind: ShellItemKind::Move,
            source_path: Some(source.clone()),
            hresult: HRESULT(0),
            actual_path: Some(target),
            actual_identity,
            recycled_item_from_callback: false,
        }],
        perform_hresult: HRESULT(0),
        finish_hresult: Some(HRESULT(0)),
        aborted: false,
        cancel_observed: cancellation.is_cancelled(),
    }))
}

#[cfg(test)]
fn run_windows_semantic_operations_with_cancellation(
    operations: &[ShellFileOperation],
    replace_existing: bool,
    requires_elevation: bool,
    cancellation: ShellCancellation,
) -> Result<ShellBatchResult> {
    let replacements = if replace_existing {
        let mut targets = ReplacementTargets::new();
        for target in operation_targets(operations).unwrap() {
            if !path_confirmed_missing(&target) {
                targets.insert(
                    normalized_destination_key(&target),
                    ReplacementStamp::capture(&target).unwrap(),
                );
            }
        }
        Some(targets)
    } else {
        None
    };
    run_guarded_shell_operations(
        operations,
        replacements.as_ref(),
        HashMap::new(),
        requires_elevation,
        cancellation,
    )
}

fn replacement_target_matches(
    allowed: &ReplacementTargets,
    target: &Path,
    allow_children: bool,
) -> bool {
    if let Some(expected) = allowed.get(&normalized_destination_key(target)) {
        return ReplacementStamp::capture(target) == Some(*expected);
    }
    // Replace is an IFileOperation-wide flag. Other top-level names must
    // still be unused. A directory merge also generates descendant callbacks;
    // only permit overwrites below the actual directory approved by the user.
    if path_confirmed_missing(target) {
        return true;
    }
    if !allow_children || ReplacementStamp::capture(target).is_none() {
        return false;
    }
    for parent in target.ancestors().skip(1) {
        if let Some(expected) = allowed.get(&normalized_destination_key(parent)) {
            // The merge itself may have updated its directory's write time.
            return expected.directory
                && ReplacementStamp::capture(parent).is_some_and(|current| {
                    current.directory && current.identity == expected.identity
                });
        }
        if !ReplacementStamp::capture(parent).is_some_and(|stamp| stamp.directory) {
            return false;
        }
    }
    false
}

fn run_guarded_shell_operations(
    operations: &[ShellFileOperation],
    replacements: Option<&ReplacementTargets>,
    guarded_sources: HashMap<String, FileIdentity>,
    requires_elevation: bool,
    cancellation: ShellCancellation,
) -> Result<ShellBatchResult> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .context("initialize managed Shell transfer thread")?;
    let result = (|| -> Result<ShellBatchResult> {
        let operation: IFileOperation =
            unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }
                .context("create managed IFileOperation")?;
        let progress_state = Arc::new(Mutex::new(ShellProgressState::default()));
        let mut sink = ShellProgressSink::new(cancellation.clone(), Arc::clone(&progress_state));
        sink.replacements = replacements.cloned();
        sink.guarded_sources = guarded_sources.clone();
        sink.expected_sources = Some(count_shell_sources(
            operations
                .iter()
                .flat_map(|item| item.sources.iter())
                .map(|path| normalized_destination_key(path)),
        ));
        let progress_sink: IFileOperationProgressSink = sink.into();
        let progress_cookie = unsafe { operation.Advise(&progress_sink) }
            .context("attach managed Shell progress sink")?;
        let flags = managed_shell_operation_flags(replacements.is_some(), requires_elevation);
        unsafe { operation.SetOperationFlags(FILEOPERATION_FLAGS(flags)) }
            .context("configure managed Shell transfer")?;

        for item in operations {
            let destination = shell_item_from_path(&item.dest)?;
            for source_path in &item.sources {
                let source = shell_item_from_path(source_path)?;
                let target_name = item.target_name.as_ref().map(|name| {
                    name.encode_utf16()
                        .chain(std::iter::once(0))
                        .collect::<Vec<_>>()
                });
                let target_name = target_name
                    .as_ref()
                    .map(|value| PCWSTR(value.as_ptr()))
                    .unwrap_or_else(PCWSTR::null);
                match item.cmd {
                    FastCopyCmd::Copy => {
                        unsafe { operation.CopyItem(&source, &destination, target_name, None) }
                            .context("queue managed Shell copy")?
                    }
                    FastCopyCmd::Move => {
                        unsafe { operation.MoveItem(&source, &destination, target_name, None) }
                            .context("queue managed Shell move")?
                    }
                    _ => anyhow::bail!("unsupported managed Shell command: {:?}", item.cmd),
                }
            }
        }

        source_guard::recheck(operations, &guarded_sources, &cancellation)?;
        if let Some(allowed) = replacements {
            let targets =
                operation_targets(operations).context("无法核验即将替换的目标，未开始写入")?;
            if !targets
                .iter()
                .all(|target| replacement_target_matches(allowed, target, false))
            {
                anyhow::bail!("排队期间目标已改变或无法核验，已停止替换，未开始写入");
            }
        }
        let perform_hresult = match unsafe { operation.PerformOperations() } {
            Ok(()) => HRESULT(0),
            Err(error) => error.code(),
        };
        let aborted = match unsafe { operation.GetAnyOperationsAborted() } {
            Ok(value) => value.as_bool(),
            Err(error) => {
                log::warn!("could not query managed Shell aborted state: {error}");
                true
            }
        };
        if let Err(error) = unsafe { operation.Unadvise(progress_cookie) } {
            log::warn!("could not detach managed Shell progress sink: {error}");
        }
        Ok(snapshot_shell_progress(
            &progress_state,
            &cancellation,
            shell_item_count(operations),
            perform_hresult,
            aborted,
        ))
    })();
    unsafe { CoUninitialize() };
    result
}

fn shell_item_from_path(path: &std::path::Path) -> Result<IShellItem> {
    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .with_context(|| format!("create Shell item for {}", path.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellUndoOperation {
    Recycle(PathBuf),
    Copy {
        source: PathBuf,
        destination: PathBuf,
        target_name: String,
    },
    Move {
        source: PathBuf,
        destination: PathBuf,
        target_name: String,
    },
}

fn shell_undo_operations(plan: &UndoPlan) -> Result<Vec<ShellUndoOperation>> {
    if !plan.conflicts.is_empty() {
        anyhow::bail!(
            "undo requires conflict resolution before execution: {} conflict(s)",
            plan.conflicts.len()
        );
    }
    plan.actions
        .iter()
        .filter(|action| !action.is_stationary_move())
        .map(|action| match action {
            UndoAction::RemoveCopy { path, .. } => Ok(ShellUndoOperation::Recycle(path.clone())),
            UndoAction::RestoreMove { from, to, .. } => {
                let destination = to.parent().map(Path::to_path_buf).ok_or_else(|| {
                    anyhow::anyhow!("restore target has no parent: {}", to.display())
                })?;
                let target_name = to
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!("restore target has no final name: {}", to.display())
                    })?;
                Ok(ShellUndoOperation::Move {
                    source: from.clone(),
                    destination,
                    target_name,
                })
            }
            UndoAction::ReapplyCopy { from, to, .. } => {
                let destination = to.parent().map(Path::to_path_buf).ok_or_else(|| {
                    anyhow::anyhow!("restore target has no parent: {}", to.display())
                })?;
                let target_name = to
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!("restore target has no final name: {}", to.display())
                    })?;
                Ok(ShellUndoOperation::Copy {
                    source: from.clone(),
                    destination,
                    target_name,
                })
            }
            UndoAction::ReapplyMove { from, to, .. } => {
                let destination = to.parent().map(Path::to_path_buf).ok_or_else(|| {
                    anyhow::anyhow!("restore target has no parent: {}", to.display())
                })?;
                let target_name = to
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!("restore target has no final name: {}", to.display())
                    })?;
                Ok(ShellUndoOperation::Move {
                    source: from.clone(),
                    destination,
                    target_name,
                })
            }
        })
        .collect()
}

/// Match receipts to the order of history actions before checking paths or
/// passing File IDs to the journal. Shell may report a different order.
fn ordered_shell_undo_result(
    operations: &[ShellUndoOperation],
    mut batch: ShellBatchResult,
) -> Result<Vec<ShellItemResult>> {
    if operations.len() != batch.expected_items || !batch.is_complete_success() {
        anyhow::bail!("历史操作回执不完整：{}", batch.detail());
    }
    let mut indices = HashMap::with_capacity(operations.len());
    for (index, operation) in operations.iter().enumerate() {
        let key = normalized_destination_key(operation.source());
        if indices.insert(key, index).is_some() {
            anyhow::bail!("历史操作包含重复的源路径");
        }
    }
    let mut ordered = vec![None; operations.len()];
    for item in batch.items.drain(..) {
        let source = item.source_path.as_deref().context("历史操作回执缺少源位置")?;
        let index = indices.remove(&normalized_destination_key(source))
            .context("历史操作回执的源位置重复或与原计划不符")?;
        ordered[index] = Some(item);
    }
    batch.items.extend(ordered.into_iter().flatten());
    validate_shell_undo_result(operations, &batch)?;
    Ok(batch.items)
}

fn validate_shell_undo_result(
    operations: &[ShellUndoOperation],
    batch: &ShellBatchResult,
) -> Result<()> {
    if !batch.is_complete_success() {
        anyhow::bail!(
            "history Shell operation was not fully verified: {}",
            batch.detail()
        );
    }
    for (operation, item) in operations.iter().zip(&batch.items) {
        let (expected_kind, expected_source, expected_path) = match operation {
            ShellUndoOperation::Recycle(source) => (ShellItemKind::Delete, source, None),
            ShellUndoOperation::Copy {
                source,
                destination,
                target_name,
            } => (
                ShellItemKind::Copy,
                source,
                Some(destination.join(target_name)),
            ),
            ShellUndoOperation::Move {
                source,
                destination,
                target_name,
            } => (
                ShellItemKind::Move,
                source,
                Some(destination.join(target_name)),
            ),
        };
        if item.kind != expected_kind {
            anyhow::bail!(
                "history Shell callback kind mismatch: expected {expected_kind:?}, got {:?}",
                item.kind
            );
        }
        let expected_source_key = normalized_destination_key(expected_source);
        if item
            .source_path
            .as_deref()
            .map(normalized_destination_key)
            .as_deref()
            != Some(expected_source_key.as_str())
        {
            anyhow::bail!(
                "history Shell callback source mismatch for {}",
                expected_source.display()
            );
        }
        if matches!(operation, ShellUndoOperation::Recycle(_)) && !item.recycled_item_from_callback
        {
            anyhow::bail!(
                "history Shell delete did not return a Recycle Bin item for {}",
                expected_source.display()
            );
        }
        if let Some(expected_path) = expected_path {
            let actual_path = item.actual_path.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "history Shell operation did not identify the object created for {}",
                    expected_path.display()
                )
            })?;
            if normalized_destination_key(actual_path) != normalized_destination_key(&expected_path)
            {
                anyhow::bail!(
                    "目标在执行瞬间出现同名项目；Windows 为避免覆盖把本次结果放到了 {}，记录已转入异常恢复",
                    actual_path.display()
                );
            }
        }
    }
    Ok(())
}

impl ShellUndoOperation {
    fn source(&self) -> &Path {
        match self {
            Self::Recycle(path) => path,
            Self::Copy { source, .. } | Self::Move { source, .. } => source,
        }
    }
}

#[cfg(test)]
fn run_shell_undo(plan: &UndoPlan) -> Result<Vec<ShellItemResult>> {
    let identities = shell_undo_operations(plan)?
        .iter()
        .map(|operation| {
            collect_service_file_identity(operation.source())?.context("missing test file identity")
        })
        .collect::<Result<Vec<_>>>()?;
    run_verified_shell_undo(plan, identities)
}

fn run_verified_shell_undo(
    plan: &UndoPlan,
    identities: Vec<FileIdentity>,
) -> Result<Vec<ShellItemResult>> {
    let operations = shell_undo_operations(plan)?;
    if identities.len() != operations.len() {
        anyhow::bail!("历史操作的源文件身份数量不一致");
    }
    if operations.is_empty() {
        return Ok(Vec::new());
    }
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .context("initialize undo Shell thread")?;
    let result = (|| -> Result<Vec<ShellItemResult>> {
        let operation: IFileOperation =
            unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }
                .context("create undo IFileOperation")?;
        let progress_state = Arc::new(Mutex::new(ShellProgressState::default()));
        let cancellation = ShellCancellation::Never;
        let mut sink = ShellProgressSink::new(cancellation.clone(), Arc::clone(&progress_state));
        sink.protect_history_destination = true;
        for (operation, identity) in operations.iter().zip(identities) {
            let key = normalized_destination_key(operation.source());
            if sink.guarded_sources.insert(key, identity).is_some() {
                anyhow::bail!("历史操作包含重复的源路径");
            }
        }
        sink.expected_sources = Some(count_shell_sources(sink.guarded_sources.keys().cloned()));
        let progress_sink: IFileOperationProgressSink = sink.into();
        let progress_cookie = unsafe { operation.Advise(&progress_sink) }
            .context("attach undo Shell progress sink")?;
        let flags = history_shell_operation_flags();
        unsafe { operation.SetOperationFlags(FILEOPERATION_FLAGS(flags)) }
            .context("configure undo Shell operation")?;

        for undo in &operations {
            match undo {
                ShellUndoOperation::Recycle(path) => {
                    let item = shell_item_from_path(path)?;
                    unsafe { operation.DeleteItem(&item, None) }.with_context(|| {
                        format!("queue recoverable removal for {}", path.display())
                    })?;
                }
                ShellUndoOperation::Move {
                    source,
                    destination,
                    target_name,
                } => {
                    std::fs::create_dir_all(destination).with_context(|| {
                        format!("create original parent directory {}", destination.display())
                    })?;
                    let source_item = shell_item_from_path(source)?;
                    let destination_item = shell_item_from_path(destination)?;
                    let target_name = target_name
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect::<Vec<_>>();
                    unsafe {
                        operation.MoveItem(
                            &source_item,
                            &destination_item,
                            PCWSTR(target_name.as_ptr()),
                            None,
                        )
                    }
                    .with_context(|| {
                        format!(
                            "queue direct lineage restore from {} to {}",
                            source.display(),
                            destination.display()
                        )
                    })?;
                }
                ShellUndoOperation::Copy {
                    source,
                    destination,
                    target_name,
                } => {
                    std::fs::create_dir_all(destination).with_context(|| {
                        format!("create restore destination {}", destination.display())
                    })?;
                    let source_item = shell_item_from_path(source)?;
                    let destination_item = shell_item_from_path(destination)?;
                    let target_name = target_name
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect::<Vec<_>>();
                    unsafe {
                        operation.CopyItem(
                            &source_item,
                            &destination_item,
                            PCWSTR(target_name.as_ptr()),
                            None,
                        )
                    }
                    .with_context(|| {
                        format!(
                            "queue history copy from {} to {}",
                            source.display(),
                            destination.display()
                        )
                    })?;
                }
            }
        }
        let perform_hresult = match unsafe { operation.PerformOperations() } {
            Ok(()) => HRESULT(0),
            Err(error) => error.code(),
        };
        let aborted = unsafe { operation.GetAnyOperationsAborted() }
            .context("read undo Shell result")?
            .as_bool();
        if let Err(error) = unsafe { operation.Unadvise(progress_cookie) } {
            log::warn!("could not detach undo Shell progress sink: {error}");
        }
        let batch = snapshot_shell_progress(
            &progress_state,
            &cancellation,
            operations.len(),
            perform_hresult,
            aborted,
        );
        ordered_shell_undo_result(&operations, batch)
    })();
    unsafe { CoUninitialize() };
    result
}

fn history_shell_operation_flags() -> u32 {
    // The callback rejects occupied targets. Retain no-clobber protection for
    // races after the check: NOCONFIRMATION alone consents to overwriting.
    // History can touch a protected source (recycle/move) as well as a protected
    // destination. Let Shell request UAC only when needed; NOERRORUI otherwise
    // silently aborts undo of a successfully elevated C-root copy. The user has
    // already confirmed in our UI: REQUIREELEVATION skips Shell's redundant
    // "provide administrator permission" dialog, NOT the secure UAC consent.
    FOF_SILENT.0
        | FOF_RENAMEONCOLLISION.0
        | FOF_NOCONFIRMATION.0
        | FOF_NOCONFIRMMKDIR.0
        | FOF_NOERRORUI.0
        | FOF_ALLOWUNDO.0
        | FOFX_ADDUNDORECORD.0
        | FOFX_RECYCLEONDELETE.0
        | FOFX_SHOWELEVATIONPROMPT.0
        | FOFX_REQUIREELEVATION.0
}

fn check_history_execution(journal: &OperationJournal, plan: &UndoPlan) -> Result<UndoPlan> {
    let checked = journal.validate_undo_for_execution(plan)?;
    if !checked.conflicts.is_empty() {
        let detail = checked
            .conflicts
            .iter()
            .take(3)
            .map(|conflict| conflict.message.as_str())
            .collect::<Vec<_>>()
            .join("，");
        anyhow::bail!("执行前发现文件状态变化，已停止操作：{detail}");
    }
    Ok(checked)
}

fn history_retry_is_safe(journal: &OperationJournal, plan: &UndoPlan) -> bool {
    // The execution check already verified all sources against the durable
    // content and identity, and all destinations were vacant. Recheck that
    // baseline only on failure instead of hashing every successful task twice.
    journal
        .validate_undo_for_execution(plan)
        .is_ok_and(|checked| checked.conflicts.is_empty() && checked == *plan)
}

fn sync_history_chain_cards(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    record_id: u64,
    direction: Option<HistoryDirection>,
    reason: String,
) {
    if let Ok(ids) = journal.related_history_record_ids(record_id) {
        for id in ids {
            // A durable journal record may outlive its in-memory task card.
            let _ = tasks.sync_history_action(id, direction, Some(reason.clone()));
        }
    }
}

pub fn start_undo_task(
    journal: OperationJournal,
    tasks: TaskRegistry,
    record_id: u64,
) -> Result<u64> {
    let plan = journal.plan_undo(record_id)?;
    start_confirmed_undo_task(journal, tasks, record_id, &plan)
}

pub fn start_confirmed_undo_task(
    journal: OperationJournal,
    tasks: TaskRegistry,
    record_id: u64,
    expected_plan: &UndoPlan,
) -> Result<u64> {
    if expected_plan.record_id != record_id || !expected_plan.conflicts.is_empty() {
        anyhow::bail!("历史操作已发生变化，请重新预览");
    }
    let _admission = tasks.try_admit_work()?;
    let permit = tasks.scheduler.reserve_history(expected_plan)?;
    let record = journal
        .get(record_id)
        .ok_or_else(|| anyhow::anyhow!("operation journal record {record_id} was not found"))?;
    // Only execute a fresh backend plan. The UI preview is a comparison value.
    let plan = match journal.begin_matching_undo(record_id, Some(expected_plan)) {
        Ok(plan) if plan.conflicts.is_empty() => plan,
        Ok(plan) => anyhow::bail!(serde_json::to_string(&plan.conflicts)?),
        Err(error) => anyhow::bail!(error.to_string()),
    };
    let current_sources = plan
        .actions
        .iter()
        .map(|action| match action {
            UndoAction::RemoveCopy { path, .. } => path.clone(),
            UndoAction::RestoreMove { from, .. }
            | UndoAction::ReapplyCopy { from, .. }
            | UndoAction::ReapplyMove { from, .. } => from.clone(),
        })
        .collect::<Vec<_>>();
    let destination = match plan.direction {
        HistoryDirection::Undo => record
            .items
            .first()
            .and_then(|item| item.original_path.parent()),
        HistoryDirection::Restore => plan.actions.first().and_then(|action| match action {
            UndoAction::ReapplyCopy { to, .. } | UndoAction::ReapplyMove { to, .. } => to.parent(),
            _ => None,
        }),
    }
    .unwrap_or_else(|| Path::new(""));
    let task_id = tasks.prepare_shell_task(
        record.command,
        &current_sources,
        destination,
        CopyTaskEngine::WindowsSemantic,
        TaskDetailMode::Immediate,
    );
    if let Err(error) = tasks
        .attach_journal_record(task_id, record_id)
        .and_then(|_| tasks.label_history_task(task_id, plan.direction))
    {
        fail_history_task(
            &journal,
            &tasks,
            task_id,
            record_id,
            plan.direction,
            true,
            error.to_string(),
        );
        return Err(error.into());
    }
    sync_history_chain_cards(
        &journal,
        &tasks,
        record_id,
        None,
        match plan.direction {
            HistoryDirection::Undo => "正在撤销，请等待结果核验".to_string(),
            HistoryDirection::Restore => "正在恢复传输，请等待结果核验".to_string(),
        },
    );
    if let Err(error) = tasks.mark_running_with_engine(
        task_id,
        CopyTaskEngine::WindowsSemantic,
        match plan.direction {
            HistoryDirection::Undo => "正在撤销并恢复原始位置",
            HistoryDirection::Restore => "正在恢复上一次传输",
        },
    ) {
        fail_history_task(
            &journal,
            &tasks,
            task_id,
            record_id,
            plan.direction,
            true,
            error.to_string(),
        );
        return Err(error.into());
    }
    let worker_tasks = tasks.clone();
    let worker_journal = journal.clone();
    let direction = plan.direction;
    let spawn = std::thread::Builder::new()
        .name(format!("fluentcopy-history-{task_id}"))
        .spawn(move || {
            let _permit = permit;
            finish_history_task(worker_journal, worker_tasks, task_id, plan);
        });
    if let Err(error) = spawn {
        let detail = format!("无法启动历史操作：{error}");
        fail_history_task(
            &journal,
            &tasks,
            task_id,
            record_id,
            direction,
            true,
            detail.clone(),
        );
        anyhow::bail!(detail);
    }
    Ok(task_id)
}

fn finish_history_task(
    journal: OperationJournal,
    tasks: TaskRegistry,
    task_id: u64,
    plan: UndoPlan,
) {
    let record_id = plan.record_id;
    let checked = match check_history_execution(&journal, &plan) {
        Ok(checked) => checked,
        Err(error) => {
            // No Shell operation ran. Keep the original baseline for a later retry.
            fail_history_task(
                &journal,
                &tasks,
                task_id,
                record_id,
                plan.direction,
                true,
                error.to_string(),
            );
            return;
        }
    };
    let outcome = journal
        .history_source_identities(&checked)
        .map_err(anyhow::Error::from)
        .and_then(|identities| {
            let execution = if identities.is_empty() {
                ExecutionInfo::selected(ExecutionEngine::Skipped, "项目已在目标位置，仅核验文件")
            } else {
                let reason = match plan.direction {
                    HistoryDirection::Undo => "按已核验的历史记录撤销文件操作",
                    HistoryDirection::Restore => "按已核验的历史记录恢复传输",
                };
                ExecutionInfo::selected(ExecutionEngine::WindowsSemantic, reason)
            };
            tasks.note_execution(task_id, execution);
            run_verified_shell_undo(&checked, identities)
        })
        .and_then(|results| {
            let _ = tasks.mark_verifying(task_id);
            let receipts = results
                .into_iter()
                .map(|item| item.actual_identity)
                .collect::<Vec<_>>();
            journal
                .complete_shell_history(&checked, &receipts)
                .map_err(|error| anyhow::anyhow!("历史操作结果未能确认：{error}"))
        });
    if let Err(error) = outcome {
        let unchanged = history_retry_is_safe(&journal, &plan);
        fail_history_task(
            &journal,
            &tasks,
            task_id,
            record_id,
            plan.direction,
            unchanged,
            error.to_string(),
        );
        return;
    }
    tasks.complete(task_id);
    let (next, reason) = match plan.direction {
        HistoryDirection::Restore => (Some(HistoryDirection::Undo), "可再次撤销此次传输"),
        HistoryDirection::Undo
            if journal.get(record_id).is_some_and(|record| {
                record
                    .items
                    .iter()
                    .all(|item| item.file_identity.is_some() && item.fingerprint.is_some())
            }) =>
        {
            (
                Some(HistoryDirection::Restore),
                "已撤销，可恢复到原目标位置",
            )
        }
        HistoryDirection::Undo => (None, "副本已撤回，原文件已变化或无法核验，无法恢复传输"),
    };
    sync_history_chain_cards(&journal, &tasks, record_id, next, reason.to_string());
}

fn fail_history_task(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: u64,
    direction: HistoryDirection,
    unchanged: bool,
    mut detail: String,
) {
    let abort = journal.abort_history_action(record_id, direction, unchanged, detail.clone());
    let retry_direction = (unchanged && abort.is_ok()).then_some(direction);
    let reason = if let Err(error) = abort {
        detail.push_str(&format!("，历史记录更新失败：{error}"));
        "历史记录更新失败，请在异常恢复中检查"
    } else if unchanged {
        "操作没有改变文件，可检查后重试"
    } else {
        "部分结果无法确认，请在异常恢复中检查"
    };
    sync_history_chain_cards(
        journal,
        tasks,
        record_id,
        retry_direction,
        reason.to_string(),
    );
    tasks.fail(task_id, detail);
}

pub type SharedConfig = Arc<RwLock<Config>>;

mod transfer;
mod panel;
pub use panel::PanelTransfers;

/// 嵌入桌面应用或 daemon 的本地服务句柄。
pub struct LocalService {
    reservations: DestinationReservations,
    config: SharedConfig,
    ready: Arc<AtomicBool>,
    last_error: Arc<RwLock<Option<String>>>,
    running: Arc<AtomicBool>,
    tasks: TaskRegistry,
    journal: OperationJournal,
    conflict_decisions: ConflictDecisionRegistry,
    owned_jobs: OwnedJobLimiter,
    stop: pipe_stop::PipeStop,
    thread: Option<JoinHandle<()>>,
}

impl LocalService {
    pub fn start(config: Config, pipe_name: impl Into<String>) -> Result<Self> {
        let journal_path = Config::config_path()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?
            .with_file_name("operations.jsonl");
        Self::start_with_journal_path(config, pipe_name, journal_path)
    }

    fn start_with_journal_path(
        config: Config,
        pipe_name: impl Into<String>,
        journal_path: PathBuf,
    ) -> Result<Self> {
        let config = Arc::new(RwLock::new(config));
        let ready = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(RwLock::new(None));
        let running = Arc::new(AtomicBool::new(true));
        let tasks = TaskRegistry::default();
        let conflict_decisions = ConflictDecisionRegistry::default();
        let owned_jobs = OwnedJobLimiter::new(OWNED_JOB_CAPACITY);
        let journal = OperationJournal::open(journal_path)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;

        let reservations = DestinationReservations {
            scheduler: tasks.scheduler.clone(),
            ..DestinationReservations::default()
        };
        let thread_reservations = reservations.clone();
        let thread_config = config.clone();
        let thread_ready = ready.clone();
        let thread_error = last_error.clone();
        let thread_running = running.clone();
        let thread_tasks = tasks.clone();
        let thread_journal = journal.clone();
        let thread_conflict_decisions = conflict_decisions.clone();
        let thread_owned_jobs = owned_jobs.clone();
        let thread_pipe_name = pipe_name.into();
        let stop = pipe_stop::PipeStop::create()?;
        let thread_stop = stop.clone();

        let thread = std::thread::Builder::new()
            .name("fluentcopy-local-service".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .max_blocking_threads(8)
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        set_last_error(&thread_error, format!("create runtime failed: {error}"));
                        return;
                    }
                };

                let result = run_pipe_server(
                    &thread_pipe_name,
                    thread_stop,
                    thread_config,
                    thread_running,
                    thread_ready.clone(),
                    runtime.handle().clone(),
                    thread_tasks,
                    thread_journal,
                    thread_conflict_decisions,
                    thread_owned_jobs,
                    thread_reservations,
                );
                thread_ready.store(false, Ordering::SeqCst);
                if let Err(error) = result {
                    set_last_error(&thread_error, format!("{error:#}"));
                }
            })
            .context("failed to start local service thread")?;

        Ok(Self {
            reservations,
            config,
            ready,
            last_error,
            running,
            tasks,
            journal,
            conflict_decisions,
            owned_jobs,
            stop,
            thread: Some(thread),
        })
    }

    pub fn config(&self) -> SharedConfig {
        self.config.clone()
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.read().ok().and_then(|value| value.clone())
    }

    pub fn tasks(&self) -> TaskRegistry {
        self.tasks.clone()
    }

    pub fn journal(&self) -> OperationJournal {
        self.journal.clone()
    }

    pub fn conflict_decisions(&self) -> ConflictDecisionRegistry {
        self.conflict_decisions.clone()
    }
}

impl Drop for LocalService {
    fn drop(&mut self) {
        // Stop new ownership immediately, before touching locks owned by work
        // that may be blocked in the filesystem or an elevated Shell operation.
        self.ready.store(false, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        self.stop.signal();
        if let Some(thread) = self.thread.take() {
            let owned_jobs = self.owned_jobs.clone();
            let tasks = self.tasks.clone();
            finish_service_shutdown(move || {
                owned_jobs.stop_accepting_and_cancel(&tasks);
                // Keep task/journal/runtime ownership alive until the workers
                // finish. A blocked rollback must not become a UI-thread join.
                let _ = thread.join();
            });
        }
    }
}

fn finish_service_shutdown(cleanup: impl FnOnce() + Send + 'static) -> bool {
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let cleanup_thread = std::thread::Builder::new()
        .name("fluentcopy-service-shutdown".to_string())
        .spawn(move || {
            cleanup();
            let _ = finished_tx.send(());
        });
    let Ok(cleanup_thread) = cleanup_thread else {
        log::error!(target: "fluentcopy.shutdown", "event=service_cleanup_thread_unavailable action=fail_open");
        return false;
    };
    if finished_rx
        .recv_timeout(SERVICE_SHUTDOWN_WAIT_BUDGET)
        .is_ok()
    {
        // The completion message is sent after all expensive cleanup. Detach
        // the now-finishing worker instead of adding even one unbounded join.
        drop(cleanup_thread);
        true
    } else {
        log::warn!(
            target: "fluentcopy.shutdown",
            "event=service_cleanup_timeout timeout_ms={} action=fail_open_background_cleanup",
            SERVICE_SHUTDOWN_WAIT_BUDGET.as_millis()
        );
        drop(cleanup_thread);
        false
    }
}

fn set_last_error(target: &Arc<RwLock<Option<String>>>, message: String) {
    if let Ok(mut value) = target.write() {
        *value = Some(message);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pipe_server(
    pipe_name: &str,
    stop: pipe_stop::PipeStop,
    config: SharedConfig,
    running: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    tasks: TaskRegistry,
    journal: OperationJournal,
    conflict_decisions: ConflictDecisionRegistry,
    owned_jobs: OwnedJobLimiter,
    destination_reservations: DestinationReservations,
) -> Result<()> {
    let pipe_name_w = Arc::new(
        std::ffi::OsStr::new(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>(),
    );
    let ready_event_name = crate::ipc::service_ready_event_name()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let ready_security = crate::ipc_security::LogonIpcSecurity::new(0x0010_0000)?;
    let ready_attributes = ready_security.attributes();
    // Claim the pipe before creating the readiness marker so that a duplicate
    // server never advertises itself.
    let owner_handle = create_pipe_instance(&pipe_name_w, true)?;
    let ready_event = match unsafe {
        CreateEventExW(
            Some(&ready_attributes),
            PCWSTR(ready_event_name.as_ptr()),
            CREATE_EVENT_MANUAL_RESET | CREATE_EVENT_INITIAL_SET,
            0x0010_0000,
        )
    } {
        Ok(event) => event,
        Err(error) => {
            close_unconnected_pipe(owner_handle);
            return Err(error).context("create service ready event");
        }
    };

    // Create the ownership instance synchronously before publishing readiness
    // or starting additional workers. FILE_FLAG_FIRST_PIPE_INSTANCE makes a
    // second FluentCopy runtime fail rather than joining the same pipe name.
    let next_connection_id = Arc::new(AtomicU32::new(1));
    let mut workers = Vec::with_capacity(PIPE_WORKER_COUNT);
    let mut initial_handle = Some(owner_handle);

    for worker_id in 0..PIPE_WORKER_COUNT {
        let worker_pipe_name = pipe_name_w.clone();
        let worker_stop = stop.clone();
        let worker_config = config.clone();
        let worker_running = running.clone();
        let worker_runtime = runtime.clone();
        let worker_tasks = tasks.clone();
        let worker_journal = journal.clone();
        let worker_conflict_decisions = conflict_decisions.clone();
        let worker_owned_jobs = owned_jobs.clone();
        let worker_reservations = destination_reservations.clone();
        let worker_connection_id = next_connection_id.clone();
        let worker_initial_handle = if worker_id == 0 {
            initial_handle.take().map(|instance| PipeInstanceTransfer {
                pipe: instance.pipe.0 as usize,
                connect_event: instance.connect_event.0 as usize,
                overlapped: Box::into_raw(instance.overlapped) as usize,
                connect_pending: instance.connect_pending,
            })
        } else {
            None
        };
        match std::thread::Builder::new()
            .name(format!("fluentcopy-pipe-{worker_id}"))
            .spawn(move || {
                run_pipe_worker(
                    worker_id,
                    worker_pipe_name,
                    worker_stop,
                    worker_initial_handle,
                    worker_config,
                    worker_running,
                    worker_runtime,
                    worker_tasks,
                    worker_journal,
                    worker_conflict_decisions,
                    worker_owned_jobs,
                    worker_reservations,
                    worker_connection_id,
                )
            }) {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                if let Some(instance) = worker_initial_handle {
                    // Spawn failed, so this thread still owns the pending connection.
                    close_unconnected_pipe(unsafe { instance.restore() });
                }
                running.store(false, Ordering::SeqCst);
                stop.signal();
                for worker in workers {
                    let _ = worker.join();
                }
                unsafe {
                    let _ = CloseHandle(ready_event);
                }
                anyhow::bail!("start named pipe worker #{worker_id}: {error}");
            }
        }
    }

    ready.store(running.load(Ordering::SeqCst), Ordering::SeqCst);

    let mut worker_error = None;
    for worker in workers {
        match worker.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                log::warn!("named pipe worker stopped: {error}");
                worker_error.get_or_insert(error);
            }
            Err(_) => {
                let error = anyhow::anyhow!("named pipe worker panicked");
                log::error!("{error}");
                worker_error.get_or_insert(error);
            }
        }
    }

    ready.store(false, Ordering::SeqCst);
    unsafe {
        let _ = CloseHandle(ready_event);
    }
    match worker_error {
        Some(error) if running.load(Ordering::SeqCst) => Err(error),
        _ => Ok(()),
    }
}

struct PipeInstance {
    pipe: HANDLE,
    connect_event: HANDLE,
    overlapped: Box<OVERLAPPED>,
    connect_pending: bool,
}

#[derive(Clone, Copy)]
struct PipeInstanceTransfer {
    pipe: usize,
    connect_event: usize,
    overlapped: usize,
    connect_pending: bool,
}

impl PipeInstanceTransfer {
    unsafe fn restore(self) -> PipeInstance {
        PipeInstance {
            pipe: HANDLE(self.pipe as *mut _),
            connect_event: HANDLE(self.connect_event as *mut _),
            overlapped: unsafe { Box::from_raw(self.overlapped as *mut OVERLAPPED) },
            connect_pending: self.connect_pending,
        }
    }
}

fn cancel_pipe_io(handle: HANDLE, overlapped: &OVERLAPPED) {
    // CancelIoEx only requests cancellation. Keep the OVERLAPPED, its event and
    // the operation's buffer alive until the local pipe driver completes it.
    unsafe {
        let _ = CancelIoEx(handle, Some(overlapped));
        let mut transferred = 0;
        let _ = GetOverlappedResult(handle, overlapped, &mut transferred, true);
    }
}

fn close_unconnected_pipe(instance: PipeInstance) {
    if instance.connect_pending {
        cancel_pipe_io(instance.pipe, &instance.overlapped);
    }
    unsafe {
        let _ = CloseHandle(instance.pipe);
        let _ = CloseHandle(instance.connect_event);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pipe_worker(
    worker_id: usize,
    pipe_name_w: Arc<Vec<u16>>,
    stop: pipe_stop::PipeStop,
    initial_handle: Option<PipeInstanceTransfer>,
    config: SharedConfig,
    running: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    tasks: TaskRegistry,
    journal: OperationJournal,
    conflict_decisions: ConflictDecisionRegistry,
    owned_jobs: OwnedJobLimiter,
    destination_reservations: DestinationReservations,
    next_connection_id: Arc<AtomicU32>,
) -> Result<()> {
    let mut initial_instance = initial_handle.map(|instance| unsafe { instance.restore() });
    while running.load(Ordering::SeqCst) {
        let instance = match initial_instance.take() {
            Some(instance) => instance,
            None => create_pipe_instance(&pipe_name_w, false)?,
        };
        let handle = instance.pipe;
        let mut connected = !instance.connect_pending || stop.connected(instance.connect_event);
        if connected && instance.connect_pending {
            let mut ignored = 0u32;
            connected = unsafe {
                GetOverlappedResult(handle, instance.overlapped.as_ref(), &mut ignored, false)
                    .is_ok()
            };
        }
        if !connected {
            close_unconnected_pipe(instance);
            if !running.load(Ordering::SeqCst) {
                break;
            }
            log::warn!("named pipe worker #{worker_id} connect failed");
            continue;
        }

        let pipe = ConnectedPipe {
            handle,
            event: instance.connect_event,
        };
        if !running.load(Ordering::SeqCst) {
            break;
        }

        let id = next_connection_id.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = handle_connection(
            pipe,
            id,
            config.clone(),
            running.clone(),
            runtime.clone(),
            tasks.clone(),
            journal.clone(),
            conflict_decisions.clone(),
            &owned_jobs,
            &destination_reservations,
        ) {
            log::warn!("connection #{id} failed: {error}");
        }
    }
    if let Some(instance) = initial_instance {
        close_unconnected_pipe(instance);
    }
    Ok(())
}

fn create_pipe_instance(pipe_name_w: &[u16], first_instance: bool) -> Result<PipeInstance> {
    let open_mode = if first_instance {
        PIPE_ACCESS_DUPLEX_FLAG | FILE_FLAG_FIRST_PIPE_INSTANCE.0 | FILE_FLAG_OVERLAPPED.0
    } else {
        PIPE_ACCESS_DUPLEX_FLAG | FILE_FLAG_OVERLAPPED.0
    };
    let security = crate::ipc_security::LogonIpcSecurity::pipe()?;
    let attributes = security.attributes();
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_name_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(open_mode),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_WORKER_COUNT as u32,
            4096,
            4096,
            0,
            Some(&attributes),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let error = unsafe { windows::Win32::Foundation::GetLastError() };
        anyhow::bail!("CreateNamedPipeW failed: {}", error.0);
    }
    let connect_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .inspect_err(|_| unsafe {
            let _ = CloseHandle(handle);
        })
        .context("create named pipe connect event")?;
    let mut overlapped = Box::new(OVERLAPPED {
        hEvent: connect_event,
        ..Default::default()
    });
    let connect_pending = match unsafe { ConnectNamedPipe(handle, Some(overlapped.as_mut())) } {
        Ok(()) => false,
        Err(error) if error.code() == windows::Win32::Foundation::ERROR_IO_PENDING.to_hresult() => {
            true
        }
        Err(error)
            if error.code() == windows::Win32::Foundation::ERROR_PIPE_CONNECTED.to_hresult() =>
        {
            unsafe {
                let _ = windows::Win32::System::Threading::SetEvent(connect_event);
            }
            false
        }
        Err(error) => {
            unsafe {
                let _ = CloseHandle(connect_event);
                let _ = CloseHandle(handle);
            }
            return Err(error).context("begin named pipe connect");
        }
    };
    Ok(PipeInstance {
        pipe: handle,
        connect_event,
        overlapped,
        connect_pending,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_connection(
    pipe: ConnectedPipe,
    id: u32,
    config: SharedConfig,
    running: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    tasks: TaskRegistry,
    journal: OperationJournal,
    conflict_decisions: ConflictDecisionRegistry,
    owned_jobs: &OwnedJobLimiter,
    destination_reservations: &DestinationReservations,
) -> Result<()> {
    let started = Instant::now();
    let request_deadline = started + REQUEST_READ_TIMEOUT;
    let mut length_bytes = [0u8; 4];
    if !pipe.read_exact(&mut length_bytes, request_deadline) {
        return Ok(());
    }

    let length = u32::from_be_bytes(length_bytes) as usize;
    if length == 0 || length > crate::ipc::MAX_IPC_FRAME_BYTES {
        return Ok(());
    }

    let mut request_bytes = vec![0u8; length];
    if !pipe.read_exact(&mut request_bytes, request_deadline) {
        return Ok(());
    }

    let message: IpcMessage = serde_json::from_slice(&request_bytes)?;
    let offered_desktop = match &message.payload {
        IpcMessagePayload::Request(IpcRequest::ShellFileOperationBatch { .. }) => desktop_shell_process_id(),
        _ => None,
    };
    let (mut prepared_shell, mut response) = match &message.payload {
        IpcMessagePayload::Request(IpcRequest::ShellFileOperationBatch { .. }) if offered_desktop.is_none() => (
            None,
            IpcResponse::ShellFileOperationResult {
                handled: false,
                error: Some("未检测到 Windows 文件资源管理器，FluentCopy 已暂停接管".to_string()),
            },
        ),
        IpcMessagePayload::Request(IpcRequest::ShellFileOperationBatch { operations }) => {
            match authorize_explorer_pipe_client(pipe.handle) {
                Ok(()) => match prepare_shell_transfer(
                    operations.clone(),
                    &config,
                    destination_reservations,
                ) {
                    Ok(prepared) => (
                        Some(prepared),
                        IpcResponse::ShellFileOperationResult {
                            handled: true,
                            error: None,
                        },
                    ),
                    Err(error) => (
                        None,
                        IpcResponse::ShellFileOperationResult {
                            handled: false,
                            error,
                        },
                    ),
                },
                Err(detail) => {
                    log::warn!("connection #{id} rejected untrusted Shell client: {detail}");
                    (
                        None,
                        IpcResponse::ShellFileOperationResult {
                            handled: false,
                            error: Some(
                                "Shell request rejected: the named-pipe client is not the current Windows Explorer"
                                    .to_string(),
                            ),
                        },
                    )
                }
            }
        }
        _ => (
            None,
            process_request(&message, &config, &running, &runtime, id),
        ),
    };
    let mut owned_job_permit = None;
    if prepared_shell.is_some() {
        if !running.load(Ordering::SeqCst) {
            prepared_shell = None;
            response = IpcResponse::ShellFileOperationResult {
                handled: false,
                error: Some(
                    "FluentCopy 正在安全停止，本次操作继续由 Windows 文件资源管理器执行"
                        .to_string(),
                ),
            };
        } else if let Some(permit) = owned_jobs.try_reserve() {
            owned_job_permit = Some(permit);
        } else {
            prepared_shell = None;
            response = IpcResponse::ShellFileOperationResult {
                handled: false,
                error: Some(
                    "FluentCopy 的安全任务队列已满，本次操作继续由 Windows 执行".to_string(),
                ),
            };
        }
    }
    let offer_accepted = prepared_shell.is_some();
    let response_message = IpcMessage {
        id: message.id,
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: IpcMessagePayload::Response(response),
    };

    let response_json = serde_json::to_vec(&response_message)?;
    let mut response_frame = Vec::with_capacity(4 + response_json.len());
    response_frame.extend_from_slice(&(response_json.len() as u32).to_be_bytes());
    response_frame.extend_from_slice(&response_json);

    let response_written = pipe.write_all(&response_frame, RESPONSE_WRITE_TIMEOUT);
    if !response_written {
        log::warn!(
            "connection #{id} could not write the complete {} byte response",
            response_frame.len()
        );
    }

    let committed = if response_written && offer_accepted {
        let mut commit = [0u8; 1];
        pipe.read_exact(&mut commit, Instant::now() + SHELL_COMMIT_TIMEOUT)
            && commit[0] == crate::ipc::SHELL_COMMIT_REQUEST
    } else {
        false
    };
    if committed {
        if let Some(prepared) = prepared_shell {
            let command = prepared.command;
            let may_claim = || {
                running.load(Ordering::SeqCst)
                    && config
                        .try_read()
                        .is_ok_and(|value| shell_command_enabled(&value, command))
            };
            let Some(mut owned_job_permit) = owned_job_permit.take() else {
                // No ownership capability has been sent yet. Preserve Explorer's queued
                // operation instead of panicking a pipe worker if an internal reservation
                // invariant is ever broken by a future change.
                log::error!(
                    "Shell batch #{id} was accepted without an owned-job reservation; leaving the operation with Explorer"
                );
                return Ok(());
            };
            // The Hook has requested a capability but has not received one yet.
            // Closing here is still a native replay; publishing after shutdown
            // starts would create an owned job that process teardown could cut off.
            if !may_claim() || desktop_shell_process_id() != offered_desktop {
                return Ok(());
            }
            // Target probing, conflict enumeration and executable discovery
            // still run only after Explorer has transferred ownership.
            let Ok(task_id) = register_committed_shell_task(&prepared, &tasks) else {
                // No capability was issued. Closing the pipe returns the whole
                // declaration batch to Explorer, including during an update.
                return Ok(());
            };
            owned_job_permit.attach_task(task_id);

            let ownership = match create_shell_ownership_capability() {
                Ok(ownership) => ownership,
                Err(error) => {
                    let _ = tasks.discard_unconfirmed(task_id);
                    log::error!("Shell batch #{id} could not create ownership event: {error}");
                    return Ok(());
                }
            };
            if !may_claim() || desktop_shell_process_id() != offered_desktop {
                let _ = tasks.discard_unconfirmed(task_id);
                log::debug!("Shell batch #{id} revoked before ownership because capture was disabled or the desktop changed");
                return Ok(());
            }
            let handoff_id = match prepare_shell_handoff(&prepared, task_id, &journal) {
                Ok(record_id) => record_id,
                Err(error) => {
                    log::warn!("Shell batch #{id} left with Explorer: {error}");
                    let _ = tasks.discard_unconfirmed(task_id);
                    return Ok(());
                }
            };
            if !may_claim() || desktop_shell_process_id() != offered_desktop {
                drop(pipe);
                discard_unstarted_handoff(&journal, handoff_id);
                let _ = tasks.discard_unconfirmed(task_id);
                return Ok(());
            }

            let capability_written = pipe.write_all(&ownership.capability, SHELL_COMMIT_TIMEOUT);
            let ownership_committed = if capability_written {
                await_shell_ownership_decision(
                    pipe.handle,
                    ownership.event,
                    ownership.claim,
                    may_claim,
                    Instant::now() + SHELL_OWNERSHIP_DECISION_TIMEOUT,
                )
            } else {
                // A timed-out write can race with delivery. Revoke the offer
                // through the claim token, or honor a claim the Hook already made.
                hook_claimed_ownership(ownership.claim)
            };
            drop(pipe);
            match ownership_committed {
                Ok(false) => {
                    discard_unstarted_handoff(&journal, handoff_id);
                    let _ = tasks.discard_unconfirmed(task_id);
                    log::debug!("Shell batch #{id} left with Explorer because ownership was not claimed");
                    return Ok(());
                }
                Err(error) => {
                    // No proof that Explorer replayed the batch, nor that it
                    // relinquished it. Preserve the intent without reissuing I/O.
                    let detail = "无法确认资源管理器是否已交接。FluentCopy 未执行传输，请核对源和目标后再决定是否重试。";
                    let saved = transition_journal(
                        &journal, &tasks, task_id, Some(handoff_id),
                        JournalState::NeedsAttention, Some(detail.into()),
                    );
                    let _ = tasks.attach_journal_record(task_id, handoff_id);
                    tasks.fail(task_id, detail);
                    if let Err(publish_error) = tasks.confirm_ownership(task_id) {
                        log::error!("could not publish uncertain handoff #{id}: {publish_error}");
                    }
                    log::error!("event=handoff_uncertain batch={id} record={handoff_id} saved={saved} error={error}");
                    return Ok(());
                }
                Ok(true) => {}
            }

            if let Err(error) = tasks.confirm_ownership(task_id) {
                // The shared kernel event has already transferred ownership. A UI publication
                // failure must never replay or drop the file operation; continue the owned
                // task and retain diagnostics.
                log::error!("Shell batch #{id} could not publish task {task_id}: {error}");
            }

            let work = transfer::TransferWork {
                id, task_id, handoff_id, prepared, owned_job_permit, offered_desktop,
                tasks: tasks.clone(),
                journal: journal.clone(),
                conflict_decisions: conflict_decisions.clone(),
                reservations: destination_reservations.clone(),
                running: Arc::clone(&running),
            };
            runtime.spawn_blocking(move || work.run());
        }
    }
    log::debug!(
        "connection #{id} completed in {}ms",
        started.elapsed().as_millis()
    );
    Ok(())
}

fn wait_for_desktop_shell(running: &AtomicBool, tasks: &TaskRegistry, task_id: u64, previous: Option<u32>) -> Option<u32> {
    let mut previous = previous;
    let mut paused = false;
    while running.load(Ordering::SeqCst) && !tasks.cancel_requested(task_id) {
        let observed = desktop_shell_process_id();
        if observed.is_some() && observed == previous {
            if paused {
                let _ = tasks.update_active_detail(task_id, "资源管理器已恢复，正在准备传输");
            }
            return observed;
        }
        if !paused {
            let _ = tasks.update_active_detail(task_id, "资源管理器未就绪，任务已暂停，恢复后继续");
            paused = true;
        }
        previous = observed;
        std::thread::sleep(Duration::from_millis(250));
    }
    // The service may stop before its cancellation request reaches this task.
    let _ = tasks.mark_rolling_back(task_id, "已停止等待资源管理器，正在取消任务");
    None
}

fn authorize_explorer_pipe_client(handle: HANDLE) -> std::result::Result<(), String> {
    let mut client_process_id = 0u32;
    unsafe { GetNamedPipeClientProcessId(handle, &mut client_process_id) }
        .map_err(|error| format!("read pipe client process id: {error}"))?;
    if client_process_id == 0 {
        return Err("pipe reported client process id 0".to_string());
    }

    let current_session = process_session_id(std::process::id())
        .ok_or_else(|| "read service process session id".to_string())?;
    let client_session = process_session_id(client_process_id)
        .ok_or_else(|| format!("read client process {client_process_id} session id"))?;
    let client_image = process_image_path(client_process_id)
        .ok_or_else(|| format!("read client process {client_process_id} image path"))?;
    let system_explorer = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("explorer.exe"))
        .ok_or_else(|| "resolve absolute SystemRoot Explorer path".to_string())?;

    if is_trusted_explorer_client(
        client_session,
        current_session,
        &client_image,
        &system_explorer,
    ) {
        Ok(())
    } else {
        Err(format!(
            "pid={client_process_id}, session={client_session}/{current_session}, image={}",
            client_image.display()
        ))
    }
}

struct ShellOwnershipCapability {
    event: HANDLE,
    claim: HANDLE,
    capability: [u8; crate::ipc::SHELL_OWNERSHIP_CAPABILITY_BYTES],
}

impl Drop for ShellOwnershipCapability {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.claim);
        }
    }
}

fn create_shell_ownership_capability() -> Result<ShellOwnershipCapability> {
    let security =
        crate::ipc_security::LogonIpcSecurity::new(crate::ipc_security::EVENT_CLIENT_ACCESS)?;
    let attributes = security.attributes();
    let capability = unsafe { CoCreateGuid() }
        .context("generate Shell ownership capability")?
        .to_u128();
    let event_name = crate::ipc::shell_ownership_event_name(capability)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let event =
        unsafe { CreateEventW(Some(&attributes), true, false, PCWSTR(event_name.as_ptr())) }
            .context("create Shell ownership event")?;
    let claim_name = crate::ipc::shell_ownership_claim_name(capability)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let claim =
        match unsafe { CreateSemaphoreW(Some(&attributes), 1, 1, PCWSTR(claim_name.as_ptr())) } {
            Ok(claim) => claim,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(event);
                }
                return Err(error).context("create Shell ownership claim");
            }
        };
    Ok(ShellOwnershipCapability {
        event,
        claim,
        capability: capability.to_be_bytes(),
    })
}

fn await_shell_ownership_decision(
    pipe: HANDLE,
    ownership_event: HANDLE,
    ownership_claim: HANDLE,
    may_claim: impl Fn() -> bool,
    deadline: Instant,
) -> Result<bool> {
    loop {
        // Revocation competes for the same token as Explorer. An already won
        // claim remains owned even if the policy changed before SetEvent arrived.
        if !may_claim() || Instant::now() >= deadline {
            return hook_claimed_ownership(ownership_claim);
        }
        let status = unsafe { WaitForSingleObject(ownership_event, 5) };
        if status == WAIT_OBJECT_0 || status == WAIT_FAILED {
            return hook_claimed_ownership(ownership_claim);
        }

        if unsafe { PeekNamedPipe(pipe, None, 0, None, None, None) }.is_err() {
            return hook_claimed_ownership(ownership_claim);
        }
    }
}

fn hook_claimed_ownership(ownership_claim: HANDLE) -> Result<bool> {
    match unsafe { WaitForSingleObject(ownership_claim, 0) } {
        // The service consumed the only token, atomically revoking the offer.
        WAIT_OBJECT_0 => Ok(false),
        // The Hook consumed it first. Execute even if its SetEvent was delayed.
        WAIT_TIMEOUT => Ok(true),
        WAIT_FAILED => Err(std::io::Error::last_os_error().into()),
        status => anyhow::bail!("unexpected ownership wait result {}", status.0),
    }
}

fn process_session_id(process_id: u32) -> Option<u32> {
    let mut session_id = 0u32;
    unsafe { ProcessIdToSessionId(process_id, &mut session_id) }
        .ok()
        .map(|_| session_id)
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

fn is_trusted_explorer_client(
    process_session: u32,
    current_session: u32,
    image_path: &std::path::Path,
    system_explorer: &std::path::Path,
) -> bool {
    process_session == current_session
        && image_path.is_absolute()
        && system_explorer.is_absolute()
        && image_path
            .to_string_lossy()
            .eq_ignore_ascii_case(&system_explorer.to_string_lossy())
}

fn shell_command_enabled(config: &Config, command: FastCopyCmd) -> bool {
    config.engine_mode == EngineMode::FastCopy
        && config.explorer_shell_hook_enabled
        && config.explorer_paste_enabled
        && config.operation_enabled(command)
}

fn prepare_shell_transfer(
    operations: Vec<ShellFileOperation>,
    config: &SharedConfig,
    destination_reservations: &DestinationReservations,
) -> std::result::Result<PreparedShellTransfer, Option<String>> {
    prepare_transfer(operations, config, destination_reservations, TransferOrigin::Explorer)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferOrigin {
    Explorer,
    Panel,
}

fn prepare_transfer(
    operations: Vec<ShellFileOperation>,
    config: &SharedConfig,
    destination_reservations: &DestinationReservations,
    origin: TransferOrigin,
) -> std::result::Result<PreparedShellTransfer, Option<String>> {
    if operations.is_empty()
        || operations.iter().any(|operation| {
            operation.sources.is_empty()
                || !matches!(operation.cmd, FastCopyCmd::Copy | FastCopyCmd::Move)
        })
    {
        return Err(Some(
            "empty or unsupported Shell file operation batch".to_string(),
        ));
    }
    let first = &operations[0];
    if operations
        .iter()
        .any(|operation| operation.cmd != first.cmd || operation.dest != first.dest)
    {
        return Err(Some(
            "mixed Shell commands or destinations require native execution".to_string(),
        ));
    }
    let command = first.cmd;
    let destination = first.dest.clone();
    let requested_sources = operations
        .iter()
        .flat_map(|operation| operation.sources.iter().cloned())
        .collect::<Vec<_>>();
    let (
        accepted,
        preflight_enabled,
        executable,
        options,
        shell_refresh_enabled,
        detail_mode,
        conflict_policy,
        max_parallel_transfers,
    ) = config
        .read()
        .map(|value| {
            let source_strings = requested_sources
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let destination_string = destination.to_string_lossy();
            (
                origin == TransferOrigin::Panel || (shell_command_enabled(&value, command)
                    && value.should_use_fastcopy_for_transfer(
                        &source_strings,
                        destination_string.as_ref(),
                    )),
                value.destination_preflight_enabled,
                value.fastcopy_exe.clone(),
                value.fastcopy_options.clone(),
                value.shell_refresh_enabled,
                TaskDetailMode::from_exact_progress(value.exact_progress_enabled),
                if origin == TransferOrigin::Panel { ConflictPolicy::AskApp } else { value.conflict_policy },
                value.max_parallel_transfers(),
            )
        })
        .map_err(|error| Some(error.to_string()))?;
    if !accepted {
        return Err(None);
    }
    let offer_reservation = destination_reservations
        .reserve_offer_targets(&operations)
        .ok_or(None)?;
    Ok(PreparedShellTransfer {
        origin,
        operations,
        command,
        sources: requested_sources,
        source_snapshot: source_guard::SourceSnapshot::default(),
        destination,
        shell_refresh_enabled,
        config: config.clone(),
        detail_mode,
        replace_existing: false,
        requires_elevation: false,
        skipped_count: 0,
        max_parallel_transfers,
        scheduler: destination_reservations.scheduler.clone(),
        fallback_reason: None,
        copy_preference: CopyPreference::Auto,
        execution: PreparedShellExecution::ResolveAfterOwnership {
            preflight_enabled,
            executable,
            options,
            policy: conflict_policy,
        },
        _offer_reservation: Some(offer_reservation),
        _destination_reservation: None,
    })
}

enum OwnedTransferResolution {
    Ready(Box<PreparedShellTransfer>),
    Cancelled,
}

fn managed_fallback_after_ownership(
    mut prepared: PreparedShellTransfer,
    tasks: &TaskRegistry,
    task_id: u64,
    detail: impl Into<String>,
    requires_elevation: bool,
) -> OwnedTransferResolution {
    let detail = detail.into();
    log::warn!("owned Shell task {task_id} entered conservative fallback: {detail}");
    let _ = tasks.update_active_detail(task_id, &detail);
    prepared.requires_elevation = requires_elevation;
    prepared.fallback_reason = Some(if requires_elevation {
        "目标权限或预留状态无法确认，改由 Windows 处理授权与同名项目"
    } else {
        "同名目标的预留状态无法确认，改由 Windows 保留两份文件"
    });
    prepared.replace_existing = false;
    prepared.skipped_count = 0;
    prepared.execution = PreparedShellExecution::WindowsSemantic;
    prepared._offer_reservation.take();
    prepared._destination_reservation.take();
    OwnedTransferResolution::Ready(Box::new(prepared))
}

fn resolve_owned_shell_transfer(
    mut prepared: PreparedShellTransfer,
    destination_reservations: &DestinationReservations,
    conflict_decisions: &ConflictDecisionRegistry,
    tasks: &TaskRegistry,
    task_id: u64,
    decision_timeout: Duration,
) -> OwnedTransferResolution {
    // Other entry points without an Explorer wait still need a snapshot.
    prepared.bind_sources(tasks, task_id);
    let pending = std::mem::replace(&mut prepared.execution, PreparedShellExecution::Skipped);
    let PreparedShellExecution::ResolveAfterOwnership {
        preflight_enabled,
        executable,
        mut options,
        policy,
    } = pending
    else {
        prepared.execution = pending;
        return OwnedTransferResolution::Ready(Box::new(prepared));
    };

    if tasks.cancel_requested(task_id) {
        return OwnedTransferResolution::Cancelled;
    }

    // This is an ownership safety gate, not an optional performance feature.
    // Turning off the UI's additional destination diagnostics must never make a
    // protected target enter FastCopy staging under an unelevated process.
    let destination_access = match destination_handoff_access(
        &prepared.destination,
        &prepared.sources,
    ) {
        Ok(access) => access,
        Err(error) => {
            return managed_fallback_after_ownership(
                prepared,
                tasks,
                task_id,
                format!(
                    "目标权限检查异常，已切换到带 UAC 授权的 Windows 文件事务并安全保留同名项目：{error}"
                ),
                true,
            )
        }
    };
    prepared.requires_elevation = destination_access == DestinationHandoffAccess::RequiresElevation;
    if preflight_enabled && prepared.requires_elevation {
        let _ = tasks.update_active_detail(
            task_id,
            "目标位置需要管理员权限；将在实际写入时显示 Windows UAC 授权",
        );
    }

    let Some(offer) = prepared._offer_reservation.as_ref() else {
        return managed_fallback_after_ownership(
            prepared,
            tasks,
            task_id,
            "目标预留意外失效，已改用 Windows 文件事务的自动保留两者策略",
            destination_access == DestinationHandoffAccess::RequiresElevation,
        );
    };
    let conflicts = match if policy == ConflictPolicy::AskApp {
        destination_reservations.conflict_items(&prepared.operations, offer)
    } else {
        // The resolver below probes its own candidates. Only interactive
        // conflicts need a separate snapshot before the user's decision.
        Some(Vec::new())
    } {
        Some(conflicts) => conflicts,
        None => {
            return managed_fallback_after_ownership(
                prepared,
                tasks,
                task_id,
                "同名预留状态异常，已改用 Windows 文件事务的自动保留两者策略",
                destination_access == DestinationHandoffAccess::RequiresElevation,
            )
        }
    };

    let mut displayed_targets = ReplacementTargets::new();
    let effective_policy = if policy == ConflictPolicy::AskApp && !conflicts.is_empty() {
        for conflict in &conflicts {
            if conflict.target_exists && !conflict.reserved_by_active_task {
                let path = Path::new(&conflict.target);
                if let Some(stamp) = ReplacementStamp::capture(path) {
                    displayed_targets.insert(normalized_destination_key(path), stamp);
                }
            }
        }
        let request_id = conflict_decisions.register(
            task_id,
            prepared.command,
            &prepared.destination,
            conflicts,
        );
        let _ =
            tasks.update_active_detail(task_id, "发现同名项目，正在等待 FluentCopy 内的处理选择");
        match conflict_decisions.wait_for_decision(request_id, decision_timeout, || {
            tasks.cancel_requested(task_id)
        }) {
            ConflictWaitOutcome::Decided(decision) => decision.policy(),
            ConflictWaitOutcome::Cancelled => return OwnedTransferResolution::Cancelled,
            ConflictWaitOutcome::TimedOut => {
                let _ = tasks.update_active_detail(
                    task_id,
                    "同名处理等待超时；已采用安全的“跳过冲突项”策略，不会覆盖已有文件",
                );
                ConflictPolicy::Skip
            }
            ConflictWaitOutcome::Unavailable => {
                let _ = tasks.update_active_detail(
                    task_id,
                    "应用内同名请求意外失效；已自动跳过冲突项，其他项目继续传输",
                );
                ConflictPolicy::Skip
            }
        }
    } else if policy == ConflictPolicy::AskApp {
        ConflictPolicy::Auto
    } else {
        policy
    };

    let Some((operations, destination_reservation, conflict_count, skipped_count)) =
        destination_reservations.resolve_and_reserve(&prepared.operations, effective_policy)
    else {
        return managed_fallback_after_ownership(
            prepared,
            tasks,
            task_id,
            "同名目标分配异常，已改用 Windows 文件事务的自动保留两者策略",
            destination_access == DestinationHandoffAccess::RequiresElevation,
        );
    };
    if policy == ConflictPolicy::AskApp
        && effective_policy == ConflictPolicy::Replace
        && destination_reservation
            .replacements
            .iter()
            .any(|(key, stamp)| displayed_targets.get(key) != Some(stamp))
    {
        drop(destination_reservation);
        return managed_fallback_after_ownership(
            prepared,
            tasks,
            task_id,
            "确认期间同名目标发生变化或无法核验，改为由 Windows 保留两份文件",
            destination_access == DestinationHandoffAccess::RequiresElevation,
        );
    }
    prepared._offer_reservation.take();
    prepared._destination_reservation = Some(destination_reservation);
    prepared.operations = operations;
    prepared.skipped_count = skipped_count;
    tasks.record_skipped_items(task_id, skipped_count);
    prepared.replace_existing = conflict_count != 0 && effective_policy == ConflictPolicy::Replace;
    if prepared.replace_existing {
        tasks.flag_replacement_risk(task_id);
    }
    let resolved_sources = prepared
        .operations
        .iter()
        .flat_map(|operation| operation.sources.iter().cloned())
        .collect::<Vec<_>>();
    if !resolved_sources.is_empty() {
        prepared.sources = resolved_sources;
    }

    prepared.execution = if prepared.operations.is_empty() {
        PreparedShellExecution::Skipped
    } else {
        let engine = if prepared.origin == TransferOrigin::Panel {
            ShellExecutionEngine::WindowsSemantic
        } else {
            choose_post_ownership_execution(
                preflight_enabled,
                destination_access,
                prepared.replace_existing,
                &prepared.operations,
            )
        };
        match engine {
            ShellExecutionEngine::FastCopy => {
                options.overwrite = OverwriteMode::False;
                // Acceleration is optional. Decide before exposing an override
                // or creating a stage. Launch revalidates after the queue.
                match FastCopy::resolve_background(executable.as_deref()) {
                    Ok(fastcopy) => PreparedShellExecution::FastCopy { fastcopy, options },
                    Err(_) => {
                        prepared.fallback_reason = Some("未启用外部加速，使用内置 Windows 文件操作");
                        let _ = tasks.update_active_detail(task_id, "正在准备内置 Windows 文件操作");
                        PreparedShellExecution::WindowsSemantic
                    }
                }
            }
            ShellExecutionEngine::WindowsSemantic => PreparedShellExecution::WindowsSemantic,
        }
    };
    OwnedTransferResolution::Ready(Box::new(prepared))
}

fn register_committed_shell_task(prepared: &PreparedShellTransfer, tasks: &TaskRegistry) -> Result<u64> {
    let engine = match prepared.execution {
        PreparedShellExecution::FastCopy { .. } => CopyTaskEngine::FastCopy,
        PreparedShellExecution::ResolveAfterOwnership { .. }
        | PreparedShellExecution::WindowsSemantic
        | PreparedShellExecution::Skipped => CopyTaskEngine::WindowsSemantic,
    };
    Ok(tasks.prepare_shell_task_pending_ownership(
        prepared.command,
        &prepared.sources,
        &prepared.destination,
        engine,
        prepared.detail_mode,
    )?)
}

fn journal_target_paths(prepared: &PreparedShellTransfer) -> Result<Vec<(PathBuf, PathBuf)>> {
    let resolved = prepared
        .operations
        .iter()
        .flat_map(|operation| {
            operation.sources.iter().filter_map(|source| {
                let name = operation
                    .target_name
                    .as_deref()
                    .map(std::ffi::OsStr::new)
                    .or_else(|| source.file_name())?;
                Some((source.clone(), operation.dest.join(name)))
            })
        })
        .collect::<Vec<_>>();
    if resolved.len() != prepared.sources.len() {
        anyhow::bail!("not every prepared operation has a journalable target path");
    }
    Ok(resolved)
}

fn prepare_shell_handoff(
    prepared: &PreparedShellTransfer,
    task_id: u64,
    journal: &OperationJournal,
) -> Result<u64> {
    let requested = journal_target_paths(prepared)?;
    journal
        .try_prepare_shell_handoff(task_id, prepared.command, &requested, &prepared.destination)
        .context("record requested Shell handoff")
}

fn discard_unstarted_handoff(journal: &OperationJournal, handoff_id: u64) {
    if let Err(error) = journal.discard_shell_handoff(handoff_id) {
        log::warn!("Shell handoff #{handoff_id} needs reconciliation: {error}");
    }
}

fn retire_unstarted_owned_handoff(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    handoff_id: u64,
) -> bool {
    let Err(error) = journal.discard_shell_handoff(handoff_id) else {
        return true;
    };
    let detail = format!("未开始传输，但未能清除临时接管记录，请核对日志：{error}");
    transition_journal(
        journal,
        tasks,
        task_id,
        Some(handoff_id),
        JournalState::Failed,
        Some(detail.clone()),
    );
    tasks.fail(task_id, detail);
    false
}

fn finish_unstarted_shell_cancellation(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    handoff_id: u64,
    detail: &str,
) {
    if retire_unstarted_owned_handoff(journal, tasks, task_id, handoff_id) {
        finish_cancelled_rollback(journal, tasks, task_id, None, || Ok(()), detail);
    }
}

fn attach_operation_record(
    prepared: &PreparedShellTransfer,
    tasks: &TaskRegistry,
    task_id: u64,
    journal: &OperationJournal,
    handoff_id: u64,
) -> Result<u64> {
    let resolved = journal_target_paths(prepared)?;
    journal
        .confirm_resolved_handoff(handoff_id, &resolved, prepared.replace_existing)
        .context("persist resolved Shell operation")?;
    tasks
        .attach_journal_record(task_id, handoff_id)
        .context("attach persistent Shell operation to task")?;
    Ok(handoff_id)
}

fn finish_managed_shell_success(
    prepared: &PreparedShellTransfer,
    tasks: &TaskRegistry,
    journal: &OperationJournal,
    task_id: u64,
    record_id: Option<u64>,
    batch: &ShellBatchResult,
    copy_sources: Option<&shell_proof::CopySources>,
) {
    if tasks.cancel_requested(task_id) || batch.cancel_observed {
        finish_managed_shell_rollback(
            prepared,
            tasks,
            journal,
            task_id,
            record_id,
            batch,
            true,
            "Windows 兼容传输已停止",
        );
        return;
    }
    if !batch.is_complete_success() {
        finish_managed_shell_rollback(
            prepared,
            tasks,
            journal,
            task_id,
            record_id,
            batch,
            false,
            &batch.detail(),
        );
        return;
    }
    if let Err(error) = tasks.mark_verifying(task_id) {
        if tasks.cancel_requested(task_id) {
            finish_managed_shell_rollback(
                prepared,
                tasks,
                journal,
                task_id,
                record_id,
                batch,
                true,
                "核验开始时收到停止请求",
            );
        } else {
            tasks.fail(task_id, error.to_string());
        }
        return;
    }
    let journal_verifying = transition_journal(
        journal,
        tasks,
        task_id,
        record_id,
        JournalState::Verifying,
        None,
    );
    if record_id.is_some() && !journal_verifying {
        tasks.fail(
            task_id,
            "传输已结束，但无法持久化核验状态；已停止完成登记，请在恢复中心检查",
        );
        return;
    }
    let mut verified_targets = match ordered_resolved_targets(&prepared.operations, batch) {
        Ok(targets) => targets,
        Err(error) => {
            transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::NeedsAttention,
                Some(error.to_string()),
            );
            tasks.fail(
                task_id,
                format!("传输已结束，但无法安全记录 Windows 实际创建的文件：{error}"),
            );
            return;
        }
    };
    let resolved_targets = verified_targets
        .iter()
        .map(|target| target.path.clone())
        .collect::<Vec<_>>();
    if let Some(record_id) = record_id {
        if let Err(error) = journal.replace_resolved_targets(record_id, &resolved_targets) {
            transition_journal(
                journal,
                tasks,
                task_id,
                Some(record_id),
                JournalState::NeedsAttention,
                Some(error.to_string()),
            );
            tasks.fail(
                task_id,
                format!("传输已结束，但实际目标写入恢复记录失败：{error}"),
            );
            return;
        }
    }
    if tasks.cancel_requested(task_id) {
        finish_managed_shell_rollback(
            prepared,
            tasks,
            journal,
            task_id,
            record_id,
            batch,
            true,
            "核验阶段收到停止请求",
        );
        return;
    }
    if prepared.shell_refresh_enabled {
        notify_shell_directory_changed(&prepared.destination);
        if prepared.command == FastCopyCmd::Move {
            let source_directories = prepared
                .sources
                .iter()
                .filter_map(|source| source.parent())
                .collect::<HashSet<_>>();
            for directory in source_directories {
                if directory != prepared.destination {
                    notify_shell_directory_changed(directory);
                }
            }
        }
    }
    let requested_undo = record_id.is_some()
        && live_safe_undo_enabled(&prepared.config)
        && !prepared.replace_existing;
    let captured = requested_undo && shell_proof::capture_targets(
        prepared.command,
        copy_sources,
        &mut verified_targets,
        &|| tasks.cancel_requested(task_id),
    );
    if tasks.cancel_requested(task_id) {
        finish_managed_shell_rollback(
            prepared, tasks, journal, task_id, record_id, batch, true,
            "撤销摘要核验时收到停止请求",
        );
        return;
    }
    let unverified = requested_undo && !captured;
    if unverified {
        log::warn!("event=undo_proof_unavailable task={task_id} engine=managed_shell");
    }
    let completed_record = transition_completed_journal(
        journal,
        tasks,
        task_id,
        record_id,
        captured && live_safe_undo_enabled(&prepared.config),
        &verified_targets,
    );
    if tasks.cancel_requested(task_id) {
        finish_managed_shell_rollback(
            prepared,
            tasks,
            journal,
            task_id,
            record_id,
            batch,
            true,
            "完成登记时收到停止请求",
        );
        return;
    }
    let completed_record = match completed_record {
        Ok(record) => record,
        Err(error) => {
            let detail = format!("完成登记未通过，请在恢复中心核对结果后再决定是否重试：{error}");
            transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::NeedsAttention,
                Some(detail.clone()),
            );
            tasks.fail(task_id, detail);
            return;
        }
    };
    let totals = completed_record.as_ref().and_then(verified_target_totals);
    if !commit_transfer_completion(tasks, task_id, totals.map(|(_, bytes)| bytes)) {
        finish_managed_shell_rollback(
            prepared,
            tasks,
            journal,
            task_id,
            record_id,
            batch,
            true,
            "完成登记同时收到停止请求",
        );
        return;
    }
    if let Some((count, bytes)) = totals {
        tasks.apply_completed_target_totals(task_id, count, bytes);
    }
    // Verified totals do not necessarily include a type/size distribution.
    tasks.refresh_completed_target_stats(task_id, resolved_targets.iter());
    let safe_undo_ready = safe_undo_allowed(
        completed_record.is_some()
            && record_id.is_some_and(|record_id| journal_history_actionable(journal, record_id)),
        prepared.replace_existing,
    );
    let _ = tasks.set_undo_availability(
        task_id,
        safe_undo_ready,
        Some(if safe_undo_ready {
            if prepared.command == FastCopyCmd::Move {
                "可撤销：移动链将直接恢复到最初位置".to_string()
            } else {
                "可撤销：只移除本次创建且未改变的副本".to_string()
            }
        } else if prepared.replace_existing {
            "本次替换了既有项目；未保存原项目备份，因此不会提供可能误删数据的撤销".to_string()
        } else if unverified {
            "未能核对整批文件的身份和内容，已保留结果并关闭本次撤销，请检查目标文件".to_string()
        } else {
            "本任务没有可用的持久化撤销记录".to_string()
        }),
    );
}

fn safe_undo_allowed(journal_ready: bool, replace_existing: bool) -> bool {
    journal_ready && !replace_existing
}

fn live_safe_undo_enabled(config: &SharedConfig) -> bool {
    config
        .read()
        .map(|value| value.safe_undo_enabled)
        .unwrap_or(false)
}

fn journal_history_actionable(journal: &OperationJournal, record_id: u64) -> bool {
    // Completion already captured the content digest. Re-running plan_undo here
    // reread the entire payload while still owning the disk scheduler permit.
    // This is only a button-availability hint; the explicit undo request still
    // performs full planning and execution-boundary content/identity checks.
    journal.get(record_id).is_some_and(|record| {
        record.state == JournalState::Completed
            && !record.items.is_empty()
            && record.items.iter().all(|item| {
                item.fingerprint
                    .is_some_and(|fingerprint| fingerprint.content_digest.is_some())
                    && item.file_identity.is_some()
                    && std::fs::symlink_metadata(&item.current_path).is_ok()
            })
    })
}

fn commit_transfer_completion(
    tasks: &TaskRegistry,
    task_id: u64,
    transferred_bytes: Option<u64>,
) -> bool {
    tasks.complete_if_not_cancelled(task_id, transferred_bytes)
}

#[allow(clippy::too_many_arguments)]
fn finish_managed_shell_rollback(
    prepared: &PreparedShellTransfer,
    tasks: &TaskRegistry,
    journal: &OperationJournal,
    task_id: u64,
    record_id: Option<u64>,
    batch: &ShellBatchResult,
    cancelled: bool,
    reason: &str,
) {
    // A successful post-copy callback proves the current object's identity,
    // not that this batch created it. Removing a merged directory would also
    // remove the user's pre-existing contents. We have no pre-replace backup.
    if prepared.replace_existing {
        let detail = if cancelled {
            "已停止传输。替换或合并可能已经部分完成，无法自动还原，请核对源位置和目标位置。"
                .to_string()
        } else {
            format!("替换或合并未完整完成。已保留现有结果，请核对源位置和目标位置。{reason}")
        };
        let saved = transition_journal(
            journal,
            tasks,
            task_id,
            record_id,
            JournalState::NeedsAttention,
            Some(detail.clone()),
        );
        tasks.fail(
            task_id,
            if record_id.is_some() && !saved {
                format!("{detail} 恢复记录写入失败，请勿直接重复操作。")
            } else {
                detail
            },
        );
        return;
    }
    let _ = tasks.mark_rolling_back(
        task_id,
        if cancelled {
            "已收到停止请求，正在核验并恢复本次创建的文件"
        } else {
            "传输未完整完成，正在核验并恢复已创建的文件"
        },
    );
    let journal_entered = transition_journal(
        journal,
        tasks,
        task_id,
        record_id,
        JournalState::RollingBack,
        Some(reason.to_string()),
    );
    if record_id.is_some() && !journal_entered {
        tasks.fail(
            task_id,
            "无法保存回滚意图，已保留文件供核对；请勿重复传输或撤销".to_string(),
        );
        log::error!("event=rollback_blocked task={task_id} reason=journal_intent_unavailable engine=managed_shell");
        return;
    }
    let rollback = cancellation_rollback_from_results(
        record_id.unwrap_or(task_id),
        &prepared.operations,
        batch,
    );
    match execute_verified_shell_rollback(&rollback) {
        Ok(()) => {
            let journal_finished = transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::RolledBack,
                None,
            );
            if record_id.is_some() && (!journal_entered || !journal_finished) {
                tasks.fail(
                    task_id,
                    "文件已恢复，但恢复日志没有完成落盘；请在安全诊断中检查".to_string(),
                );
            } else if cancelled {
                if let Err(error) = tasks.mark_cancelled(task_id) {
                    tasks.fail(task_id, error.to_string());
                }
            } else {
                tasks.fail(task_id, format!("{reason}；已安全恢复本次产生的文件"));
            }
        }
        Err(error) => {
            transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::NeedsAttention,
                Some(error.to_string()),
            );
            tasks.fail(
                task_id,
                format!("{reason}；只回滚了身份可确认的结果，仍需检查：{error}"),
            );
        }
    }
}

fn finish_managed_shell_error_after_cancel(
    tasks: &TaskRegistry,
    journal: &OperationJournal,
    task_id: u64,
    record_id: Option<u64>,
    engine_error: &str,
) -> bool {
    if !tasks.cancel_requested(task_id) {
        return false;
    }
    // Errors returned before PerformOperations mean that no queued operation was executed.
    // In particular, never infer destination names and delete them: a pre-existing file may
    // already occupy that path.
    finish_cancelled_rollback(
        journal,
        tasks,
        task_id,
        record_id,
        || Ok(()),
        &format!("FluentCopy 安全文件引擎（Windows 文件 API）在执行前中止：{engine_error}"),
    );
    true
}

fn finish_skipped_shell_transfer(tasks: &TaskRegistry, task_id: u64, skipped_count: usize) {
    tasks.record_skipped_items(task_id, skipped_count);
    if let Err(error) = tasks.mark_running_with_engine(
        task_id,
        CopyTaskEngine::WindowsSemantic,
        format!("无需写入：已跳过 {skipped_count} 个项目（原位置或同名处理规则）"),
    ) {
        if tasks.cancel_requested(task_id) {
            let _ = tasks.mark_cancelled(task_id);
        } else {
            tasks.fail(task_id, error.to_string());
        }
        return;
    }
    tasks.note_execution(
        task_id,
        ExecutionInfo::selected(ExecutionEngine::Skipped, "所选项目均已跳过，未写入目标"),
    );
    if !commit_transfer_completion(tasks, task_id, Some(0)) {
        if tasks.cancel_requested(task_id) {
            let _ = tasks.mark_cancelled(task_id);
        } else {
            tasks.fail(task_id, "跳过任务无法登记完成状态".to_string());
        }
        return;
    }
    let _ = tasks.set_undo_availability(
        task_id,
        false,
        Some("没有写入目标，因此无需撤销".to_string()),
    );
}

fn note_transfer_execution(
    journal: &OperationJournal,
    record_id: Option<u64>,
    tasks: &TaskRegistry,
    task_id: u64,
    execution: ExecutionInfo,
) {
    log::info!(
        "event=transfer_execution task={task_id} record={record_id:?} engine={:?} fallback={}",
        execution.engine,
        execution.fallback
    );
    if let Some(id) = record_id {
        journal.note_execution(id, &execution);
    }
    tasks.note_execution(task_id, execution);
}

fn windows_execution(prepared: &PreparedShellTransfer) -> ExecutionInfo {
    if let Some(reason) = prepared.fallback_reason {
        return ExecutionInfo::fallback(ExecutionEngine::WindowsSemantic, reason);
    }
    let reason = if prepared.copy_preference == CopyPreference::WindowsSemantic {
        "按手动选择使用 Windows 文件事务"
    } else if prepared.requires_elevation {
        "目标位置需要 Windows 管理员授权"
    } else if prepared.replace_existing {
        "同名项目按已选规则替换"
    } else if prepared.command == FastCopyCmd::Move {
        "移动需要逐项记录目标，便于停止时回滚"
    } else if prepared
        .operations
        .iter()
        .any(|operation| operation.target_name.is_some())
    {
        "需要按指定名称保存复制结果"
    } else {
        "目标名称冲突或无法确认空闲，交由 Windows 处理"
    };
    ExecutionInfo::selected(ExecutionEngine::WindowsSemantic, reason)
}

#[allow(clippy::too_many_arguments)]
fn execute_owned_windows_semantic_transfer(
    prepared: &PreparedShellTransfer,
    tasks: &TaskRegistry,
    journal: &OperationJournal,
    connection_id: u32,
    task_id: u64,
    record_id: Option<u64>,
    permit: TransferPermit,
    running_detail: String,
) {
    if tasks.cancel_requested(task_id) {
        finish_cancelled_rollback(
            journal,
            tasks,
            task_id,
            record_id,
            || Ok(()),
            "传输引擎启动前已停止；没有写入目标内容",
        );
        return;
    }

    if let Err(error) = tasks.mark_running_with_engine(
        task_id,
        CopyTaskEngine::WindowsSemantic,
        running_detail,
    ) {
        if tasks.cancel_requested(task_id) {
            finish_cancelled_rollback(
                journal,
                tasks,
                task_id,
                record_id,
                || Ok(()),
                "传输引擎启动同时收到停止请求；没有写入目标内容",
            );
            return;
        }
        // The in-memory card is presentation state. Ownership has already moved from
        // Explorer, so a poisoned/missing card must not suppress the actual file operation.
        log::error!(
            "Shell batch #{connection_id} could not publish running state for task {task_id}: {error}; continuing owned operation"
        );
        let _ = tasks.set_undo_availability(
            task_id,
            false,
            Some(format!("任务状态更新失败，本次仍继续传输：{error}")),
        );
    }

    let _permit = permit;
    let cancellation = ShellCancellation::task(tasks, task_id);
    tasks.record_engine_start(task_id);
    let mut guarded_sources = if prepared.command == FastCopyCmd::Move
        || prepared.replace_existing
        || !prepared.source_snapshot.is_empty()
    {
        match prepared.source_snapshot.selected(&prepared.operations) {
            Ok(ids) => ids,
            Err(error) => {
                let detail = error.to_string();
                transition_journal(
                    journal,
                    tasks,
                    task_id,
                    record_id,
                    JournalState::Failed,
                    Some(detail.clone()),
                );
                tasks.fail(task_id, detail);
                return;
            }
        }
    } else {
        HashMap::new()
    };
    let mut route = windows_execution(prepared);
    if !prepared.replace_existing && !prepared.requires_elevation {
        if let [operation] = prepared.operations.as_slice() {
            match try_same_volume_move(operation, &cancellation, &guarded_sources) {
                None => {}
                Some(DirectMoveAttempt::SourceUnchanged) => {
                    route = ExecutionInfo::fallback(
                        ExecutionEngine::WindowsSemantic,
                        "同卷直接移动未成功，已核对源文件身份，交由 Windows 处理",
                    );
                }
                Some(DirectMoveAttempt::Finished(batch)) => {
                    let execution = match prepared.fallback_reason {
                        Some(reason) => {
                            ExecutionInfo::fallback(ExecutionEngine::SameVolumeMove, reason)
                        }
                        None => ExecutionInfo::selected(
                            ExecutionEngine::SameVolumeMove,
                            "同一磁盘卷上的单项移动，直接更改位置",
                        ),
                    };
                    note_transfer_execution(journal, record_id, tasks, task_id, execution);
                    if batch.is_complete_success() {
                        tasks.mark_same_volume_move(task_id);
                    }
                    log::info!(
                        "event=same_volume_move batch={connection_id} task={task_id} {}",
                        batch.detail()
                    );
                    finish_managed_shell_success(
                        prepared, tasks, journal, task_id, record_id, &batch, None,
                    );
                    return;
                }
            }
        }
    }
    note_transfer_execution(journal, record_id, tasks, task_id, route);
    let replacements = if prepared.replace_existing {
        prepared
            ._destination_reservation
            .as_ref()
            .map(|reservation| &reservation.replacements)
    } else {
        None
    };
    let copy_sources = if prepared.command == FastCopyCmd::Copy
        && record_id.is_some()
        && !prepared.replace_existing
        && live_safe_undo_enabled(&prepared.config)
    {
        let _ = tasks.update_active_detail(task_id, "正在为安全撤销核对复制源");
        let proof = shell_proof::CopySources::capture(
            &prepared.operations, &mut guarded_sources, &|| cancellation.is_cancelled(),
        );
        if cancellation.is_cancelled() {
            finish_cancelled_rollback(
                journal, tasks, task_id, record_id, || Ok(()),
                "核对复制源时已停止，尚未写入目标",
            );
            return;
        }
        let _ = tasks.update_active_detail(task_id, "正在使用 Windows 文件操作复制");
        proof
    } else {
        None
    };
    match run_guarded_shell_operations(
        &prepared.operations,
        replacements,
        guarded_sources,
        prepared.requires_elevation,
        cancellation,
    ) {
        Ok(batch) => {
            finish_managed_shell_success(
                prepared,
                tasks,
                journal,
                task_id,
                record_id,
                &batch,
                copy_sources.as_ref(),
            );
            if batch.is_complete_success() && !batch.cancel_observed {
                log::info!(
                    "event=shell_batch_result batch={connection_id} {}",
                    batch.detail()
                );
            } else {
                log::warn!(
                    "event=shell_batch_result batch={connection_id} {}",
                    batch.detail()
                );
            }
        }
        Err(error) => {
            let error = error.to_string();
            if finish_managed_shell_error_after_cancel(
                tasks,
                journal,
                task_id,
                record_id,
                &error,
            ) {
                return;
            }
            transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::Failed,
                Some(error.clone()),
            );
            tasks.fail(task_id, &error);
            log::error!("Shell batch #{connection_id} failed: {error}");
        }
    }
}

fn launch_prepared_shell_transfer(
    mut prepared: PreparedShellTransfer,
    tasks: &TaskRegistry,
    journal: &OperationJournal,
    connection_id: u32,
    task_id: u64,
    record_id: u64,
    permit: TransferPermit,
) {
    if matches!(prepared.execution, PreparedShellExecution::Skipped) {
        finish_skipped_shell_transfer(tasks, task_id, prepared.skipped_count);
        drop(permit);
        return;
    }
    if tasks.cancel_requested(task_id) {
        finish_cancelled_rollback(
            journal,
            tasks,
            task_id,
            Some(record_id),
            || Ok(()),
            "传输引擎尚未启动，已取消本次操作",
        );
        return;
    }
    // Freeze the selected route before creating staging files or invoking any
    // engine. Both UI overrides and this claim use the same task write lock.
    if matches!(prepared.execution, PreparedShellExecution::FastCopy { .. }) {
        prepared.copy_preference = tasks.lock_copy_choice(task_id).unwrap_or_default();
        if prepared.copy_preference == CopyPreference::WindowsSemantic {
            prepared.execution = PreparedShellExecution::WindowsSemantic;
        }
    }
    let planned_stage = (prepared.command == FastCopyCmd::Copy
        && matches!(prepared.execution, PreparedShellExecution::FastCopy { .. }))
    .then(|| StagedCopyTransaction::planned_path(task_id, &prepared.destination));
    // The concrete staging path is now recoverable even if the app exits
    // after creating the directory but before receiving the engine result.
    if let Err(error) = journal.start_transfer(record_id, planned_stage.as_deref()) {
        let detail = format!(
            "无法保存任务运行记录，已停止传输，源和目标均未更改。请核对日志后重试。{error}"
        );
        let _ = transition_journal(
            journal,
            tasks,
            task_id,
            Some(record_id),
            JournalState::Failed,
            Some(detail.clone()),
        );
        tasks.fail(task_id, detail);
        return;
    }
    let record_id = Some(record_id);
    if matches!(prepared.execution, PreparedShellExecution::WindowsSemantic) {
        let running_detail = if prepared.requires_elevation {
            "目标位置需要管理员授权；授权后由 FluentCopy 安全文件引擎继续传输"
        } else {
            "正在使用 FluentCopy 安全文件引擎（Windows 文件 API）传输"
        };
        execute_owned_windows_semantic_transfer(
            &prepared,
            tasks,
            journal,
            connection_id,
            task_id,
            record_id,
            permit,
            running_detail.to_string(),
        );
        return;
    }

    let Some((fastcopy, options)) = (match &prepared.execution {
        PreparedShellExecution::FastCopy { fastcopy, options } => Some((fastcopy, options)),
        _ => None,
    }) else {
        // Ownership is already ours. Treat an unexpected future execution state
        // as a managed Windows transfer instead of panicking and losing the task.
        prepared.fallback_reason = Some("原执行计划不可用");
        execute_owned_windows_semantic_transfer(
            &prepared,
            tasks,
            journal,
            connection_id,
            task_id,
            record_id,
            permit,
            "执行计划状态异常，已切换到 Windows 文件事务".to_string(),
        );
        return;
    };
    // Staging a Move with FastCopy's move command would remove the source before the
    // private stage is published. A cancellation could then destroy the only remaining
    // copy. The resolver normally routes every Move to WindowsSemantic; retain this
    // independent last-line guard so a future planner regression cannot cause data loss.
    if prepared.command != FastCopyCmd::Copy {
        prepared.fallback_reason = Some("此操作不适用于复制暂存区，已切换到可回滚的移动方式");
        execute_owned_windows_semantic_transfer(
            &prepared,
            tasks,
            journal,
            connection_id,
            task_id,
            record_id,
            permit,
            "移动操作已切换到可回滚的 Windows 文件事务".to_string(),
        );
        return;
    }
    if tasks.cancel_requested(task_id) {
        finish_cancelled_rollback(
            journal,
            tasks,
            task_id,
            record_id,
            || Ok(()),
            "传输引擎尚未启动，已取消本次操作",
        );
        return;
    }
    // Keep-both and skip decisions can also have waited on a conflict
    // prompt. Never discard a captured source identity when switching engines.
    if !prepared.source_snapshot.is_empty() {
        let cancellation = ShellCancellation::task(tasks, task_id);
        let checked = prepared.source_snapshot.selected(&prepared.operations).and_then(|ids| {
            source_guard::recheck(&prepared.operations, &ids, &cancellation)
        });
        if let Err(error) = checked {
            if tasks.cancel_requested(task_id) {
                finish_cancelled_rollback(
                    journal, tasks, task_id, record_id, || Ok(()),
                    "源项目核对期间已停止，未写入目标",
                );
            } else {
                let detail = error.to_string();
                transition_journal(
                    journal, tasks, task_id, record_id, JournalState::Failed, Some(detail.clone()),
                );
                tasks.fail(task_id, detail);
            }
            return;
        }
    }
    let staging = match planned_stage
        .context("未记录 FastCopy 暂存计划")
        .and_then(|path| {
            StagedCopyTransaction::create_planned(path, &prepared.sources, &prepared.destination)
        }) {
        Ok(staging) => staging,
        Err(error) => {
            prepared.fallback_reason = Some("无法在目标磁盘创建 FastCopy 暂存区");
            execute_owned_windows_semantic_transfer(
                &prepared,
                tasks,
                journal,
                connection_id,
                task_id,
                record_id,
                permit,
                format!("无法建立 FastCopy 安全暂存区，已切换到 Windows 文件事务：{error}"),
            );
            return;
        }
    };
    // Process creation cannot happen on Explorer's fail-fast IPC path: even a healthy
    // CreateProcess call can exceed the Hook's total deadline and make every request fall
    // back to Windows.  The offer therefore validates the executable and all transfer
    // semantics, then the dispatcher starts the engine only after the commit byte arrives.
    // A transient FastCopy launch failure is retried off the Explorer thread; if all attempts
    // fail, the already accepted batch is still executed with a managed IFileOperation.
    let mut last_launch_error = None;
    let mut job = None;
    for attempt in 0..3 {
        if tasks.cancel_requested(task_id) {
            break;
        }
        tasks.record_engine_start(task_id);
        match fastcopy.spawn_background_job(
            prepared.command,
            &prepared.sources,
            staging.stage_root(),
            options,
        ) {
            Ok(started) => {
                job = Some(started);
                break;
            }
            Err(error) => {
                last_launch_error = Some(error.to_string());
                if !crate::fastcopy::is_retryable_fastcopy_launch_error(&error) {
                    break;
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
    let Some(mut job) = job else {
        if tasks.cancel_requested(task_id) {
            finish_cancelled_rollback(
                journal,
                tasks,
                task_id,
                record_id,
                || staging.rollback(),
                "传输启动前已取消，私有暂存区已清理",
            );
            return;
        }
        let fastcopy_error = last_launch_error
            .unwrap_or_else(|| "FastCopy process could not be started".to_string());
        log::warn!(
            "Shell batch #{connection_id} FastCopy launch failed; using managed Windows fallback: {fastcopy_error}"
        );
        prepared.fallback_reason = Some("FastCopy 未能启动，已改用 Windows 文件事务");
        if !clear_stage_for_fallback(&staging, journal, tasks, task_id, record_id, &fastcopy_error) {
            return;
        }
        execute_owned_windows_semantic_transfer(
            &prepared,
            tasks,
            journal,
            connection_id,
            task_id,
            record_id,
            permit,
            format!(
                "FastCopy 启动失败，已切换到 Windows 文件事务：{fastcopy_error}"
            ),
        );
        return;
    };
    note_transfer_execution(
        journal,
        record_id,
        tasks,
        task_id,
        ExecutionInfo::selected(
            ExecutionEngine::FastCopy,
            if prepared.copy_preference == CopyPreference::FastCopy {
                "按手动选择使用 FastCopy，先暂存再发布"
            } else {
                "目标可直接写入，先复制到同盘暂存区再发布"
            },
        ),
    );
    if let Err(error) = tasks.attach_process_handle_with_engine(
        task_id,
        job.process_id(),
        job.process_handle(),
        CopyTaskEngine::FastCopy,
    ) {
        if tasks.cancel_requested(task_id) {
            let abort = job.abort();
            finish_cancelled_rollback(
                journal,
                tasks,
                task_id,
                record_id,
                || match abort {
                    Ok(()) => staging.rollback(),
                    Err(error) => anyhow::bail!(
                        "未能确认 FastCopy 已停止（{error}），保留私有暂存区以避免并发删除"
                    ),
                },
                "传输启动时收到停止请求，私有暂存区已清理",
            );
        } else {
            match job.abort() {
                Ok(()) => {
                    if !clear_stage_for_fallback(
                        &staging, journal, tasks, task_id, record_id, &error.to_string(),
                    ) {
                        return;
                    }
                    prepared.fallback_reason = Some("无法跟踪 FastCopy 进程，已确认其停止");
                    execute_owned_windows_semantic_transfer(
                        &prepared,
                        tasks,
                        journal,
                        connection_id,
                        task_id,
                        record_id,
                        permit,
                        format!(
                            "无法登记 FastCopy 进程（{error}），已安全停止并切换到 Windows 文件事务"
                        ),
                    );
                }
                Err(abort_error) => {
                    let detail = format!(
                        "{error}；未能确认 FastCopy 已停止：{abort_error}；为避免重复写入，私有暂存区已保留"
                    );
                    transition_journal(
                        journal,
                        tasks,
                        task_id,
                        record_id,
                        JournalState::NeedsAttention,
                        Some(detail.clone()),
                    );
                    tasks.fail(task_id, detail);
                }
            }
        }
        return;
    }
    let task_registry = tasks.clone();
    let task_journal = journal.clone();
    let _permit = permit;
    let mut verification_registration_failed = false;
    let result = job.wait_with_verification(
        || task_registry.cancel_requested(task_id),
        || {
            // The last writer has exited. Count footer, file and directory
            // verification separately from engine throughput, including failures.
            if let Err(error) = task_registry.mark_verifying(task_id) {
                verification_registration_failed = true;
                return Err(format!("无法登记核验状态，未发布传输结果：{error}"));
            }
            if record_id.is_some()
                && !transition_journal(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    JournalState::Verifying,
                    None,
                )
            {
                verification_registration_failed = true;
                return Err("未能保存核验状态，未发布传输结果".to_string());
            }
            Ok(())
        },
    );
    match result {
        Ok(completion) => {
            let snapshots = if live_safe_undo_enabled(&prepared.config)
                && !prepared.replace_existing && !task_registry.cancel_requested(task_id)
            {
                let _ = task_registry.update_active_detail(task_id, "正在为安全撤销核对暂存内容");
                staging.undo_snapshots(&|| task_registry.cancel_requested(task_id))
            } else {
                None
            };
            if task_registry.cancel_requested(task_id) {
                finish_cancelled_rollback(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    || staging.rollback(),
                    "核验阶段收到停止请求，未发布的暂存内容已清理",
                );
                return;
            }
            if let Err(error) = staging.commit_with_cleanup(snapshots.as_deref(), |path| {
                staging.directory.remove_empty(path)
            }) {
                let journal_state = staged_commit_failure_state(&error);
                let detail = if error.requires_attention() {
                    format!(
                            "发布过程没有完成，部分文件或私有暂存证据已保留；请勿重试或手动删除，请在恢复中心检查：{error}"
                        )
                } else {
                    format!("发布暂存传输结果失败；未发布内容已安全清理：{error}")
                };
                transition_journal(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    journal_state,
                    Some(detail.clone()),
                );
                task_registry.fail(task_id, detail);
                return;
            }
            if task_registry.cancel_requested(task_id) {
                finish_cancelled_rollback_with_stage(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    Some(staging.stage_root()),
                    || staging.revert_committed(),
                    "完成瞬间收到停止请求，已撤回刚发布的文件",
                );
                return;
            }
            if prepared.shell_refresh_enabled {
                notify_shell_directory_changed(&prepared.destination);
            }
            let completed_record = transition_completed_journal(
                &task_journal,
                &task_registry,
                task_id,
                record_id,
                snapshots.is_some() && live_safe_undo_enabled(&prepared.config),
                &staging.verified_targets(),
            );
            if task_registry.cancel_requested(task_id) {
                finish_cancelled_rollback_with_stage(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    Some(staging.stage_root()),
                    || staging.revert_committed(),
                    "完成登记时收到停止请求，已撤回刚发布的文件",
                );
                return;
            }
            let completed_record = match completed_record {
                Ok(record) => record,
                Err(error) => {
                    let detail = format!("完成登记未通过，请在恢复中心核对结果后再决定是否重试：{error}");
                    transition_journal(
                        &task_journal,
                        &task_registry,
                        task_id,
                        record_id,
                        JournalState::NeedsAttention,
                        Some(detail.clone()),
                    );
                    task_registry.fail(task_id, detail);
                    return;
                }
            };
            let totals = completed_record
                .as_ref()
                .and_then(verified_target_totals)
                .or_else(|| completion.verified_totals());
            let transferred_bytes = completion.written_bytes.or(totals.map(|(_, bytes)| bytes));
            if !commit_transfer_completion(&task_registry, task_id, transferred_bytes) {
                finish_cancelled_rollback_with_stage(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    Some(staging.stage_root()),
                    || staging.revert_committed(),
                    "完成提交同时收到停止请求，已撤回刚发布的文件",
                );
                return;
            }
            if let Some((count, bytes)) = totals {
                task_registry.apply_completed_target_totals(task_id, count, bytes);
            }
            task_registry.refresh_completed_target_stats(
                task_id,
                staging.entries.iter().map(|(_, target)| target),
            );
            let safe_undo_ready = safe_undo_allowed(
                completed_record.is_some()
                    && record_id.is_some_and(|record_id| {
                        journal_history_actionable(&task_journal, record_id)
                    }),
                prepared.replace_existing,
            );
            let _ = task_registry.set_undo_availability(
                task_id,
                safe_undo_ready,
                Some(if safe_undo_ready {
                    "可撤销：将只移除本次创建且未改变的副本".to_string()
                } else if prepared.replace_existing {
                    "本次替换了既有项目；未保存原项目备份，因此不会提供可能误删数据的撤销"
                        .to_string()
                } else {
                    "本任务没有可用的持久化撤销记录".to_string()
                }),
            );
        }
        Err(error) => {
            // A failed wait is not proof of termination. In particular a
            // WAIT_FAILED must never cause cleanup while FastCopy can write.
            if let Err(stop_error) = job.abort() {
                let detail = format!("{error}；无法确认 FastCopy 已停止：{stop_error}；暂存文件已保留，请在异常恢复中检查");
                transition_journal(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    JournalState::NeedsAttention,
                    Some(detail.clone()),
                );
                task_registry.fail(task_id, detail);
                return;
            }
            if task_registry.cancel_requested(task_id) {
                finish_cancelled_rollback(
                    &task_journal,
                    &task_registry,
                    task_id,
                    record_id,
                    || staging.rollback(),
                    "传输进程已停止，私有暂存区已清理",
                );
                return;
            }
            let (status, error) = match staging.rollback() {
                Ok(()) if verification_registration_failed => (
                    JournalState::NeedsAttention,
                    format!("{error}。未发布的暂存内容已清理"),
                ),
                Ok(()) => (JournalState::Failed, error),
                Err(cleanup) => (
                    JournalState::NeedsAttention,
                    format!(
                        "{error}；未能清理私有暂存区 {}，请在恢复中心核对：{cleanup:#}",
                        staging.stage_root().display(),
                    ),
                ),
            };
            transition_journal(
                &task_journal,
                &task_registry,
                task_id,
                record_id,
                status,
                Some(error.clone()),
            );
            task_registry.fail(task_id, error);
        }
    }
}

/// A successful fallback would clear planned_stage from the completion record.
/// Preserve the only recovery pointer if private cleanup cannot be proven.
fn clear_stage_for_fallback(
    staged: &StagedCopyTransaction,
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: Option<u64>,
    cause: &str,
) -> bool {
    let Err(cleanup) = staged.rollback() else {
        return true;
    };
    let detail = format!(
        "FastCopy 未能正常启动（{cause}）。暂存区清理未完成，已停止切换引擎。请在恢复中心核对：{cleanup:#}"
    );
    transition_journal(
        journal,
        tasks,
        task_id,
        record_id,
        JournalState::NeedsAttention,
        Some(detail.clone()),
    );
    tasks.fail(task_id, detail);
    false
}

fn finish_cancelled_rollback<F>(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: Option<u64>,
    rollback: F,
    success_detail: &str,
) where
    F: FnOnce() -> Result<()>,
{
    finish_cancelled_rollback_with_stage(
        journal, tasks, task_id, record_id, None, rollback, success_detail,
    );
}

fn finish_cancelled_rollback_with_stage<F>(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: Option<u64>,
    stage: Option<&Path>,
    rollback: F,
    success_detail: &str,
) where
    F: FnOnce() -> Result<()>,
{
    let journal_entered = match (record_id, stage) {
        (Some(id), Some(path)) => journal.start_staged_rollback(id, path)
            .map_err(|error| log::error!("task {task_id} rollback intent: {error}"))
            .is_ok(),
        _ => transition_journal(
            journal, tasks, task_id, record_id, JournalState::RollingBack, None,
        ),
    };
    if record_id.is_some() && !journal_entered {
        tasks.fail(
            task_id,
            "无法保存回滚意图，已保留文件供核对；请勿重复传输或撤销".to_string(),
        );
        log::error!("event=rollback_blocked task={task_id} reason=journal_intent_unavailable engine=fastcopy");
        return;
    }
    // The recovery intent is persisted before any file is moved or removed. A crash after this
    // boundary is therefore reopened as an explicit rollback that needs reconciliation, never
    // as a stale Running/Verifying task that might be replayed.
    let _ = tasks.update_active_detail(
        task_id,
        "正在核对暂存内容并回滚。较大的文件需要更多时间，未确认的项目将保留",
    );
    match rollback() {
        Ok(()) => {
            let journal_finished = transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::RolledBack,
                None,
            );
            if record_id.is_some() && !journal_finished {
                tasks.fail(
                    task_id,
                    "文件已回滚，但撤销日志未能确认完成；请在恢复中心检查".to_string(),
                );
                return;
            }
            if let Err(error) = tasks.mark_cancelled(task_id) {
                log::error!("task {task_id} could not publish cancellation: {error}");
                tasks.fail(task_id, format!("文件已回滚，但任务状态更新失败：{error}"));
                return;
            }
            log::info!("task {task_id} cancellation completed: {success_detail}");
        }
        Err(error) => {
            transition_journal(
                journal,
                tasks,
                task_id,
                record_id,
                JournalState::NeedsAttention,
                Some(format!("{error:#}")),
            );
            tasks.fail(task_id, format!("停止传输后未能完整清理暂存内容：{error:#}"));
        }
    }
}

fn transition_journal(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: Option<u64>,
    state: JournalState,
    error: Option<String>,
) -> bool {
    let Some(record_id) = record_id else {
        return false;
    };
    match journal.transition(record_id, state, error) {
        Ok(_) => true,
        Err(journal_error) => {
            let _ = tasks.set_undo_availability(
                task_id,
                false,
                Some(format!("撤销记录更新失败：{journal_error}")),
            );
            log::error!(
                "task {task_id} journal record {record_id} failed to enter {state:?}: {journal_error}"
            );
            false
        }
    }
}

fn transition_completed_journal(
    journal: &OperationJournal,
    tasks: &TaskRegistry,
    task_id: u64,
    record_id: Option<u64>,
    capture_undo_material: bool,
    verified_targets: &[VerifiedTransferTarget],
) -> Result<Option<OperationRecord>> {
    let Some(record_id) = record_id else {
        return Ok(None);
    };
    let started = Instant::now();
    let result = journal.transition_verified_completion(
        record_id,
        capture_undo_material,
        verified_targets,
        tasks.execution_clock(task_id),
    );
    if let Some(timing) = result.as_ref().ok().and_then(|record| record.timing) {
        log::info!(
            "event=transfer_phases task={task_id} record={record_id} preparation_ms={} queue_ms={} execution_ms={} verification_ms={}",
            timing.preparation_ms, timing.queue_ms, timing.execution_ms, timing.verification_ms
        );
    }
    log::info!(
        "event=transfer_completion task={task_id} record={record_id} undo_capture={capture_undo_material} elapsed_ms={} success={}",
        started.elapsed().as_millis(),
        result.is_ok()
    );
    match result {
        Ok(record) => Ok(Some(record)),
        Err(journal_error) => {
            let _ = tasks.set_undo_availability(
                task_id,
                false,
                Some(format!("撤销记录更新失败：{journal_error}")),
            );
            log::error!(
                "task {task_id} journal record {record_id} failed to enter Completed: {journal_error}"
            );
            Err(journal_error.into())
        }
    }
}

fn verified_target_totals(record: &OperationRecord) -> Option<(u64, u64)> {
    if record.state != JournalState::Completed || record.items.is_empty() {
        return None;
    }
    // The history snapshot already inspected the complete published output.
    record
        .items
        .iter()
        .try_fold((0_u64, 0_u64), |(files, bytes), item| {
            let fingerprint = item
                .fingerprint
                .filter(|value| value.content_digest.is_some())?;
            Some((
                files.checked_add(fingerprint.file_count)?,
                bytes.checked_add(fingerprint.total_bytes)?,
            ))
        })
}

#[cfg(test)]
fn prepare_shell_offer(operations: &[ShellFileOperation], config: &SharedConfig) -> IpcResponse {
    match prepare_shell_transfer(
        operations.to_vec(),
        config,
        &DestinationReservations::default(),
    ) {
        Ok(_) => IpcResponse::ShellFileOperationResult {
            handled: true,
            error: None,
        },
        Err(error) => IpcResponse::ShellFileOperationResult {
            handled: false,
            error,
        },
    }
}

struct ConnectedPipe {
    handle: HANDLE,
    event: HANDLE,
}

impl ConnectedPipe {
    fn read_exact(&self, buffer: &mut [u8], deadline: Instant) -> bool {
        let mut offset = 0;
        while offset < buffer.len() {
            let Some(mut operation) = self.begin_io(deadline) else {
                return false;
            };
            let start = unsafe {
                ReadFile(self.handle, Some(&mut buffer[offset..]), None, Some(&mut operation))
            };
            let Some(count) = self.finish_io(&operation, start, deadline) else {
                return false;
            };
            offset += count;
        }
        true
    }

    fn write_all(&self, buffer: &[u8], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut offset = 0;
        while offset < buffer.len() {
            let Some(mut operation) = self.begin_io(deadline) else {
                return false;
            };
            let start = unsafe {
                WriteFile(self.handle, Some(&buffer[offset..]), None, Some(&mut operation))
            };
            let Some(count) = self.finish_io(&operation, start, deadline) else {
                return false;
            };
            offset += count;
        }
        true
    }

    fn begin_io(&self, deadline: Instant) -> Option<OVERLAPPED> {
        if Instant::now() >= deadline || unsafe { ResetEvent(self.event) }.is_err() {
            return None;
        }
        Some(OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        })
    }

    fn finish_io(
        &self,
        operation: &OVERLAPPED,
        start: windows::core::Result<()>,
        deadline: Instant,
    ) -> Option<usize> {
        use windows::Win32::Foundation::ERROR_IO_PENDING;

        let mut count = 0;
        let completed = match start {
            Ok(()) => unsafe { GetOverlappedResult(self.handle, operation, &mut count, false) },
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                let wait_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
                let result = unsafe {
                    GetOverlappedResultEx(self.handle, operation, &mut count, wait_ms, false)
                };
                if result.is_err() {
                    cancel_pipe_io(self.handle, operation);
                }
                result
            }
            Err(_) => return None,
        };
        (completed.is_ok() && count > 0).then_some(count as usize)
    }
}

impl Drop for ConnectedPipe {
    fn drop(&mut self) {
        // Leave buffered response bytes readable. DisconnectNamedPipe drops
        // them, and FlushFileBuffers would wait for an unresponsive client.
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

fn process_request(
    message: &IpcMessage,
    config: &SharedConfig,
    running: &Arc<AtomicBool>,
    runtime: &tokio::runtime::Handle,
    connection_id: u32,
) -> IpcResponse {
    let IpcMessagePayload::Request(request) = &message.payload else {
        return IpcResponse::Error {
            message: "expected request".to_string(),
        };
    };

    match request {
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::GetEngineMode => {
            let mode = config
                .read()
                .map(|value| value.engine_mode)
                .unwrap_or(EngineMode::WindowsNative);
            IpcResponse::EngineMode {
                mode: engine_mode_name(mode).to_string(),
            }
        }
        IpcRequest::ToggleEngine => match config.write() {
            Ok(mut value) => match value.toggle_engine() {
                Ok(mode) => IpcResponse::EngineMode {
                    mode: engine_mode_name(mode).to_string(),
                },
                Err(error) => IpcResponse::Error {
                    message: error.to_string(),
                },
            },
            Err(error) => IpcResponse::Error {
                message: error.to_string(),
            },
        },
        IpcRequest::SetEngineMode { mode } => {
            let Some(mode) = parse_engine_mode(mode) else {
                return IpcResponse::Error {
                    message: format!("unknown engine mode: {mode}"),
                };
            };
            match config.write() {
                Ok(mut value) => match value.set_engine(mode) {
                    Ok(()) => IpcResponse::Ok,
                    Err(error) => IpcResponse::Error {
                        message: error.to_string(),
                    },
                },
                Err(error) => IpcResponse::Error {
                    message: error.to_string(),
                },
            }
        }
        IpcRequest::Shutdown => {
            running.store(false, Ordering::SeqCst);
            IpcResponse::Ok
        }
        IpcRequest::CopyOp { cmd, sources, dest } => handle_copy_operation(
            *cmd,
            sources.clone(),
            dest.clone(),
            config,
            runtime,
            connection_id,
        ),
        // Explorer batches are accepted only by `handle_connection`, which
        // authenticates Explorer and completes the ownership capability
        // handshake. Keeping a second direct execution path here would let a
        // future caller bypass that safety boundary and reintroduce duplicate
        // or orphaned transfers.
        IpcRequest::ShellFileOperationBatch { .. } => IpcResponse::ShellFileOperationResult {
            handled: false,
            error: Some(
                "Shell batch must use the authenticated FluentCopy ownership handshake".to_string(),
            ),
        },
    }
}

fn handle_copy_operation(
    _command: FastCopyCmd,
    _sources: Vec<PathBuf>,
    _destination: Option<PathBuf>,
    _config: &SharedConfig,
    _runtime: &tokio::runtime::Handle,
    _connection_id: u32,
) -> IpcResponse {
    IpcResponse::CopyOpResult {
        handled: false,
        error: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_shutdown_returns_while_worker_cleanup_is_blocked() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let finished = finish_service_shutdown(move || {
            // Simulate a stalled filesystem/COM worker without user files.
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
            let _ = completed_tx.send(());
        });
        let elapsed = started.elapsed();
        release_tx.send(()).unwrap();
        completed_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!finished, "a blocked cleanup must not report completion");
        assert!(elapsed < Duration::from_secs(1));
    }

    #[test]
    fn service_shutdown_reports_a_completed_cleanup() {
        let cleaned = Arc::new(AtomicBool::new(false));
        let worker_cleaned = cleaned.clone();
        assert!(finish_service_shutdown(move || {
            worker_cleaned.store(true, Ordering::Release);
        }));
        assert!(cleaned.load(Ordering::Acquire));
    }

    #[test]
    fn owned_job_reservations_are_bounded_before_explorer_ownership() {
        let limiter = OwnedJobLimiter::new(8);
        let mut permits = (0..1_000)
            .filter_map(|_| limiter.try_reserve())
            .collect::<Vec<_>>();
        assert_eq!(permits.len(), 8);
        assert_eq!(limiter.in_flight(), 8);
        assert!(limiter.try_reserve().is_none());

        permits.pop();
        assert_eq!(limiter.in_flight(), 7);
        assert!(limiter.try_reserve().is_some());

        limiter.stop_accepting_and_cancel(&TaskRegistry::default());
        assert!(limiter.try_reserve().is_none());
    }

    #[test]
    fn ownership_claim_is_atomic_at_shutdown_and_never_waits_on_a_live_pipe_forever() {
        let running = AtomicBool::new(false);
        let service_wins = create_shell_ownership_capability().unwrap();
        let started = Instant::now();
        assert!(!await_shell_ownership_decision(
            INVALID_HANDLE_VALUE,
            service_wins.event,
            service_wins.claim,
            || running.load(Ordering::SeqCst),
            Instant::now() + Duration::from_secs(1),
        ).unwrap());
        assert!(started.elapsed() < Duration::from_millis(50));

        let hook_wins = create_shell_ownership_capability().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(hook_wins.claim, 0) },
            WAIT_OBJECT_0
        );
        assert!(await_shell_ownership_decision(
            INVALID_HANDLE_VALUE,
            hook_wins.event,
            hook_wins.claim,
            || running.load(Ordering::SeqCst),
            Instant::now() + Duration::from_secs(1),
        ).unwrap());
    }

    #[test]
    fn failed_claim_wait_does_not_prove_native_replay() {
        // NULL cannot identify a semaphore. Do not use the current-process
        // pseudo handle INVALID_HANDLE_VALUE, which may be waitable.
        assert!(hook_claimed_ownership(HANDLE::default()).is_err());
    }

    #[test]
    fn ownership_wait_has_a_small_explicit_upper_bound() {
        assert!(SHELL_OWNERSHIP_DECISION_TIMEOUT <= Duration::from_millis(100));
        let running = AtomicBool::new(true);
        let ownership = create_shell_ownership_capability().unwrap();
        let started = Instant::now();
        assert!(!await_shell_ownership_decision(
            INVALID_HANDLE_VALUE,
            ownership.event,
            ownership.claim,
            || running.load(Ordering::SeqCst),
            Instant::now() + Duration::from_millis(10),
        ).unwrap());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn disabling_move_after_offer_revokes_the_unclaimed_token() {
        let mut config = Config {
            app_enabled: true,
            explorer_shell_hook_enabled: true,
            explorer_paste_enabled: true,
            intercept_move_enabled: true,
            engine_mode: EngineMode::FastCopy,
            ..Config::default()
        };
        assert!(shell_command_enabled(&config, FastCopyCmd::Move));
        let ownership = create_shell_ownership_capability().unwrap();
        config.intercept_move_enabled = false;

        assert!(!await_shell_ownership_decision(
            INVALID_HANDLE_VALUE,
            ownership.event,
            ownership.claim,
            || shell_command_enabled(&config, FastCopyCmd::Move),
            Instant::now() + Duration::from_millis(100),
        ).unwrap());
        assert_eq!(unsafe { WaitForSingleObject(ownership.claim, 0) }, WAIT_TIMEOUT);
    }

    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
        OPEN_EXISTING,
    };

    struct TestPipeHandle(HANDLE);

    impl Drop for TestPipeHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn unique_test_pipe(label: &str) -> String {
        format!(
            r"\\.\pipe\fluentcopy-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    }

    struct ServiceTestDirectory(PathBuf);

    impl ServiceTestDirectory {
        fn new(pipe_name: &str) -> Self {
            let name = pipe_name.rsplit('\\').next().unwrap();
            let root = std::env::temp_dir().join(name);
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn start(&self, config: Config, pipe_name: &str) -> LocalService {
            LocalService::start_with_journal_path(
                config,
                pipe_name,
                self.0.join("operations.jsonl"),
            )
            .unwrap()
        }
    }

    impl Drop for ServiceTestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wait_until_ready(service: &LocalService) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !service.is_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            service.is_ready(),
            "local service never became ready: {:?}",
            service.last_error()
        );
    }

    fn connect_test_pipe(pipe_name: &str) -> TestPipeHandle {
        let pipe_name = std::ffi::OsStr::new(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(handle) = unsafe {
                CreateFileW(
                    PCWSTR(pipe_name.as_ptr()),
                    FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
                    None,
                )
            } {
                return TestPipeHandle(handle);
            }
            assert!(
                Instant::now() < deadline,
                "timed out connecting to test pipe"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn write_test_pipe(handle: HANDLE, bytes: &[u8]) {
        let mut offset = 0;
        while offset < bytes.len() {
            let mut written = 0;
            unsafe { WriteFile(handle, Some(&bytes[offset..]), Some(&mut written), None) }.unwrap();
            assert_ne!(written, 0, "test pipe closed before the request completed");
            offset += written as usize;
        }
    }

    fn read_test_pipe(handle: HANDLE, bytes: &mut [u8]) {
        let mut offset = 0usize;
        while offset < bytes.len() {
            let mut read = 0u32;
            unsafe {
                ReadFile(handle, Some(&mut bytes[offset..]), Some(&mut read), None).unwrap();
            }
            assert_ne!(read, 0, "test pipe closed before the response completed");
            offset += read as usize;
        }
    }

    fn request_service(pipe_name: &str, id: u64, request: IpcRequest) -> IpcResponse {
        let pipe = connect_test_pipe(pipe_name);
        let request = crate::ipc::encode(&IpcMessage {
            id,
            timestamp_ms: 0,
            payload: IpcMessagePayload::Request(request),
        })
        .unwrap();
        write_test_pipe(pipe.0, &request);

        let mut length_bytes = [0u8; 4];
        read_test_pipe(pipe.0, &mut length_bytes);
        let mut response = vec![0u8; u32::from_be_bytes(length_bytes) as usize];
        read_test_pipe(pipe.0, &mut response);
        let response: IpcMessage = serde_json::from_slice(&response).unwrap();
        assert_eq!(response.id, id);
        match response.payload {
            IpcMessagePayload::Response(response) => response,
            _ => panic!("service returned a request instead of a response"),
        }
    }

    fn ping_service(pipe_name: &str, id: u64) -> IpcResponse {
        request_service(pipe_name, id, IpcRequest::Ping)
    }

    fn copy_operation(source: PathBuf, destination: PathBuf) -> Vec<ShellFileOperation> {
        vec![ShellFileOperation {
            cmd: FastCopyCmd::Copy,
            sources: vec![source],
            dest: destination,
            target_name: None,
        }]
    }

    fn move_operation(source: PathBuf, destination: PathBuf) -> Vec<ShellFileOperation> {
        vec![ShellFileOperation {
            cmd: FastCopyCmd::Move,
            sources: vec![source],
            dest: destination,
            target_name: None,
        }]
    }

    fn resolve_owned_for_test(
        prepared: PreparedShellTransfer,
        reservations: &DestinationReservations,
    ) -> PreparedShellTransfer {
        match resolve_owned_shell_transfer(
            prepared,
            reservations,
            &ConflictDecisionRegistry::default(),
            &TaskRegistry::default(),
            1,
            Duration::from_millis(1),
        ) {
            OwnedTransferResolution::Ready(prepared) => *prepared,
            OwnedTransferResolution::Cancelled => {
                panic!("test transfer was unexpectedly cancelled")
            }
        }
    }

    #[test]
    fn destination_native_rule_declines_the_offer_before_taking_explorer_ownership() {
        let config = Arc::new(RwLock::new(Config {
            destination_preflight_enabled: false,
            path_rules: crate::config::PathRules {
                blacklist: vec![r"C:\Windows".to_string()],
                ..Default::default()
            },
            ..Config::default()
        }));
        let result = prepare_shell_transfer(
            copy_operation(
                PathBuf::from(r"D:\source\file.bin"),
                PathBuf::from(r"C:\Windows\Temp"),
            ),
            &config,
            &DestinationReservations::default(),
        );

        assert!(matches!(result, Err(None)));
    }

    #[test]
    fn local_service_can_be_managed_by_desktop_runtime() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LocalService>();
    }

    #[test]
    fn explorer_client_identity_requires_same_session_and_system_absolute_path() {
        let expected = std::path::Path::new(r"C:\Windows\explorer.exe");
        assert!(is_trusted_explorer_client(3, 3, expected, expected));
        assert!(is_trusted_explorer_client(
            3,
            3,
            std::path::Path::new(r"c:\WINDOWS\EXPLORER.EXE"),
            expected,
        ));
        assert!(!is_trusted_explorer_client(4, 3, expected, expected));
        assert!(!is_trusted_explorer_client(
            3,
            3,
            std::path::Path::new(r"C:\Temp\explorer.exe"),
            expected,
        ));
        assert!(!is_trusted_explorer_client(
            3,
            3,
            std::path::Path::new("explorer.exe"),
            std::path::Path::new("explorer.exe"),
        ));
    }

    #[test]
    fn non_explorer_pipe_client_cannot_offer_or_dispatch_shell_transfer() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-untrusted-shell-client-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("item.txt");
        std::fs::write(&source, b"must-not-be-dispatched").unwrap();

        let pipe_name = unique_test_pipe("untrusted-shell-client");
        let fixture = ServiceTestDirectory::new(&pipe_name);
        let service = fixture.start(
            Config {
                fastcopy_exe: Some(
                    PathBuf::from(std::env::var("SystemRoot").unwrap()).join(r"System32\cmd.exe"),
                ),
                ..Config::default()
            },
            &pipe_name,
        );
        wait_until_ready(&service);

        let response = request_service(
            &pipe_name,
            73,
            IpcRequest::ShellFileOperationBatch {
                operations: copy_operation(source, destination.clone()),
            },
        );
        assert!(matches!(
            response,
            IpcResponse::ShellFileOperationResult {
                handled: false,
                error: Some(ref error),
            } if error.contains("not the current Windows Explorer")
        ));
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            service.tasks().snapshot().is_empty(),
            "an untrusted pipe client reached the transfer dispatcher"
        );
        assert!(std::fs::read_dir(&destination).unwrap().next().is_none());

        drop(service);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_service_shutdown_wakes_blocking_pipe_accept() {
        let pipe = unique_test_pipe("shutdown-test");
        let fixture = ServiceTestDirectory::new(&pipe);
        let started = Instant::now();
        {
            let service = fixture.start(Config::default(), &pipe);
            wait_until_ready(&service);
        }
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn stalled_client_does_not_block_a_second_connection() {
        let pipe_name = unique_test_pipe("concurrent-clients");
        let fixture = ServiceTestDirectory::new(&pipe_name);
        let service = fixture.start(Config::default(), &pipe_name);
        wait_until_ready(&service);

        let stalled = connect_test_pipe(&pipe_name);
        // Leave the four-byte length prefix incomplete. A synchronous one-instance
        // server remains occupied until REQUEST_READ_TIMEOUT expires.
        write_test_pipe(stalled.0, &[0, 0]);

        let started = Instant::now();
        assert!(matches!(ping_service(&pipe_name, 41), IpcResponse::Pong));
        assert!(
            started.elapsed() < Duration::from_millis(180),
            "a stalled client blocked the next pipe connection for {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn fixed_worker_pool_bounds_parallel_pipe_instances() {
        let pipe_name = unique_test_pipe("bounded-workers");
        let fixture = ServiceTestDirectory::new(&pipe_name);
        let service = fixture.start(Config::default(), &pipe_name);
        wait_until_ready(&service);

        let stalled_clients = (0..PIPE_WORKER_COUNT)
            .map(|_| {
                let client = connect_test_pipe(&pipe_name);
                write_test_pipe(client.0, &[0, 0]);
                client
            })
            .collect::<Vec<_>>();

        let pipe_name_w = std::ffi::OsStr::new(&pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let extra = unsafe {
            CreateFileW(
                PCWSTR(pipe_name_w.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
                None,
            )
        };
        assert!(
            extra.is_err(),
            "worker pool accepted an unbounded fifth client"
        );
        drop(stalled_clients);
    }

    #[test]
    fn duplicate_service_cannot_join_existing_pipe_owner() {
        let pipe_name = unique_test_pipe("unique-owner");
        let fixture = ServiceTestDirectory::new(&pipe_name);
        let service = fixture.start(Config::default(), &pipe_name);
        wait_until_ready(&service);

        let duplicate = fixture.start(Config::default(), &pipe_name);
        let deadline = Instant::now() + Duration::from_secs(2);
        while duplicate.last_error().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!duplicate.is_ready());
        assert!(
            duplicate
                .last_error()
                .is_some_and(|error| error.contains("CreateNamedPipeW failed")),
            "duplicate service did not report ownership failure: {:?}",
            duplicate.last_error()
        );
        assert!(matches!(
            ping_service(&pipe_name, 99),
            IpcResponse::Pong
        ));
    }

    #[test]
    fn existing_read_only_ready_marker_does_not_prevent_service_startup() {
        // Both endpoints share the protocol marker. CreateEventW would request
        // EVENT_ALL_ACCESS on the second open, beyond the same-logon ACL.
        let first_pipe = unique_test_pipe("ready-first");
        let fixture = ServiceTestDirectory::new(&first_pipe);
        let first = fixture.start(Config::default(), &first_pipe);
        wait_until_ready(&first);
        let second_pipe = unique_test_pipe("ready-second");
        let second = fixture.start(Config::default(), &second_pipe);
        wait_until_ready(&second);
        assert!(matches!(
            ping_service(&second_pipe, 101),
            IpcResponse::Pong
        ));
    }

    #[test]
    fn shutdown_is_bounded_with_all_workers_serving_stalled_clients() {
        let pipe_name = unique_test_pipe("bounded-busy-shutdown");
        let fixture = ServiceTestDirectory::new(&pipe_name);
        let service = fixture.start(Config::default(), &pipe_name);
        wait_until_ready(&service);
        let stalled_clients = (0..PIPE_WORKER_COUNT)
            .map(|_| {
                let client = connect_test_pipe(&pipe_name);
                write_test_pipe(client.0, &[0, 0]);
                client
            })
            .collect::<Vec<_>>();

        let started = Instant::now();
        drop(service);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "busy service shutdown was not bounded: {:?}",
            started.elapsed()
        );
        drop(stalled_clients);
    }

    #[test]
    fn engine_mode_names_round_trip() {
        for mode in [EngineMode::FastCopy, EngineMode::WindowsNative] {
            assert_eq!(parse_engine_mode(engine_mode_name(mode)), Some(mode));
        }
    }

    #[test]
    fn existing_destination_name_uses_managed_shell_semantics() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-collision-plan-{}", std::process::id()));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("1.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("1.txt"), b"existing").unwrap();

        assert_eq!(
            choose_shell_execution(&copy_operation(source, destination.clone())),
            ShellExecutionEngine::WindowsSemantic
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_conflict_policy_keeps_both_with_a_reserved_windows_style_name() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-auto-conflict-{}-{}",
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
        let source = source_dir.join("photo.jpg");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("photo.jpg"), b"existing").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: crate::config::ConflictPolicy::Auto,
            ..Config::default()
        }));

        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source, destination.clone()),
            &config,
            &reservations,
        )
        .expect("auto conflict resolution should remain managed by FluentCopy");
        let prepared = resolve_owned_for_test(prepared, &reservations);
        assert_eq!(prepared.operations.len(), 1);
        assert_eq!(
            prepared.operations[0].target_name.as_deref(),
            Some("photo - 副本.jpg")
        );
        assert_eq!(
            operation_targets(&prepared.operations).unwrap(),
            vec![destination.join("photo - 副本.jpg")]
        );
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::WindowsSemantic
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ask_app_conflict_policy_accepts_ownership_without_waiting_for_a_user_on_the_hook_path() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-ask-conflict-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: crate::config::ConflictPolicy::AskApp,
            ..Config::default()
        }));

        let prepared = prepare_shell_transfer(
            copy_operation(source, destination),
            &config,
            &DestinationReservations::default(),
        )
        .expect("AskApp must remain owned instead of replaying Explorer");
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::ResolveAfterOwnership { .. }
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initial_shell_offer_does_not_probe_any_source_or_destination_target() {
        let reservations = DestinationReservations::default();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(PathBuf::from(r"Z:\missing\FastCopy.exe")),
            destination_preflight_enabled: true,
            conflict_policy: ConflictPolicy::KeepBoth,
            ..Config::default()
        }));
        let operations = copy_operation(
            PathBuf::from(r"Z:\offline-source\same.txt"),
            PathBuf::from(r"Z:\offline-target"),
        );

        let prepared = prepare_shell_transfer(operations, &config, &reservations)
            .expect("offer planning must stay memory-only");

        assert_eq!(
            reservations.filesystem_probes.load(Ordering::Relaxed),
            0,
            "the handled response path must not call Path::exists"
        );
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::ResolveAfterOwnership { .. }
        ));
    }

    #[test]
    fn disabling_optional_destination_diagnostics_never_allows_fastcopy_for_elevation() {
        let operations =
            copy_operation(PathBuf::from(r"C:\source\item.bin"), PathBuf::from(r"C:\"));

        assert_eq!(
            choose_post_ownership_execution(
                false,
                DestinationHandoffAccess::RequiresElevation,
                false,
                &operations,
            ),
            ShellExecutionEngine::WindowsSemantic
        );
    }

    #[test]
    fn skip_conflict_policy_completes_as_a_managed_noop_instead_of_replaying_windows() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-skip-conflict-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: crate::config::ConflictPolicy::Skip,
            ..Config::default()
        }));

        let reservations = DestinationReservations::default();
        let prepared =
            prepare_shell_transfer(copy_operation(source, destination), &config, &reservations)
                .expect("skip must remain owned so Windows does not show the conflict again");
        let prepared = resolve_owned_for_test(prepared, &reservations);
        assert!(prepared.operations.is_empty());
        assert_eq!(prepared.skipped_count, 1);
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::Skipped
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cancelled_all_skip_task_reaches_cancelled_instead_of_sticking_in_rollback() {
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\already-exists.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.cancel(task_id).unwrap();

        finish_skipped_shell_transfer(&tasks, task_id, 1);

        let task = tasks.latest().unwrap();
        assert_eq!(task.status, crate::tasks::CopyTaskStatus::Cancelled);
        assert_eq!(task.transferred_bytes, 0);
    }

    #[test]
    fn only_a_verified_non_replacing_record_is_advertised_for_undo() {
        assert!(safe_undo_allowed(true, false));
        assert!(!safe_undo_allowed(true, true));
        assert!(!safe_undo_allowed(false, false));
    }

    #[test]
    fn safe_undo_switch_is_read_live_instead_of_from_the_offer_snapshot() {
        let config = Arc::new(RwLock::new(Config::default()));
        config.write().unwrap().safe_undo_enabled = false;
        assert!(!live_safe_undo_enabled(&config));
        config.write().unwrap().safe_undo_enabled = true;
        assert!(live_safe_undo_enabled(&config));
    }

    #[test]
    fn safe_undo_is_not_advertised_when_the_completed_record_is_not_actionable() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-actionable-history-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("item.bin");
        let destination = root.join("destination");
        let target = destination.join("item.bin");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&target, b"copy").unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin(
                1,
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &destination,
            )
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        journal
            .transition(record.id, JournalState::Verifying, None)
            .unwrap();
        journal
            .transition(record.id, JournalState::Completed, None)
            .unwrap();
        assert!(journal_history_actionable(&journal, record.id));

        std::fs::remove_file(target).unwrap();
        assert!(!journal_history_actionable(&journal, record.id));

        let uncaptured_source = source.parent().unwrap().join("uncaptured.bin");
        let uncaptured_target = destination.join("uncaptured.bin");
        std::fs::write(&uncaptured_source, b"source").unwrap();
        std::fs::write(&uncaptured_target, b"copy").unwrap();
        let uncaptured = journal
            .begin(
                2,
                FastCopyCmd::Copy,
                std::slice::from_ref(&uncaptured_source),
                &destination,
            )
            .unwrap();
        journal
            .transition(uncaptured.id, JournalState::Running, None)
            .unwrap();
        journal
            .transition(uncaptured.id, JournalState::Verifying, None)
            .unwrap();
        journal.transition_completed(uncaptured.id, false).unwrap();
        assert!(journal.get(uncaptured.id).unwrap().items[0]
            .fingerprint
            .is_none());
        assert!(!journal_history_actionable(&journal, uncaptured.id));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_conflict_policy_stays_managed_and_never_replays_the_windows_conflict_dialog() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-replace-native-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: crate::config::ConflictPolicy::Replace,
            ..Config::default()
        }));

        let reservations = DestinationReservations::default();
        let prepared =
            prepare_shell_transfer(copy_operation(source, destination), &config, &reservations)
                .expect("replace must remain owned by FluentCopy");
        let prepared = resolve_owned_for_test(prepared, &reservations);
        assert!(prepared.replace_existing);
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::WindowsSemantic
        ));
        assert_eq!(prepared.operations[0].target_name, None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_policy_rejects_duplicate_final_targets_in_one_batch() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-replace-duplicate-target-{}-{}",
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
        let first = source_dir.join("first.txt");
        let second = source_dir.join("second.txt");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let operations = vec![
            ShellFileOperation {
                cmd: FastCopyCmd::Copy,
                sources: vec![first],
                dest: destination.clone(),
                target_name: Some("same.txt".to_string()),
            },
            ShellFileOperation {
                cmd: FastCopyCmd::Copy,
                sources: vec![second],
                dest: destination,
                target_name: Some("same.txt".to_string()),
            },
        ];
        let reservations = DestinationReservations::default();
        assert!(reservations
            .resolve_and_reserve(&operations, ConflictPolicy::Replace)
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_and_keep_both_move_conflicts_preserve_both_names() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-auto-move-conflict-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing").unwrap();
        let operation = move_operation(source, destination.clone());
        let reservations = DestinationReservations::default();

        let auto = reservations
            .resolve_and_reserve(&operation, ConflictPolicy::Auto)
            .expect("automatic policy must remain managed");
        assert_eq!(auto.0.len(), 1);
        assert_eq!(auto.0[0].target_name.as_deref(), Some("same - 副本.txt"));
        assert_eq!(auto.3, 0);
        drop(auto);

        let keep_both = reservations
            .resolve_and_reserve(&operation, ConflictPolicy::KeepBoth)
            .expect("keep-both policy must remain managed");
        assert_eq!(
            keep_both.0[0].target_name.as_deref(),
            Some("same - 副本.txt")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_decision_registry_is_single_resolution_and_cancellation_safe() {
        let registry = ConflictDecisionRegistry::default();
        let request_id = registry.register(
            41,
            FastCopyCmd::Copy,
            Path::new(r"D:\target"),
            vec![AppConflictItem {
                source: r"C:\source\same.txt".to_string(),
                target: r"D:\target\same.txt".to_string(),
                target_exists: true,
                reserved_by_active_task: false,
            }],
        );
        assert_eq!(registry.list().len(), 1);
        registry
            .resolve(request_id, AppConflictDecision::KeepBoth)
            .unwrap();
        assert!(registry
            .resolve(request_id, AppConflictDecision::Replace)
            .is_err());
        assert_eq!(
            registry.wait_for_decision(request_id, Duration::from_secs(1), || false),
            ConflictWaitOutcome::Decided(AppConflictDecision::KeepBoth)
        );
        assert!(registry.list().is_empty());

        let cancelled_id =
            registry.register(42, FastCopyCmd::Copy, Path::new(r"D:\target"), Vec::new());
        assert_eq!(
            registry.wait_for_decision(cancelled_id, Duration::from_secs(1), || true),
            ConflictWaitOutcome::Cancelled
        );
        assert!(registry.list().is_empty());
    }

    #[test]
    fn conflict_decision_timeout_removes_the_request_without_inventing_a_user_choice() {
        let registry = ConflictDecisionRegistry::default();
        let request_id =
            registry.register(43, FastCopyCmd::Copy, Path::new(r"D:\target"), Vec::new());

        assert_eq!(
            registry.wait_for_decision(request_id, Duration::from_millis(1), || false),
            ConflictWaitOutcome::TimedOut
        );
        assert!(registry.list().is_empty());
        assert!(registry
            .resolve(request_id, AppConflictDecision::Skip)
            .is_err());
    }

    #[test]
    fn ask_app_resolution_waits_off_path_and_applies_the_selected_keep_both_policy() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-app-conflict-resolution-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"old").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: ConflictPolicy::AskApp,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[source],
            &destination,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        let registry = ConflictDecisionRegistry::default();
        let worker_registry = registry.clone();
        let worker_tasks = tasks.clone();
        let worker_reservations = reservations.clone();
        let worker = std::thread::spawn(move || {
            resolve_owned_shell_transfer(
                prepared,
                &worker_reservations,
                &worker_registry,
                &worker_tasks,
                task_id,
                Duration::from_secs(2),
            )
        });
        let request = (0..100)
            .find_map(|_| {
                let request = registry.list().into_iter().next();
                if request.is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                request
            })
            .expect("application conflict request was not published");
        assert_eq!(request.task_id, task_id);
        registry
            .resolve(request.id, AppConflictDecision::KeepBoth)
            .unwrap();

        let OwnedTransferResolution::Ready(prepared) = worker.join().unwrap() else {
            panic!("selected conflict policy did not produce a ready transfer");
        };
        assert_eq!(
            prepared.operations[0].target_name.as_deref(),
            Some("same - 副本.txt")
        );
        assert!(registry.list().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelling_while_ask_app_is_waiting_never_starts_or_replays_the_transfer() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-app-conflict-cancel-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"old").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: ConflictPolicy::AskApp,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[source],
            &destination,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        let registry = ConflictDecisionRegistry::default();
        let worker_registry = registry.clone();
        let worker_tasks = tasks.clone();
        let worker_reservations = reservations.clone();
        let worker = std::thread::spawn(move || {
            resolve_owned_shell_transfer(
                prepared,
                &worker_reservations,
                &worker_registry,
                &worker_tasks,
                task_id,
                Duration::from_secs(2),
            )
        });
        for _ in 0..100 {
            if !registry.list().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!registry.list().is_empty());
        tasks.cancel(task_id).unwrap();

        assert!(matches!(
            worker.join().unwrap(),
            OwnedTransferResolution::Cancelled
        ));
        assert!(registry.list().is_empty());
        assert_eq!(std::fs::read(destination.join("same.txt")).unwrap(), b"old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ask_app_timeout_safely_skips_the_collision_instead_of_replaying_explorer() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-app-conflict-timeout-{}-{}",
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
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(destination.join("same.txt"), b"old").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: ConflictPolicy::AskApp,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[source],
            &destination,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );

        let OwnedTransferResolution::Ready(prepared) = resolve_owned_shell_transfer(
            prepared,
            &reservations,
            &ConflictDecisionRegistry::default(),
            &tasks,
            task_id,
            Duration::from_millis(1),
        ) else {
            panic!("timeout did not return a safe managed result");
        };
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::Skipped
        ));
        assert_eq!(prepared.skipped_count, 1);
        assert_eq!(std::fs::read(destination.join("same.txt")).unwrap(), b"old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_free_batch_keeps_fastcopy_acceleration() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-fast-plan-{}", std::process::id()));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("unique.txt");
        std::fs::write(&source, b"new").unwrap();

        assert_eq!(
            choose_shell_execution(&copy_operation(source, destination.clone())),
            ShellExecutionEngine::FastCopy
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_free_move_uses_license_independent_windows_semantics() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-safe-move-plan-{}", std::process::id()));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("unique.txt");
        std::fs::write(&source, b"new").unwrap();

        assert_eq!(
            choose_shell_execution(&move_operation(source, destination.clone())),
            ShellExecutionEngine::WindowsSemantic
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_explorer_target_name_uses_managed_shell_semantics() {
        let mut operation = copy_operation(
            PathBuf::from(r"C:\source\1.txt"),
            PathBuf::from(r"D:\destination"),
        );
        operation[0].target_name = Some("1 - 副本.txt".to_string());
        assert_eq!(
            choose_shell_execution(&operation),
            ShellExecutionEngine::WindowsSemantic
        );
    }

    #[test]
    fn same_name_sources_in_one_batch_use_managed_shell_semantics() {
        let destination = PathBuf::from(r"D:\destination");
        let operations = vec![ShellFileOperation {
            cmd: FastCopyCmd::Copy,
            sources: vec![
                PathBuf::from(r"C:\first\same.txt"),
                PathBuf::from(r"C:\second\same.txt"),
            ],
            dest: destination,
            target_name: None,
        }];

        assert_eq!(
            choose_shell_execution(&operations),
            ShellExecutionEngine::WindowsSemantic
        );
    }

    #[test]
    #[ignore = "checks the current standard user's C drive-root directory permission"]
    fn protected_c_root_accepts_a_directory_only_fastcopy_handoff() {
        let source = std::env::temp_dir().join(format!(
            "fluentcopy-c-root-folder-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested").join("payload.bin"), b"folder handoff").unwrap();

        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: true,
            ..Config::default()
        }));
        let result = prepare_shell_transfer(
            copy_operation(source.clone(), PathBuf::from(r"C:\")),
            &config,
            &DestinationReservations::default(),
        );
        let decline_reason = match result {
            Ok(prepared) => {
                drop(prepared);
                None
            }
            Err(reason) => reason,
        };
        std::fs::remove_dir_all(&source).unwrap();

        assert!(
            decline_reason.is_none(),
            "a folder-only batch only needs permission to create a top-level directory; decline={decline_reason:?}"
        );
    }

    fn assert_destination_reservation_progress_during_paused_probe(same_target: bool) {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-paused-reservation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let slow_destination = root.join("slow");
        let blocked_target = slow_destination.join("same.txt");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let probe_entered = entered.clone();
        let probe_release = release.clone();
        let paused = AtomicBool::new(false);
        let reservations = DestinationReservations {
            before_target_probe: Some(Arc::new(move |path| {
                if path == blocked_target && !paused.swap(true, Ordering::SeqCst) {
                    probe_entered.wait();
                    probe_release.wait();
                }
            })),
            ..DestinationReservations::default()
        };
        let slow_operations = copy_operation(root.join("source\\same.txt"), slow_destination);
        let slow_reservations = reservations.clone();
        let slow_worker = std::thread::spawn(move || {
            slow_reservations
                .resolve_and_reserve(&slow_operations, ConflictPolicy::KeepBoth)
                .unwrap()
        });
        entered.wait();

        let other_destination = root.join(if same_target { "slow" } else { "other" });
        let other_operations = copy_operation(root.join("source\\same.txt"), other_destination);
        let other_reservations = reservations.clone();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let other_worker = std::thread::spawn(move || {
            let result = other_reservations
                .resolve_and_reserve(&other_operations, ConflictPolicy::KeepBoth)
                .unwrap();
            assert!(completed_tx.send(result).is_ok());
        });
        let early_result = completed_rx.recv_timeout(Duration::from_secs(1)).ok();
        let progressed_while_paused = early_result.is_some();
        // Always release and join before asserting, including on the old locking path.
        release.wait();
        let slow_result = slow_worker.join().unwrap();
        other_worker.join().unwrap();
        let other_result = early_result
            .or_else(|| completed_rx.try_recv().ok())
            .unwrap();
        if same_target {
            assert_ne!(
                operation_targets(&slow_result.0),
                operation_targets(&other_result.0),
                "racing batches must not reserve the same final target"
            );
        }
        drop(slow_result);
        drop(other_result);
        assert!(reservations.active.lock().unwrap().is_empty());
        assert!(
            progressed_while_paused,
            "a paused destination filesystem probe blocked another reservation"
        );
    }

    #[test]
    fn destination_reservation_probe_does_not_block_an_unrelated_target() {
        assert_destination_reservation_progress_during_paused_probe(false);
    }

    #[test]
    fn destination_reservation_probe_race_rechecks_the_candidate_before_commit() {
        assert_destination_reservation_progress_during_paused_probe(true);
    }

    #[test]
    fn stale_gui_never_becomes_an_untracked_background_route() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-gui-route-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let gui = root.join("FastCopy.exe");
        std::fs::write(&gui, []).unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(gui.clone()),
            destination_preflight_enabled: false,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(PathBuf::from(r"C:\source\file.bin"), root.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let resolved = resolve_owned_for_test(prepared, &reservations);
        match resolved.execution {
            PreparedShellExecution::WindowsSemantic => {
                assert!(resolved.fallback_reason.unwrap().contains("内置"));
            }
            PreparedShellExecution::FastCopy { fastcopy, .. } => {
                // A machine-wide console installation can replace a stale setting.
                assert_ne!(fastcopy.exe_path(), gui);
                assert_eq!(fastcopy.background_command_path().unwrap(), crate::fastcopy::find_fastcopy_exe().unwrap());
            }
            _ => panic!("expected a usable copy route"),
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn active_destination_reservation_allocates_a_distinct_windows_style_name() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-reservation-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(
                PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32\\cmd.exe"),
            ),
            destination_preflight_enabled: false,
            ..Config::default()
        }));
        let operations = copy_operation(PathBuf::from(r"C:\source\reserved.txt"), root.clone());
        let reservations = DestinationReservations::default();

        let first = prepare_shell_transfer(operations.clone(), &config, &reservations).unwrap();
        let first = resolve_owned_for_test(first, &reservations);
        assert!(matches!(
            &first.execution,
            PreparedShellExecution::FastCopy {
                options: FastCopyOptions {
                    overwrite: OverwriteMode::False,
                    ..
                },
                ..
            }
        ));
        let second = prepare_shell_transfer(operations.clone(), &config, &reservations)
            .expect("rapid repeated paste should stay managed and receive a distinct name");
        let second = resolve_owned_for_test(second, &reservations);
        assert_eq!(
            second.operations[0].target_name.as_deref(),
            Some("reserved - 副本.txt")
        );

        drop(first);
        drop(second);
        assert!(prepare_shell_transfer(operations, &config, &reservations).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_replace_never_recycles_a_merged_directory_or_ignores_a_changed_target() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-merge-stop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("from").join("folder");
        let destination = root.join("to");
        let target = destination.join("folder");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old"), b"must remain").unwrap();
        let config = Arc::new(RwLock::new(Config {
            conflict_policy: ConflictPolicy::Replace,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let prepared = resolve_owned_for_test(prepared, &reservations);
        assert!(prepared.replace_existing);
        let allowed = &prepared
            ._destination_reservation
            .as_ref()
            .unwrap()
            .replacements;
        assert!(replacement_target_matches(allowed, &target, false));
        assert!(replacement_target_matches(
            allowed,
            &target.join("old"),
            true
        ));
        let other = destination.join("new-collision");
        std::fs::write(&other, b"unapproved").unwrap();
        assert!(!replacement_target_matches(allowed, &other, false));
        let tasks = TaskRegistry::default();
        let id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.flag_replacement_risk(id);
        tasks.mark_running(id).unwrap();
        let journal = OperationJournal::open(root.join("actions.jsonl")).unwrap();
        let record = journal
            .begin_resolved(
                id,
                FastCopyCmd::Copy,
                &[(source.clone(), target.clone())],
                &destination,
            )
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        tasks.cancel(id).unwrap();
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult::for_test(
                ShellItemKind::Copy,
                source,
                HRESULT(0),
                Some(target.clone()),
                collect_service_file_identity(&target).unwrap(),
            )],
            true,
        );
        finish_managed_shell_rollback(
            &prepared,
            &tasks,
            &journal,
            id,
            Some(record.id),
            &batch,
            true,
            "停止",
        );
        assert_eq!(
            journal.get(record.id).unwrap().state,
            JournalState::NeedsAttention
        );
        assert!(tasks.latest().unwrap().error.unwrap().contains("核对"));
        assert_eq!(std::fs::read(target.join("old")).unwrap(), b"must remain");
        std::fs::rename(&target, destination.join("elsewhere")).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(!replacement_target_matches(allowed, &target, false));
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn second_replace_batch_does_not_overwrite_a_reserved_target() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-replace-reservation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let destination = root.join("destination");
        let first_source = root.join("first").join("same.txt");
        let second_source = root.join("second").join("same.txt");
        std::fs::create_dir_all(first_source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second_source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&first_source, b"first").unwrap();
        std::fs::write(&second_source, b"second").unwrap();
        std::fs::write(destination.join("same.txt"), b"old").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            conflict_policy: ConflictPolicy::Replace,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();

        let first = prepare_shell_transfer(
            copy_operation(first_source, destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let first = resolve_owned_for_test(first, &reservations);
        let second = prepare_shell_transfer(
            copy_operation(second_source, destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let second = resolve_owned_for_test(second, &reservations);
        let key = normalized_destination_key(&destination.join("same.txt"));
        assert!(first.replace_existing);
        assert!(!second.replace_existing);
        assert!(second.fallback_reason.is_some());
        assert!(matches!(
            second.execution,
            PreparedShellExecution::WindowsSemantic
        ));
        assert_eq!(reservations.active.lock().unwrap().get(&key), Some(&1));

        drop(second);
        assert_eq!(reservations.active.lock().unwrap().get(&key), Some(&1));
        drop(first);
        assert!(!reservations.active.lock().unwrap().contains_key(&key));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn committed_transfer_is_registered_but_hidden_until_ownership_is_confirmed() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-register-before-launch-{}-{}",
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
        std::fs::write(&source, b"payload").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            ..Config::default()
        }));
        let prepared = prepare_shell_transfer(
            copy_operation(source, destination),
            &config,
            &DestinationReservations::default(),
        )
        .unwrap();
        let tasks = TaskRegistry::default();

        let id = register_committed_shell_task(&prepared, &tasks).unwrap();
        assert!(tasks.latest().is_none());
        tasks.confirm_ownership(id).unwrap();
        let task = tasks.latest().unwrap();
        assert_eq!(task.id, id);
        assert_eq!(task.status, crate::tasks::CopyTaskStatus::Preparing);
        assert_eq!(task.process_id, None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn owned_windows_move_does_not_write_when_running_state_is_rejected() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-move-without-durable-start-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("payload.bin");
        let destination = root.join("target");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"payload").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            move_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = register_committed_shell_task(&prepared, &tasks).unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        // A provisional record rejects Running even after the Shell has handed off.
        let record_id = prepare_shell_handoff(&prepared, task_id, &journal).unwrap();
        tasks.confirm_ownership(task_id).unwrap();
        let prepared = resolve_owned_for_test(prepared, &reservations);
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::WindowsSemantic
        ));
        let permit = prepared
            .scheduler
            .acquire(
                &prepared.sources,
                &prepared.destination,
                prepared.max_parallel_transfers,
                &tasks,
                task_id,
            )
            .unwrap();

        launch_prepared_shell_transfer(prepared, &tasks, &journal, 1, task_id, record_id, permit);

        assert_eq!(
            tasks.latest().unwrap().status,
            crate::tasks::CopyTaskStatus::Failed
        );
        assert_eq!(journal.get(record_id).unwrap().state, JournalState::Failed);
        assert_eq!(std::fs::read(&source).unwrap(), b"payload");
        assert!(std::fs::read_dir(&destination).unwrap().next().is_none());
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn owned_transfer_resolves_then_attaches_a_durable_record_before_file_execution() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-attach-journal-{}-{}",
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
        std::fs::write(&source, b"payload").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(std::env::current_exe().unwrap()),
            destination_preflight_enabled: false,
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared =
            prepare_shell_transfer(copy_operation(source, destination), &config, &reservations)
                .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = register_committed_shell_task(&prepared, &tasks).unwrap();
        let journal =
            crate::journal::OperationJournal::open(root.join("operations.jsonl")).unwrap();

        assert!(tasks.latest().is_none());
        let handoff_id = prepare_shell_handoff(&prepared, task_id, &journal).unwrap();
        tasks.confirm_ownership(task_id).unwrap();
        let prepared = match resolve_owned_shell_transfer(
            prepared,
            &reservations,
            &ConflictDecisionRegistry::default(),
            &tasks,
            task_id,
            Duration::from_millis(1),
        ) {
            OwnedTransferResolution::Ready(prepared) => prepared,
            _ => panic!("owned transfer did not resolve"),
        };
        let record_id =
            attach_operation_record(&prepared, &tasks, task_id, &journal, handoff_id).unwrap();
        assert_eq!(record_id, handoff_id);
        assert_eq!(tasks.latest().unwrap().journal_record_id, Some(record_id));
        assert_eq!(
            journal.get(record_id).unwrap().state,
            crate::journal::JournalState::Prepared
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires installed FastCopy and the workspace on a different volume from Windows TEMP"]
    fn owned_cross_volume_folder_copy_reaches_fastcopy_and_commits_its_journal() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("fluentcopy-owned-copy-{}-{stamp}", std::process::id());
        let source_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(&name);
        let destination = std::env::temp_dir().join(name);
        assert_ne!(
            volume_resource_key(&source_root),
            volume_resource_key(&destination)
        );
        let source = source_root.join("game-files");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        // Larger than the background metadata scan's budget. The completed
        // journal already verifies the whole directory during normal undo capture.
        let file_count = 4105_u64;
        let file_size = 64_u64;
        for index in 0..file_count {
            std::fs::write(
                source.join(format!("{index}.bin")),
                vec![index as u8; file_size as usize],
            )
            .unwrap();
        }
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(crate::fastcopy::find_fastcopy_exe().unwrap()),
            safe_undo_enabled: true,
            path_rules: crate::config::PathRules {
                whitelist: vec![
                    source_root.display().to_string(),
                    destination.display().to_string(),
                ],
                ..Default::default()
            },
            ..Config::default()
        }));
        let reservations = DestinationReservations::default();
        let prepared = prepare_shell_transfer(
            copy_operation(source.clone(), destination.clone()),
            &config,
            &reservations,
        )
        .unwrap();
        let tasks = TaskRegistry::default();
        let task_id = register_committed_shell_task(&prepared, &tasks).unwrap();
        let journal = OperationJournal::open(source_root.join("operations.jsonl")).unwrap();
        let handoff_id = prepare_shell_handoff(&prepared, task_id, &journal).unwrap();
        tasks.confirm_ownership(task_id).unwrap();
        let prepared = match resolve_owned_shell_transfer(
            prepared,
            &reservations,
            &ConflictDecisionRegistry::default(),
            &tasks,
            task_id,
            Duration::from_millis(1),
        ) {
            OwnedTransferResolution::Ready(prepared) => *prepared,
            _ => panic!("cross-volume copy failed to resolve"),
        };
        assert!(matches!(
            prepared.execution,
            PreparedShellExecution::FastCopy { .. }
        ));
        let record_id =
            attach_operation_record(&prepared, &tasks, task_id, &journal, handoff_id).unwrap();
        let permit = prepared
            .scheduler
            .acquire(
                &prepared.sources,
                &prepared.destination,
                prepared.max_parallel_transfers,
                &tasks,
                task_id,
            )
            .unwrap();
        launch_prepared_shell_transfer(
            prepared,
            &tasks,
            &journal,
            1,
            task_id,
            record_id,
            permit,
        );

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let task = tasks.latest().unwrap();
            assert_ne!(
                task.status,
                crate::tasks::CopyTaskStatus::Failed,
                "{task:?}"
            );
            if task.status == crate::tasks::CopyTaskStatus::Completed && task.completed_target_stats
            {
                assert_eq!(task.engine, CopyTaskEngine::FastCopy);
                assert_eq!(task.file_count, file_count);
                assert_eq!(task.transferred_bytes, file_count * file_size);
                assert_eq!(
                    journal.get(record_id).unwrap().state,
                    JournalState::Completed
                );
                break;
            }
            assert!(Instant::now() < deadline, "copy did not complete: {task:?}");
            std::thread::sleep(Duration::from_millis(15));
        }
        let transferred = destination.join("game-files");
        for index in 0..file_count {
            let file = format!("{index}.bin");
            assert_eq!(
                std::fs::read(transferred.join(&file)).unwrap(),
                std::fs::read(source.join(&file)).unwrap()
            );
        }
        drop(journal);
        std::fs::remove_dir_all(source_root).unwrap();
        std::fs::remove_dir_all(destination).unwrap();
    }

    #[test]
    fn undo_plan_keeps_copy_removal_recoverable_and_restores_moves_directly() {
        let plan = crate::journal::UndoPlan {
            record_id: 7,
            direction: crate::journal::HistoryDirection::Undo,
            actions: vec![
                crate::journal::UndoAction::RemoveCopy {
                    path: PathBuf::from(r"C:\target\copy.bin"),
                    lineage_id: "copy".into(),
                },
                crate::journal::UndoAction::RestoreMove {
                    from: PathBuf::from(r"C:\current\folder"),
                    to: PathBuf::from(r"G:\original\folder"),
                    lineage_id: "move".into(),
                },
            ],
            conflicts: Vec::new(),
        };
        assert_eq!(
            shell_undo_operations(&plan).unwrap(),
            vec![
                ShellUndoOperation::Recycle(PathBuf::from(r"C:\target\copy.bin")),
                ShellUndoOperation::Move {
                    source: PathBuf::from(r"C:\current\folder"),
                    destination: PathBuf::from(r"G:\original"),
                    target_name: "folder".into(),
                },
            ]
        );
    }

    #[test]
    fn failed_history_retry_requires_identical_content_not_just_existing_folders() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-retry-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/data.txt"), b"original").unwrap();
        let journal = OperationJournal::open(root.join("history.jsonl")).unwrap();
        let record = journal
            .begin_resolved(
                1,
                FastCopyCmd::Move,
                &[(destination.clone(), source.clone())],
                &root,
            )
            .unwrap();
        for state in [
            JournalState::Running,
            JournalState::Verifying,
            JournalState::Completed,
        ] {
            journal.transition(record.id, state, None).unwrap();
        }
        let plan = journal.begin_undo(record.id).unwrap();
        assert!(history_retry_is_safe(&journal, &plan));
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join("partially-copied.txt"), b"partial").unwrap();
        assert!(source.exists() && destination.exists());
        assert!(!history_retry_is_safe(&journal, &plan));
        std::fs::remove_dir_all(&destination).unwrap();
        std::fs::write(source.join("nested/data.txt"), b"modified").unwrap();
        assert!(!history_retry_is_safe(&journal, &plan));
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_restore_executes_real_file_and_folder_moves_and_copies() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-history-roundtrip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("from")).unwrap();
        std::fs::create_dir_all(root.join("to")).unwrap();
        for (index, (copy, folder)) in [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .enumerate()
        {
            let source = root.join("from").join(format!("item{index}"));
            let target = root.join("to").join(format!("item{index}"));
            let payload = if folder {
                std::fs::create_dir_all(source.join("nested")).unwrap();
                source.join("nested").join("payload.txt")
            } else {
                source.clone()
            };
            std::fs::write(payload, b"verified history data").unwrap();
            let action = if copy {
                UndoAction::ReapplyCopy {
                    from: source.clone(),
                    to: target.clone(),
                    lineage_id: "test".into(),
                }
            } else {
                UndoAction::RestoreMove {
                    from: source.clone(),
                    to: target.clone(),
                    lineage_id: "test".into(),
                }
            };
            run_shell_undo(&UndoPlan {
                record_id: 1,
                direction: crate::journal::HistoryDirection::Undo,
                actions: vec![action],
                conflicts: vec![],
            })
            .unwrap();
            let payload = if folder {
                target.join("nested").join("payload.txt")
            } else {
                target
            };
            assert_eq!(std::fs::read(payload).unwrap(), b"verified history data");
            assert_eq!(source.exists(), copy);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires the workspace and Windows temporary directory on different volumes"]
    fn multiple_recorded_folders_roundtrip_across_volumes_without_the_middle_directory() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let suffix = format!("fluentcopy-cross-volume-undo-{}-{stamp}", std::process::id());
        let workspace_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(&suffix);
        let temp_fixture = std::env::temp_dir().join(&suffix);
        assert_ne!(
            volume_resource_key(&workspace_fixture),
            volume_resource_key(&temp_fixture)
        );
        let origin = workspace_fixture.join("A");
        let middle = workspace_fixture.join("B");
        let current = temp_fixture.join("C");
        std::fs::create_dir_all(&middle).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        let folders = ["photos", "project"];
        for name in folders {
            let nested = origin.join(name).join("nested");
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(nested.join("payload.bin"), name.as_bytes()).unwrap();
        }

        let journal = OperationJournal::open(workspace_fixture.join("operations.jsonl")).unwrap();
        let mut records = Vec::new();
        for (index, (from, to)) in [(&origin, &middle), (&middle, &current)]
            .into_iter()
            .enumerate()
        {
            let sources = folders.map(|name| from.join(name));
            let record = journal
                .begin(index as u64 + 1, FastCopyCmd::Move, &sources, to)
                .unwrap();
            journal
                .transition(record.id, JournalState::Running, None)
                .unwrap();
            run_shell_undo(&UndoPlan {
                record_id: record.id,
                direction: HistoryDirection::Restore,
                actions: folders
                    .into_iter()
                    .map(|name| UndoAction::ReapplyMove {
                        from: from.join(name),
                        to: to.join(name),
                        lineage_id: name.into(),
                    })
                    .collect(),
                conflicts: Vec::new(),
            })
            .unwrap();
            journal
                .transition(record.id, JournalState::Verifying, None)
                .unwrap();
            journal.transition_completed(record.id, true).unwrap();
            records.push(record.id);
        }
        std::fs::remove_dir(&middle).unwrap();

        for (expected_state, present, absent) in [
            (JournalState::Undone, &origin, &current),
            (JournalState::Completed, &current, &origin),
        ] {
            let plan = journal.begin_undo(records[1]).unwrap();
            assert!(plan.conflicts.is_empty(), "{:?}", plan.conflicts);
            assert_eq!(plan.actions.len(), 2);
            let checked = check_history_execution(&journal, &plan).unwrap();
            let receipts = run_shell_undo(&checked)
                .unwrap()
                .into_iter()
                .map(|item| item.actual_identity)
                .collect::<Vec<_>>();
            journal.complete_shell_history(&checked, &receipts).unwrap();
            for &id in &records {
                assert_eq!(journal.get(id).unwrap().state, expected_state);
            }
            for name in folders {
                assert_eq!(
                    std::fs::read(present.join(name).join("nested/payload.bin")).unwrap(),
                    name.as_bytes()
                );
                assert!(!absent.join(name).exists());
            }
            assert!(!middle.exists());
        }
        drop(journal);
        std::fs::remove_dir_all(workspace_fixture).unwrap();
        std::fs::remove_dir_all(temp_fixture).unwrap();
    }

    #[test]
    fn history_restore_never_overwrites_a_target_created_after_planning() {
        // Exercise the real Shell worker with an occupied destination, as can
        // happen between journal validation and PerformOperations.
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-history-collision-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("from")).unwrap();
        std::fs::create_dir_all(root.join("to")).unwrap();
        for copy in [false, true] {
            let source = root.join("from").join("item.txt");
            let target = root.join("to").join("item.txt");
            std::fs::write(&source, b"owned source").unwrap();
            std::fs::write(&target, b"unrelated destination").unwrap();
            let action = if copy {
                UndoAction::ReapplyCopy {
                    from: source.clone(),
                    to: target.clone(),
                    lineage_id: "test".into(),
                }
            } else {
                UndoAction::RestoreMove {
                    from: source.clone(),
                    to: target.clone(),
                    lineage_id: "test".into(),
                }
            };
            let result = run_shell_undo(&UndoPlan {
                record_id: 1,
                direction: crate::journal::HistoryDirection::Undo,
                actions: vec![action],
                conflicts: vec![],
            });
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"unrelated destination",
                "history must never replace a late collision"
            );
            assert_eq!(
                std::fs::read(&source).unwrap(),
                b"owned source",
                "blocked restore must remain retryable"
            );
            assert!(result.is_err());
            assert_eq!(
                std::fs::read_dir(root.join("to")).unwrap().count(),
                1,
                "blocked restore must not silently create a renamed copy"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_shell_result_rejects_a_collision_renamed_destination() {
        let operation = ShellUndoOperation::Move {
            source: PathBuf::from(r"C:\current\item.bin"),
            destination: PathBuf::from(r"D:\original"),
            target_name: "item.bin".to_string(),
        };
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult {
                kind: ShellItemKind::Move,
                source_path: Some(PathBuf::from(r"C:\current\item.bin")),
                hresult: HRESULT(0),
                actual_path: Some(PathBuf::from(r"D:\original\item (2).bin")),
                actual_identity: Some(FileIdentity {
                    volume_serial_number: 1,
                    file_id: [9; 16],
                }),
                recycled_item_from_callback: false,
            }],
            false,
        );

        let error = validate_shell_undo_result(&[operation], &batch)
            .expect_err("a no-clobber rename must never be reported as an exact restore");
        assert!(error.to_string().contains("item (2).bin"));
    }

    #[test]
    fn history_receipts_are_joined_by_source_before_returning_identities() {
        let origin = PathBuf::from(r"C:\original");
        let operation = |name: &str| ShellUndoOperation::Move {
            source: PathBuf::from(r"D:\current").join(name),
            destination: origin.clone(),
            target_name: name.to_string(),
        };
        let receipt = |name: &str, id: u8| ShellItemResult::for_test(
            ShellItemKind::Move, PathBuf::from(r"D:\current").join(name),
            HRESULT(0), Some(origin.join(name)), Some(test_file_identity(id)),
        );
        let ops = [operation("game"), operation("music")];
        let batch = ShellBatchResult::for_test(
            2, vec![receipt("music", 2), receipt("game", 1)], false,
        );
        let ordered = ordered_shell_undo_result(&ops, batch.clone()).unwrap();
        assert_eq!(ordered[0].actual_identity, Some(test_file_identity(1)));
        assert_eq!(ordered[1].actual_identity, Some(test_file_identity(2)));
        let mut duplicate = batch.clone();
        duplicate.items[1] = receipt("music", 2);
        assert!(ordered_shell_undo_result(&ops, duplicate).is_err());
        let mut wrong_kind = batch;
        wrong_kind.items[1].kind = ShellItemKind::Copy;
        assert!(ordered_shell_undo_result(&ops, wrong_kind).is_err());
    }

    #[test]
    fn skipped_or_pending_callbacks_never_authorize_undo_even_with_a_file_id() {
        use windows::Win32::UI::Shell::{
            COPYENGINE_S_NOT_HANDLED, COPYENGINE_S_PENDING, COPYENGINE_S_PENDING_DELETE,
            COPYENGINE_S_USER_IGNORED, COPYENGINE_S_USER_RETRY,
        };
        let operations = copy_operation(PathBuf::from(r"G:\source.txt"), PathBuf::from(r"C:\"));
        for code in [
            HRESULT(1), COPYENGINE_S_USER_IGNORED, COPYENGINE_S_USER_RETRY,
            COPYENGINE_S_PENDING, COPYENGINE_S_NOT_HANDLED, COPYENGINE_S_PENDING_DELETE,
        ] {
            let batch = ShellBatchResult::for_test(
                1, vec![elevation_retry_result(code.0 as u32, true)], false,
            );
            assert_eq!(batch.disposition(), ShellBatchDisposition::Uncertain);
            let rollback = cancellation_rollback_from_results(1, &operations, &batch);
            assert!(rollback.actions.is_empty());
            assert!(!rollback.uncertainties.is_empty());
            let mut pending = ShellBatchResult::for_test(
                1, vec![elevation_retry_result(0, true)], false,
            );
            pending.finish_hresult = Some(code);
            assert!(!pending.is_complete_success());
            let unresolved = cancellation_rollback_from_results(2, &operations, &pending);
            assert!(unresolved.actions.is_empty());
            assert!(!unresolved.uncertainties.is_empty());
        }
    }

    #[test]
    fn history_shell_result_rejects_a_delete_without_a_recycled_item() {
        let source = PathBuf::from(r"C:\target\copy.bin");
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult::for_test(
                ShellItemKind::Delete,
                source.clone(),
                HRESULT(0),
                None,
                None,
            )],
            false,
        );

        assert!(
            validate_shell_undo_result(&[ShellUndoOperation::Recycle(source)], &batch).is_err()
        );
    }

    #[test]
    fn history_shell_result_accepts_a_matching_recycled_item_callback() {
        let source = PathBuf::from(r"C:\target\copy.bin");
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult {
                kind: ShellItemKind::Delete,
                source_path: Some(source.clone()),
                hresult: HRESULT(0),
                actual_path: None,
                actual_identity: None,
                recycled_item_from_callback: true,
            }],
            false,
        );

        assert!(validate_shell_undo_result(&[ShellUndoOperation::Recycle(source)], &batch).is_ok());
    }

    #[test]
    fn history_shell_result_rejects_a_delete_callback_for_a_different_source() {
        let source = PathBuf::from(r"C:\target\copy.bin");
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult::for_test(
                ShellItemKind::Delete,
                PathBuf::from(r"C:\other\copy.bin"),
                HRESULT(0),
                None,
                None,
            )],
            false,
        );

        assert!(
            validate_shell_undo_result(&[ShellUndoOperation::Recycle(source)], &batch).is_err()
        );
    }

    fn test_file_identity(seed: u8) -> crate::journal::FileIdentity {
        crate::journal::FileIdentity {
            volume_serial_number: u64::from(seed),
            file_id: [seed; 16],
        }
    }

    #[test]
    fn rollback_move_checks_the_shell_receipt_across_volumes() {
        let before = test_file_identity(1);
        let other_on_same_volume = FileIdentity {
            volume_serial_number: before.volume_serial_number,
            ..test_file_identity(2)
        };
        let restored_on_other_volume = FileIdentity {
            volume_serial_number: before.volume_serial_number.wrapping_add(1),
            ..other_on_same_volume
        };
        assert!(rollback_move_identity_matches(before, Some(before), Some(before)));
        assert!(rollback_move_identity_matches(
            before,
            Some(restored_on_other_volume),
            Some(restored_on_other_volume)
        ));
        assert!(!rollback_move_identity_matches(
            before,
            Some(other_on_same_volume),
            Some(other_on_same_volume)
        ));
        assert!(!rollback_move_identity_matches(
            before,
            Some(restored_on_other_volume),
            Some(other_on_same_volume)
        ));
        assert!(!rollback_move_identity_matches(before, None, None));
    }

    #[test]
    fn cancellation_rollback_uses_post_copy_path_instead_of_the_occupied_requested_target() {
        let operations = copy_operation(
            PathBuf::from(r"C:\source\same.txt"),
            PathBuf::from(r"D:\destination"),
        );
        let actual = PathBuf::from(r"D:\destination\same (2).txt");
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult::for_test(
                ShellItemKind::Copy,
                PathBuf::from(r"C:\source\same.txt"),
                windows::core::HRESULT(0),
                Some(actual.clone()),
                Some(test_file_identity(7)),
            )],
            false,
        );

        let rollback = cancellation_rollback_from_results(51, &operations, &batch);

        assert!(rollback.uncertainties.is_empty());
        assert_eq!(rollback.actions.len(), 1);
        assert!(matches!(
            &rollback.actions[0].action,
            UndoAction::RemoveCopy { path, .. } if path == &actual
        ));
        assert!(!rollback.actions.iter().any(|action| matches!(
            &action.action,
            UndoAction::RemoveCopy { path, .. }
                if path == Path::new(r"D:\destination\same.txt")
        )));
    }

    #[test]
    fn successful_post_without_a_path_and_identity_never_generates_a_delete_action() {
        let operations = copy_operation(
            PathBuf::from(r"C:\source\payload.bin"),
            PathBuf::from(r"D:\destination"),
        );
        let batch = ShellBatchResult::for_test(
            1,
            vec![ShellItemResult::for_test(
                ShellItemKind::Copy,
                PathBuf::from(r"C:\source\payload.bin"),
                windows::core::HRESULT(0),
                None,
                None,
            )],
            true,
        );

        let rollback = cancellation_rollback_from_results(52, &operations, &batch);

        assert!(rollback.actions.is_empty());
        assert!(!rollback.uncertainties.is_empty());
        assert_eq!(batch.disposition(), ShellBatchDisposition::Uncertain);
    }

    #[test]
    fn managed_shell_observes_a_preexisting_cancel_before_creating_any_destination() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-semantic-pre-cancel-{}-{}",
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
        std::fs::write(&source, vec![7u8; 64 * 1024]).unwrap();
        let operations = copy_operation(source.clone(), destination.clone());
        let tasks = TaskRegistry::default();
        let task_id = tasks.start_managed_shell(FastCopyCmd::Copy, &[source], &destination);
        tasks.cancel(task_id).unwrap();

        let batch = run_windows_semantic_operations_with_cancellation(
            &operations,
            false,
            false,
            ShellCancellation::task(&tasks, task_id),
        )
        .unwrap();

        assert!(batch.cancel_observed);
        assert!(!batch.is_complete_success());
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_elevation_keeps_windows_progress_silent_but_allows_uac() {
        let flags = managed_shell_operation_flags(false, true);

        assert_ne!(flags & FOF_SILENT.0, 0);
        assert_ne!(flags & FOF_NOERRORUI.0, 0);
        assert_ne!(flags & FOFX_SHOWELEVATIONPROMPT.0, 0);
        assert_ne!(
            flags & windows::Win32::UI::Shell::FOFX_REQUIREELEVATION.0,
            0,
        );
        assert_eq!(
            managed_shell_operation_flags(false, false) & FOFX_SHOWELEVATIONPROMPT.0,
            0,
        );
    }

    #[test]
    fn history_operations_allow_uac_without_a_second_shell_confirmation() {
        let flags = history_shell_operation_flags();
        assert_ne!(flags & FOF_SILENT.0, 0);
        assert_ne!(flags & FOF_NOERRORUI.0, 0);
        assert_ne!(flags & FOFX_SHOWELEVATIONPROMPT.0, 0);
        assert_ne!(flags & FOFX_RECYCLEONDELETE.0, 0);
        assert_ne!(flags & FOF_RENAMEONCOLLISION.0, 0);
        assert_ne!(flags & FOFX_REQUIREELEVATION.0, 0);
    }

    #[test]
    #[ignore = "creates and recycles only a unique C-root fixture; may require user UAC consent"]
    fn c_root_history_recycle_keeps_the_original_source() {
        let name = format!(
            "__FluentCopyUndoUacProbe-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&name);
        std::fs::create_dir(&root).unwrap();
        let source = root.join(&name);
        let target = PathBuf::from(r"C:\").join(&name);
        assert!(!target.exists());
        let payload = b"FluentCopy isolated C-root history recycle regression";
        std::fs::write(&source, payload).unwrap();
        let batch = run_windows_semantic_operations_with_cancellation(
            &copy_operation(source.clone(), PathBuf::from(r"C:\")),
            false,
            true,
            ShellCancellation::Never,
        )
        .unwrap();
        assert!(batch.is_complete_success(), "{batch:#?}");
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        let result = run_shell_undo(&UndoPlan {
            record_id: 1,
            direction: crate::journal::HistoryDirection::Undo,
            actions: vec![UndoAction::RemoveCopy {
                path: target.clone(),
                lineage_id: "isolated-probe".into(),
            }],
            conflicts: vec![],
        });
        // Preserve failed fixtures for diagnosis; never weaken C-root ACLs or
        // substitute an unrelated delete path just to make this test pass.
        assert!(result.is_ok(), "history recycle failed: {result:?}");
        assert!(!target.exists());
        assert_eq!(std::fs::read(&source).unwrap(), payload);
        std::fs::remove_file(source).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn partial_success_is_never_reported_as_a_complete_shell_batch() {
        let batch = ShellBatchResult::for_test(
            2,
            vec![
                ShellItemResult::for_test(
                    ShellItemKind::Copy,
                    PathBuf::from(r"C:\source\one.bin"),
                    windows::core::HRESULT(0),
                    Some(PathBuf::from(r"D:\destination\one.bin")),
                    Some(test_file_identity(1)),
                ),
                ShellItemResult::for_test(
                    ShellItemKind::Copy,
                    PathBuf::from(r"C:\source\two.bin"),
                    windows::core::HRESULT(0x80070020u32 as i32),
                    None,
                    None,
                ),
            ],
            false,
        );

        assert_eq!(batch.disposition(), ShellBatchDisposition::Partial);
        assert!(!batch.is_complete_success());
    }

    #[test]
    fn cancellation_observed_after_the_last_item_keeps_all_confirmed_results_rollbackable() {
        let operations = vec![ShellFileOperation {
            cmd: FastCopyCmd::Move,
            sources: vec![
                PathBuf::from(r"C:\source\one.bin"),
                PathBuf::from(r"C:\source\two.bin"),
            ],
            dest: PathBuf::from(r"D:\destination"),
            target_name: None,
        }];
        let batch = ShellBatchResult::for_test(
            2,
            vec![
                ShellItemResult::for_test(
                    ShellItemKind::Move,
                    PathBuf::from(r"C:\source\one.bin"),
                    windows::core::HRESULT(0),
                    Some(PathBuf::from(r"D:\destination\one.bin")),
                    Some(test_file_identity(11)),
                ),
                ShellItemResult::for_test(
                    ShellItemKind::Move,
                    PathBuf::from(r"C:\source\two.bin"),
                    windows::core::HRESULT(0),
                    Some(PathBuf::from(r"D:\destination\two.bin")),
                    Some(test_file_identity(12)),
                ),
            ],
            true,
        );

        let rollback = cancellation_rollback_from_results(53, &operations, &batch);

        assert!(rollback.uncertainties.is_empty());
        assert_eq!(rollback.actions.len(), 2);
        assert!(rollback.actions.iter().any(|action| matches!(
            &action.action,
            UndoAction::RestoreMove { from, to, .. }
                if from == Path::new(r"D:\destination\one.bin")
                    && to == Path::new(r"C:\source\one.bin")
        )));
        assert!(rollback.actions.iter().any(|action| matches!(
            &action.action,
            UndoAction::RestoreMove { from, to, .. }
                if from == Path::new(r"D:\destination\two.bin")
                    && to == Path::new(r"C:\source\two.bin")
        )));
    }

    #[test]
    fn journal_undo_execution_rechecks_the_fingerprint_at_the_shell_boundary() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-undo-recheck-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source.txt");
        let destination = root.join("destination");
        let target = destination.join("source.txt");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&target, b"owned").unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin(1, FastCopyCmd::Copy, &[source], &destination)
            .unwrap();
        let record = journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        let record = journal
            .transition(record.id, JournalState::Verifying, None)
            .unwrap();
        let record = journal
            .transition(record.id, JournalState::Completed, None)
            .unwrap();
        let plan = journal.begin_undo(record.id).unwrap();
        std::fs::write(&target, b"externally replaced").unwrap();

        let error = check_history_execution(&journal, &plan)
            .unwrap_err()
            .to_string();
        assert!(error.contains("执行前") || error.contains("冲突"));
        assert_eq!(std::fs::read(&target).unwrap(), b"externally replaced");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn undoing_a_move_chain_updates_every_original_task_card() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-chain-cards-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let a = root.join("A");
        let b = root.join("B");
        let c = root.join("C");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&c).unwrap();
        let original = a.join("item.txt");
        let middle = b.join("item.txt");
        let current = c.join("item.txt");
        std::fs::write(&current, b"managed move chain").unwrap();

        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let tasks = TaskRegistry::default();
        let mut original_cards = Vec::new();
        for (source, destination, id) in [(&original, &b, 1), (&middle, &c, 2)] {
            let record = journal
                .begin(
                    id,
                    FastCopyCmd::Move,
                    std::slice::from_ref(source),
                    destination,
                )
                .unwrap();
            for state in [
                JournalState::Running,
                JournalState::Verifying,
                JournalState::Completed,
            ] {
                journal.transition(record.id, state, None).unwrap();
            }
            let card = tasks.prepare_shell_task(
                FastCopyCmd::Move,
                std::slice::from_ref(source),
                destination,
                CopyTaskEngine::WindowsSemantic,
                TaskDetailMode::Immediate,
            );
            tasks.attach_journal_record(card, record.id).unwrap();
            tasks
                .mark_running_with_engine(card, CopyTaskEngine::WindowsSemantic, "moving")
                .unwrap();
            tasks.mark_verifying(card).unwrap();
            tasks.complete(card);
            tasks.set_undo_availability(card, true, None).unwrap();
            original_cards.push(card);
        }

        let action = start_undo_task(journal.clone(), tasks.clone(), 1).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let task = tasks
                .snapshot()
                .into_iter()
                .find(|task| task.id == action)
                .unwrap();
            if matches!(
                task.status,
                crate::tasks::CopyTaskStatus::Completed
                    | crate::tasks::CopyTaskStatus::Failed
                    | crate::tasks::CopyTaskStatus::Cancelled
            ) {
                assert_eq!(
                    task.status,
                    crate::tasks::CopyTaskStatus::Completed,
                    "{task:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "undo task did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(original.exists());
        assert!(!current.exists());
        for card_id in &original_cards {
            let card = tasks
                .snapshot()
                .into_iter()
                .find(|task| task.id == *card_id)
                .unwrap();
            assert_eq!(card.history_direction, Some(HistoryDirection::Restore));
            assert!(card.can_undo);
        }

        let restore_action = start_undo_task(journal.clone(), tasks.clone(), 2).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let task = tasks
                .snapshot()
                .into_iter()
                .find(|task| task.id == restore_action)
                .unwrap();
            if matches!(
                task.status,
                crate::tasks::CopyTaskStatus::Completed
                    | crate::tasks::CopyTaskStatus::Failed
                    | crate::tasks::CopyTaskStatus::Cancelled
            ) {
                assert_eq!(
                    task.status,
                    crate::tasks::CopyTaskStatus::Completed,
                    "{task:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "restore task did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!original.exists());
        assert!(current.exists());
        for card_id in original_cards {
            let card = tasks
                .snapshot()
                .into_iter()
                .find(|task| task.id == card_id)
                .unwrap();
            assert_eq!(card.history_direction, Some(HistoryDirection::Undo));
            assert!(card.can_undo);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn already_claimed_history_action_does_not_create_a_failed_task_card() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-undo-claim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("item.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(destination.join("item.txt"), b"source").unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin(1, FastCopyCmd::Copy, &[source], &destination)
            .unwrap();
        for state in [
            JournalState::Running,
            JournalState::Verifying,
            JournalState::Completed,
        ] {
            journal.transition(record.id, state, None).unwrap();
        }
        let tasks = TaskRegistry::default();
        let plan = journal.begin_undo(record.id).unwrap();
        assert!(plan.conflicts.is_empty());

        assert!(start_undo_task(journal.clone(), tasks.clone(), record.id).is_err());
        assert!(tasks.snapshot().is_empty());
        assert_eq!(journal.get(record.id).unwrap().state, JournalState::Undoing);

        journal
            .abort_history_action(record.id, HistoryDirection::Undo, true, "test".to_string())
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_preserves_unknown_stage_entries_before_removing_anything() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-foreign-stage-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("original.txt");
        let transaction = StagedCopyTransaction::create(81, &[source], &root).unwrap();
        let staged = transaction.staged_paths().remove(0);
        let extra = transaction.stage_root().join("other.txt");
        std::fs::write(&staged, b"partial").unwrap();
        std::fs::write(&extra, b"unrelated").unwrap();
        assert!(transaction.rollback().is_err());
        assert_eq!(std::fs::read(&staged).unwrap(), b"partial");
        assert_eq!(std::fs::read(&extra).unwrap(), b"unrelated");
        drop(transaction);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_recreated_empty_stage_cannot_claim_an_already_published_result() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-recreated-stage-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let target = root.join("payload");
        let transaction =
            StagedCopyTransaction::create(82, &[root.join("from/payload")], &root).unwrap();
        std::fs::write(&transaction.staged_paths()[0], b"new").unwrap();
        transaction.commit().unwrap();
        std::fs::create_dir(transaction.stage_root()).unwrap();
        assert!(transaction.revert_committed().is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(transaction.stage_root().is_dir());
        drop(transaction);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_copy_is_published_only_after_the_engine_finishes() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-commit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("alpha.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"alpha").unwrap();

        let transaction = StagedCopyTransaction::create(71, &[source], &destination).unwrap();
        std::fs::write(transaction.staged_paths()[0].clone(), b"alpha").unwrap();
        assert!(!destination.join("alpha.txt").exists());

        transaction.commit().unwrap();
        assert_eq!(
            std::fs::read(destination.join("alpha.txt")).unwrap(),
            b"alpha"
        );
        assert!(!transaction.stage_root().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn published_file_can_capture_undo_while_the_transaction_still_owns_it() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-published-digest-{}", std::process::id()
        ));
        let source = root.join("from").join("same.bin");
        let dest = root.join("to");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(&source, b"contents").unwrap();
        let journal = OperationJournal::open(root.join("history.jsonl")).unwrap();
        let record = journal.begin(72, FastCopyCmd::Copy, std::slice::from_ref(&source), &dest).unwrap();
        let stage = StagedCopyTransaction::create(72, &[source], &dest).unwrap();
        journal.start_transfer(record.id, Some(stage.stage_root())).unwrap();
        std::fs::write(&stage.staged_paths()[0], b"contents").unwrap();
        journal.transition(record.id, JournalState::Verifying, None).unwrap();
        let snapshots = stage.undo_snapshots(&|| false).unwrap();
        stage.commit_with_cleanup(Some(&snapshots), |path| stage.directory.remove_empty(path)).unwrap();
        let completed = journal.transition_verified_completion(
            record.id, true, &stage.verified_targets(), None,
        ).unwrap();
        assert!(completed.items[0].fingerprint.unwrap().content_digest.is_some());
        assert!(journal.plan_undo(record.id).unwrap().conflicts.is_empty());
        assert!(std::fs::OpenOptions::new().write(true).open(dest.join("same.bin")).is_err());
        stage.revert_committed().unwrap();
        assert!(!stage.stage_root().exists());
        assert!(!dest.join("same.bin").exists());
        drop((stage, journal));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelling_after_publication_never_discards_a_new_directory_child() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-published-directory-{}", std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("from/game");
        std::fs::create_dir_all(&source).unwrap();
        let stage = StagedCopyTransaction::create(73, &[source], &root).unwrap();
        std::fs::create_dir(&stage.staged_paths()[0]).unwrap();
        let journal = OperationJournal::open(root.join("history.jsonl")).unwrap();
        let record = journal.begin(73, FastCopyCmd::Copy, &[root.join("from/game")], &root).unwrap();
        journal.start_transfer(record.id, Some(stage.stage_root())).unwrap();
        journal.transition(record.id, JournalState::Verifying, None).unwrap();
        let snapshots = stage.undo_snapshots(&|| false).unwrap();
        stage.commit_with_cleanup(Some(&snapshots), |path| stage.directory.remove_empty(path)).unwrap();
        let added = root.join("game/new.txt");
        std::fs::write(&added, b"after publication").unwrap();
        journal.transition_verified_completion(
            record.id, true, &stage.verified_targets(), None,
        ).unwrap();
        assert!(!journal.plan_undo(record.id).unwrap().conflicts.is_empty());
        drop(journal);
        assert!(stage.revert_committed().is_err());
        assert_eq!(std::fs::read(&added).unwrap(), b"after publication");
        drop(stage);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_stage_cleanup_failure_never_changes_a_published_transfer_to_failed() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-cleanup-warning-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("alpha.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"alpha").unwrap();
        let transaction = StagedCopyTransaction::create(710, &[source], &destination).unwrap();
        std::fs::write(transaction.staged_paths()[0].clone(), b"alpha").unwrap();

        transaction
            .commit_with_cleanup(None, |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "held by indexer",
                ))
            })
            .unwrap();

        assert_eq!(
            std::fs::read(destination.join("alpha.txt")).unwrap(),
            b"alpha"
        );
        assert!(transaction.stage_root().is_dir());
        transaction.revert_committed().unwrap();
        assert!(!destination.join("alpha.txt").exists());
        assert!(!transaction.stage_root().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn staged_copy_conflict_rolls_back_every_already_published_item() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-conflict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_a = root.join("source").join("a.txt");
        let source_b = root.join("source").join("b.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source_a, b"a").unwrap();
        std::fs::write(&source_b, b"b").unwrap();
        let transaction =
            StagedCopyTransaction::create(72, &[source_a, source_b], &destination).unwrap();
        std::fs::write(&transaction.staged_paths()[0], b"new-a").unwrap();
        std::fs::write(&transaction.staged_paths()[1], b"new-b").unwrap();
        std::fs::write(destination.join("b.txt"), b"existing-b").unwrap();

        assert!(transaction.commit().is_err());
        assert!(!destination.join("a.txt").exists());
        assert_eq!(
            std::fs::read(destination.join("b.txt")).unwrap(),
            b"existing-b"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn staged_copy_missing_precommit_item_cleans_the_private_stage() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-missing-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("missing.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        let transaction =
            StagedCopyTransaction::create(721, std::slice::from_ref(&source), &destination)
                .unwrap();

        let error = transaction.commit().unwrap_err();

        assert!(matches!(error, StagedCommitError::Cleanable { .. }));
        assert!(error.to_string().contains("missing"));
        assert!(
            !transaction.stage_root().exists(),
            "a pre-publish validation failure must clean its private stage"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn staged_copy_cleanup_failure_is_classified_as_needing_attention() {
        use std::os::windows::fs::OpenOptionsExt;

        use windows::Win32::Storage::FileSystem::{
            FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-cleanup-retained-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("missing.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        let transaction =
            StagedCopyTransaction::create(723, std::slice::from_ref(&source), &destination)
                .unwrap();
        let blocker = transaction.stage_root().join("cleanup-blocker.bin");
        std::fs::write(&blocker, b"held").unwrap();
        let stage_lock = std::fs::OpenOptions::new()
            .access_mode(FILE_GENERIC_READ.0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(&blocker)
            .unwrap();

        let error = transaction.commit().unwrap_err();

        assert!(matches!(
            error,
            StagedCommitError::PartialNeedsAttention { .. }
        ));
        assert!(transaction.stage_root().exists());
        drop(stage_lock);
        drop(transaction);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn partial_staged_commit_failure_is_persisted_as_needs_attention() {
        let cleanable = StagedCommitError::cleanable("cleaned");
        let partial = StagedCommitError::needs_attention("retained");

        assert_eq!(
            staged_commit_failure_state(&cleanable),
            JournalState::Failed
        );
        assert_eq!(
            staged_commit_failure_state(&partial),
            JournalState::NeedsAttention
        );
    }

    #[test]
    fn handle_bound_rename_never_moves_a_replacement_at_the_old_path() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-handle-rename-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let original_path = root.join("payload.txt");
        let displaced_path = root.join("payload.external-location.txt");
        let recovery_path = root.join("payload.recovery-stage.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&original_path, b"owned published object").unwrap();
        let owned_handle = open_staged_identity_handle(&original_path).unwrap();
        std::fs::rename(&original_path, &displaced_path).unwrap();
        std::fs::write(&original_path, b"external replacement").unwrap();

        rename_open_staged_object(&owned_handle, &recovery_path).unwrap();

        assert_eq!(
            std::fs::read(&original_path).unwrap(),
            b"external replacement"
        );
        assert_eq!(
            std::fs::read(&recovery_path).unwrap(),
            b"owned published object"
        );
        assert!(!displaced_path.exists());
        drop(owned_handle);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn committed_copy_revert_refuses_an_external_replacement() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-replacement-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("payload.txt");
        let destination = root.join("destination");
        let target = destination.join("payload.txt");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        let transaction =
            StagedCopyTransaction::create(722, std::slice::from_ref(&source), &destination)
                .unwrap();
        std::fs::write(&transaction.staged_paths()[0], b"published").unwrap();
        transaction.commit().unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, b"external replacement").unwrap();

        let error = transaction.revert_committed().unwrap_err().to_string();

        assert!(error.contains("身份") || error.contains("identity"));
        assert_eq!(std::fs::read(&target).unwrap(), b"external replacement");
        assert!(
            transaction.stage_root().exists(),
            "an uncertain rollback must retain its private recovery stage"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn same_volume_drag_moves_a_file_and_keeps_an_existing_target() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-drag-move-{}", std::process::id()));
        let source = root.join("source.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"new").unwrap();
        let target = destination.join("source.txt");
        let operation = ShellFileOperation {
            cmd: FastCopyCmd::Move,
            sources: vec![source.clone()],
            dest: destination,
            target_name: None,
        };
        std::fs::write(&target, b"existing").unwrap();
        let guarded = source_guard::SourceSnapshot::capture(&operation.sources, || false)
            .selected(std::slice::from_ref(&operation))
            .unwrap();
        assert!(try_same_volume_move(&operation, &ShellCancellation::Never, &guarded).is_none());
        assert_eq!(std::fs::read(&source).unwrap(), b"new");
        assert_eq!(std::fs::read(&target).unwrap(), b"existing");

        std::fs::remove_file(&target).unwrap();
        let Some(DirectMoveAttempt::Finished(batch)) =
            try_same_volume_move(&operation, &ShellCancellation::Never, &guarded)
        else {
            panic!("same-volume move did not complete directly");
        };
        assert!(batch.is_complete_success(), "{batch:#?}");
        assert!(!source.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn volume_resource_key_groups_regular_and_extended_windows_paths() {
        assert_eq!(
            volume_resource_key(Path::new(r"G:\source")),
            volume_resource_key(Path::new(r"\\?\g:\target")),
        );
        let normal_share = volume_resource_key(Path::new(r"\\Server\Share\source"));
        let extended_share = volume_resource_key(Path::new(r"\\?\UNC\server\share\target"));
        let other_share = volume_resource_key(Path::new(r"\\?\UNC\server\other\target"));
        assert_eq!(normal_share.as_deref(), Some(r"\\server\share"));
        assert_eq!(normal_share, extended_share);
        assert_ne!(extended_share, other_share);
    }

    #[test]
    fn adaptive_scheduler_serializes_transfers_that_share_a_volume() {
        let scheduler = AdaptiveTransferScheduler::default();
        let tasks = TaskRegistry::default();
        let first_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\one")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let second_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\two")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let first = scheduler
            .acquire(
                &[PathBuf::from(r"G:\one")],
                Path::new(r"C:\target"),
                3,
                &tasks,
                first_id,
            )
            .unwrap();
        let waiter = scheduler.clone();
        let waiter_tasks = tasks.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let permit = waiter.acquire(
                &[PathBuf::from(r"G:\two")],
                Path::new(r"D:\target"),
                3,
                &waiter_tasks,
                second_id,
            );
            ready_tx.send(permit.is_some()).unwrap();
            permit
        });
        assert!(ready_rx.recv_timeout(Duration::from_millis(60)).is_err());
        drop(first);
        assert!(ready_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        drop(thread.join().unwrap());
    }

    #[test]
    fn adaptive_scheduler_runs_disjoint_volume_pairs_in_parallel() {
        let scheduler = AdaptiveTransferScheduler::default();
        let tasks = TaskRegistry::default();
        let first_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\one")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let second_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"H:\two")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let first = scheduler
            .acquire(
                &[PathBuf::from(r"G:\one")],
                Path::new(r"C:\target"),
                2,
                &tasks,
                first_id,
            )
            .unwrap();
        let second = scheduler
            .acquire(
                &[PathBuf::from(r"H:\two")],
                Path::new(r"D:\target"),
                2,
                &tasks,
                second_id,
            )
            .unwrap();
        drop((first, second));
    }

    #[test]
    fn private_cleanup_never_sweeps_foreign_children_or_replaced_content() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-foreign-child-{}", std::process::id()
        ));
        let source = root.join("from/game");
        let dest = root.join("to");
        std::fs::create_dir_all(source.join("data")).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(source.join("data/asset"), b"abcdefgh").unwrap();
        let stage = StagedCopyTransaction::create(186, &[source], &dest).unwrap();
        let data = stage.staged_paths()[0].join("data");
        std::fs::create_dir_all(&data).unwrap();
        let partial = data.join("asset");
        let extra = data.join("other");
        std::fs::write(&partial, b"abcd").unwrap();
        std::fs::write(&extra, b"unrelated").unwrap();
        assert!(stage.rollback().is_err());
        assert_eq!(std::fs::read(&extra).unwrap(), b"unrelated");
        assert_eq!(std::fs::read(&partial).unwrap(), b"abcd");
        std::fs::remove_file(extra).unwrap();
        std::fs::write(&partial, b"replaced").unwrap();
        assert!(stage.rollback().is_err());
        assert_eq!(std::fs::read(&partial).unwrap(), b"replaced");
        std::fs::write(&partial, b"abcd").unwrap();
        stage.rollback().unwrap();
        assert!(!stage.stage_root().exists());
        drop(stage);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelling_a_staged_copy_removes_only_the_private_stage() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-staged-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("keep.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"source-stays").unwrap();
        let transaction =
            StagedCopyTransaction::create(73, std::slice::from_ref(&source), &destination).unwrap();
        std::fs::write(&transaction.staged_paths()[0], b"source-").unwrap();

        transaction.rollback().unwrap();
        assert_eq!(std::fs::read(source).unwrap(), b"source-stays");
        assert!(!destination.join("keep.txt").exists());
        assert!(!transaction.stage_root().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancellation_does_not_touch_files_when_rollback_record_is_unavailable() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-rollback-write-denied-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("source.txt");
        std::fs::write(&source, b"original").unwrap();
        let journal_path = root.join("operations.jsonl");
        let journal = OperationJournal::open(&journal_path).unwrap();
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &root,
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let record = journal
            .begin(
                task_id,
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &root,
            )
            .unwrap();
        tasks.cancel(task_id).unwrap();
        let touched = std::sync::atomic::AtomicBool::new(false);
        finish_cancelled_rollback(
            &journal,
            &tasks,
            task_id,
            Some(record.id + 1),
            || {
                touched.store(true, Ordering::SeqCst);
                Ok(())
            },
            "must not run",
        );
        assert!(!touched.load(Ordering::SeqCst));
        assert_eq!(
            tasks.latest().unwrap().status,
            crate::tasks::CopyTaskStatus::Failed
        );
        assert_eq!(std::fs::read(source).unwrap(), b"original");
        drop(journal);
        let reopened = OperationJournal::open(&journal_path).unwrap();
        assert_eq!(
            reopened.get(record.id).unwrap().state,
            JournalState::NeedsAttention
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_persists_rollback_intent_before_touching_files() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-rollback-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("payload.bin");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"payload").unwrap();

        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin(
                task_id,
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &destination,
            )
            .unwrap();
        tasks.attach_journal_record(task_id, record.id).unwrap();
        tasks.cancel(task_id).unwrap();

        let observed = std::sync::atomic::AtomicBool::new(false);
        finish_cancelled_rollback(
            &journal,
            &tasks,
            task_id,
            Some(record.id),
            || {
                assert_eq!(
                    journal.get(record.id).unwrap().state,
                    JournalState::RollingBack
                );
                observed.store(true, Ordering::SeqCst);
                Ok(())
            },
            "test rollback",
        );

        assert!(observed.load(Ordering::SeqCst));
        assert_eq!(
            journal.get(record.id).unwrap().state,
            JournalState::RolledBack
        );
        assert_eq!(
            tasks.latest().unwrap().status,
            crate::tasks::CopyTaskStatus::Cancelled
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_completion_boundary_reports_when_cancellation_won() {
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.mark_running(task_id).unwrap();
        tasks.mark_verifying(task_id).unwrap();
        tasks.cancel(task_id).unwrap();

        assert!(!commit_transfer_completion(&tasks, task_id, Some(5)));
        assert_eq!(
            tasks.latest().unwrap().status,
            crate::tasks::CopyTaskStatus::RollingBack
        );
    }

    #[test]
    fn a_missing_durable_record_rejects_completion() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-completion-record-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let tasks = TaskRegistry::default();
        let task_id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[root.join("source.bin")],
            &root,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.mark_running(task_id).unwrap();
        tasks.mark_verifying(task_id).unwrap();
        assert!(transition_completed_journal(&journal, &tasks, task_id, None, false, &[])
            .unwrap()
            .is_none());
        assert!(transition_completed_journal(&journal, &tasks, task_id, Some(1), false, &[])
            .is_err());
        assert_eq!(
            tasks.latest().unwrap().status,
            crate::tasks::CopyTaskStatus::Verifying
        );
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn elevation_retry_result(code: u32, created: bool) -> ShellItemResult {
        ShellItemResult::for_test(
            ShellItemKind::Copy,
            PathBuf::from(r"G:\source.txt"),
            HRESULT(code as i32),
            created.then(|| PathBuf::from(r"C:\source.txt")),
            created.then(|| test_file_identity(3)),
        )
    }

    #[test]
    fn shell_callbacks_are_correlated_by_kind_path_and_duplicate_order() {
        let source = PathBuf::from(r"G:\source.txt");
        let mut index = ShellResultIndex::new(&[
            (ShellItemKind::Move, source.clone()),
            (ShellItemKind::Copy, source.clone()),
            (ShellItemKind::Copy, source),
        ]);
        let mut result = elevation_retry_result(0, true);
        assert_eq!(index.take(&result), Some(1));
        result.kind = ShellItemKind::Move;
        assert_eq!(index.take(&result), Some(0));
        assert_eq!(index.take(&result), None);
        result.kind = ShellItemKind::Copy;
        assert_eq!(index.take(&result), Some(2));
        assert_eq!(index.take(&result), None);
    }

    #[test]
    fn elevation_callbacks_are_attempts_not_three_files() {
        let mut state = ShellProgressState::default();
        for code in [0x80270002, 0x80270002, 0] {
            record_shell_result(&mut state, elevation_retry_result(code, code == 0), true);
        }
        let batch = ShellBatchResult::for_test(1, state.items, false);
        assert!(batch.is_complete_success(), "{batch:#?}");
        let operations = copy_operation(PathBuf::from(r"G:\source.txt"), PathBuf::from(r"C:\"));
        let targets = ordered_resolved_targets(&operations, &batch).unwrap();
        assert_eq!(targets[0].path, PathBuf::from(r"C:\source.txt"));
        assert_eq!(targets[0].identity, test_file_identity(3));
        let rollback = cancellation_rollback_from_results(5, &operations, &batch);
        assert_eq!(rollback.actions.len(), 1);
        assert!(rollback.uncertainties.is_empty());
    }

    #[test]
    fn elevation_denial_remains_failure_not_success() {
        let mut state = ShellProgressState::default();
        for code in [0x80270002, 0x80270002, 0x800704c7] {
            record_shell_result(&mut state, elevation_retry_result(code, false), true);
        }
        let batch = ShellBatchResult::for_test(1, state.items, true);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.disposition(), ShellBatchDisposition::Failed);
    }

    #[test]
    fn elevation_retry_coalescing_never_hides_ambiguous_or_created_results() {
        for unique in [false, true] {
            let mut state = ShellProgressState::default();
            record_shell_result(&mut state, elevation_retry_result(0, true), unique);
            record_shell_result(&mut state, elevation_retry_result(0, true), unique);
            assert_eq!(
                state.items.len(),
                2,
                "two successes must not be silently deduplicated"
            );
        }
        let mut state = ShellProgressState::default();
        record_shell_result(&mut state, elevation_retry_result(0x80270002, false), false);
        record_shell_result(&mut state, elevation_retry_result(0, true), false);
        assert_eq!(
            state.items.len(),
            2,
            "a source queued twice cannot be safely collapsed"
        );
        let mut state = ShellProgressState::default();
        record_shell_result(&mut state, elevation_retry_result(0x80070005, false), true);
        record_shell_result(&mut state, elevation_retry_result(0, true), true);
        assert_eq!(
            state.items.len(),
            2,
            "unclassified failures must not be hidden"
        );
    }

    #[test]
    #[ignore = "writes a unique C-root fixture and may require user UAC consent"]
    fn managed_elevated_c_root_copy_correlates_terminal_callback() {
        let name = format!(
            "__FluentCopyManagedUacProbe-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&name);
        std::fs::create_dir(&root).unwrap();
        let source = root.join(&name);
        let destination = PathBuf::from(r"C:\");
        let target = destination.join(&name);
        assert!(!target.exists());
        let payload = b"FluentCopy isolated managed-elevation callback regression";
        std::fs::write(&source, payload).unwrap();
        let operations = copy_operation(source.clone(), destination);
        let batch = run_windows_semantic_operations_with_cancellation(
            &operations,
            false,
            true,
            ShellCancellation::Never,
        )
        .unwrap();
        eprintln!("managed elevation callback evidence: {batch:#?}");
        assert!(batch.is_complete_success(), "{}", batch.detail());
        assert_eq!(
            ordered_resolved_targets(&operations, &batch).unwrap()[0].path,
            target
        );
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert_eq!(std::fs::read(&source).unwrap(), payload);
        // A medium-integrity process can read this C-root result but cannot
        // necessarily delete it. Return only our unique fixture through the
        // same managed elevation path instead of weakening the root ACL.
        let returned = root.join("returned");
        std::fs::create_dir(&returned).unwrap();
        let cleanup = run_windows_semantic_operations_with_cancellation(
            &move_operation(target.clone(), returned.clone()),
            false,
            true,
            ShellCancellation::Never,
        )
        .unwrap();
        assert!(cleanup.is_complete_success(), "{cleanup:#?}");
        assert!(!target.exists());
        assert_eq!(std::fs::read(returned.join(&name)).unwrap(), payload);
        std::fs::remove_file(returned.join(&name)).unwrap();
        std::fs::remove_dir(returned).unwrap();
        std::fs::remove_file(source).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn managed_shell_copy_preserves_existing_collision_target() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-semantic-copy-{}", std::process::id()));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"new-content").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing-content").unwrap();

        let operations = copy_operation(source, destination.clone());
        let batch = run_windows_semantic_operations(&operations, false).unwrap();
        assert!(batch.is_complete_success(), "{}", batch.detail());
        let resolved = ordered_resolved_targets(&operations, &batch).unwrap();
        assert_ne!(resolved[0].path, destination.join("same.txt"));

        let contents = std::fs::read_dir(&destination)
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|value| value == b"existing-content"));
        assert!(contents.iter().any(|value| value == b"new-content"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_replace_overwrites_without_opening_or_renaming_through_explorer() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-semantic-replace-{}-{}",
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
        let source = source_dir.join("same.txt");
        let target = destination.join("same.txt");
        std::fs::write(&source, b"new-content").unwrap();
        std::fs::write(&target, b"existing-content").unwrap();

        let operations = copy_operation(source, destination.clone());
        let batch = run_windows_semantic_operations(&operations, true).unwrap();

        assert!(batch.is_complete_success(), "{}", batch.detail());
        assert_eq!(
            ordered_resolved_targets(&operations, &batch).unwrap()[0].path,
            target
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new-content");
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_shell_move_preserves_collision_and_removes_source() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-semantic-move-{}", std::process::id()));
        let source_dir = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_dir.join("same.txt");
        std::fs::write(&source, b"moved-content").unwrap();
        std::fs::write(destination.join("same.txt"), b"existing-content").unwrap();

        let operations = move_operation(source.clone(), destination.clone());
        let batch = run_windows_semantic_operations(&operations, false).unwrap();
        assert!(batch.is_complete_success(), "{}", batch.detail());
        let resolved = ordered_resolved_targets(&operations, &batch).unwrap();
        assert_ne!(resolved[0].path, destination.join("same.txt"));

        assert!(!source.exists());
        let contents = std::fs::read_dir(&destination)
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|value| value == b"existing-content"));
        assert!(contents.iter().any(|value| value == b"moved-content"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_offer_is_rejected_before_execution_when_disabled() {
        let config = Arc::new(RwLock::new(Config {
            app_enabled: false,
            ..Config::default()
        }));
        let operations = copy_operation(
            PathBuf::from(r"C:\source\item.txt"),
            PathBuf::from(r"D:\destination"),
        );
        assert!(matches!(
            prepare_shell_offer(&operations, &config),
            IpcResponse::ShellFileOperationResult { handled: false, .. }
        ));
    }

    #[test]
    fn shell_offer_only_acknowledges_valid_uniform_batches() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-offer-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("item.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"offer validation").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(
                PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32\\cmd.exe"),
            ),
            ..Config::default()
        }));
        let operations = copy_operation(source, destination);
        let response = prepare_shell_offer(&operations, &config);
        assert!(
            matches!(
                response,
                IpcResponse::ShellFileOperationResult { handled: true, .. }
            ),
            "unexpected preparation response: {response:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_offer_never_launches_the_engine_on_explorer_hot_path() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-offer-no-launch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source").join("unique.txt");
        let destination = root.join("destination");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(&source, b"hot path preparation").unwrap();
        let invalid_executable = root.join("not-a-process.exe");
        std::fs::write(&invalid_executable, b"not a PE image").unwrap();
        let config = Arc::new(RwLock::new(Config {
            fastcopy_exe: Some(invalid_executable),
            ..Config::default()
        }));
        let operations = copy_operation(source, destination);

        // The offer only validates eligibility. Process creation is deliberately deferred
        // until the commit has left Explorer's fail-fast call path.
        assert!(matches!(
            prepare_shell_offer(&operations, &config),
            IpcResponse::ShellFileOperationResult {
                handled: true,
                error: None
            }
        ));

        std::fs::remove_dir_all(root).unwrap();
    }
}
