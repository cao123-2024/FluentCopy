//! Lifecycle manager for the Explorer IFileOperation hook artifacts.

#![cfg(windows)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, FILETIME, HANDLE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, MOVE_FILE_FLAGS,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcessId, GetProcessId, GetProcessTimes, OpenEventW,
    OpenProcess, QueryFullProcessImageNameW, ReleaseMutex, ResetEvent, SetEvent,
    WaitForSingleObject, EVENT_MODIFY_STATE, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

use crate::config::{Config, EngineMode};
use crate::error::{Error, Result};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const DESKTOP_RESTART_WINDOW: Duration = Duration::from_secs(5 * 60);
const DESKTOP_RESTART_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const INJECTOR_TIMEOUT: Duration = Duration::from_secs(6);
const LIFECYCLE_BATCH_TIMEOUT: Duration = Duration::from_secs(8);
const READY_EVENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
// Windows is already tearing down user processes at this point. The shutdown
// path must never wait for the normal unload/injector budgets above.
const SHUTDOWN_READY_EVENT_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);
const SHUTDOWN_MANAGER_JOIN_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_INJECTION_ATTEMPTS: u32 = 5;
const RETRY_BASE_DELAY: Duration = Duration::from_secs(5);

#[cfg(test)]
static INJECTOR_SPAWN_ATTEMPTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Cross-layer shutdown state shared by Tauri, the Explorer lifecycle manager,
/// and the injector launch boundary.
///
/// Admission to an injector launch and shutdown share one atomic state. A
/// CreateProcess already admitted before shutdown may finish in the kernel;
/// the Windows session callback must never wait for that system call. New
/// launches cannot obtain a permit after shutdown has been published.
#[derive(Debug, Default)]
pub struct ShutdownCoordinator {
    state: AtomicU32,
}

const SHUTTING_DOWN: u32 = 1;
const RUNTIME_CLEANUP_CLAIMED: u32 = 2;
const HOOK_CLEANUP_CLAIMED: u32 = 4;
// Upper bits count concurrent spawn permits; lower bits remain lifecycle flags.
const INJECTOR_SPAWN_ADMITTED: u32 = 8;

struct InjectorSpawnPermit<'a>(&'a ShutdownCoordinator);

impl Drop for InjectorSpawnPermit<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .fetch_sub(INJECTOR_SPAWN_ADMITTED, Ordering::AcqRel);
    }
}

impl ShutdownCoordinator {
    pub fn begin_shutdown(&self) -> bool {
        // A loader, antivirus filter, or a slow executable volume can stall
        // Command::spawn. Never acquire a lock held across it on the UI thread.
        let first = self.state.fetch_or(SHUTTING_DOWN, Ordering::AcqRel) & SHUTTING_DOWN == 0;
        // Close the named authorization event synchronously. Existing hooks
        // fail open even when the process is stopped before lifecycle cleanup
        // can signal every PID.
        revoke_named_hook_authorization_event();
        if first {
            log::info!(target: "fluentcopy.shutdown", "event=shutdown_entered component=shell_hook");
        }
        first
    }

    pub fn is_shutting_down(&self) -> bool {
        self.state.load(Ordering::Acquire) & SHUTTING_DOWN != 0
    }

    /// `WM_QUERYENDSESSION` can be cancelled by Windows. If no runtime or hook
    /// cleanup has started, reopen only the gate that the query closed so the
    /// still-running app can continue its normal bridge lifecycle.
    pub fn cancel_pending_shutdown(&self) -> bool {
        // One CAS also prevents a concurrent cleanup claim from slipping
        // between separate bool checks and reopening an irreversible shutdown.
        if self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & SHUTTING_DOWN != 0
                    && state & (RUNTIME_CLEANUP_CLAIMED | HOOK_CLEANUP_CLAIMED) == 0)
                    .then_some(state & !SHUTTING_DOWN)
            })
            .is_err()
        {
            return false;
        }
        // The lifecycle thread restores authorization after checking current
        // configuration. The window callback must not resurrect a disabled hook.
        log::info!(target: "fluentcopy.shutdown", "event=shutdown_cancelled action=lifecycle_resume_requested");
        true
    }

    /// The Tauri `ExitRequested`/`Exit` pair and a native session message can
    /// arrive in different orders. Keep the app-owned cleanup claim separate
    /// from the shutdown bit so an early WM_QUERYENDSESSION never suppresses
    /// the actual manager/service teardown.
    pub fn claim_runtime_cleanup(&self) -> bool {
        self.state
            .fetch_or(SHUTTING_DOWN | RUNTIME_CLEANUP_CLAIMED, Ordering::AcqRel)
            & RUNTIME_CLEANUP_CLAIMED
            == 0
    }

    fn claim_hook_cleanup(&self) -> bool {
        self.state
            .fetch_or(SHUTTING_DOWN | HOOK_CLEANUP_CLAIMED, Ordering::AcqRel)
            & HOOK_CLEANUP_CLAIMED
            == 0
    }

    fn try_begin_injector_spawn(&self) -> Option<InjectorSpawnPermit<'_>> {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & SHUTTING_DOWN == 0)
                    .then(|| state.checked_add(INJECTOR_SPAWN_ADMITTED))
                    .flatten()
            })
            .ok()
            .map(|_| InjectorSpawnPermit(self))
    }
}

#[derive(Debug, Default)]
struct InjectionRetryState {
    failures: u32,
    retry_after: Option<Instant>,
    exhausted: bool,
    first_error: Option<String>,
    latest_error: Option<String>,
    instance: Option<u64>,
}

#[derive(Debug)]
struct BridgeFailure {
    detail: String,
    retry: bool,
}

impl BridgeFailure {
    fn blocked(detail: String) -> Self {
        Self {
            detail,
            retry: false,
        }
    }

    fn temporary(detail: String) -> Self {
        Self {
            detail,
            retry: true,
        }
    }
}

impl InjectionRetryState {
    fn observe_instance(&mut self, marker: Option<u64>) {
        // A failed identity read cannot prove that the PID was recycled.
        if let Some(marker) = marker {
            if self.instance.is_some_and(|previous| previous != marker) {
                *self = Self::default();
            }
            self.instance = Some(marker);
        }
    }

    fn note_failure(&mut self, now: Instant, failure: BridgeFailure) {
        self.record_failure(now);
        self.first_error
            .get_or_insert_with(|| failure.detail.clone());
        self.latest_error = Some(failure.detail);
        if !failure.retry {
            self.exhausted = true;
            self.retry_after = None;
        }
    }

    fn report(&self, pid: u32) -> Option<String> {
        let first = self.first_error.as_deref()?;
        let mut detail = format!("PID {pid} 首次失败：{first}");
        if let Some(last) = self.latest_error.as_deref().filter(|last| *last != first) {
            detail.push_str(&format!("。最近一次：{last}"));
        }
        if self.exhausted {
            detail.push_str("。已停止自动重试，当前使用 Windows 文件操作");
        } else {
            detail.push_str(&format!(
                "（尝试 {}/{}，等待重试）",
                self.failures, MAX_INJECTION_ATTEMPTS
            ));
        }
        Some(detail)
    }

    fn can_attempt(&self, now: Instant) -> bool {
        !self.exhausted && self.retry_after.is_none_or(|deadline| now >= deadline)
    }

    fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= MAX_INJECTION_ATTEMPTS {
            self.exhausted = true;
            self.retry_after = None;
            return;
        }
        let exponent = self.failures.saturating_sub(1).min(5);
        self.retry_after = Some(now + RETRY_BASE_DELAY * (1 << exponent));
    }
}

#[derive(Debug, Default)]
struct CleanupRetryState {
    failures: u32,
    retry_after: Option<Instant>,
}

impl CleanupRetryState {
    fn can_attempt(&self, now: Instant) -> bool {
        self.retry_after.is_none_or(|deadline| now >= deadline)
    }

    fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let exponent = self.failures.saturating_sub(1).min(3);
        self.retry_after = Some(now + RETRY_BASE_DELAY * (1 << exponent));
    }

    fn reset(&mut self) {
        self.failures = 0;
        self.retry_after = None;
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct HookRefreshPlan {
    eject: Vec<u32>,
    inject: Vec<u32>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ProcessResultSummary {
    successful: Vec<u32>,
    details: Vec<String>,
    errors: Vec<String>,
}

fn summarize_process_results(
    results: Vec<(u32, std::result::Result<String, String>)>,
) -> ProcessResultSummary {
    let mut summary = ProcessResultSummary::default();
    for (process_id, result) in results {
        match result {
            Ok(detail) => {
                summary.successful.push(process_id);
                summary.details.push(format!("PID {process_id}: {detail}"));
            }
            Err(error) => summary.errors.push(format!("PID {process_id}: {error}")),
        }
    }
    summary
}

fn finalize_process_summary(summary: ProcessResultSummary) -> std::result::Result<String, String> {
    let mut report = summary.details;
    let failed = !summary.errors.is_empty();
    report.extend(summary.errors);
    if failed {
        Err(report.join("；"))
    } else {
        Ok(report.join("\n"))
    }
}

fn refresh_plan(current: &[u32], ready: &[u32], startup_version_refresh: bool) -> HookRefreshPlan {
    if startup_version_refresh {
        let stale = current
            .iter()
            .filter(|process_id| !ready.contains(process_id))
            .copied()
            .collect::<Vec<_>>();
        return HookRefreshPlan {
            eject: stale.clone(),
            inject: stale,
        };
    }
    HookRefreshPlan {
        eject: Vec::new(),
        inject: current
            .iter()
            .filter(|process_id| !ready.contains(process_id))
            .copied()
            .collect(),
    }
}

fn observed_ready_processes(current: &[u32], missing_ready: &[u32]) -> Vec<u32> {
    current
        .iter()
        .filter(|process_id| !missing_ready.contains(process_id))
        .copied()
        .collect()
}

fn run_two_phase_process_batch<Signal, Wait>(
    process_ids: &[u32],
    signal: Signal,
    wait: Wait,
) -> ProcessResultSummary
where
    Signal: Fn(u32) -> std::result::Result<bool, String>,
    Wait: Fn(u32, std::result::Result<bool, String>) -> std::result::Result<String, String> + Sync,
{
    // Signalling is deliberately a separate first phase. A PID whose hook takes
    // a long time to drain cannot prevent later Explorer processes from seeing
    // their shutdown request.
    let signalled = process_ids
        .iter()
        .map(|process_id| (*process_id, signal(*process_id)))
        .collect::<Vec<_>>();

    let results = std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(signalled.len());
        for (process_id, signal_result) in signalled {
            let wait = &wait;
            workers.push((
                process_id,
                scope.spawn(move || wait(process_id, signal_result)),
            ));
        }
        workers
            .into_iter()
            .map(|(process_id, worker)| {
                let result = worker
                    .join()
                    .unwrap_or_else(|_| Err("Explorer 生命周期等待线程意外退出".to_string()));
                (process_id, result)
            })
            .collect::<Vec<_>>()
    });
    summarize_process_results(results)
}

