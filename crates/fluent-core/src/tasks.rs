//! 独立于 Explorer 生命周期的复制任务状态。

#![cfg(windows)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessIoCounters, OpenProcess, TerminateProcess, WaitForSingleObject,
    IO_COUNTERS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

use crate::error::{Error, Result};
use crate::fastcopy::FastCopyCmd;
use crate::journal::{ExecutionEngine, ExecutionInfo, HistoryDirection, TransferTiming};
use crate::timing::TransferClock;

const MAX_TASK_HISTORY: usize = 30;
mod stats;
pub use stats::{Coverage, FileProfile};

fn directory_source_kind(source_count: usize) -> CopyTaskSourceKind {
    if source_count == 1 {
        CopyTaskSourceKind::Folder
    } else {
        CopyTaskSourceKind::Items
    }
}

fn live_progress_percent(transferred_bytes: u64, total_bytes: u64) -> Option<f32> {
    if total_bytes == 0 {
        return None;
    }
    Some(((transferred_bytes as f64 / total_bytes as f64) * 100.0).min(99.0) as f32)
}

fn process_write_bytes(handle: HANDLE) -> Option<u64> {
    let mut counters = IO_COUNTERS::default();
    let result = unsafe { GetProcessIoCounters(handle, &mut counters) };
    result.ok().map(|_| counters.WriteTransferCount)
}

struct TrackedProcess(HANDLE);

struct TaskExecution {
    engine: CopyTaskEngine,
    process_id: Option<u32>,
    tracked_process: Option<TrackedProcess>,
    detail_mode: TaskDetailMode,
}

#[derive(Debug, Clone)]
struct DeferredSourceStats {
    sources: Vec<PathBuf>,
    truncated: bool,
    detail_mode: TaskDetailMode,
}

// A process HANDLE refers to the original kernel process object even after its PID is reused.
// Access is synchronized by TaskRegistry's Mutex and Windows permits HANDLE use across threads.
unsafe impl Send for TrackedProcess {}