fn should_attempt_disabled_cleanup(has_managed_processes: bool, cleanup_done: bool) -> bool {
    has_managed_processes || !cleanup_done
}

fn should_enable_hook(config: &Config) -> bool {
    config.app_enabled
        && config.explorer_shell_hook_enabled
        && config.engine_mode == EngineMode::FastCopy
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorerPauseReason {
    Missing,
    Restarting,
    RepeatedRestarts,
}

impl ExplorerPauseReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::Missing => {
                "未检测到 Windows 文件资源管理器，已暂停接管。资源管理器恢复后会自动重连。"
            }
            Self::Restarting => "Windows 文件资源管理器正在重启，已暂停接管，正在等待重新连接。",
            Self::RepeatedRestarts => "检测到资源管理器在 5 分钟内多次重启，新操作已交给 Windows。最近一次重启 10 分钟后自动尝试重连。",
        }
    }
}

#[derive(Default)]
struct ExplorerPresence {
    previous_pid: Option<u32>,
    was_missing: bool,
    last_change: Option<Instant>,
    cooldown_until: Option<Instant>,
}

impl ExplorerPresence {
    fn disabled(&mut self) {
        // Ignore replacements while monitoring is disabled. A brief settings
        // toggle must not clear a protection interval already in force.
        self.previous_pid = None;
        self.was_missing = false;
        self.last_change = None;
    }

    fn observe(&mut self, pid: Option<u32>, now: Instant) -> Option<ExplorerPauseReason> {
        // Only a change of the desktop shell counts. Missing snapshots, folder
        // windows and failed bridge attempts cannot establish another restart.
        let cooling = self.cooldown_until.is_some_and(|until| now < until);
        let Some(pid) = pid else {
            self.was_missing = true;
            return Some(if cooling {
                ExplorerPauseReason::RepeatedRestarts
            } else {
                ExplorerPauseReason::Missing
            });
        };
        let changed = self.previous_pid.replace(pid).is_some_and(|old| old != pid);
        let was_missing = std::mem::take(&mut self.was_missing);
        if changed {
            let recent = self
                .last_change
                .replace(now)
                .is_some_and(|last| now.saturating_duration_since(last) <= DESKTOP_RESTART_WINDOW);
            if cooling || recent {
                self.cooldown_until = Some(now + DESKTOP_RESTART_COOLDOWN);
                return Some(ExplorerPauseReason::RepeatedRestarts);
            }
        }
        if cooling {
            return Some(ExplorerPauseReason::RepeatedRestarts);
        }
        (changed || was_missing).then_some(ExplorerPauseReason::Restarting)
    }
}

pub(crate) fn desktop_shell_process_id() -> Option<u32> {
    // The Windows shell window is scoped to the current interactive desktop.
    // A separate Explorer folder process can survive a desktop-shell restart.
    let shell = unsafe { GetShellWindow() };
    if shell.is_invalid() {
        return None;
    }
    let mut pid = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(shell, Some(&mut pid)) };
    (thread_id != 0 && pid != 0).then_some(pid)
}

fn create_hook_authorization_event() -> std::result::Result<HANDLE, String> {
    create_named_hook_authorization_event(&crate::ipc::hook_authorization_event_name())
}

fn create_named_hook_authorization_event(name: &str) -> std::result::Result<HANDLE, String> {
    let security = crate::ipc_security::LogonIpcSecurity::new(0x0010_0000)
        .map_err(|error| error.to_string())?;
    let attributes = security.attributes();
    let name = name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let event = unsafe { CreateEventW(Some(&attributes), true, false, PCWSTR(name.as_ptr())) }
        .map_err(|error| format!("创建 Explorer 桥接授权事件失败：{error}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(event);
        }
        return Err("Explorer 仍在结束上一次接管会话".to_string());
    }
    if let Err(error) = unsafe { SetEvent(event) } {
        unsafe {
            let _ = CloseHandle(event);
        }
        return Err(format!("启用 Explorer 桥接授权事件失败：{error}"));
    }
    Ok(event)
}

#[derive(Debug)]
struct OwnedHookHostLivenessMutex {
    handle: HANDLE,
}

impl Drop for OwnedHookHostLivenessMutex {
    fn drop(&mut self) {
        // The lifecycle thread that created the mutex also drops it, so it is
        // the valid owner. Releasing wakes every Explorer hook; closing alone
        // would leave ownership tied to the still-running thread.
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

fn create_owned_hook_host_liveness_mutex(
    name: &str,
) -> std::result::Result<OwnedHookHostLivenessMutex, String> {
    let security =
        crate::ipc_security::LogonIpcSecurity::new(crate::ipc_security::MUTEX_CLIENT_ACCESS)
            .map_err(|error| error.to_string())?;
    let attributes = security.attributes();
    let wide_name = name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let handle = unsafe { CreateMutexW(Some(&attributes), true, PCWSTR(wide_name.as_ptr())) }
        .map_err(|error| format!("创建 Explorer 桥接宿主存活互斥体失败：{error}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err("Explorer 桥接宿主存活互斥体已被另一个实例占用".to_string());
    }
    Ok(OwnedHookHostLivenessMutex { handle })
}

fn create_hook_host_liveness_mutex() -> std::result::Result<OwnedHookHostLivenessMutex, String> {
    create_owned_hook_host_liveness_mutex(&crate::ipc::hook_host_liveness_mutex_name())
}

fn revoke_hook_authorization_event(event: &mut Option<HANDLE>) {
    if let Some(handle) = event.take() {
        unsafe {
            let _ = ResetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

fn revoke_named_hook_authorization_event() {
    let event_name = crate::ipc::hook_authorization_event_name();
    // Unit tests run beside the user's installed app. Never reset its live
    // authorization event while exercising a synthetic coordinator.
    #[cfg(test)]
    let event_name = format!("{event_name}_test_{}", std::process::id());
    let name = event_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    if let Ok(handle) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) } {
        unsafe {
            let _ = ResetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

fn shutdown_managed_hooks(
    authorization_event: &mut Option<HANDLE>,
    ready: &AtomicBool,
    shutdown: &ShutdownCoordinator,
) {
    if !shutdown.claim_hook_cleanup() {
        ready.store(false, Ordering::Release);
        log::debug!(target: "fluentcopy.shutdown", "event=hook_cleanup_skipped reason=already_claimed");
        return;
    }
    revoke_hook_authorization_event(authorization_event);
    let targets = explorer_process_ids();
    if !targets.is_empty() {
        if let Err(error) = eject_explorer_processes(&targets, shutdown) {
            // Shutdown must fail open. This never retries and never falls back
            // to a new injector process after Windows has started teardown.
            log::warn!(
                target: "fluentcopy.shutdown",
                "event=hook_cooperative_shutdown_incomplete pids=?targets error={error} action=fail_open"
            );
        }
    }
    ready.store(false, Ordering::Release);
}

pub struct ExplorerShellHookManager {
    ready: Arc<AtomicBool>,
    process_coverage: Arc<AtomicU64>,
    stop_confirmed: Arc<AtomicBool>,
    last_error: Arc<RwLock<Option<String>>>,
    pause_reason: Arc<RwLock<Option<ExplorerPauseReason>>>,
    stopping: Arc<AtomicBool>,
    shutdown: Arc<ShutdownCoordinator>,
    stop: Option<Sender<()>>,
    finished: Option<Mutex<Receiver<()>>>,
    thread: Option<JoinHandle<()>>,
}

impl ExplorerShellHookManager {
    pub fn start(config: Arc<RwLock<Config>>, shutdown: Arc<ShutdownCoordinator>) -> Result<Self> {
        let ready = Arc::new(AtomicBool::new(false));
        let process_coverage = Arc::new(AtomicU64::new(0));
        let stop_confirmed = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(RwLock::new(None));
        let pause_reason = Arc::new(RwLock::new(None));
        let (stop_tx, stop_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let thread_ready = Arc::clone(&ready);
        let thread_coverage = Arc::clone(&process_coverage);
        let thread_stop_confirmed = Arc::clone(&stop_confirmed);
        let thread_error = Arc::clone(&last_error);
        let thread_pause_reason = Arc::clone(&pause_reason);
        let stopping = Arc::new(AtomicBool::new(false));
        let thread_stopping = Arc::clone(&stopping);
        let thread_shutdown = Arc::clone(&shutdown);

        let thread = std::thread::Builder::new()
            .name("fluentcopy-shell-hook-manager".to_string())
            .spawn(move || {
                let run_lifecycle = || {
                let _host_liveness = loop {
                    match create_hook_host_liveness_mutex() {
                        Ok(mutex) => break mutex,
                        Err(error) => {
                            thread_ready.store(false, Ordering::Release);
                            if thread_error.read().ok().as_deref().and_then(Option::as_deref)
                                != Some(error.as_str())
                            {
                                log::warn!("Explorer bridge waiting for host lifecycle: {error}");
                                set_error(&thread_error, Some(error));
                            }
                            if thread_stopping.load(Ordering::Acquire)
                                || stop_rx.recv_timeout(REFRESH_INTERVAL).is_ok()
                            {
                                return;
                            }
                        }
                    }
                };
                let mut managed_processes = Vec::new();
                let mut retry_states = HashMap::<u32, InjectionRetryState>::new();
                let mut startup_refresh_pending = true;
                let mut disabled_cleanup_done = false;
                let mut disabled_cleanup_retry = CleanupRetryState::default();
                let mut authorization_event = None;
                let mut desktop = ExplorerPresence::default();
                let pause_for_desktop = |event: &mut Option<HANDLE>,
                                         targets: &[u32],
                                         reason: ExplorerPauseReason,
                                         pid: Option<u32>| {
                    // Revoke before logging or waiting. Only pending offers are
                    // affected. Jobs already claimed belong to the service.
                    let had_grant = event.is_some();
                    revoke_hook_authorization_event(event);
                    thread_ready.store(false, Ordering::Release);
                    set_process_coverage(&thread_coverage, 0, targets.len());
                    let previous = thread_pause_reason.write().ok()
                        .and_then(|mut pause| pause.replace(reason));
                    if reason == ExplorerPauseReason::RepeatedRestarts && previous != Some(reason) {
                        log::warn!(
                            target: "fluentcopy.shutdown",
                            "event=desktop_restart_guard desktop_pid={pid:?} window_s={} cooldown_s={} action=windows_native",
                            DESKTOP_RESTART_WINDOW.as_secs(), DESKTOP_RESTART_COOLDOWN.as_secs()
                        );
                    }
                    // Park once on entry. Repeated polling during a cooldown
                    // must not keep signalling stopped or unrelated processes.
                    if had_grant
                        || previous != Some(reason)
                        || reason != ExplorerPauseReason::RepeatedRestarts
                    {
                        let _ = cooperative_shutdown_for_processes(targets);
                    }
                };
                loop {
                    if thread_stopping.load(Ordering::Acquire) {
                        shutdown_managed_hooks(
                            &mut authorization_event,
                            &thread_ready,
                            &thread_shutdown,
                        );
                        break;
                    }
                    if thread_shutdown.is_shutting_down() {
                        // A session query may still be cancelled. Revoke now,
                        // without claiming irreversible cleanup or republishing
                        // readiness. A cancelled query resumes via fresh config.
                        revoke_hook_authorization_event(&mut authorization_event);
                        thread_ready.store(false, Ordering::Release);
                        set_process_coverage(&thread_coverage, 0, 0);
                        if stop_rx.recv_timeout(REFRESH_INTERVAL).is_ok() {
                            shutdown_managed_hooks(
                                &mut authorization_event,
                                &thread_ready,
                                &thread_shutdown,
                            );
                            break;
                        }
                        continue;
                    }
                    let enabled = config
                        .read()
                        .map(|value| should_enable_hook(&value))
                        .unwrap_or(false);
                    if enabled {
                        thread_stop_confirmed.store(false, Ordering::Release);
                    }
                    let process_ids = if enabled { explorer_process_ids() } else { Vec::new() };
                    let desktop_pid = desktop_shell_process_id().filter(|pid| process_ids.contains(pid));
                    if !enabled {
                        desktop.disabled();
                        retry_states.clear();
                    } else if let Some(reason) = desktop.observe(desktop_pid, Instant::now()) {
                        pause_for_desktop(&mut authorization_event, &process_ids, reason, desktop_pid);
                        if stop_rx.recv_timeout(REFRESH_INTERVAL).is_ok() {
                            shutdown_managed_hooks(
                                &mut authorization_event,
                                &thread_ready,
                                &thread_shutdown,
                            );
                            break;
                        }
                        continue;
                    }
                    if let Ok(mut pause) = thread_pause_reason.write() {
                        // The panel prioritizes pause messages over failures.
                        // Clear stale restart notices before attempting recovery.
                        *pause = None;
                    }
                    let authorization_ready = if enabled {
                        if authorization_event.as_ref().is_some_and(|event| {
                            (unsafe { WaitForSingleObject(*event, 0) }) != WAIT_OBJECT_0
                        }) {
                            revoke_hook_authorization_event(&mut authorization_event);
                            let _ = cooperative_shutdown_for_processes(&process_ids);
                        }
                        if authorization_event.is_none() {
                            let grant_if_enabled = || {
                                let current = config.read().map_err(|error| error.to_string())?;
                                if should_enable_hook(&current) {
                                    create_hook_authorization_event()
                                } else {
                                    Err("Explorer 接管已按设置停用".to_string())
                                }
                            };
                            let grant = grant_if_enabled().or_else(|_| {
                                let _ = cooperative_shutdown_for_processes(&process_ids);
                                grant_if_enabled()
                            });
                            match grant {
                                Ok(event) => authorization_event = Some(event),
                                Err(error) => {
                                    thread_ready.store(false, Ordering::Release);
                                    set_process_coverage(&thread_coverage, 0, process_ids.len());
                                    set_error(&thread_error, Some(error));
                                }
                            }
                        }
                        authorization_event.is_some()
                    } else {
                        // Reset before closing: a timed-out LoadLibrary worker that
                        // already opened the event observes revocation too.
                        revoke_hook_authorization_event(&mut authorization_event);
                        false
                    };
                    // `Drop` can race with the short window between the loop's first check
                    // and event creation. Recheck after creation so shutdown can never publish
                    // a fresh authorization event after the synchronous revocation step.
                    if thread_stopping.load(Ordering::Acquire) {
                        shutdown_managed_hooks(
                            &mut authorization_event,
                            &thread_ready,
                            &thread_shutdown,
                        );
                        break;
                    }
                    if thread_shutdown.is_shutting_down() {
                        revoke_hook_authorization_event(&mut authorization_event);
                        thread_ready.store(false, Ordering::Release);
                        continue;
                    }

                    if enabled && authorization_ready {
                        retry_states.retain(|pid, _| process_ids.contains(pid));
                        let observed_missing = missing_ready_events(&process_ids);
                        let observed_ready =
                            observed_ready_processes(&process_ids, &observed_missing);
                        for process_id in &observed_ready {
                            // A hook can publish after an injector timeout. Once a live
                            // ready event is observed, stale retry/exhaustion state must
                            // not suppress a later recovery if that hook self-unloads.
                            retry_states.remove(process_id);
                        }
                        managed_processes = observed_ready.clone();
                        let plan =
                            refresh_plan(&process_ids, &observed_ready, startup_refresh_pending);
                        startup_refresh_pending = false;

                        let now = Instant::now();
                        let stale = plan.eject;
                        let mut current_desktop = desktop_pid;
                        for process_id in plan.inject {
                            let retry = retry_states.entry(process_id).or_default();
                            retry.observe_instance(current_explorer_instance(process_id));
                            if !retry.can_attempt(now) {
                                continue;
                            }
                            if !capture_grant_live(authorization_event, &thread_shutdown, &thread_stopping) {
                                break;
                            }
                            // Previous attempts may have waited several seconds.
                            // Stop walking a stale snapshot after a shell change.
                            current_desktop = desktop_shell_process_id();
                            if current_desktop != desktop_pid {
                                break;
                            }
                            let refresh_result = match observe_bridge(process_id) {
                                Ok(BridgeState::Ready) => Ok("已确认本构建桥接就绪".to_string()),
                                Ok(BridgeState::Parked) => resume_resident_hook(process_id),
                                Ok(BridgeState::Vacant) if stale.contains(&process_id) => {
                                    match run_injector_for_process(true, process_id, &thread_shutdown) {
                                        Ok(_) => {
                                            current_desktop = desktop_shell_process_id();
                                            if current_desktop != desktop_pid
                                                || !capture_grant_live(authorization_event, &thread_shutdown, &thread_stopping)
                                            {
                                                break;
                                            }
                                            // Cleanup can span a late publication. Never start
                                            // another attempt on top of a resident worker.
                                            match observe_bridge(process_id) {
                                                Ok(BridgeState::Vacant) =>
                                                    run_injector_for_process(false, process_id, &thread_shutdown),
                                                Ok(BridgeState::Ready) => Ok("本构建桥接已就绪".into()),
                                                Ok(other) => Err(not_ready_reason(other)),
                                                Err(error) => Err(BridgeFailure::blocked(error)),
                                            }
                                        }
                                        Err(error) => Err(error),
                                    }
                                }
                                Ok(BridgeState::Vacant) => run_injector_for_process(false, process_id, &thread_shutdown),
                                Ok(state) => Err(not_ready_reason(state)),
                                Err(error) => Err(BridgeFailure::blocked(error)),
                            };
                            current_desktop = desktop_shell_process_id();
                            if current_desktop != desktop_pid {
                                break;
                            }
                            match refresh_result.and_then(|detail| verify_ready_event(process_id).map(|_| detail)) {
                                Ok(detail) => {
                                    managed_processes.push(process_id);
                                    retry_states.remove(&process_id);
                                    log::debug!("Explorer PID {process_id} hook updated: {detail}");
                                }
                                Err(mut failure) => {
                                    // Compare only after a failure. Different elevation is
                                    // context, never proof that Windows denied this request.
                                    if retry.failures == 0 {
                                        if let Some(hint) = elevation_hint(process_id) {
                                            failure.detail.push_str(hint);
                                        }
                                        log::warn!("event=bridge_first_failure pid={process_id} build={} error={}",
                                            crate::ipc::hook_build_id(), failure.detail);
                                    }
                                    retry.note_failure(Instant::now(), failure);
                                }
                            }
                        }
                        managed_processes.sort_unstable();
                        managed_processes.dedup();

                        let mut missing = Vec::new();
                        if current_desktop == desktop_pid {
                            missing = missing_ready_events(&process_ids);
                            managed_processes = observed_ready_processes(&process_ids, &missing);
                            current_desktop = desktop_shell_process_id();
                        }
                        if current_desktop != desktop_pid {
                            // Count even a short-lived replacement seen only at
                            // the end of this batch, not again on the next poll.
                            let reason = desktop.observe(current_desktop, Instant::now())
                                .unwrap_or(ExplorerPauseReason::Restarting);
                            pause_for_desktop(&mut authorization_event, &process_ids, reason, current_desktop);
                        } else if !capture_grant_live(authorization_event, &thread_shutdown, &thread_stopping) {
                            thread_ready.store(false, Ordering::Release);
                            set_process_coverage(&thread_coverage, 0, process_ids.len());
                        } else if missing.is_empty() {
                            set_process_coverage(&thread_coverage, process_ids.len(), process_ids.len());
                            thread_ready.store(true, Ordering::Release);
                            set_error(&thread_error, None);
                            if let Ok(mut pause) = thread_pause_reason.write() {
                                *pause = None;
                            }
                        } else {
                            set_process_coverage(&thread_coverage, managed_processes.len(), process_ids.len());
                            thread_ready.store(false, Ordering::Release);
                            let details = missing.iter().map(|pid| {
                                retry_states.get(pid).and_then(|state| state.report(*pid))
                                    .unwrap_or_else(|| format!("PID {pid} 尚未确认本构建桥接就绪，当前使用 Windows 文件操作"))
                            }).collect::<Vec<_>>();
                            set_error(&thread_error, Some(details.join("；")));
                        }
                        disabled_cleanup_done = false;
                        disabled_cleanup_retry.reset();
                    } else if enabled {
                        thread_ready.store(false, Ordering::Release);
                    } else {
                        if should_attempt_disabled_cleanup(
                            !managed_processes.is_empty(),
                            disabled_cleanup_done,
                        ) && disabled_cleanup_retry.can_attempt(Instant::now())
                        {
                            let targets = explorer_process_ids();
                            if let Err(error) = eject_explorer_processes(&targets, &thread_shutdown) {
                                log::warn!("Failed to eject Explorer Shell hook: {error}");
                                disabled_cleanup_retry.record_failure(Instant::now());
                                set_error(
                                    &thread_error,
                                    Some(format!(
                                        "{error}；桥接已禁用，将在退避后复核停用状态"
                                    )),
                                );
                                // Keep the known PID set and cleanup_done=false so a
                                // cooperative DLL that finishes draining later is
                                // observed and cleaned on the next bounded retry.
                                disabled_cleanup_done = false;
                                thread_stop_confirmed.store(false, Ordering::Release);
                            } else {
                                managed_processes.clear();
                                disabled_cleanup_done = true;
                                set_process_coverage(&thread_coverage, 0, 0);
                                thread_stop_confirmed.store(true, Ordering::Release);
                                disabled_cleanup_retry.reset();
                                set_error(&thread_error, None);
                            }
                        }
                        thread_ready.store(false, Ordering::Release);
                    }

                    if stop_rx.recv_timeout(REFRESH_INTERVAL).is_ok() {
                        shutdown_managed_hooks(
                            &mut authorization_event,
                            &thread_ready,
                            &thread_shutdown,
                        );
                        break;
                    }
                }
                };
                run_lifecycle();
                let _ = finished_tx.send(());
            })
            .map_err(|error| Error::ProcessError(format!("start Shell hook manager: {error}")))?;

        Ok(Self {
            ready,
            process_coverage,
            stop_confirmed,
            last_error,
            pause_reason,
            stopping,
            shutdown,
            stop: Some(stop_tx),
            finished: Some(Mutex::new(finished_rx)),
            thread: Some(thread),
        })
    }

    pub fn is_ready(&self) -> bool {
        !self.stopping.load(Ordering::Acquire)
            && !self.shutdown.is_shutting_down()
            && self.ready.load(Ordering::Acquire)
    }

    /// Number of ready processes and total number of observed Explorer targets.
    pub fn process_coverage(&self) -> (usize, usize) {
        if self.stopping.load(Ordering::Acquire) || self.shutdown.is_shutting_down() {
            return (0, 0);
        }
        let snapshot = self.process_coverage.load(Ordering::Acquire);
        ((snapshot >> 32) as usize, (snapshot as u32) as usize)
    }

    pub fn is_stop_confirmed(&self) -> bool {
        self.stop_confirmed.load(Ordering::Acquire)
    }

    /// Reset an existing authorization synchronously while applying config.
    pub fn revoke_capture_authorization() {
        revoke_named_hook_authorization_event();
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.read().ok().and_then(|value| value.clone())
    }

    pub fn pause_reason(&self) -> Option<ExplorerPauseReason> {
        self.pause_reason.read().ok().and_then(|reason| *reason)
    }

    /// Starts the irreversible shutdown path before Tauri begins tearing down
    /// its event loop. It is safe to call from ExitRequested, Exit, Drop, or a
    /// native WM_QUERYENDSESSION handler.
    pub fn begin_shutdown(&self) {
        set_process_coverage(&self.process_coverage, 0, 0);
        self.stop_confirmed.store(false, Ordering::Release);
        self.shutdown.begin_shutdown();
        self.stopping.store(true, Ordering::Release);
        if let Some(stop) = &self.stop {
            let _ = stop.send(());
        }
    }
}

fn set_process_coverage(coverage: &AtomicU64, ready: usize, total: usize) {
    coverage.store(((ready as u64) << 32) | (total as u64), Ordering::Release);
}

impl Drop for ExplorerShellHookManager {
    fn drop(&mut self) {
        // Revoke authorization synchronously before waiting for the lifecycle thread. If an
        // injector is currently inside a bounded wait, Explorer still fails open immediately
        // instead of accepting a new hook during application or Windows shutdown.
        self.begin_shutdown();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let completed = self
            .finished
            .take()
            .and_then(|finished| {
                finished
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recv_timeout(SHUTDOWN_MANAGER_JOIN_TIMEOUT)
                    .ok()
            })
            .is_some();
        if let Some(thread) = self.thread.take() {
            if completed {
                let _ = thread.join();
            } else {
                // The detached lifecycle thread can only send cooperative
                // events now; the shared coordinator has already closed every
                // injector spawn path. Do not hold Windows shutdown hostage.
                log::warn!(
                    target: "fluentcopy.shutdown",
                    "event=hook_manager_join_timeout timeout_ms={} action=fail_open_detach",
                    SHUTDOWN_MANAGER_JOIN_TIMEOUT.as_millis()
                );
                drop(thread);
            }
        }
    }
}

fn eject_explorer_processes(
    process_ids: &[u32],
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, String> {
    run_injector_for_processes(true, process_ids, shutdown)
}

fn run_injector_for_processes(
    eject: bool,
    process_ids: &[u32],
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, String> {
    if process_ids.is_empty() {
        return Ok(String::new());
    }
    // This gate lives at the batch boundary as well as the actual spawn
    // boundary below. During Windows shutdown we still broadcast the
    // cooperative event, but deliberately never discover or launch an
    // injector as a fallback.
    if shutdown.is_shutting_down() {
        if eject {
            return cooperative_shutdown_for_processes(process_ids);
        }
        log::info!(
            target: "fluentcopy.shutdown",
            "event=injector_spawn_skipped operation=inject pids=?process_ids reason=shutting_down"
        );
        return Err("Windows 正在退出；已禁止启动 fluent-injector.exe".to_string());
    }
    let summary = if eject {
        run_two_phase_process_batch(
            process_ids,
            signal_hook_shutdown_event,
            |process_id, signal_result| {
                // Artifact discovery belongs to the wait phase. Even if the
                // portable files were moved or removed, every published hook is
                // still offered its cooperative shutdown event first.
                finish_process_eject(process_id, signal_result, shutdown)
            },
        )
    } else {
        let (injector, hook) = bridge_components(false)?;
        // This path is currently used one PID at a time, but retain independent
        // per-PID budgets if a future caller batches injection.
        run_two_phase_process_batch(
            process_ids,
            |_| Ok(false),
            |process_id, _| {
                run_injector_with_timeout(
                    &injector,
                    &hook,
                    false,
                    process_id,
                    INJECTOR_TIMEOUT,
                    shutdown,
                )
            },
        )
    };
    finalize_process_summary(summary)
}

fn cooperative_shutdown_for_processes(process_ids: &[u32]) -> std::result::Result<String, String> {
    // One batch deadline, not a fresh 150 ms for each Explorer process.
    let deadline = Instant::now() + SHUTDOWN_READY_EVENT_DRAIN_TIMEOUT;
    let summary = run_two_phase_process_batch(
        process_ids,
        signal_hook_shutdown_event,
        |process_id, signal_result| {
            let detail = match signal_result {
                Ok(true) => match wait_until_hook_inactive(
                    process_id,
                    deadline.saturating_duration_since(Instant::now()),
                    None,
                ) {
                    Ok(()) => "cooperative shutdown acknowledged".to_string(),
                    Err(error) => {
                        log::warn!(
                            target: "fluentcopy.shutdown",
                            "event=hook_cooperative_drain_timeout pid={process_id} timeout_ms={} error={error} action=fail_open",
                            SHUTDOWN_READY_EVENT_DRAIN_TIMEOUT.as_millis()
                        );
                        "cooperative shutdown timed out; fail-open without injector".to_string()
                    }
                },
                Ok(false) => {
                    log::info!(
                        target: "fluentcopy.shutdown",
                        "event=hook_shutdown_event_absent pid={process_id} action=fail_open_without_injector"
                    );
                    "no cooperative hook event; fail-open without injector".to_string()
                }
                Err(error) => {
                    log::warn!(
                        target: "fluentcopy.shutdown",
                        "event=hook_shutdown_event_failed pid={process_id} error={error} action=fail_open_without_injector"
                    );
                    "cooperative event failed; fail-open without injector".to_string()
                }
            };
            Ok(detail)
        },
    );
    finalize_process_summary(summary)
}

fn signal_hook_shutdown_event(process_id: u32) -> std::result::Result<bool, String> {
    let name = crate::ipc::hook_shutdown_event_name(process_id);
    let Some(shutdown) = open_bridge_event(&name, EVENT_MODIFY_STATE)? else {
        return Ok(false);
    };
    let parked_name = crate::ipc::hook_parked_event_name(process_id);
    // Always request shutdown, even if clearing an earlier acknowledgement
    // failed. In that case a signalled parked marker cannot confirm this stop.
    let reset = open_bridge_event(&parked_name, EVENT_MODIFY_STATE).and_then(|parked| {
        let Some(parked) = parked else { return Ok(()) };
        let result = unsafe { ResetEvent(parked) };
        unsafe {
            let _ = CloseHandle(parked);
        }
        result.map_err(|error| event_access_error(&parked_name, error.code()))
    });
    let result = unsafe { SetEvent(shutdown) };
    unsafe {
        let _ = CloseHandle(shutdown);
    }
    result.map_err(|error| event_access_error(&name, error.code()))?;
    reset?;
    Ok(true)
}

fn open_bridge_event(
    name: &str,
    access: windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS,
) -> std::result::Result<Option<HANDLE>, String> {
    let wide = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    match unsafe { OpenEventW(access, false, PCWSTR(wide.as_ptr())) } {
        Ok(handle) => Ok(Some(handle)),
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) =>
        {
            Ok(None)
        }
        Err(error) => Err(event_access_error(name, error.code())),
    }
}

fn event_access_error(name: &str, code: windows::core::HRESULT) -> String {
    let detail = if code
        == windows::core::HRESULT::from_win32(windows::Win32::Foundation::ERROR_ACCESS_DENIED.0)
    {
        "访问被拒绝，请核对 FluentCopy 与资源管理器的运行权限"
    } else {
        "事件状态无法核实，请保留错误码"
    };
    format!("{detail}（{name}，0x{:08X}）", code.0 as u32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeState {
    Vacant,
    Starting,
    Ready,
    Parked,
    Stopping,
    NativeOnly,
    Unidentified,
}

fn classify_bridge(
    ready: Option<bool>,
    resident: Option<bool>,
    parked: Option<bool>,
    shutdown: Option<bool>,
    resume_exists: bool,
) -> BridgeState {
    use BridgeState::*;
    match (ready, resident, parked, shutdown, resume_exists) {
        (_, _, _, Some(true), _) => Stopping,
        (Some(true), Some(true), Some(false), Some(false), true) => Ready,
        (None, Some(true), Some(true), Some(false), true) => Parked,
        // Failed installation or a failed worker wait can leave only these
        // two manual markers. Neither identifies the build or the cause.
        (None, Some(true), Some(true), None, false) => NativeOnly,
        (None, None, None, None, false) => Vacant,
        (_, Some(true), _, _, false) => Unidentified,
        _ => Starting,
    }
}

fn observe_bridge(pid: u32) -> std::result::Result<BridgeState, String> {
    // Resume is auto-reset. A zero-time wait could steal a notification.
    let resume = open_bridge_event(
        &crate::ipc::hook_resume_event_name(pid),
        SYNCHRONIZATION_SYNCHRONIZE,
    )?;
    if let Some(handle) = resume {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
    let resident = probe_bridge_event(crate::ipc::hook_resident_event_name(pid))?;
    let parked = probe_bridge_event(crate::ipc::hook_parked_event_name(pid))?;
    let shutdown = probe_bridge_event(crate::ipc::hook_shutdown_event_name(pid))?;
    let ready = probe_bridge_event(crate::ipc::hook_ready_event_name(pid))?;
    Ok(classify_bridge(
        ready,
        resident,
        parked,
        shutdown,
        resume.is_some(),
    ))
}

fn not_ready_reason(state: BridgeState) -> BridgeFailure {
    match state {
        BridgeState::NativeOnly => BridgeFailure::blocked(
            "桥接仅保留停用标记，未发现工作线程的控制事件。可能在初始化或运行期间退出，请保留桥接日志".into()),
        BridgeState::Unidentified => BridgeFailure::blocked(
            "检测到驻留桥接，但缺少本构建的恢复信号，无法确认驻留版本。请核对安装目录和构建编号".into()),
        BridgeState::Parked => BridgeFailure::temporary("本构建桥接仍处于停用状态，尚未确认恢复".into()),
        BridgeState::Stopping => BridgeFailure::temporary("桥接正在停用，等待停用完成".into()),
        BridgeState::Starting => BridgeFailure::temporary("桥接信号尚不完整，未确认初始化完成".into()),
        BridgeState::Vacant => BridgeFailure::temporary("未观察到桥接就绪信号，请核对安装组件与启动日志".into()),
        BridgeState::Ready => BridgeFailure::temporary("桥接状态已变化，等待重新核对".into()),
    }
}

fn resume_resident_hook(process_id: u32) -> std::result::Result<String, BridgeFailure> {
    let name = crate::ipc::hook_resume_event_name(process_id);
    let Some(event) =
        open_bridge_event(&name, EVENT_MODIFY_STATE).map_err(BridgeFailure::blocked)?
    else {
        return Err(BridgeFailure::temporary(
            "本构建的恢复事件已消失，等待重新核对".into(),
        ));
    };
    let result = unsafe { SetEvent(event) };
    unsafe {
        let _ = CloseHandle(event);
    }
    result
        .map(|_| "已请求恢复同一构建的 Explorer 桥接".to_string())
        .map_err(|error| BridgeFailure::blocked(event_access_error(&name, error.code())))
}

fn finish_process_eject(
    process_id: u32,
    signal_result: std::result::Result<bool, String>,
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, String> {
    if shutdown.is_shutting_down() {
        return cooperative_shutdown_for_processes(&[process_id]);
    }
    let deadline = Instant::now() + LIFECYCLE_BATCH_TIMEOUT;
    let mut prior_error = None;

    match signal_result {
        Ok(true) => {
            if let Err(error) = wait_until_hook_inactive(
                process_id,
                READY_EVENT_DRAIN_TIMEOUT.min(LIFECYCLE_BATCH_TIMEOUT),
                Some(shutdown),
            ) {
                if shutdown.is_shutting_down() {
                    return cooperative_shutdown_for_processes(&[process_id]);
                }
                prior_error = Some(error);
            }
        }
        Ok(false) => {}
        Err(error) => return Err(error),
    }

    if probe_bridge_event(crate::ipc::hook_resident_event_name(process_id))? == Some(true) {
        if let Some(error) = prior_error {
            return Err(error);
        }
        wait_until_hook_inactive(process_id, Duration::ZERO, Some(shutdown))?;
        return Ok("Explorer 已停用接管，桥接模块保留为原生透传".to_string());
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(prior_error.unwrap_or_else(|| "该 PID 生命周期操作已超时".to_string()));
    }
    let (injector, hook) = bridge_components(true)?;
    match run_injector_with_timeout(
        &injector,
        &hook,
        true,
        process_id,
        remaining.min(INJECTOR_TIMEOUT),
        shutdown,
    ) {
        Ok(detail) => Ok(detail),
        Err(error) => Err(match prior_error {
            Some(prior_error) => format!("{prior_error}；{error}"),
            None => error,
        }),
    }
}

fn wait_until_hook_inactive(
    process_id: u32,
    timeout: Duration,
    shutdown: Option<&ShutdownCoordinator>,
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let inactive = if probe_bridge_event(crate::ipc::hook_resident_event_name(process_id))?
            == Some(true)
        {
            probe_bridge_event(crate::ipc::hook_parked_event_name(process_id))? == Some(true)
        } else {
            probe_bridge_event(crate::ipc::hook_shutdown_event_name(process_id))?.is_none()
        };
        if inactive {
            return Ok(());
        }
        if shutdown.is_some_and(ShutdownCoordinator::is_shutting_down) {
            return Err("Windows 正在退出；停止等待 hook ready event".to_string());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Explorer 在 {} 秒内未确认停用接管",
                timeout.as_secs_f32()
            ));
        }
        std::thread::sleep(
            Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn run_injector_for_process(
    eject: bool,
    process_id: u32,
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, BridgeFailure> {
    if shutdown.is_shutting_down() {
        return run_injector_for_processes(eject, &[process_id], shutdown)
            .map_err(BridgeFailure::temporary);
    }
    let (injector, hook) = bridge_components(eject).map_err(BridgeFailure::blocked)?;
    run_injector(&injector, &hook, eject, process_id, shutdown).map_err(BridgeFailure::temporary)
}

fn capture_grant_live(
    grant: Option<HANDLE>,
    shutdown: &ShutdownCoordinator,
    stopping: &AtomicBool,
) -> bool {
    !stopping.load(Ordering::Acquire)
        && !shutdown.is_shutting_down()
        && grant.is_some_and(|event| unsafe { WaitForSingleObject(event, 0) } == WAIT_OBJECT_0)
}

fn current_explorer_instance(pid: u32) -> Option<u64> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let marker = explorer_instance_marker(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    marker
}

fn token_elevation(process: HANDLE) -> Option<bool> {
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result.ok().map(|_| elevation.TokenIsElevated != 0)
}

fn elevation_hint(pid: u32) -> Option<&'static str> {
    let host = token_elevation(unsafe { windows::Win32::System::Threading::GetCurrentProcess() })?;
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let explorer = explorer_instance_marker(process).and_then(|_| token_elevation(process));
    unsafe {
        let _ = CloseHandle(process);
    }
    match (host, explorer?) {
        (true, false) => Some("。FluentCopy 以管理员身份运行，资源管理器未提升。可退出 FluentCopy 后以普通方式重新打开"),
        (false, true) => Some("。资源管理器已提升，FluentCopy 未提升。请核对两个进程的运行方式"),
        _ => None,
    }
}

fn run_injector(
    injector: &Path,
    hook: &Path,
    eject: bool,
    process_id: u32,
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, String> {
    run_injector_with_timeout(
        injector,
        hook,
        eject,
        process_id,
        INJECTOR_TIMEOUT,
        shutdown,
    )
}

fn run_injector_with_timeout(
    injector: &Path,
    hook: &Path,
    eject: bool,
    process_id: u32,
    timeout: Duration,
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<String, String> {
    let Some(_spawn_permit) = shutdown.try_begin_injector_spawn() else {
        log::info!(
            target: "fluentcopy.shutdown",
            "event=injector_spawn_skipped operation={} pid={process_id} reason=shutting_down",
            if eject { "eject" } else { "inject" }
        );
        return Err("Windows 正在退出；已禁止启动 fluent-injector.exe".to_string());
    };
    let expected_instance = {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
            .map_err(|error| format!("无法核对 Explorer 进程 {process_id}：{error}"))?;
        let marker = explorer_instance_marker(process);
        unsafe {
            let _ = CloseHandle(process);
        }
        marker.ok_or_else(|| format!("进程 {process_id} 已更换或不是当前会话的 Explorer"))?
    };
    let mut command = Command::new(injector);
    command
        .arg("--pid")
        .arg(process_id.to_string())
        .arg("--explorer-instance")
        .arg(expected_instance.to_string())
        .arg("--dll")
        .arg(hook)
        // This only suppresses a console window for a healthy child process.
        // Shutdown safety comes from the coordinator gate above; it does not
        // rely on CREATE_NO_WINDOW to hide loader failure dialogs.
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if eject {
        command.arg("--eject");
    }
    // Shutdown may have arrived while arguments/pipes were being prepared.
    // Refuse even a previously admitted launch if it has not entered the OS.
    if shutdown.is_shutting_down() {
        return Err("Windows 正在退出；已取消待启动的 fluent-injector.exe".to_string());
    }
    #[cfg(test)]
    INJECTOR_SPAWN_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    let child = command
        .spawn()
        .map_err(|error| format!("启动 Explorer 注入器失败：{error}"))?;
    drop(_spawn_permit);
    let output = wait_for_child_output(child, timeout, shutdown)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn wait_for_child_output(
    mut child: Child,
    timeout: Duration,
    shutdown: &ShutdownCoordinator,
) -> std::result::Result<Output, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if shutdown.is_shutting_down() => {
                let _ = child.kill();
                log::warn!(
                    target: "fluentcopy.shutdown",
                    "event=injector_wait_interrupted reason=shutting_down action=fail_open"
                );
                return Err("Windows 正在退出；已停止等待 fluent-injector.exe".to_string());
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "子进程等待超时（{} 秒），已终止",
                    timeout.as_secs_f32()
                ));
            }
            Err(error) => return Err(format!("等待子进程失败：{error}")),
        }
    }
    child
        .wait_with_output()
        .map_err(|error| format!("读取子进程结果失败：{error}"))
}

fn verify_ready_event(process_id: u32) -> std::result::Result<(), BridgeFailure> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = observe_bridge(process_id).map_err(BridgeFailure::blocked)?;
        if state == BridgeState::Ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(not_ready_reason(state));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn missing_ready_events(process_ids: &[u32]) -> Vec<u32> {
    process_ids
        .iter()
        .filter(|pid| !matches!(observe_bridge(**pid), Ok(BridgeState::Ready)))
        .copied()
        .collect()
}

fn probe_bridge_event(event_name: String) -> std::result::Result<Option<bool>, String> {
    let Some(event) = open_bridge_event(&event_name, SYNCHRONIZATION_SYNCHRONIZE)? else {
        return Ok(None);
    };
    unsafe {
        let status = WaitForSingleObject(event, 0);
        let error = (status == windows::Win32::Foundation::WAIT_FAILED).then(|| GetLastError());
        let _ = CloseHandle(event);
        match status {
            WAIT_OBJECT_0 => Ok(Some(true)),
            WAIT_TIMEOUT => Ok(Some(false)),
            _ => Err(format!(
                "无法核验桥接事件 {event_name}（{status:?}，{error:?}）"
            )),
        }
    }
}

/// Cache the mapped image outside the installation or portable folder.
pub fn stage_resident_hook(source: &Path) -> std::result::Result<PathBuf, String> {
    let stage = || -> std::io::Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| std::io::Error::other("LOCALAPPDATA is unavailable"))?;
        let image = std::fs::read(source)?;
        let digest = format!("{:x}", Sha256::digest(&image));
        // The registered installer and portable files remain replaceable while
        // the mapped image is retained by Explorer.
        let directory = base.join("FluentCopyBridgeCache").join(digest);
        std::fs::create_dir_all(&directory)?;
        let target = directory.join("fluent_hook.dll");
        if let Ok(existing) = std::fs::read(&target) {
            if existing == image {
                return Ok(target);
            }
            return Err(std::io::Error::other(
                "the cached bridge binary differs from the package",
            ));
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = directory.join(format!("staging-{}-{time}.dll", std::process::id()));
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let written = output.write_all(&image);
        drop(output);
        let moved = written.and_then(|_| {
            let from = temp
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            let to = target
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            unsafe {
                MoveFileExW(
                    PCWSTR(from.as_ptr()),
                    PCWSTR(to.as_ptr()),
                    MOVE_FILE_FLAGS(0),
                )
            }
            .map_err(std::io::Error::other)
        });
        if let Err(error) = moved {
            let _ = std::fs::remove_file(&temp);
            if std::fs::read(&target).ok().as_deref() != Some(image.as_slice()) {
                return Err(error);
            }
        }
        Ok(target)
    };
    stage().map_err(|error| format!("无法准备 Explorer 桥接缓存，已保留 Windows 原生操作：{error}"))
}

fn explorer_process_ids() -> Vec<u32> {
    unsafe {
        let current_session = process_session_id(GetCurrentProcessId());
        let system_explorer = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map(|root| root.join("explorer.exe"));
        let (Some(current_session), Some(system_explorer)) = (current_session, system_explorer)
        else {
            return Vec::new();
        };
        let snapshot = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(snapshot) => snapshot,
            Err(_) => return Vec::new(),
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_err() {
            let _ = CloseHandle(snapshot);
            return Vec::new();
        }
        let mut process_ids = Vec::new();
        loop {
            let name = String::from_utf16_lossy(
                &entry
                    .szExeFile
                    .iter()
                    .take_while(|value| **value != 0)
                    .copied()
                    .collect::<Vec<_>>(),
            );
            if name.eq_ignore_ascii_case("explorer.exe") {
                let process_id = entry.th32ProcessID;
                if let (Some(session_id), Some(image_path)) = (
                    process_session_id(process_id),
                    process_image_path(process_id),
                ) {
                    if is_current_shell_candidate(
                        session_id,
                        current_session,
                        &image_path,
                        &system_explorer,
                    ) {
                        process_ids.push(process_id);
                    }
                }
            }
            if Process32NextW(snapshot, &mut entry).is_err() {
                break;
            }
        }
        let _ = CloseHandle(snapshot);
        process_ids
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
    let image = process_image_path_for_handle(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    image
}

fn process_image_path_for_handle(process: HANDLE) -> Option<PathBuf> {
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
    result.ok()?;
    buffer.truncate(length as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&buffer)))
}

/// Identifies an Explorer instance by its image, session and creation time.
/// The caller must keep this same process handle for any subsequent operation.
pub fn explorer_instance_marker(process: HANDLE) -> Option<u64> {
    let system_explorer = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())?
        .join("explorer.exe");
    let process_id = unsafe { GetProcessId(process) };
    let process_session = process_session_id(process_id)?;
    let current_session = process_session_id(unsafe { GetCurrentProcessId() })?;
    let image = process_image_path_for_handle(process)?;
    if !is_current_shell_candidate(process_session, current_session, &image, &system_explorer) {
        return None;
    }
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn is_current_shell_candidate(
    process_session: u32,
    current_session: u32,
    image_path: &Path,
    system_explorer: &Path,
) -> bool {
    process_session == current_session
        && image_path
            .to_string_lossy()
            .eq_ignore_ascii_case(&system_explorer.to_string_lossy())
}

#[derive(serde::Deserialize)]
struct ComponentManifest {
    schema_version: u32,
    release_version: String,
    target: String,
    profile: String,
    #[serde(default, alias = "build_id")]
    bridge_build_id: Option<String>,
    components: Vec<ComponentDigest>,
}

#[derive(serde::Deserialize)]
struct ComponentDigest {
    path: String,
    sha256: String,
}

const INJECTOR_NAME: &str = "fluent-injector.exe";
const HOOK_NAME: &str = "fluent_hook.dll";

fn component_directory(exe: &Path, packaged: bool) -> std::result::Result<PathBuf, String> {
    let parent = exe
        .parent()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| "无法确认 FluentCopy 程序目录".to_string())?;
    // Distribution builds never consult the launch directory or ancestor trees.
    // A local Cargo build uses only its sibling pair if no resources are present.
    let resources = parent.join("resources");
    if packaged
        || !matches!(resources.symlink_metadata(), Err(ref error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        Ok(resources)
    } else {
        Ok(parent.to_path_buf())
    }
}

fn read_component(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || metadata.len() > max_bytes
    {
        return Err(std::io::Error::other(
            "组件不是普通文件、是重解析点或超过大小限制",
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::other("组件大小异常"));
    }
    Ok(bytes)
}

fn parse_component_manifest(
    bytes: &[u8],
    build_id: &str,
) -> std::result::Result<ComponentManifest, String> {
    let manifest: ComponentManifest = serde_json::from_slice(bytes)
        .map_err(|error| format!("桥接组件清单格式无效（{error}）"))?;
    if manifest.schema_version != 1
        || manifest.release_version != env!("CARGO_PKG_VERSION")
        || manifest.profile != "release"
        || manifest.target != "x86_64-pc-windows-msvc"
        || manifest.components.len() != 2
    {
        return Err("桥接组件清单与当前版本或平台不匹配".into());
    }
    if let Some(id) = manifest
        .bridge_build_id
        .as_deref()
        .filter(|id| *id != build_id)
    {
        if !id.is_empty()
            && id.len() <= 64
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!(
                "安装目录的桥接组件清单来自其他构建（清单 {id}，主程序 {build_id}）"
            ));
        }
        return Err("安装目录的桥接组件清单构建标识无效".into());
    }
    for name in [INJECTOR_NAME, HOOK_NAME] {
        if !manifest
            .components
            .iter()
            .any(|item| item.path == format!("resources/{name}"))
        {
            return Err(format!("组件清单缺少 {name}"));
        }
    }
    Ok(manifest)
}

fn check_component_image(
    name: &str,
    image: &[u8],
    manifest: Option<&ComponentManifest>,
    build_id: &str,
) -> std::result::Result<(), String> {
    if let Some(manifest) = manifest {
        let expected = format!("resources/{name}");
        let hash = format!("{:x}", Sha256::digest(image));
        if !manifest
            .components
            .iter()
            .any(|item| item.path == expected && item.sha256.eq_ignore_ascii_case(&hash))
        {
            return Err(format!("{name} 与桥接组件清单的 SHA-256 不符"));
        }
    }
    // Same marker contract as package-release.ps1, including schema 1 bundles
    // which predate a separate manifest build ID. This is not a signature check.
    if build_id.is_empty()
        || !image
            .windows(build_id.len())
            .any(|window| window == build_id.as_bytes())
    {
        return Err(format!("{name} 缺少当前构建标识，无法确认组件属于本次安装"));
    }
    Ok(())
}

fn bridge_components(eject: bool) -> std::result::Result<(PathBuf, PathBuf), String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("无法确认 FluentCopy 程序路径（{error}）"))?;
    let packaged = option_env!("FLUENTCOPY_BRIDGE_BUILD_ID").is_some() || !cfg!(debug_assertions);
    let dir = component_directory(&exe, packaged)?;
    let build_id = crate::ipc::hook_build_id();
    let verify = || -> std::result::Result<(), String> {
        let metadata = dir
            .symlink_metadata()
            .map_err(|error| format!("组件目录不可用（{error}）"))?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("组件目录不是普通目录".into());
        }
        let manifest = if packaged || Some(dir.as_path()) != exe.parent() {
            let bytes = read_component(&dir.join("component-manifest.json"), 64 * 1024)
                .map_err(|error| format!("无法读取组件清单（{error}）"))?;
            Some(parse_component_manifest(&bytes, build_id)?)
        } else {
            None
        };
        for name in [INJECTOR_NAME, HOOK_NAME] {
            let image = match read_component(&dir.join(name), 64 * 1024 * 1024) {
                Ok(bytes) => bytes,
                // Existing shutdown protocol uses only the DLL basename. Never
                // substitute a DLL from a different location if the file is gone.
                Err(error)
                    if eject
                        && name == HOOK_NAME
                        && error.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue
                }
                Err(error) => return Err(format!("无法读取 {name}（{error}）")),
            };
            check_component_image(name, &image, manifest.as_ref(), build_id)?;
        }
        Ok(())
    };
    verify().map_err(|reason| format!("{reason}。请使用同一安装包修复 {}", dir.display()))?;
    Ok((dir.join(INJECTOR_NAME), dir.join(HOOK_NAME)))
}

fn set_error(target: &RwLock<Option<String>>, error: Option<String>) {
    if let Ok(mut value) = target.write() {
        *value = error;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_presence_detects_missing_and_restarted_explorer() {
        use ExplorerPauseReason::{Missing, Restarting};
        let mut presence = ExplorerPresence::default();
        let now = Instant::now();
        assert_eq!(presence.observe(Some(10), now), None);
        assert_eq!(presence.observe(None, now), Some(Missing));
        assert_eq!(presence.observe(None, now), Some(Missing));
        assert_eq!(presence.observe(Some(11), now), Some(Restarting));
        assert_eq!(presence.observe(Some(11), now), None);
        // A transient lookup failure and return of the same desktop do not
        // count as a replacement, even immediately after a genuine restart.
        assert_eq!(presence.observe(None, now), Some(Missing));
        assert_eq!(presence.observe(Some(11), now), Some(Restarting));
        assert_eq!(presence.observe(Some(11), now), None);
        let later = now + DESKTOP_RESTART_WINDOW + REFRESH_INTERVAL;
        assert_eq!(presence.observe(Some(12), later), Some(Restarting));
        assert_eq!(presence.observe(Some(12), later), None);
    }

    #[test]
    fn desktop_restart_guard_counts_distinct_changes_and_extends_only_on_replacement() {
        use ExplorerPauseReason::{RepeatedRestarts, Restarting};
        let mut presence = ExplorerPresence::default();
        let now = Instant::now();
        let second = now + DESKTOP_RESTART_WINDOW;
        let third = second + DESKTOP_RESTART_COOLDOWN - REFRESH_INTERVAL;
        assert_eq!(presence.observe(Some(10), now), None);
        assert_eq!(presence.observe(Some(11), now), Some(Restarting));
        assert_eq!(presence.observe(Some(12), second), Some(RepeatedRestarts));
        assert_eq!(presence.observe(Some(12), third), Some(RepeatedRestarts));
        assert_eq!(presence.observe(Some(13), third), Some(RepeatedRestarts));
        let until = third + DESKTOP_RESTART_COOLDOWN;
        assert_eq!(
            presence.observe(None, until - REFRESH_INTERVAL),
            Some(RepeatedRestarts)
        );
        assert_eq!(
            presence.observe(Some(13), until - REFRESH_INTERVAL),
            Some(RepeatedRestarts)
        );
        assert_eq!(presence.observe(Some(13), until), None);
        assert_eq!(presence.observe(Some(14), until), Some(Restarting));
    }

    #[test]
    fn desktop_guard_survives_a_brief_settings_toggle_without_counting_disabled_time() {
        use ExplorerPauseReason::{RepeatedRestarts, Restarting};
        let mut presence = ExplorerPresence::default();
        let now = Instant::now();
        assert_eq!(presence.observe(Some(1), now), None);
        presence.disabled();
        assert_eq!(presence.observe(Some(2), now), None);
        assert_eq!(presence.observe(Some(3), now), Some(Restarting));
        assert_eq!(presence.observe(Some(4), now), Some(RepeatedRestarts));
        presence.disabled();
        assert_eq!(presence.observe(Some(5), now), Some(RepeatedRestarts));
        assert_eq!(
            presence.observe(Some(5), now + DESKTOP_RESTART_COOLDOWN),
            None
        );
    }

    #[test]
    fn session_shutdown_never_waits_for_an_admitted_injector() {
        let shutdown = Arc::new(ShutdownCoordinator::default());
        let permit = shutdown.try_begin_injector_spawn().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker_shutdown = shutdown.clone();
        let worker = std::thread::spawn(move || {
            worker_shutdown.begin_shutdown();
            done_tx.send(()).unwrap();
        });
        // The permit remains held until after this wait. An implementation
        // taking the old creation mutex cannot complete this operation.
        let completed = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
        drop(permit);
        worker.join().unwrap();
        assert!(completed, "shutdown blocked behind injector creation");
        assert!(shutdown.is_shutting_down());
        assert!(shutdown.try_begin_injector_spawn().is_none());
    }

    #[test]
    fn cancelling_session_query_preserves_multiple_in_flight_permits() {
        let shutdown = ShutdownCoordinator::default();
        let first = shutdown.try_begin_injector_spawn().unwrap();
        let second = shutdown.try_begin_injector_spawn().unwrap();
        shutdown.begin_shutdown();
        assert!(shutdown.try_begin_injector_spawn().is_none());
        assert!(shutdown.cancel_pending_shutdown());
        let resumed = shutdown.try_begin_injector_spawn().unwrap();
        drop(resumed);
        drop(first);
        drop(second);
        assert!(shutdown.try_begin_injector_spawn().is_some());
        assert!(shutdown.claim_hook_cleanup());
        assert!(!shutdown.cancel_pending_shutdown());
        assert!(shutdown.is_shutting_down());
    }

    #[test]
    fn many_explorers_share_one_cooperative_shutdown_deadline() {
        let process_ids = (0..8).map(|n| u32::MAX - n).collect::<Vec<_>>();
        let mut handles = Vec::new();
        for process_id in &process_ids {
            for name in [
                crate::ipc::hook_ready_event_name(*process_id),
                crate::ipc::hook_shutdown_event_name(*process_id),
            ] {
                let name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
                handles.push(
                    unsafe { CreateEventW(None, true, true, PCWSTR(name.as_ptr())) }.unwrap(),
                );
            }
        }
        let started = Instant::now();
        let result = cooperative_shutdown_for_processes(&process_ids);
        let elapsed = started.elapsed();
        for handle in handles {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        let summary = result.unwrap();
        assert!(summary.contains("fail-open"));
        assert!(
            elapsed < Duration::from_millis(700),
            "batch took {elapsed:?}"
        );
    }

    #[test]
    fn shutting_down_true_never_spawns_injector() {
        INJECTOR_SPAWN_ATTEMPTS.store(0, Ordering::SeqCst);
        let shutdown = ShutdownCoordinator::default();
        assert!(shutdown.begin_shutdown());

        let error = run_injector_with_timeout(
            Path::new(r"Z:\missing\fluent-injector.exe"),
            Path::new(r"Z:\missing\fluent_hook.dll"),
            false,
            42,
            Duration::from_millis(1),
            &shutdown,
        )
        .unwrap_err();

        assert!(error.contains("禁止启动"));
        assert_eq!(INJECTOR_SPAWN_ATTEMPTS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn exit_requested_exit_and_drop_claim_cleanup_once() {
        let shutdown = ShutdownCoordinator::default();
        // ExitRequested marks the coordinator; Exit and manager Drop can both
        // repeat the call without running a second cleanup transaction.
        assert!(shutdown.begin_shutdown());
        assert!(!shutdown.begin_shutdown());
        assert!(shutdown.claim_runtime_cleanup());
        assert!(!shutdown.claim_runtime_cleanup());
        assert!(shutdown.claim_hook_cleanup());
        assert!(!shutdown.claim_hook_cleanup());
        assert!(shutdown.try_begin_injector_spawn().is_none());
    }

    #[test]
    fn cancelled_query_end_session_reopens_only_an_unclaimed_shutdown_gate() {
        let shutdown = ShutdownCoordinator::default();
        assert!(shutdown.begin_shutdown());
        assert!(shutdown.cancel_pending_shutdown());
        assert!(!shutdown.is_shutting_down());
        assert!(shutdown.try_begin_injector_spawn().is_some());

        shutdown.begin_shutdown();
        assert!(shutdown.claim_runtime_cleanup());
        assert!(!shutdown.cancel_pending_shutdown());
    }

    #[test]
    fn multi_explorer_pid_shutdown_broadcast_never_spawns_injector() {
        INJECTOR_SPAWN_ATTEMPTS.store(0, Ordering::SeqCst);
        let shutdown = ShutdownCoordinator::default();
        shutdown.begin_shutdown();

        let summary = run_injector_for_processes(true, &[101, 202], &shutdown).unwrap();

        assert!(summary.contains("PID 101"));
        assert!(summary.contains("PID 202"));
        assert_eq!(INJECTOR_SPAWN_ATTEMPTS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn normal_multi_explorer_batch_admits_concurrent_injector_permits() {
        let shutdown = ShutdownCoordinator::default();
        let active = std::sync::atomic::AtomicUsize::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let summary = run_two_phase_process_batch(
            &[101, 202],
            |_| Ok(false),
            |pid, _| {
                let permit = shutdown
                    .try_begin_injector_spawn()
                    .ok_or_else(|| format!("PID {pid}: normal batch lost its injector permit"))?;
                let in_flight = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(in_flight, Ordering::SeqCst);
                // Force both wait workers to overlap; neither may be mistaken
                // for a Windows shutdown solely because another PID is active.
                let deadline = Instant::now() + Duration::from_millis(100);
                while active.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                active.fetch_sub(1, Ordering::SeqCst);
                drop(permit);
                Ok(format!("PID {pid}: completed"))
            },
        );
        assert_eq!(summary.successful, vec![101, 202], "{:?}", summary.errors);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert!(!shutdown.is_shutting_down());
    }

    #[test]
    fn shutdown_cleanup_budget_is_under_one_second() {
        assert!(
            SHUTDOWN_MANAGER_JOIN_TIMEOUT + crate::service::SERVICE_SHUTDOWN_WAIT_BUDGET
                < Duration::from_secs(1)
        );
    }

    #[test]
    fn explorer_candidate_requires_current_session_and_system_binary() {
        let expected = Path::new(r"C:\Windows\explorer.exe");
        assert!(is_current_shell_candidate(3, 3, expected, expected));
        assert!(!is_current_shell_candidate(4, 3, expected, expected));
        assert!(!is_current_shell_candidate(
            3,
            3,
            Path::new(r"C:\Temp\explorer.exe"),
            expected
        ));
    }

    #[test]
    fn repeated_injection_failures_eventually_open_the_circuit() {
        let started = Instant::now();
        let mut retry = InjectionRetryState::default();
        for attempt in 1..=MAX_INJECTION_ATTEMPTS {
            retry.record_failure(started);
            assert_eq!(retry.failures, attempt);
        }
        assert!(retry.exhausted);
        assert!(!retry.can_attempt(started + Duration::from_secs(24 * 60 * 60)));
    }

    #[test]
    fn injection_retry_backoff_grows_between_attempts() {
        let started = Instant::now();
        let mut retry = InjectionRetryState::default();
        retry.record_failure(started);
        let first = retry.retry_after.expect("first retry deadline");
        retry.record_failure(started);
        let second = retry.retry_after.expect("second retry deadline");
        assert!(second > first);
        assert!(!retry.can_attempt(started));
    }

    #[test]
    fn one_pid_failure_does_not_discard_other_pid_successes() {
        let results = summarize_process_results(vec![
            (100, Ok("ready".to_string())),
            (200, Err("access denied".to_string())),
            (300, Ok("ready".to_string())),
        ]);
        assert_eq!(results.successful, vec![100, 300]);
        assert_eq!(results.errors, vec!["PID 200: access denied"]);
    }

    #[test]
    fn bridge_contract_accepts_only_consistent_current_build_readiness() {
        use BridgeState::*;
        let on = Some(true);
        let off = Some(false);
        assert_eq!(classify_bridge(on, on, off, off, true), Ready);
        assert_eq!(classify_bridge(on, None, None, None, false), Starting);
        assert_eq!(classify_bridge(on, on, off, off, false), Unidentified);
        assert_eq!(classify_bridge(on, on, off, on, true), Stopping);
        assert_eq!(classify_bridge(off, on, off, off, true), Starting);
        assert_eq!(classify_bridge(None, on, on, off, true), Parked);
        assert_eq!(classify_bridge(None, on, on, None, false), NativeOnly);
        assert_eq!(classify_bridge(None, on, on, off, false), Unidentified);
        assert_eq!(classify_bridge(None, None, None, None, false), Vacant);
        assert!(!not_ready_reason(Unidentified).retry);
        assert!(!not_ready_reason(NativeOnly).retry);
    }

    #[test]
    fn bridge_contract_first_error_survives_backoff_and_terminal_failure() {
        let now = Instant::now();
        let mut state = InjectionRetryState::default();
        state.note_failure(now, BridgeFailure::temporary("首轮超时".into()));
        assert!(!state.can_attempt(now));
        assert!(state.report(10820).unwrap().contains("首轮超时"));
        let denied = event_access_error("test", windows::core::HRESULT::from_win32(5));
        state.note_failure(now + RETRY_BASE_DELAY, BridgeFailure::blocked(denied));
        let report = state.report(10820).unwrap();
        for detail in [
            "10820",
            "首轮超时",
            "访问被拒绝",
            "0x80070005",
            "停止自动重试",
        ] {
            assert!(report.contains(detail), "{report}");
        }
        assert!(!report.contains("其他构建"));
        assert!(!state.can_attempt(now + Duration::from_secs(3600)));
    }

    #[test]
    fn bridge_contract_only_a_verified_new_instance_resets_a_terminal_error() {
        let mut retry = InjectionRetryState::default();
        retry.observe_instance(Some(100));
        retry.note_failure(Instant::now(), not_ready_reason(BridgeState::NativeOnly));
        for marker in [None, Some(100)] {
            retry.observe_instance(marker);
            assert!(!retry.can_attempt(Instant::now()));
            assert!(retry.report(10820).unwrap().contains("停用标记"));
        }
        retry.observe_instance(Some(101));
        assert!(retry.can_attempt(Instant::now()));
        assert!(retry.report(10820).is_none());
    }

    #[test]
    fn bridge_contract_ready_signals_cannot_replace_a_missing_grant() {
        let shutdown = ShutdownCoordinator::default();
        let stopping = AtomicBool::new(false);
        assert!(!capture_grant_live(None, &shutdown, &stopping));
        stopping.store(true, Ordering::Release);
        assert!(!capture_grant_live(None, &shutdown, &stopping));
    }

    #[test]
    fn bridge_contract_release_paths_are_siblings_under_resources() {
        let exe = Path::new(r"C:\app\FluentCopy.exe");
        let root = component_directory(exe, true).unwrap();
        assert_eq!(root, Path::new(r"C:\app\resources"));
        assert_eq!(
            root.join(INJECTOR_NAME).parent(),
            root.join(HOOK_NAME).parent()
        );
        assert!(component_directory(Path::new("FluentCopy.exe"), true).is_err());
    }

    #[test]
    fn bridge_contract_rejects_cross_build_or_mixed_components() {
        let id = "build-one";
        let image = b"fixture-build-one";
        let hash = format!("{:x}", Sha256::digest(image));
        let mut doc = serde_json::json!({
            "schema_version": 1, "release_version": env!("CARGO_PKG_VERSION"),
            "profile": "release", "target": "x86_64-pc-windows-msvc",
            "components": [
                {"path": "resources/fluent-injector.exe","sha256":hash},
                {"path": "resources/fluent_hook.dll","sha256":hash}
            ]
        });
        let parse = |doc: &serde_json::Value| {
            parse_component_manifest(&serde_json::to_vec(doc).unwrap(), id)
        };
        let manifest = parse(&doc).unwrap();
        assert!(check_component_image(HOOK_NAME, image, Some(&manifest), id).is_ok());
        assert!(check_component_image(INJECTOR_NAME, image, Some(&manifest), "build-two").is_err());
        assert!(check_component_image(HOOK_NAME, b"other-build-one", Some(&manifest), id).is_err());
        doc["bridge_build_id"] = "build-two".into();
        let error = parse(&doc).err().unwrap();
        assert!(error.contains("清单来自其他构建"));
        assert!(error.contains("build-one") && error.contains("build-two"));
        doc["bridge_build_id"] = id.into();
        doc["components"][0]["path"] = "resources/fluent_hook.dll".into();
        assert!(parse(&doc).is_err());
    }

    #[test]
    fn child_process_wait_timeout_is_hard_and_terminates_the_child() {
        let child = Command::new("cmd.exe")
            .args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let shutdown = ShutdownCoordinator::default();
        let error = wait_for_child_output(child, Duration::from_millis(50), &shutdown).unwrap_err();
        assert!(error.contains("超时"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn disabled_cleanup_runs_until_it_is_confirmed_complete() {
        assert!(!should_attempt_disabled_cleanup(false, true));
        assert!(should_attempt_disabled_cleanup(true, true));
        assert!(should_attempt_disabled_cleanup(false, false));
    }

    #[test]
    fn windows_native_engine_never_leaves_the_explorer_hook_enabled() {
        let native = Config {
            engine_mode: EngineMode::WindowsNative,
            ..Config::default()
        };
        assert!(!should_enable_hook(&native));
        assert!(should_enable_hook(&Config::default()));
    }

    #[test]
    fn failed_disabled_cleanup_uses_bounded_backoff_without_giving_up() {
        let started = Instant::now();
        let mut retry = CleanupRetryState::default();
        retry.record_failure(started);
        assert!(!retry.can_attempt(started));
        assert!(retry.can_attempt(started + Duration::from_secs(6)));

        for attempt in 0..12 {
            retry.record_failure(started + Duration::from_secs(attempt));
        }
        assert!(retry.retry_after.is_some());
        assert!(retry.failures > MAX_INJECTION_ATTEMPTS);
        retry.reset();
        assert!(retry.can_attempt(started));
    }

    #[test]
    fn manager_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ExplorerShellHookManager>();
    }

    #[test]
    fn host_liveness_mutex_release_wakes_a_waiting_hook_without_polling() {
        let name = format!(
            "Local\\FluentCopyHookHostAlive-Test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let owner = create_owned_hook_host_liveness_mutex(&name).unwrap();
        let wide_name = name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || unsafe {
            use windows::Win32::Foundation::WAIT_OBJECT_0;
            use windows::Win32::System::Threading::{
                OpenMutexW, ReleaseMutex, WaitForSingleObject, MUTEX_MODIFY_STATE,
            };

            let handle = OpenMutexW(
                SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE,
                false,
                PCWSTR(wide_name.as_ptr()),
            )
            .unwrap();
            ready_tx.send(()).unwrap();
            let result = WaitForSingleObject(handle, 1_000);
            if result == WAIT_OBJECT_0 {
                ReleaseMutex(handle).expect("the hook waiter must be able to release ownership");
            }
            let _ = CloseHandle(handle);
            result
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(owner);

        assert_eq!(
            waiter.join().unwrap(),
            windows::Win32::Foundation::WAIT_OBJECT_0
        );
    }

    #[test]
    fn a_revoked_authorization_handle_cannot_be_reused_for_the_next_session() {
        let name = format!("Local\\FluentCopyAuthIsolationTest-{}", std::process::id());
        let mut old = Some(create_named_hook_authorization_event(&name).unwrap());
        let wide = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let hook_handle =
            unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(wide.as_ptr())) }
                .unwrap();
        revoke_hook_authorization_event(&mut old);
        let rejected = create_named_hook_authorization_event(&name).is_err();
        let revoked = unsafe { WaitForSingleObject(hook_handle, 0) };
        unsafe { CloseHandle(hook_handle) }.unwrap();
        let mut next = Some(create_named_hook_authorization_event(&name).unwrap());
        revoke_hook_authorization_event(&mut next);
        assert!(rejected);
        assert_ne!(revoked, WAIT_OBJECT_0);
    }

    #[test]
    fn absent_hook_ready_events_are_reported_without_disk_markers() {
        assert_eq!(missing_ready_events(&[u32::MAX]), vec![u32::MAX]);
    }

    #[test]
    fn explorer_instance_marker_rejects_the_test_process() {
        let process = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
        assert_eq!(explorer_instance_marker(process), None);
    }

    #[test]
    fn ready_marker_alone_does_not_confirm_an_active_session() {
        let process_id = u32::MAX - 32 - std::process::id() % 4096;
        let name = crate::ipc::hook_ready_event_name(process_id)
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let event = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }.unwrap();
        let before_signal = (
            probe_bridge_event(crate::ipc::hook_ready_event_name(process_id)).unwrap(),
            missing_ready_events(&[process_id]),
        );
        unsafe { SetEvent(event) }.unwrap();
        let after_signal = missing_ready_events(&[process_id]);
        unsafe { ResetEvent(event) }.unwrap();
        let draining = probe_bridge_event(crate::ipc::hook_ready_event_name(process_id)).unwrap();
        unsafe { CloseHandle(event) }.unwrap();

        assert_eq!(before_signal, (Some(false), vec![process_id]));
        assert_eq!(after_signal, vec![process_id]);
        assert_eq!(draining, Some(false));
        assert_eq!(
            probe_bridge_event(crate::ipc::hook_ready_event_name(process_id)).unwrap(),
            None
        );
    }

    #[test]
    fn refresh_plan_never_reinjects_healthy_explorer_processes() {
        let plan = refresh_plan(&[100, 200], &[100], false);
        assert_eq!(plan.inject, vec![200]);
        assert!(plan.eject.is_empty());
    }

    #[test]
    fn stale_version_is_replaced_only_once_during_startup() {
        let plan = refresh_plan(&[100, 200], &[100], true);
        assert_eq!(plan.eject, vec![200]);
        assert_eq!(plan.inject, vec![200]);

        let steady_state = refresh_plan(&[100, 200], &[], false);
        assert!(steady_state.eject.is_empty());
        assert_eq!(steady_state.inject, vec![100, 200]);
    }

    #[test]
    fn healthy_version_is_left_untouched_on_application_restart() {
        let plan = refresh_plan(&[100, 200], &[100, 200], true);
        assert!(plan.eject.is_empty());
        assert!(plan.inject.is_empty());
    }

    #[test]
    fn steady_state_reconciles_cached_processes_with_live_ready_events() {
        let observed_ready = observed_ready_processes(&[700, 800], &[700]);
        assert_eq!(observed_ready, vec![800]);

        // PID 700 used to be managed, but its live ready event disappeared.
        // The next steady-state pass must retry only that PID.
        let plan = refresh_plan(&[700, 800], &observed_ready, false);
        assert_eq!(plan.inject, vec![700]);
        assert!(plan.eject.is_empty());
    }

    #[test]
    fn batch_shutdown_signals_every_pid_before_independent_waits_begin() {
        use std::sync::{Barrier, Mutex};

        let signals = Arc::new(Mutex::new(Vec::new()));
        let wait_barrier = Arc::new(Barrier::new(2));
        let signal_log = Arc::clone(&signals);
        let wait_log = Arc::clone(&signals);
        let wait_gate = Arc::clone(&wait_barrier);

        let summary = run_two_phase_process_batch(
            &[100, 200],
            move |process_id| {
                signal_log.lock().unwrap().push(process_id);
                Ok(true)
            },
            move |process_id, signal_result| {
                assert_eq!(*wait_log.lock().unwrap(), vec![100, 200]);
                assert_eq!(signal_result, Ok(true));

                // Both PID waiters must be running concurrently. A serial
                // implementation would deadlock at this barrier.
                wait_gate.wait();
                if process_id == 100 {
                    Err("drain timed out".to_string())
                } else {
                    Ok("unloaded".to_string())
                }
            },
        );

        assert_eq!(summary.successful, vec![200]);
        assert_eq!(summary.details, vec!["PID 200: unloaded"]);
        assert_eq!(summary.errors, vec!["PID 100: drain timed out"]);
    }

    #[test]
    fn partial_batch_report_keeps_each_pid_success_and_failure() {
        let summary = ProcessResultSummary {
            successful: vec![200],
            details: vec!["PID 200: unloaded".to_string()],
            errors: vec!["PID 100: drain timed out".to_string()],
        };
        let report = finalize_process_summary(summary).unwrap_err();
        assert!(report.contains("PID 100: drain timed out"));
        assert!(report.contains("PID 200: unloaded"));
    }
}