impl TrackedProcess {
    fn open(process_id: u32) -> Option<Self> {
        unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                false,
                process_id,
            )
        }
        .ok()
        .map(Self)
    }

    fn duplicate(handle: HANDLE) -> Option<Self> {
        let current = unsafe { GetCurrentProcess() };
        let mut duplicate = HANDLE::default();
        unsafe {
            DuplicateHandle(
                current,
                handle,
                current,
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .ok()
        .map(|_| Self(duplicate))
    }
}

impl Drop for TrackedProcess {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyTaskStatus {
    Preparing,
    Running,
    Verifying,
    RollingBack,
    Completed,
    Failed,
    Cancelled,
}

impl CopyTaskStatus {
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Running | Self::Verifying | Self::RollingBack
        )
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyTaskEngine {
    FastCopy,
    WindowsSemantic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyTaskSourceKind {
    Files,
    Folder,
    Items,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDetailMode {
    Immediate,
    Exact,
}

impl TaskDetailMode {
    pub fn from_exact_progress(enabled: bool) -> Self {
        if enabled {
            Self::Exact
        } else {
            Self::Immediate
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyPreference {
    #[default]
    Auto,
    FastCopy,
    WindowsSemantic,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CopyRouting {
    pub session: CopyPreference,
    pub next: Option<CopyPreference>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingScope {
    Session,
    Next,
}

#[derive(Debug, Clone, Serialize)]
pub struct CopyTask {
    pub id: u64,
    pub command: FastCopyCmd,
    pub title: String,
    pub destination: String,
    pub source_count: usize,
    pub skipped_count: usize,
    #[serde(skip)]
    pub skipped_acknowledged: bool,
    pub source_preview: Vec<String>,
    pub source_kind: Option<CopyTaskSourceKind>,
    pub file_count: u64,
    pub total_bytes: u64,
    pub total_bytes_known: bool,
    pub transferred_bytes: u64,
    pub speed_bytes_per_second: u64,
    pub progress_percent: Option<f32>,
    pub current_item: Option<String>,
    pub engine: CopyTaskEngine,
    pub execution: Option<ExecutionInfo>,
    /// Present only between successful eligibility checks and the write barrier.
    pub copy_choice: Option<CopyPreference>,
    pub replacement_risk: bool,
    pub process_id: Option<u32>,
    pub same_volume_move: bool,
    pub status: CopyTaskStatus,
    pub journal_record_id: Option<u64>,
    pub can_undo: bool,
    pub history_direction: Option<HistoryDirection>,
    pub undo_reason: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub timing: Option<TransferTiming>,
    #[serde(skip)]
    clock: TransferClock,
    pub status_detail: Option<String>,
    pub error: Option<String>,
    #[serde(skip)]
    cancel_requested: bool,
    history_action: bool,
    #[serde(skip)]
    deferred_source_stats: Option<DeferredSourceStats>,
    pub completion_bytes_explicit: bool,
    pub completed_target_stats: bool,
    pub verified_totals: bool,
    pub file_profile: Option<FileProfile>,
    #[serde(skip)]
    target_scan_requested: bool,
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    pub(crate) scheduler: crate::service::AdaptiveTransferScheduler,
    copy_routing: Arc<Mutex<CopyRouting>>,
    tasks: Arc<RwLock<VecDeque<CopyTask>>>,
    // Both admission and reservation are serialized by the task list lock.
    update_reserved: Arc<AtomicBool>,
    starting: Arc<AtomicU64>,
    next_id: Arc<AtomicU64>,
    process_handles: Arc<Mutex<HashMap<u64, TrackedProcess>>>,
    unconfirmed_ownership: Arc<Mutex<HashSet<u64>>>,
    changes: Arc<(Mutex<u64>, Condvar)>,
}

/// Keep this guard alive until work finishes or an active task owns it.
#[must_use = "Keep the admission guard alive for the duration of the operation"]
pub struct TaskAdmission(Arc<AtomicU64>);

impl Drop for TaskAdmission {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl TaskRegistry {
    /// Exclude new work before the updater is launched. Hidden Explorer offers
    /// are deliberately included, unlike active_count() used by presentation.
    pub fn try_reserve_update(&self) -> Result<()> {
        let busy = || Error::ProcessError("有传输或历史操作正在准备或执行，请稍后重试更新".into());
        let pending = self.unconfirmed_ownership.try_lock().map_err(|_| busy())?;
        let tasks = self.tasks.try_write().map_err(|_| busy())?;
        if !pending.is_empty()
            || self.starting.load(Ordering::Acquire) != 0
            || tasks.iter().any(|task| task.status.is_active())
        {
            return Err(busy());
        }
        if self.update_reserved.swap(true, Ordering::AcqRel) {
            return Err(Error::ProcessError("更新正在准备中，请勿重复启动".into()));
        }
        Ok(())
    }

    pub fn release_update(&self) {
        self.update_reserved.store(false, Ordering::Release);
    }

    // History changes its journal and the legacy clipboard broker acknowledges
    // a paste before a card exists. Bridge that gap without holding a lock over I/O.
    pub fn try_admit_work(&self) -> Result<TaskAdmission> {
        let _tasks = self
            .tasks
            .read()
            .map_err(|_| Error::ProcessError("任务列表不可用".into()))?;
        self.check_admission()?;
        self.starting.fetch_add(1, Ordering::AcqRel);
        Ok(TaskAdmission(self.starting.clone()))
    }

    fn check_admission(&self) -> Result<()> {
        if self.update_reserved.load(Ordering::Acquire) {
            return Err(Error::ProcessError(
                "正在更新 FluentCopy，暂不接收新任务".into(),
            ));
        }
        Ok(())
    }

    pub fn start_with_process_handle(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        process_id: u32,
        process_handle: HANDLE,
        detail_mode: TaskDetailMode,
    ) -> u64 {
        self.start_with_engine_status(
            command,
            sources,
            destination,
            TaskExecution {
                engine: CopyTaskEngine::FastCopy,
                process_id: Some(process_id),
                tracked_process: TrackedProcess::duplicate(process_handle),
                detail_mode,
            },
            CopyTaskStatus::Running,
        )
    }

    pub fn start(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        process_id: u32,
    ) -> u64 {
        self.start_with_engine_status(
            command,
            sources,
            destination,
            TaskExecution {
                engine: CopyTaskEngine::FastCopy,
                process_id: Some(process_id),
                tracked_process: None,
                detail_mode: TaskDetailMode::Immediate,
            },
            CopyTaskStatus::Running,
        )
    }

    pub fn start_with_details(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        process_id: u32,
        detail_mode: TaskDetailMode,
    ) -> u64 {
        self.start_with_engine_status(
            command,
            sources,
            destination,
            TaskExecution {
                engine: CopyTaskEngine::FastCopy,
                process_id: Some(process_id),
                tracked_process: None,
                detail_mode,
            },
            CopyTaskStatus::Running,
        )
    }

    pub fn start_managed_shell(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
    ) -> u64 {
        self.start_with_engine_status(
            command,
            sources,
            destination,
            TaskExecution {
                engine: CopyTaskEngine::WindowsSemantic,
                process_id: None,
                tracked_process: None,
                detail_mode: TaskDetailMode::Immediate,
            },
            CopyTaskStatus::Running,
        )
    }

    pub fn prepare_shell_task(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        engine: CopyTaskEngine,
        detail_mode: TaskDetailMode,
    ) -> u64 {
        self.start_with_engine_status(
            command,
            sources,
            destination,
            TaskExecution {
                engine,
                process_id: None,
                tracked_process: None,
                detail_mode,
            },
            CopyTaskStatus::Preparing,
        )
    }

    /// Registers crash-recovery ownership without publishing a user-visible task yet.
    /// The service calls `confirm_ownership` only after its receipt can be written back to
    /// Explorer; a failed handshake can therefore fall back without flashing a fake window.
    pub fn prepare_shell_task_pending_ownership(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        engine: CopyTaskEngine,
        detail_mode: TaskDetailMode,
    ) -> Result<u64> {
        self.start_with_engine_status_impl(
            command,
            sources,
            destination,
            TaskExecution {
                engine,
                process_id: None,
                tracked_process: None,
                detail_mode,
            },
            CopyTaskStatus::Preparing,
            false,
        )
    }

    pub fn confirm_ownership(&self, id: u64) -> Result<()> {
        let mut pending = self
            .unconfirmed_ownership
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !pending.remove(&id) {
            return Err(Error::ProcessError(format!(
                "copy task {id} does not have pending Explorer ownership"
            )));
        }
        let mut tasks = match self.tasks.write() {
            Ok(tasks) => tasks,
            Err(error) => {
                pending.insert(id);
                return Err(Error::ProcessError(format!("lock task registry: {error}")));
            }
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            pending.insert(id);
            return Err(Error::ProcessError(format!("copy task {id} was not found")));
        };
        let deferred_stats = task.deferred_source_stats.take();
        drop(tasks);
        drop(pending);
        self.notify_change();
        if let Some(deferred_stats) = deferred_stats {
            self.collect_deferred_source_stats(id, deferred_stats);
        }
        Ok(())
    }

    pub fn discard_unconfirmed(&self, id: u64) -> Result<()> {
        if !self
            .unconfirmed_ownership
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id)
        {
            return Err(Error::ProcessError(format!(
                "copy task {id} does not have pending Explorer ownership"
            )));
        }
        self.tasks
            .write()
            .map_err(|error| Error::ProcessError(format!("lock task registry: {error}")))?
            .retain(|task| task.id != id);
        self.process_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
        self.notify_change();
        Ok(())
    }

    fn start_with_engine_status(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        execution: TaskExecution,
        initial_status: CopyTaskStatus,
    ) -> u64 {
        self.start_with_engine_status_impl(
            command,
            sources,
            destination,
            execution,
            initial_status,
            true,
        )
        // Existing public numeric IDs start at one. No task exists for zero.
        .unwrap_or(0)
    }

    fn start_with_engine_status_impl(
        &self,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
        execution: TaskExecution,
        initial_status: CopyTaskStatus,
        publish_change: bool,
    ) -> Result<u64> {
        let mut deferred = Some(DeferredSourceStats::capture(sources, execution.detail_mode));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let title = task_title(command, sources);
        let source_preview = sources
            .iter()
            .take(3)
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let task = CopyTask {
            id,
            command,
            title,
            destination: destination.to_string_lossy().into_owned(),
            source_count: sources.len(),
            skipped_count: 0,
            skipped_acknowledged: false,
            source_preview,
            source_kind: None,
            file_count: 0,
            total_bytes: 0,
            total_bytes_known: false,
            transferred_bytes: 0,
            speed_bytes_per_second: 0,
            progress_percent: None,
            current_item: None,
            engine: execution.engine,
            copy_choice: None,
            replacement_risk: false,
            execution: (initial_status == CopyTaskStatus::Running).then(|| {
                match execution.engine {
                    CopyTaskEngine::FastCopy => {
                        ExecutionInfo::selected(ExecutionEngine::FastCopy, "已启动 FastCopy 进程")
                    }
                    CopyTaskEngine::WindowsSemantic => ExecutionInfo::selected(
                        ExecutionEngine::WindowsSemantic,
                        "由 Windows 文件操作接口执行",
                    ),
                }
            }),
            process_id: execution.process_id,
            same_volume_move: false,
            status: initial_status,
            journal_record_id: None,
            can_undo: false,
            history_direction: None,
            undo_reason: Some("等待传输完成并核验撤销记录".to_string()),
            started_at_ms: now_ms(),
            finished_at_ms: None,
            timing: None,
            clock: TransferClock::new(),
            status_detail: (initial_status == CopyTaskStatus::Preparing)
                .then(|| "已接管操作，正在启动传输引擎".to_string()),
            error: None,
            cancel_requested: false,
            history_action: false,
            deferred_source_stats: if publish_change {
                None
            } else {
                deferred.take()
            },
            target_scan_requested: false,
            verified_totals: false,
            file_profile: None,
            completion_bytes_explicit: false,
            completed_target_stats: false,
        };
        let tracked_process = execution
            .tracked_process
            .or_else(|| execution.process_id.and_then(TrackedProcess::open));
        {
            // Match confirm_ownership's lock order and publish both entries
            // together. Never send a capability for a failed registration.
            let mut pending = if publish_change {
                None
            } else {
                Some(
                    self.unconfirmed_ownership
                        .lock()
                        .map_err(|_| Error::ProcessError("任务所有权状态不可用".into()))?,
                )
            };
            let mut tasks = self
                .tasks
                .write()
                .map_err(|_| Error::ProcessError("任务列表不可用".into()))?;
            self.check_admission()?;
            if let Some(set) = pending.as_mut() {
                set.insert(id);
            }
            tasks.push_front(task);
            trim_finished_history(&mut tasks);
        }
        if let Some(process) = tracked_process {
            self.process_handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id, process);
        }
        if publish_change {
            self.notify_change();
        }
        if let Some(source) = deferred {
            self.collect_deferred_source_stats(id, source);
        }
        Ok(id)
    }

    pub(crate) fn record_queue_wait(&self, id: u64, wait: Duration) {
        if let Ok(mut tasks) = self.tasks.write() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                task.clock.queued_for(wait);
            }
        }
    }

    pub(crate) fn record_engine_start(&self, id: u64) {
        if let Ok(mut tasks) = self.tasks.write() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                task.clock.engine_start();
            }
        }
    }

    pub(crate) fn execution_clock(&self, id: u64) -> Option<TransferClock> {
        self.tasks
            .read()
            .ok()?
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.clock)
    }

    pub fn copy_routing(&self) -> CopyRouting {
        *self
            .copy_routing
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_copy_routing(
        &self,
        scope: RoutingScope,
        preference: Option<CopyPreference>,
    ) -> Result<CopyRouting> {
        let mut routing = self
            .copy_routing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match scope {
            RoutingScope::Session => {
                routing.session =
                    preference.ok_or_else(|| Error::Other("请选择本次会话的复制方式".into()))?;
            }
            RoutingScope::Next => routing.next = preference,
        }
        Ok(*routing)
    }

    pub(crate) fn flag_replacement_risk(&self, id: u64) {
        let mut tasks = self
            .tasks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status != CopyTaskStatus::Preparing {
            return;
        }
        task.replacement_risk = true;
        task.file_count = 0;
        task.total_bytes = 0;
        task.total_bytes_known = false;
        task.can_undo = false;
        task.undo_reason = Some("替换或合并没有原件备份，停止后需核对两边的文件".to_string());
        drop(tasks);
        self.notify_change();
    }

    pub(crate) fn queue_copy_choice(&self, id: u64) {
        let mut tasks = self
            .tasks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.command != FastCopyCmd::Copy
            || task.status != CopyTaskStatus::Preparing
            || task.history_action
            || task.replacement_risk
            || task.copy_choice.is_some()
        {
            return;
        }
        // Consume a one-shot choice only for an owned, selectable copy. The
        // task lock serializes this with cancellation and per-task overrides.
        let mut routing = self
            .copy_routing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        task.copy_choice = Some(routing.next.take().unwrap_or(routing.session));
        drop(routing);
        drop(tasks);
        self.notify_change();
    }

    pub fn set_task_copy_choice(&self, id: u64, preference: CopyPreference) -> Result<()> {
        let mut tasks = self
            .tasks
            .write()
            .map_err(|error| Error::Other(error.to_string()))?;
        let task = tasks
            .iter_mut()
            .find(|task| task.id == id)
            .ok_or_else(|| Error::Other("该任务已从队列移除".into()))?;
        if task.status != CopyTaskStatus::Preparing || task.copy_choice.is_none() {
            return Err(Error::Other(
                "任务已锁定执行方式或不支持切换，请刷新队列".into(),
            ));
        }
        task.copy_choice = Some(preference);
        drop(tasks);
        self.notify_change();
        Ok(())
    }

    pub(crate) fn lock_copy_choice(&self, id: u64) -> Option<CopyPreference> {
        let mut tasks = self
            .tasks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let task = tasks.iter_mut().find(|task| task.id == id)?;
        let choice = task.copy_choice.take()?;
        drop(tasks);
        self.notify_change();
        Some(choice)
    }

    pub(crate) fn note_execution(&self, id: u64, execution: ExecutionInfo) {
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status.is_terminal() || task.execution.as_ref() == Some(&execution) {
            return;
        }
        task.execution = Some(execution);
        drop(tasks);
        self.notify_change();
    }

    pub(crate) fn record_skipped_items(&self, id: u64, count: usize) {
        if count == 0 {
            return;
        }
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status != CopyTaskStatus::Preparing || task.skipped_count == count {
            return;
        }
        task.skipped_count = count;
        task.file_profile = None;
        // The source scan covers the original selection. After resolving
        // conflicts only the verified outputs can supply accurate totals.
        task.total_bytes = 0;
        task.file_count = 0;
        task.total_bytes_known = count == task.source_count;
        drop(tasks);
        self.notify_change();
    }

    pub fn mark_running(&self, id: u64) -> Result<()> {
        self.transition(
            id,
            &[CopyTaskStatus::Preparing],
            CopyTaskStatus::Running,
            Some("正在传输".to_string()),
        )
    }

    pub fn attach_journal_record(&self, id: u64, record_id: u64) -> Result<()> {
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if !task.status.is_active() {
                return Err(Error::ProcessError(format!(
                    "finished task {id} cannot attach a new undo journal record"
                )));
            }
            task.journal_record_id = Some(record_id);
            task.undo_reason = Some("撤销记录已建立，完成核验后即可使用".to_string());
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    pub fn label_history_task(&self, id: u64, direction: HistoryDirection) -> Result<()> {
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            let prefix = match direction {
                HistoryDirection::Undo => "撤销",
                HistoryDirection::Restore => "恢复传输",
            };
            task.title = format!("{prefix}：{}", task.title);
            task.history_action = true;
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    pub fn set_undo_availability(
        &self,
        id: u64,
        available: bool,
        reason: Option<String>,
    ) -> Result<()> {
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if available
                && (task.status != CopyTaskStatus::Completed || task.journal_record_id.is_none())
            {
                return Err(Error::ProcessError(
                    "undo cannot be enabled before a journaled task completes".to_string(),
                ));
            }
            task.can_undo = available;
            task.history_direction = available.then_some(HistoryDirection::Undo);
            task.undo_reason = reason;
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    /// Updates every in-memory card that points at the same durable record. This keeps an
    /// original task card and later undo/restore task cards in sync after either endpoint
    /// changes, instead of leaving stale one-shot buttons behind.
    pub fn sync_history_action(
        &self,
        record_id: u64,
        direction: Option<HistoryDirection>,
        reason: Option<String>,
    ) -> Result<()> {
        let mut matched = false;
        if let Ok(mut tasks) = self.tasks.write() {
            for task in tasks
                .iter_mut()
                .filter(|task| task.journal_record_id == Some(record_id))
            {
                task.can_undo = direction.is_some();
                task.history_direction = direction;
                task.undo_reason = reason.clone();
                matched = true;
            }
        }
        if !matched {
            return Err(Error::Other(format!(
                "no task is attached to operation journal record {record_id}"
            )));
        }
        self.notify_change();
        Ok(())
    }

    pub fn mark_running_with_engine(
        &self,
        id: u64,
        engine: CopyTaskEngine,
        detail: impl Into<String>,
    ) -> Result<()> {
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if task.status != CopyTaskStatus::Preparing {
                return Err(Error::ProcessError(format!(
                    "task {id} cannot start from {:?}",
                    task.status
                )));
            }
            task.engine = engine;
            task.status = CopyTaskStatus::Running;
            task.status_detail = Some(detail.into());
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    pub fn attach_process_handle(
        &self,
        id: u64,
        process_id: u32,
        process_handle: HANDLE,
    ) -> Result<()> {
        self.attach_process_handle_with_engine(
            id,
            process_id,
            process_handle,
            CopyTaskEngine::FastCopy,
        )
    }

    /// Attach the owned process and publish the engine that will actually execute the task.
    ///
    /// Shell ownership is published before the concrete execution plan is launched, so the
    /// task starts in `Preparing` with a conservative Windows-semantic label. The FastCopy path
    /// must replace that label at the same moment it attaches its process handle; otherwise the
    /// UI and cancellation policy can continue to report Windows while FastCopy is writing.
    pub fn attach_process_handle_with_engine(
        &self,
        id: u64,
        process_id: u32,
        process_handle: HANDLE,
        engine: CopyTaskEngine,
    ) -> Result<()> {
        if self.task_status(id)? != CopyTaskStatus::Preparing {
            return Err(Error::ProcessError(format!(
                "copy task {id} is not waiting for an engine process"
            )));
        }
        let process = TrackedProcess::duplicate(process_handle).ok_or_else(|| {
            Error::ProcessError("duplicate copy engine process handle failed".to_string())
        })?;
        self.process_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, process);

        let result = if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if task.status != CopyTaskStatus::Preparing {
                Err(Error::ProcessError(format!(
                    "copy task {id} left the preparing state before process attachment"
                )))
            } else {
                task.process_id = Some(process_id);
                task.engine = engine;
                task.status = CopyTaskStatus::Running;
                task.status_detail = Some(match engine {
                    CopyTaskEngine::FastCopy => "正在使用 FastCopy 高速数据引擎传输".to_string(),
                    CopyTaskEngine::WindowsSemantic => {
                        "正在使用 FluentCopy 安全文件引擎传输".to_string()
                    }
                });
                Ok(())
            }
        } else {
            Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ))
        };
        if result.is_err() {
            self.process_handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
        } else {
            self.notify_change();
        }
        result
    }

    pub fn mark_verifying(&self, id: u64) -> Result<()> {
        self.transition(
            id,
            &[CopyTaskStatus::Running, CopyTaskStatus::Preparing],
            CopyTaskStatus::Verifying,
            Some("传输已结束，正在核验目标内容".to_string()),
        )
    }

    pub fn mark_rolling_back(&self, id: u64, detail: impl Into<String>) -> Result<()> {
        self.transition(
            id,
            &[
                CopyTaskStatus::Preparing,
                CopyTaskStatus::Running,
                CopyTaskStatus::Verifying,
            ],
            CopyTaskStatus::RollingBack,
            Some(detail.into()),
        )
    }

    pub fn update_active_detail(&self, id: u64, detail: impl Into<String>) -> Result<()> {
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if !task.status.is_active() {
                return Err(Error::ProcessError(format!(
                    "finished task {id} cannot update its active status detail"
                )));
            }
            task.status_detail = Some(detail.into());
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    /// Publishes IFileOperation's lightweight work counters. These counters are available
    /// without recursively scanning the source tree, so managed Windows-semantic operations
    /// can still show a work-based percentage and current path. Work units are not file counts;
    /// only source statistics may populate the task's file count and total bytes.
    pub fn update_windows_semantic_progress(
        &self,
        id: u64,
        work_total: u32,
        work_so_far: u32,
        current_item: Option<&Path>,
    ) -> Result<()> {
        let mut tasks = self
            .tasks
            .write()
            .map_err(|error| Error::ProcessError(format!("lock task registry: {error}")))?;
        let task = tasks
            .iter_mut()
            .find(|task| task.id == id)
            .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
        if task.engine != CopyTaskEngine::WindowsSemantic || task.status != CopyTaskStatus::Running
        {
            return Err(Error::ProcessError(format!(
                "copy task {id} cannot accept Windows semantic progress while {:?}",
                task.status
            )));
        }
        if work_total > 0 {
            let percent = (f64::from(work_so_far.min(work_total)) / f64::from(work_total)) * 100.0;
            task.progress_percent = Some(percent.min(99.0) as f32);
        }
        if let Some(path) = current_item {
            task.current_item = Some(path.to_string_lossy().into_owned());
        }
        drop(tasks);
        self.notify_change();
        Ok(())
    }

    /// Clear the active item on its matching post-operation callback. A missing
    /// expected path clears the item when the next callback has no usable path.
    pub fn clear_windows_semantic_current_item(&self, id: u64, expected: Option<&Path>) {
        let expected = expected.map(Path::to_string_lossy);
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| {
            task.id == id
                && task.engine == CopyTaskEngine::WindowsSemantic
                && task.status == CopyTaskStatus::Running
        }) else {
            return;
        };
        let Some(current) = task.current_item.as_deref() else {
            return;
        };
        if expected.as_deref().is_some_and(|path| path != current) {
            return;
        }
        task.current_item = None;
        drop(tasks);
        self.notify_change();
    }

    pub fn mark_cancelled(&self, id: u64) -> Result<()> {
        if self.finish(id, CopyTaskStatus::Cancelled, None, None) {
            return Ok(());
        }
        let current = self.task_status(id)?;
        Err(Error::ProcessError(format!(
            "task {id} could not record cancellation from {current:?}"
        )))
    }

    fn transition(
        &self,
        id: u64,
        allowed: &[CopyTaskStatus],
        next: CopyTaskStatus,
        detail: Option<String>,
    ) -> Result<()> {
        let mut changed = false;
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if !allowed.contains(&task.status) {
                return Err(Error::ProcessError(format!(
                    "task {id} cannot transition from {:?} to {next:?}",
                    task.status
                )));
            }
            task.status = next;
            if next == CopyTaskStatus::Verifying {
                task.clock.verifying();
            }
            task.status_detail = detail;
            changed = true;
        }
        if changed {
            self.notify_change();
        }
        Ok(())
    }

    fn task_status(&self, id: u64) -> Result<CopyTaskStatus> {
        self.tasks
            .read()
            .ok()
            .and_then(|tasks| {
                tasks
                    .iter()
                    .find(|task| task.id == id)
                    .map(|task| task.status)
            })
            .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))
    }

    pub fn revision(&self) -> u64 {
        *self
            .changes
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn wait_for_change(&self, revision: u64, timeout: Duration) -> u64 {
        let (lock, changed) = self.changes.as_ref();
        let current = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = changed
            .wait_timeout_while(current, timeout, |value| *value <= revision)
            .map(|(value, _)| value)
            .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        *current
    }

    fn notify_change(&self) {
        let (lock, changed) = self.changes.as_ref();
        let mut revision = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *revision = revision.saturating_add(1);
        changed.notify_all();
    }

    pub fn complete(&self, id: u64) {
        self.complete_with_bytes(id, None);
    }

    pub fn complete_with_bytes(&self, id: u64, transferred_bytes: Option<u64>) {
        let _ = self.finish(id, CopyTaskStatus::Completed, None, transferred_bytes);
    }

    /// Commits the terminal Completed state while holding the same task lock used by cancel().
    /// A false result means a cancellation already won and the caller must roll files back.
    pub fn complete_if_not_cancelled(&self, id: u64, transferred_bytes: Option<u64>) -> bool {
        self.finish(id, CopyTaskStatus::Completed, None, transferred_bytes)
    }

    pub(crate) fn mark_same_volume_move(&self, id: u64) {
        if let Ok(mut tasks) = self.tasks.write() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                task.same_volume_move = true;
            }
        }
    }

    pub fn fail(&self, id: u64, error: impl Into<String>) {
        let _ = self.finish(id, CopyTaskStatus::Failed, Some(error.into()), None);
    }

    fn read_visible_tasks<T>(
        &self,
        read: impl FnOnce(&VecDeque<CopyTask>, &HashSet<u64>) -> T,
    ) -> Option<T> {
        let unconfirmed = self
            .unconfirmed_ownership
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.tasks
            .read()
            .ok()
            .map(|tasks| read(&tasks, &unconfirmed))
    }

    pub fn snapshot(&self) -> Vec<CopyTask> {
        let mut snapshot: Vec<CopyTask> = self
            .read_visible_tasks(|tasks, unconfirmed| {
                tasks
                    .iter()
                    .filter(|task| !unconfirmed.contains(&task.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let current_ms = now_ms();
        for task in &mut snapshot {
            self.sample_live_progress(task, current_ms);
        }
        snapshot
    }

    fn sample_live_progress(&self, task: &mut CopyTask, current_ms: u64) {
        if !matches!(
            task.status,
            CopyTaskStatus::Running | CopyTaskStatus::Verifying
        ) {
            return;
        }
        let process_handles = self
            .process_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(process) = process_handles.get(&task.id) else {
            return;
        };
        let Some(transferred_bytes) = process_write_bytes(process.0) else {
            return;
        };
        // The process estimate includes metadata and logs. Keep it beneath known payload size.
        let transferred_bytes = if task.total_bytes_known {
            transferred_bytes.min(task.total_bytes)
        } else {
            transferred_bytes
        };
        task.transferred_bytes = transferred_bytes;
        let elapsed_ms = task
            .clock
            .execution_ms()
            .unwrap_or_else(|| current_ms.saturating_sub(task.started_at_ms))
            .max(1);
        task.speed_bytes_per_second = transferred_bytes
            .saturating_mul(1000)
            .saturating_div(elapsed_ms);
        task.progress_percent = live_progress_percent(transferred_bytes, task.total_bytes);
    }

    pub fn latest(&self) -> Option<CopyTask> {
        let mut task = self.read_latest_visible(Clone::clone)?;
        self.sample_live_progress(&mut task, now_ms());
        Some(task)
    }

    pub fn is_latest_completed(&self, id: u64) -> bool {
        self.read_latest_visible(|task| task.id == id && task.status == CopyTaskStatus::Completed)
            .unwrap_or(false)
    }

    pub fn active_count(&self) -> usize {
        self.read_visible_tasks(|tasks, unconfirmed| {
            tasks
                .iter()
                .filter(|task| task.status.is_active() && !unconfirmed.contains(&task.id))
                .count()
        })
        .unwrap_or_default()
    }

    fn read_latest_visible<T>(&self, read: impl FnOnce(&CopyTask) -> T) -> Option<T> {
        self.read_visible_tasks(|tasks, unconfirmed| {
            Self::select_latest(tasks.iter().filter(|task| !unconfirmed.contains(&task.id)))
                .map(read)
        })
        .flatten()
    }

    /// Select the foreground transfer from a newest-first snapshot. A task
    /// waiting to start must not displace a transfer already in progress.
    pub fn latest_from_snapshot(snapshot: &[CopyTask]) -> Option<&CopyTask> {
        Self::select_latest(snapshot.iter())
    }

    fn select_latest<'a>(
        mut tasks: impl Iterator<Item = &'a CopyTask> + Clone,
    ) -> Option<&'a CopyTask> {
        tasks
            .clone()
            .find(|task| task.status.is_active() && task.status != CopyTaskStatus::Preparing)
            .or_else(|| {
                tasks
                    .clone()
                    .find(|task| task.status == CopyTaskStatus::Preparing)
            })
            .or_else(|| {
                tasks.clone().find(|task| {
                    task.status == CopyTaskStatus::Completed
                        && task.skipped_count > 0
                        && !task.skipped_acknowledged
                })
            })
            .or_else(|| tasks.next())
    }

    pub fn acknowledge_skipped_result(&self, id: u64) {
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status == CopyTaskStatus::Completed && task.skipped_count > 0 {
            task.skipped_acknowledged = true;
            drop(tasks);
            self.notify_change();
        }
    }

    pub fn cancel(&self, id: u64) -> Result<()> {
        // Keep the registered handle and task stable until the stop is accepted.
        // The process waiter cannot commit completion between the stop request
        // and publishing cancellation under the same task write lock.
        let handles = self
            .process_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Ok(mut tasks) = self.tasks.write() {
            let task = tasks
                .iter_mut()
                .find(|task| task.id == id)
                .ok_or_else(|| Error::ProcessError(format!("copy task {id} was not found")))?;
            if !matches!(
                task.status,
                CopyTaskStatus::Preparing | CopyTaskStatus::Running | CopyTaskStatus::Verifying
            ) {
                return Err(Error::ProcessError(
                    "copy task is no longer running".to_string(),
                ));
            }
            if task.history_action {
                return Err(Error::ProcessError(
                    "history action cancellation is unavailable; wait for its verified result"
                        .to_string(),
                ));
            }
            let process = if task.status == CopyTaskStatus::Running
                && task.engine == CopyTaskEngine::FastCopy
            {
                Some(handles.get(&id).ok_or_else(|| {
                    Error::ProcessError(
                        "copy task process identity is unavailable; cancellation was refused for safety"
                            .to_string(),
                    )
                })?)
            } else {
                None
            };
            if let Some(process) = process {
                if let Err(error) = unsafe { TerminateProcess(process.0, 1) } {
                    // A process may have exited just before the stop request.
                    // Its waiter still cannot commit the task while this lock is held.
                    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_OBJECT_0 {
                        return Err(Error::ProcessError(format!("cancel copy process: {error}")));
                    }
                }
            }
            task.cancel_requested = true;
            task.copy_choice = None;
            task.status = CopyTaskStatus::RollingBack;
            task.status_detail = Some(if task.replacement_risk {
                "正在等待 Windows 停止写入，替换或合并的项目需手动核对".to_string()
            } else if task.engine == CopyTaskEngine::WindowsSemantic {
                "已收到停止请求；正在等待当前 Windows 文件步骤安全结束后回滚".to_string()
            } else if process.is_some() {
                "已请求停止传输引擎，正在等待引擎退出后回滚".to_string()
            } else {
                "已收到停止请求，正在取消传输并准备回滚".to_string()
            });
        } else {
            return Err(Error::ProcessError(
                "copy task registry is unavailable".to_string(),
            ));
        }
        self.notify_change();
        Ok(())
    }

    pub fn cancel_requested(&self, id: u64) -> bool {
        self.tasks
            .read()
            .ok()
            .and_then(|tasks| {
                tasks
                    .iter()
                    .find(|task| task.id == id)
                    .map(|task| task.cancel_requested)
            })
            .unwrap_or(false)
    }

    fn finish(
        &self,
        id: u64,
        status: CopyTaskStatus,
        error: Option<String>,
        transferred_bytes: Option<u64>,
    ) -> bool {
        let mut finished = false;
        if let Ok(mut tasks) = self.tasks.write() {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                if task.status.is_terminal()
                    || (status == CopyTaskStatus::Cancelled
                        && task.status != CopyTaskStatus::RollingBack)
                {
                    return false;
                }
                if task.status == CopyTaskStatus::RollingBack
                    && !matches!(status, CopyTaskStatus::Cancelled | CopyTaskStatus::Failed)
                {
                    return false;
                }
                if task.cancel_requested && status == CopyTaskStatus::Completed {
                    return false;
                }
                task.copy_choice = None;
                task.status = status;
                task.finished_at_ms = Some(now_ms());
                task.timing = task.clock.snapshot();
                task.status_detail = match status {
                    CopyTaskStatus::Completed
                        if task.skipped_count == task.source_count && task.skipped_count > 0 =>
                    {
                        Some(format!("已跳过全部 {} 项，未写入目标", task.skipped_count))
                    }
                    CopyTaskStatus::Completed if task.skipped_count > 0 => {
                        Some(format!("已处理其余项目，跳过 {} 项", task.skipped_count))
                    }
                    CopyTaskStatus::Completed => Some("传输与结果核验均已完成".to_string()),
                    CopyTaskStatus::Cancelled => Some("已停止并完成安全回滚".to_string()),
                    CopyTaskStatus::Failed => Some("任务未能完成".to_string()),
                    _ => task.status_detail.take(),
                };
                task.error = error;
                if matches!(
                    status,
                    CopyTaskStatus::Completed | CopyTaskStatus::Failed | CopyTaskStatus::Cancelled
                ) {
                    task.cancel_requested = false;
                }
                if status == CopyTaskStatus::Completed {
                    let transferred_bytes =
                        if task.skipped_count > 0 && task.skipped_count == task.source_count {
                            Some(0)
                        } else if task.replacement_risk {
                            None
                        } else {
                            transferred_bytes
                        };
                    task.completion_bytes_explicit = transferred_bytes.is_some();
                    // Running I/O samples include metadata and logs. Once complete,
                    // use payload totals or a pre-completion source estimate.
                    task.transferred_bytes = transferred_bytes.unwrap_or(task.total_bytes);
                    if !task.total_bytes_known && task.completion_bytes_explicit {
                        task.total_bytes = task.transferred_bytes;
                        task.total_bytes_known = true;
                    }
                    task.progress_percent = Some(100.0);
                    task.update_average();
                }
                finished = true;
            }
            if finished {
                trim_finished_history(&mut tasks);
            }
        }
        if !finished {
            return false;
        }
        self.process_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
        self.notify_change();
        true
    }
}

fn trim_finished_history(tasks: &mut VecDeque<CopyTask>) {
    let mut finished_seen = 0usize;
    tasks.retain(|task| {
        if task.status.is_active() {
            return true;
        }
        finished_seen += 1;
        finished_seen <= MAX_TASK_HISTORY
    });
}

fn task_title(command: FastCopyCmd, sources: &[PathBuf]) -> String {
    let action = match command {
        FastCopyCmd::Move => "移动",
        _ => "复制",
    };
    let first = sources
        .first()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "文件".to_string());
    if sources.len() > 1 {
        format!("{action} {first} 等 {} 个项目", sources.len())
    } else {
        format!("{action} {first}")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routing_task(registry: &TaskRegistry, command: FastCopyCmd) -> u64 {
        registry.prepare_shell_task(
            command,
            &[PathBuf::from(r"C:\source\one.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        )
    }

    #[test]
    fn one_shot_copy_setting_is_consumed_only_once_by_eligible_tasks() {
        let registry = TaskRegistry::default();
        registry
            .set_copy_routing(RoutingScope::Session, Some(CopyPreference::FastCopy))
            .unwrap();
        registry
            .set_copy_routing(RoutingScope::Next, Some(CopyPreference::WindowsSemantic))
            .unwrap();
        let moving = routing_task(&registry, FastCopyCmd::Move);
        let replacing = routing_task(&registry, FastCopyCmd::Copy);
        registry.flag_replacement_risk(replacing);
        let cancelled = routing_task(&registry, FastCopyCmd::Copy);
        registry.cancel(cancelled).unwrap();
        for id in [moving, replacing, cancelled] {
            registry.queue_copy_choice(id);
            assert_eq!(registry.lock_copy_choice(id), None);
            assert!(registry
                .set_task_copy_choice(id, CopyPreference::Auto)
                .is_err());
        }
        assert_eq!(
            registry.copy_routing().next,
            Some(CopyPreference::WindowsSemantic)
        );
        let first = routing_task(&registry, FastCopyCmd::Copy);
        let second = routing_task(&registry, FastCopyCmd::Copy);
        std::thread::scope(|scope| {
            scope.spawn(|| registry.queue_copy_choice(first));
            scope.spawn(|| registry.queue_copy_choice(second));
        });
        assert_eq!(registry.copy_routing().next, None);
        let choices = [
            registry.lock_copy_choice(first),
            registry.lock_copy_choice(second),
        ];
        assert!(choices.contains(&Some(CopyPreference::WindowsSemantic)));
        assert!(choices.contains(&Some(CopyPreference::FastCopy)));
        assert_eq!(registry.copy_routing().session, CopyPreference::FastCopy);
    }

    #[test]
    fn per_task_override_is_atomic_at_the_write_barrier_and_cancellable() {
        let registry = TaskRegistry::default();
        let copy = routing_task(&registry, FastCopyCmd::Copy);
        registry.queue_copy_choice(copy);
        registry
            .set_task_copy_choice(copy, CopyPreference::WindowsSemantic)
            .unwrap();
        registry
            .set_copy_routing(RoutingScope::Next, Some(CopyPreference::FastCopy))
            .unwrap();
        registry.queue_copy_choice(copy);
        assert_eq!(
            registry.lock_copy_choice(copy),
            Some(CopyPreference::WindowsSemantic)
        );
        assert!(registry
            .set_task_copy_choice(copy, CopyPreference::Auto)
            .is_err());
        assert_eq!(registry.lock_copy_choice(copy), None);
        assert_eq!(registry.copy_routing().next, Some(CopyPreference::FastCopy));
        registry.set_copy_routing(RoutingScope::Next, None).unwrap();
        assert!(registry
            .set_copy_routing(RoutingScope::Session, None)
            .is_err());
        let dropped = routing_task(&registry, FastCopyCmd::Copy);
        registry.queue_copy_choice(dropped);
        registry.cancel(dropped).unwrap();
        assert_eq!(registry.lock_copy_choice(dropped), None);
    }

    #[test]
    fn registry_tracks_and_finishes_tasks() {
        let registry = TaskRegistry::default();
        let id = registry.start(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\one.txt"), PathBuf::from(r"C:\two.txt")],
            Path::new(r"D:\target"),
            42,
        );
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Running);
        registry.complete(id);
        let task = registry.latest().unwrap();
        assert_eq!(task.status, CopyTaskStatus::Completed);
        assert_eq!(task.source_count, 2);
        assert!(task.finished_at_ms.is_some());
    }

    #[test]
    fn late_source_scan_cannot_include_skipped_files_in_completed_totals() {
        let tasks = TaskRegistry::default();
        let id = tasks.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\one.bin"), PathBuf::from(r"C:\two.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.record_skipped_items(id, 1);
        tasks.mark_running(id).unwrap();
        tasks.complete_with_bytes(id, Some(3));
        tasks.inject_source_stats(id, 2, 99);
        let result = tasks.latest().unwrap();
        assert_eq!(result.skipped_count, 1);
        assert_eq!(result.transferred_bytes, 3);
        assert_eq!(result.total_bytes, 3);
        assert!(result.status_detail.unwrap().contains("跳过 1 项"));
    }

    #[test]
    fn foreground_task_prefers_in_progress_work_to_newer_preparation() {
        let registry = TaskRegistry::default();
        let running = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\active.txt")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry.mark_running(running).unwrap();
        let preparing = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\queued.txt")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        assert_eq!(registry.latest().unwrap().id, running);
        registry.mark_verifying(running).unwrap();
        assert_eq!(registry.latest().unwrap().id, running);
        registry.complete(running);
        assert_eq!(registry.latest().unwrap().id, preparing);
        registry.fail(preparing, "probe failure");
        assert_eq!(registry.latest().unwrap().id, preparing);
    }

    #[test]
    fn registry_keeps_actionable_failure_details() {
        let registry = TaskRegistry::default();
        let id = registry.start(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source.txt")],
            Path::new(r"C:\"),
            42,
        );
        registry.fail(id, "目标目录需要 Windows 权限处理");
        let task = registry.latest().unwrap();
        assert_eq!(task.status, CopyTaskStatus::Failed);
        assert_eq!(task.error.as_deref(), Some("目标目录需要 Windows 权限处理"));
        assert!(task.finished_at_ms.is_some());
    }

    #[test]
    fn failed_task_ignores_a_late_completion() {
        let registry = TaskRegistry::default();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.txt")],
            Path::new(r"D:\target"),
        );
        registry.fail(id, "engine exited with an error");
        let failed = registry.latest().unwrap();
        let revision = registry.revision();

        registry.complete_with_bytes(id, Some(4_096));

        let task = registry.latest().unwrap();
        assert_eq!(task.status, CopyTaskStatus::Failed);
        assert_eq!(task.error, failed.error);
        assert_eq!(task.finished_at_ms, failed.finished_at_ms);
        assert_eq!(task.transferred_bytes, failed.transferred_bytes);
        assert_eq!(registry.revision(), revision);
    }

    #[test]
    fn completed_task_ignores_a_late_failure() {
        let registry = TaskRegistry::default();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.txt")],
            Path::new(r"D:\target"),
        );
        registry.complete_with_bytes(id, Some(4_096));
        let completed = registry.latest().unwrap();
        let revision = registry.revision();

        registry.fail(id, "late waiter failure");

        let task = registry.latest().unwrap();
        assert_eq!(task.status, CopyTaskStatus::Completed);
        assert_eq!(task.error, completed.error);
        assert_eq!(task.finished_at_ms, completed.finished_at_ms);
        assert_eq!(task.transferred_bytes, completed.transferred_bytes);
        assert_eq!(registry.revision(), revision);
    }

    #[test]
    fn repeated_completion_does_not_refresh_terminal_time_or_metrics() {
        let registry = TaskRegistry::default();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.txt")],
            Path::new(r"D:\target"),
        );
        registry.complete_with_bytes(id, Some(1_024));
        let completed = registry.latest().unwrap();
        let revision = registry.revision();
        std::thread::sleep(Duration::from_millis(2));

        registry.complete_with_bytes(id, Some(8_192));

        let task = registry.latest().unwrap();
        assert_eq!(task.status, CopyTaskStatus::Completed);
        assert_eq!(task.finished_at_ms, completed.finished_at_ms);
        assert_eq!(task.transferred_bytes, completed.transferred_bytes);
        assert_eq!(
            task.speed_bytes_per_second,
            completed.speed_bytes_per_second
        );
        assert_eq!(task.progress_percent, completed.progress_percent);
        assert_eq!(registry.revision(), revision);
    }

    #[test]
    fn managed_shell_tasks_accept_a_cooperative_rollback_request_without_killing_explorer() {
        let registry = TaskRegistry::default();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\one.txt")],
            Path::new(r"C:\target"),
        );
        let task = registry.latest().unwrap();
        assert_eq!(task.engine, CopyTaskEngine::WindowsSemantic);
        assert_eq!(task.process_id, None);
        registry.cancel(id).unwrap();
        assert_eq!(
            registry.latest().unwrap().status,
            CopyTaskStatus::RollingBack
        );
        assert!(registry.cancel_requested(id));
    }

    #[test]
    fn cancellation_refuses_an_unverifiable_process_identity() {
        let registry = TaskRegistry::default();
        let id = registry.start(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            u32::MAX,
        );

        let error = registry.cancel(id).unwrap_err().to_string();
        assert!(error.contains("identity is unavailable"));
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Running);
    }

    #[test]
    fn rejected_engine_stop_leaves_the_task_running_without_cancel_intent() {
        let registry = TaskRegistry::default();
        let process_id = std::process::id();
        // The test handle can only query this test runner and cannot stop it.
        let handle = TrackedProcess(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.unwrap(),
        );
        let id = registry.start_with_process_handle(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            process_id,
            handle.0,
            TaskDetailMode::Immediate,
        );

        assert!(registry.cancel(id).is_err());
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Running);
        assert!(!registry.cancel_requested(id));
    }

    #[test]
    fn preparing_task_can_be_cancelled_before_an_engine_process_is_created() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );

        registry.cancel(id).unwrap();
        assert_eq!(
            registry.latest().unwrap().status,
            CopyTaskStatus::RollingBack
        );
        assert!(registry.cancel_requested(id));
        registry.mark_cancelled(id).unwrap();
        assert!(!registry.cancel_requested(id));
    }

    #[test]
    fn racing_completion_cannot_clear_an_already_published_cancel_intent() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );

        registry.cancel(id).unwrap();
        registry.complete(id);

        assert_eq!(
            registry.latest().unwrap().status,
            CopyTaskStatus::RollingBack
        );
        assert!(registry.cancel_requested(id));
        registry.mark_cancelled(id).unwrap();
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Cancelled);
        assert!(!registry.cancel_requested(id));
    }

    #[test]
    fn completion_commit_is_atomic_with_the_last_cancel_decision() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry.mark_running(id).unwrap();
        registry.mark_verifying(id).unwrap();

        assert!(registry.complete_if_not_cancelled(id, Some(7)));
        assert!(registry.cancel(id).is_err());
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Completed);
    }

    #[test]
    fn history_action_tasks_refuse_transfer_cancellation() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Move,
            &[PathBuf::from(r"D:\target\payload.bin")],
            Path::new(r"C:\source"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry
            .label_history_task(id, HistoryDirection::Undo)
            .unwrap();
        registry.mark_running(id).unwrap();

        let serialized = serde_json::to_value(registry.latest().unwrap()).unwrap();
        assert_eq!(serialized["history_action"], true);

        let error = registry.cancel(id).unwrap_err().to_string();
        assert!(error.contains("history action"));
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Running);
    }

    #[test]
    fn process_io_sample_never_exceeds_known_payload_size() {
        let path = std::env::temp_dir().join(format!(
            "fluentcopy-io-sample-{}-{}.bin",
            std::process::id(),
            now_ms()
        ));
        std::fs::write(&path, [0_u8; 110]).unwrap();
        let registry = TaskRegistry::default();
        let id = registry.start_with_process_handle(
            FastCopyCmd::Copy,
            std::slice::from_ref(&path),
            path.parent().unwrap(),
            std::process::id(),
            unsafe { GetCurrentProcess() },
            TaskDetailMode::Immediate,
        );
        registry.inject_source_stats(id, 1, 110);
        let snapshot = registry.latest().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(
            snapshot.transferred_bytes <= 110,
            "{}",
            snapshot.transferred_bytes
        );
        assert!(snapshot.progress_percent.unwrap() < 100.0);
    }

    #[test]
    fn late_source_stats_never_rewrite_completed_average_speed() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\missing-metrics-fixture")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        registry.complete(id);
        registry.inject_source_stats(id, 1, 110);
        let task = registry.latest().unwrap();
        assert_eq!(task.speed_bytes_per_second, 0);
        assert_eq!(task.transferred_bytes, 0);
    }

    #[test]
    fn completed_folder_does_not_report_unverified_process_io_as_payload() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\missing-folder-metrics-fixture")],
            Path::new(r"D:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        {
            let mut tasks = registry.tasks.write().unwrap();
            let task = tasks.front_mut().unwrap();
            assert!(!task.total_bytes_known);
            task.transferred_bytes = 25_000_000;
        }

        registry.complete(id);
        let completed = registry.latest().unwrap();
        assert_eq!(completed.progress_percent, Some(100.0));
        assert_eq!(completed.transferred_bytes, 0);
        assert_eq!(completed.speed_bytes_per_second, 0);

        registry.apply_completed_target_totals(id, 200, 12_000_000);
        let verified = registry.latest().unwrap();
        assert!(verified.total_bytes_known);
        assert_eq!(verified.transferred_bytes, 12_000_000);
        assert!(verified.speed_bytes_per_second > 0);
    }

    #[test]
    fn an_explicit_zero_completion_never_fabricates_transferred_bytes_or_speed() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-skipped-metrics-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("skipped.bin");
        std::fs::write(&source, vec![5_u8; 32]).unwrap();
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[source],
            &root,
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry.mark_running(id).unwrap();

        registry.inject_source_stats(id, 1, 32);
        registry.complete_with_bytes(id, Some(0));
        registry.inject_source_stats(id, 1, 32);

        let task = registry.latest().unwrap();
        assert_eq!(task.total_bytes, 32);
        assert_eq!(task.transferred_bytes, 0);
        assert_eq!(task.speed_bytes_per_second, 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn finishing_a_large_burst_immediately_trims_terminal_history() {
        let registry = TaskRegistry::default();
        let ids = (0..(MAX_TASK_HISTORY + 20))
            .map(|index| {
                registry.prepare_shell_task(
                    FastCopyCmd::Copy,
                    &[PathBuf::from(format!(r"C:\source-{index}.bin"))],
                    Path::new(r"D:\target"),
                    CopyTaskEngine::WindowsSemantic,
                    TaskDetailMode::Immediate,
                )
            })
            .collect::<Vec<_>>();

        for id in ids {
            registry.complete(id);
        }

        assert_eq!(registry.snapshot().len(), MAX_TASK_HISTORY);
    }

    #[test]
    fn source_stats_include_nested_files_and_bytes() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-source-stats-{}", std::process::id()));
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("one.bin"), b"123").unwrap();
        std::fs::write(root.join("nested").join("two.bin"), b"12345").unwrap();

        let stats = stats::scan_fixture(std::slice::from_ref(&root));
        assert_eq!(stats.coverage, Coverage::Complete);
        assert_eq!(stats.files, 2);
        assert_eq!(stats.bytes, 8);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn immediate_tasks_do_not_scan_source_trees() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-immediate-details-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("payload.bin"), b"1234567").unwrap();
        let registry = TaskRegistry::default();
        registry.start(FastCopyCmd::Copy, std::slice::from_ref(&root), &root, 42);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let task = registry.latest().unwrap();
        assert_eq!(task.total_bytes, 0);
        assert_eq!(task.file_count, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn registry_exposes_detailed_source_information() {
        let root =
            std::env::temp_dir().join(format!("fluentcopy-task-details-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("detail.bin");
        std::fs::write(&source, b"1234567").unwrap();
        let registry = TaskRegistry::default();
        registry.start_with_details(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &root,
            42,
            TaskDetailMode::Exact,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let task = registry.latest().unwrap();
            if task.total_bytes == 7 {
                assert_eq!(task.file_count, 1);
                assert_eq!(task.source_preview, vec![source.to_string_lossy()]);
                assert_eq!(task.engine, CopyTaskEngine::FastCopy);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "source details timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_tasks_report_full_progress() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-complete-progress-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("complete.bin");
        std::fs::write(&source, b"12345").unwrap();
        let registry = TaskRegistry::default();
        let id = registry.start_with_details(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &root,
            42,
            TaskDetailMode::Exact,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while registry.latest().unwrap().total_bytes != 5 {
            assert!(
                std::time::Instant::now() < deadline,
                "source details timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        registry.complete(id);
        let task = registry.latest().unwrap();
        assert_eq!(task.transferred_bytes, 5);
        assert_eq!(task.progress_percent, Some(100.0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn direct_tasks_use_completed_bytes_when_prescan_total_is_unknown() {
        let registry = TaskRegistry::default();
        let id = registry.start(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source.bin")],
            Path::new(r"D:\target"),
            42,
        );
        assert!(!registry.latest().unwrap().total_bytes_known);
        registry.complete_with_bytes(id, Some(123_456));
        let task = registry.latest().unwrap();
        assert!(task.total_bytes_known);
        assert_eq!(task.total_bytes, 123_456);
        assert_eq!(task.transferred_bytes, 123_456);
        assert_eq!(task.progress_percent, Some(100.0));
    }

    #[test]
    fn a_verified_empty_folder_has_a_known_zero_file_count() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"C:\source")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry.complete_with_bytes(id, Some(0));
        let uncounted = serde_json::to_value(registry.latest().unwrap()).unwrap();
        assert_eq!(uncounted["completed_target_stats"], false);

        registry.apply_completed_target_totals(id, 0, 0);
        let counted = serde_json::to_value(registry.latest().unwrap()).unwrap();
        assert_eq!(counted["completed_target_stats"], true);
        assert_eq!(counted["file_count"], 0);
    }

    #[test]
    fn history_limit_never_hides_running_tasks() {
        let registry = TaskRegistry::default();
        for process_id in 1..=MAX_TASK_HISTORY as u32 + 5 {
            registry.start(
                FastCopyCmd::Copy,
                &[PathBuf::from(format!(r"C:\source-{process_id}.bin"))],
                Path::new(r"D:\target"),
                process_id,
            );
        }
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), MAX_TASK_HISTORY + 5);
        assert!(snapshot
            .iter()
            .all(|task| task.status == CopyTaskStatus::Running));
    }

    #[test]
    fn live_progress_is_indeterminate_without_size_and_capped_until_completion() {
        assert_eq!(live_progress_percent(50, 0), None);
        assert_eq!(live_progress_percent(50, 100), Some(50.0));
        assert_eq!(live_progress_percent(150, 100), Some(99.0));
    }

    #[test]
    fn windows_semantic_work_units_preserve_unknown_directory_count() {
        let registry = TaskRegistry::default();
        let source = std::env::temp_dir();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            Path::new(r"D:\target"),
        );

        registry
            .update_windows_semantic_progress(id, 10, 4, Some(&source))
            .unwrap();

        let task = registry.latest().unwrap();
        assert_eq!(task.file_count, 0);
        assert_eq!(task.progress_percent, Some(40.0));
        assert_eq!(task.current_item.as_deref(), source.to_str());
        assert_eq!(task.total_bytes, 0);
    }

    #[test]
    fn windows_semantic_work_units_preserve_known_file_count_and_bytes() {
        let source = std::env::temp_dir().join(format!(
            "fluentcopy-shell-work-units-{}-{}.bin",
            std::process::id(),
            now_ms()
        ));
        std::fs::write(&source, [0_u8; 82]).unwrap();
        let registry = TaskRegistry::default();
        let id = registry.start_managed_shell(
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            Path::new(r"D:\target"),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !registry.latest().unwrap().total_bytes_known {
            assert!(
                std::time::Instant::now() < deadline,
                "metadata worker timed out"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        std::fs::remove_file(&source).unwrap();

        for (work_done, expected_percent) in [(1, 50.0), (2, 99.0)] {
            registry
                .update_windows_semantic_progress(id, 2, work_done, Some(&source))
                .unwrap();
            let task = registry.latest().unwrap();
            assert_eq!(task.file_count, 1);
            assert_eq!(task.total_bytes, 82);
            assert_eq!(task.transferred_bytes, 0);
            assert_eq!(task.progress_percent, Some(expected_percent));
        }

        registry.mark_verifying(id).unwrap();
        assert!(registry.complete_if_not_cancelled(id, None));
        let task = registry.latest().unwrap();
        assert_eq!(task.file_count, 1);
        assert_eq!(task.total_bytes, 82);
        assert_eq!(task.transferred_bytes, 82);
        assert_eq!(task.progress_percent, Some(100.0));
    }

    #[test]
    fn exact_progress_is_opt_in() {
        assert_eq!(
            TaskDetailMode::from_exact_progress(false),
            TaskDetailMode::Immediate
        );
        assert_eq!(
            TaskDetailMode::from_exact_progress(true),
            TaskDetailMode::Exact
        );
    }

    #[test]
    fn accepted_shell_task_is_visible_before_the_engine_process_exists() {
        let registry = TaskRegistry::default();
        let before = registry.revision();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );

        let task = registry.latest().unwrap();
        assert_eq!(task.id, id);
        assert_eq!(task.status, CopyTaskStatus::Preparing);
        assert_eq!(task.process_id, None);
        assert!(registry.revision() > before);
    }

    #[test]
    fn update_excludes_pending_and_active_work_until_released() {
        let tasks = TaskRegistry::default();
        {
            let _read = tasks.tasks.read().unwrap();
            assert!(tasks.try_reserve_update().is_err());
        }
        {
            let _pending = tasks.unconfirmed_ownership.lock().unwrap();
            assert!(tasks.try_reserve_update().is_err());
        }
        let offer = || {
            tasks.prepare_shell_task_pending_ownership(
                FastCopyCmd::Copy,
                &[PathBuf::from("source")],
                Path::new("target"),
                CopyTaskEngine::WindowsSemantic,
                TaskDetailMode::Immediate,
            )
        };
        let admission = tasks.try_admit_work().unwrap();
        assert!(tasks.try_reserve_update().is_err());
        drop(admission);
        let pending = offer().unwrap();
        assert_eq!(tasks.active_count(), 0);
        assert!(tasks.try_reserve_update().is_err());
        tasks.discard_unconfirmed(pending).unwrap();
        tasks.try_reserve_update().unwrap();
        assert!(tasks.clone().try_reserve_update().is_err());
        assert!(tasks.try_admit_work().is_err());
        assert!(offer().is_err());
        assert!(tasks.snapshot().is_empty());
        tasks.release_update();
        let active = offer().unwrap();
        tasks.confirm_ownership(active).unwrap();
        assert!(tasks.try_reserve_update().is_err());
    }

    #[test]
    fn ownership_pending_task_stays_hidden_until_the_service_receipt_is_ready() {
        let registry = TaskRegistry::default();
        let id = registry
            .prepare_shell_task_pending_ownership(
                FastCopyCmd::Copy,
                &[PathBuf::from(r"C:\source.txt")],
                Path::new(r"D:\target"),
                CopyTaskEngine::FastCopy,
                TaskDetailMode::Immediate,
            )
            .unwrap();
        assert!(registry.snapshot().is_empty());

        registry.confirm_ownership(id).unwrap();
        assert_eq!(registry.latest().unwrap().id, id);
    }

    #[test]
    fn pending_ownership_initial_stats_do_not_invoke_the_filesystem_collector() {
        let registry = TaskRegistry::default();
        let paths = [PathBuf::from(r"C:\pending.bin")];
        let id = registry
            .prepare_shell_task_pending_ownership(
                FastCopyCmd::Copy,
                &paths,
                Path::new(r"D:\target"),
                CopyTaskEngine::FastCopy,
                TaskDetailMode::Exact,
            )
            .unwrap();
        let tasks = registry.tasks.read().unwrap();
        let task = tasks.iter().find(|task| task.id == id).unwrap();
        assert_eq!(task.deferred_source_stats.as_ref().unwrap().sources, paths);
        assert!(task.file_profile.is_none());
    }

    #[test]
    fn pending_ownership_collects_shallow_stats_only_after_confirmation() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-confirmed-stats-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("payload.bin");
        std::fs::write(&source, b"1234567").unwrap();
        let registry = TaskRegistry::default();
        let id = registry
            .prepare_shell_task_pending_ownership(
                FastCopyCmd::Copy,
                std::slice::from_ref(&source),
                &root,
                CopyTaskEngine::FastCopy,
                TaskDetailMode::Immediate,
            )
            .unwrap();
        let pending = registry
            .tasks
            .read()
            .unwrap()
            .iter()
            .find(|task| task.id == id)
            .cloned()
            .unwrap();
        assert_eq!(pending.file_count, 0);
        assert_eq!(pending.total_bytes, 0);

        registry.confirm_ownership(id).unwrap();
        for _ in 0..100 {
            if registry.latest().unwrap().total_bytes == 7 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let confirmed = registry.latest().unwrap();
        assert_eq!(confirmed.file_count, 1);
        assert_eq!(confirmed.total_bytes, 7);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejected_ownership_task_can_be_discarded_without_a_terminal_flash() {
        let registry = TaskRegistry::default();
        let id = registry
            .prepare_shell_task_pending_ownership(
                FastCopyCmd::Copy,
                &[PathBuf::from(r"C:\source.txt")],
                Path::new(r"D:\target"),
                CopyTaskEngine::FastCopy,
                TaskDetailMode::Immediate,
            )
            .unwrap();

        registry.discard_unconfirmed(id).unwrap();
        assert!(registry.snapshot().is_empty());
        assert!(registry.latest().is_none());
    }

    #[test]
    fn task_lifecycle_exposes_verification_and_rollback_instead_of_false_completion() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );

        registry.mark_running(id).unwrap();
        registry.mark_verifying(id).unwrap();
        registry
            .mark_rolling_back(id, "用户已停止，正在清理暂存数据")
            .unwrap();
        assert_eq!(
            registry.latest().unwrap().status,
            CopyTaskStatus::RollingBack
        );
        registry.mark_cancelled(id).unwrap();
        assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Cancelled);
    }

    #[test]
    fn task_change_waiter_wakes_without_polling_delay() {
        let registry = TaskRegistry::default();
        let observer = registry.clone();
        let revision = registry.revision();
        let waiter = std::thread::spawn(move || {
            observer.wait_for_change(revision, std::time::Duration::from_secs(1))
        });
        std::thread::sleep(std::time::Duration::from_millis(10));
        registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        assert!(waiter.join().unwrap() > revision);
    }

    #[test]
    fn prepared_task_attaches_the_exact_engine_process_before_running() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        let current = unsafe { GetCurrentProcess() };
        registry
            .attach_process_handle(id, std::process::id(), current)
            .unwrap();

        let task = registry.latest().unwrap();
        assert_eq!(task.process_id, Some(std::process::id()));
        assert_eq!(task.status, CopyTaskStatus::Running);
        assert_eq!(task.engine, CopyTaskEngine::FastCopy);
        assert_eq!(
            task.status_detail.as_deref(),
            Some("正在使用 FastCopy 高速数据引擎传输")
        );
    }

    #[test]
    fn prepared_task_can_publish_windows_engine_when_fastcopy_is_not_safe() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        let current = unsafe { GetCurrentProcess() };
        registry
            .attach_process_handle_with_engine(
                id,
                std::process::id(),
                current,
                CopyTaskEngine::WindowsSemantic,
            )
            .unwrap();

        let task = registry.latest().unwrap();
        assert_eq!(task.engine, CopyTaskEngine::WindowsSemantic);
        assert_eq!(
            task.status_detail.as_deref(),
            Some("正在使用 FluentCopy 安全文件引擎传输")
        );
    }

    #[test]
    fn prepared_task_reports_a_managed_fallback_before_it_runs() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::FastCopy,
            TaskDetailMode::Immediate,
        );
        registry
            .mark_running_with_engine(
                id,
                CopyTaskEngine::WindowsSemantic,
                "FastCopy 启动失败，正在使用 FluentCopy 安全文件引擎（Windows 文件 API）",
            )
            .unwrap();
        let task = registry.latest().unwrap();
        assert_eq!(task.engine, CopyTaskEngine::WindowsSemantic);
        assert_eq!(task.status, CopyTaskStatus::Running);
        assert!(task.status_detail.unwrap().contains("Windows"));
    }

    #[test]
    fn task_exposes_whether_a_durable_undo_record_is_available() {
        let registry = TaskRegistry::default();
        let id = registry.prepare_shell_task(
            FastCopyCmd::Move,
            &[PathBuf::from(r"G:\source")],
            Path::new(r"C:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        registry.attach_journal_record(id, 88).unwrap();
        let preparing = registry.latest().unwrap();
        assert_eq!(preparing.journal_record_id, Some(88));
        assert!(!preparing.can_undo);

        registry.mark_running(id).unwrap();
        registry.mark_verifying(id).unwrap();
        registry.complete(id);
        registry
            .set_undo_availability(id, true, Some("可以恢复到最初位置".into()))
            .unwrap();
        let completed = registry.latest().unwrap();
        assert!(completed.can_undo);
        assert_eq!(completed.undo_reason.as_deref(), Some("可以恢复到最初位置"));
    }
}
