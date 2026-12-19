//! FluentCopy Explorer IFileOperation bridge.
//!
//! Production DLL scope is intentionally narrow:
//! - only Explorer's batched `IFileOperation` copy/move path is hooked;
//! - command-line `CopyFileExW` / `MoveFileWithProgressW` are never hooked;
//! - IPC has a 20 ms total budget and immediately replays into Windows on failure;
//! - disabling capture keeps installed detours in native pass-through until Explorer exits.

#![cfg(windows)]

mod file_operation;

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HMODULE, WAIT_ABANDONED_0,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, FreeLibraryAndExitThread};
use windows::Win32::System::Threading::{
    CreateEventW, CreateThread, GetCurrentThreadId, OpenEventW, OpenMutexW, ReleaseMutex,
    ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, MUTEX_MODIFY_STATE,
    SYNCHRONIZATION_SYNCHRONIZE, THREAD_CREATION_FLAGS,
};

use fluent_core::ipc;

static DIAGNOSTICS_ENABLED: OnceLock<bool> = OnceLock::new();
static DIAGNOSTIC_LOAD_ID: OnceLock<u128> = OnceLock::new();
const DIAGNOSTIC_CAPACITY: usize = 192;
const TIMING_CAPACITY: usize = 144;
const SESSION_CHECK_MS: u32 = 500;
static PENDING_DIAGNOSTICS: Mutex<DiagnosticBuffer> = Mutex::new(DiagnosticBuffer {
    entries: [None; DIAGNOSTIC_CAPACITY],
    len: 0,
});
static DROPPED_DIAGNOSTICS: AtomicU64 = AtomicU64::new(0);
static NEXT_TIMING_ID: AtomicU64 = AtomicU64::new(1);

struct DiagnosticBuffer {
    entries: [Option<Diagnostic>; DIAGNOSTIC_CAPACITY],
    len: usize,
}

#[derive(Clone, Copy)]
enum Diagnostic {
    Notice {
        message: &'static str,
        timestamp_ms: u128,
    },
    Decision {
        result: &'static str,
        reason: &'static str,
        operations: usize,
        generation: u64,
        thread_id: u32,
        timestamp_ms: u128,
    },
    Timing {
        stage: &'static str,
        id: u64,
        thread_id: u32,
        outcome: &'static str,
        elapsed_us: u128,
        timestamp_ms: u128,
    },
}

struct HookTiming {
    stage: &'static str,
    id: u64,
    thread_id: u32,
    started: Instant,
}

fn trace_notice(message: &'static str) {
    if DIAGNOSTICS_ENABLED.get() == Some(&true) {
        queue_diagnostic(Diagnostic::Notice {
            message,
            timestamp_ms: timestamp_since_epoch().as_millis(),
        });
    }
}

fn trace_decision(result: &'static str, reason: &'static str, operations: usize, generation: u64) {
    if DIAGNOSTICS_ENABLED.get() == Some(&true) {
        queue_diagnostic(Diagnostic::Decision {
            result,
            reason,
            operations,
            generation,
            thread_id: unsafe { GetCurrentThreadId() },
            timestamp_ms: timestamp_since_epoch().as_millis(),
        });
    }
}

fn trace_stage(stage: &'static str) -> Option<HookTiming> {
    if DIAGNOSTICS_ENABLED.get() != Some(&true) {
        return None;
    }
    let timing = HookTiming {
        stage,
        id: NEXT_TIMING_ID.fetch_add(1, Ordering::Relaxed),
        thread_id: unsafe { GetCurrentThreadId() },
        started: Instant::now(),
    };
    timing.record("begin", Duration::ZERO);
    Some(timing)
}

impl HookTiming {
    fn finish(self, outcome: &'static str) {
        self.record(outcome, self.started.elapsed());
    }

    fn record(&self, outcome: &'static str, elapsed: Duration) {
        queue_diagnostic(Diagnostic::Timing {
            stage: self.stage,
            id: self.id,
            thread_id: self.thread_id,
            outcome,
            elapsed_us: elapsed.as_micros(),
            timestamp_ms: timestamp_since_epoch().as_millis(),
        });
    }
}

fn queue_diagnostic(entry: Diagnostic) {
    if DIAGNOSTICS_ENABLED.get() != Some(&true) {
        return;
    }
    // Keep space for ownership notices and stages that exhaust the capture budget.
    let capacity = match entry {
        Diagnostic::Timing {
            outcome: "over_budget" | "skipped_budget",
            ..
        } => DIAGNOSTIC_CAPACITY,
        Diagnostic::Timing { .. } => TIMING_CAPACITY,
        _ => DIAGNOSTIC_CAPACITY,
    };
    if let Ok(mut pending) = PENDING_DIAGNOSTICS.try_lock() {
        let index = pending.len;
        if index < capacity {
            pending.entries[index] = Some(entry);
            pending.len += 1;
            return;
        }
    }
    DROPPED_DIAGNOSTICS.fetch_add(1, Ordering::Relaxed);
}

fn flush_hook_diagnostics() {
    let Ok(mut pending) = PENDING_DIAGNOSTICS.try_lock() else {
        return;
    };
    let dropped = DROPPED_DIAGNOSTICS.swap(0, Ordering::Relaxed);
    if pending.len == 0 && dropped == 0 {
        return;
    }
    let len = std::mem::take(&mut pending.len);
    let entries = std::mem::replace(&mut pending.entries, [None; DIAGNOSTIC_CAPACITY]);
    drop(pending);

    use std::io::Write;
    let pid = std::process::id();
    let load_id = DIAGNOSTIC_LOAD_ID.get().copied().unwrap_or_default();
    let _ = write_hook_log(|log| {
        for entry in entries[..len].iter().flatten() {
            match entry {
                Diagnostic::Notice { message, timestamp_ms } => {
                    writeln!(log, "{message} timestamp_ms={timestamp_ms} pid={pid} load_id={load_id}")?
                }
                Diagnostic::Decision { result, reason, operations, generation, thread_id, timestamp_ms } => {
                    // Existing desktop acceptance helpers count this exact prefix.
                    let prefix = if *result == "claimed" { "IFileOperation batch accepted:" } else { "hook_batch" };
                    writeln!(log, "{prefix} timestamp_ms={timestamp_ms} pid={pid} load_id={load_id} tid={thread_id} generation={generation} result={result} reason={reason} operations={operations} build_id={}", ipc::hook_build_id())?
                }
                Diagnostic::Timing { stage, id, thread_id, outcome, elapsed_us, timestamp_ms } => {
                    writeln!(log, "hook_timing timestamp_ms={timestamp_ms} pid={pid} load_id={load_id} tid={thread_id} id={id} stage={stage} result={outcome} elapsed_us={elapsed_us}")?
                }
            }
        }
        if dropped != 0 {
            writeln!(
                log,
                "hook_timing timestamp_ms={} pid={pid} load_id={load_id} dropped={dropped}",
                timestamp_since_epoch().as_millis()
            )?;
        }
        Ok(())
    });
}

fn should_enable_diagnostics(environment_enabled: bool, marker_exists: bool) -> bool {
    environment_enabled || marker_exists
}

fn diagnostics_enabled() -> bool {
    *DIAGNOSTICS_ENABLED.get_or_init(|| {
        should_enable_diagnostics(
            std::env::var_os("FLUENTCOPY_HOOK_DIAGNOSTICS").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            std::env::temp_dir()
                .join("fluentcopy-hook-diagnostics.enabled")
                .is_file(),
        )
    })
}

fn log_msg(message: &str) {
    if !diagnostics_enabled() {
        return;
    }
    use std::io::Write;
    let timestamp_ms = timestamp_since_epoch().as_millis();
    let pid = std::process::id();
    let load_id = DIAGNOSTIC_LOAD_ID.get().copied().unwrap_or_default();
    let _ = write_hook_log(|log| {
        writeln!(
            log,
            "hook_lifecycle timestamp_ms={timestamp_ms} pid={pid} load_id={load_id} {message}"
        )
    });
}

fn timestamp_since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn write_hook_log(
    write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    let path = std::env::temp_dir().join("fluentcopy-hook.log");
    if path.metadata().map(|value| value.len()).unwrap_or(0) > 512 * 1024 {
        std::fs::write(&path, b"")?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let mut log = std::io::BufWriter::new(file);
    write(&mut log)?;
    log.flush()
}

#[no_mangle]
unsafe extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    const DLL_PROCESS_ATTACH: u32 = 1;

    if reason == DLL_PROCESS_ATTACH {
        // DllMain runs under the loader lock. Do only loader-safe Win32 setup here;
        // Rust allocation, COM, logging, detours and waits all live in hook_worker,
        // which cannot run until this attach notification returns.
        let _ = DisableThreadLibraryCalls(module);
        let worker = CreateThread(
            None,
            0,
            Some(hook_worker),
            Some(module.0.cast_const()),
            THREAD_CREATION_FLAGS(0),
            None,
        );
        match worker {
            Ok(worker) => {
                let _ = CloseHandle(worker);
            }
            Err(_) => return BOOL(0),
        }
    }
    BOOL(1)
}

unsafe extern "system" fn hook_worker(parameter: *mut c_void) -> u32 {
    let module = HMODULE(parameter);
    std::thread::sleep(Duration::from_millis(50));
    let diagnostics = diagnostics_enabled();
    if diagnostics {
        let _ = DIAGNOSTIC_LOAD_ID.set(timestamp_since_epoch().as_nanos());
        let instance = fluent_core::shell_hook::explorer_instance_marker(
            windows::Win32::System::Threading::GetCurrentProcess(),
        )
        .map(|created| format!(" process_creation_filetime=0x{created:x}"))
        .unwrap_or_default();
        log_msg(&format!(
            "state=load version={} build_id={}{}",
            env!("CARGO_PKG_VERSION"),
            ipc::hook_build_id(),
            instance
        ));
    }

    let service = wide_name(ipc::service_ready_event_name());
    let authorization = wide_name(ipc::hook_authorization_event_name());
    let liveness = wide_name(ipc::hook_host_liveness_mutex_name());
    let pid = std::process::id();
    let prepared = (|| {
        let host = open_hook_host(&service, &authorization, &liveness)?;
        let shutdown = new_hook_event(ipc::hook_shutdown_event_name(pid), true)?;
        let resume = new_hook_event(ipc::hook_resume_event_name(pid), false)?;
        let resident = new_hook_event(ipc::hook_resident_event_name(pid), true)?;
        let parked = new_hook_event(ipc::hook_parked_event_name(pid), true)?;
        lifecycle_allows_capture(
            &[raw_handle(&shutdown), raw_handle(&host.0)],
            raw_handle(&host.1),
        )
        .then_some((host, shutdown, resume, resident, parked))
    })();
    let Some((host, shutdown, resume, resident, parked)) = prepared else {
        log_msg("state=load_skipped reason=lifecycle_unavailable");
        drop((service, authorization, liveness));
        FreeLibraryAndExitThread(module, 0);
    };

    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        log_msg("state=load_failed reason=com_initialization");
        drop((
            host,
            shutdown,
            resume,
            resident,
            parked,
            service,
            authorization,
            liveness,
        ));
        FreeLibraryAndExitThread(module, 0);
    }
    let installed = file_operation::install_hooks();
    CoUninitialize();
    if let Err(error) = installed {
        log_msg(&format!(
            "state=load_failed reason=hook_install error={error}"
        ));
        if error.safe_to_unload() {
            drop((
                host,
                shutdown,
                resume,
                resident,
                parked,
                service,
                authorization,
                liveness,
            ));
            FreeLibraryAndExitThread(module, 0);
        }
        // A redirected thread can still be approaching a disabled detour.
        // This partially installed image retains its original loader reference.
        let _ = SetEvent(raw_handle(&parked));
        let _ = SetEvent(raw_handle(&resident));
        std::mem::forget((resident, parked));
        return 1;
    }

    // Once a detour was enabled we cannot prove that a thread has left its
    // trampoline just by counting callbacks. Keep the executable code and the
    // worker for the lifetime of this Explorer instance.
    let _ = SetEvent(raw_handle(&resident));
    let mut host = Some(host);
    let parked_handles = [raw_handle(&shutdown), raw_handle(&resume)];
    let parked_wait = if diagnostics {
        SESSION_CHECK_MS
    } else {
        u32::MAX
    };
    loop {
        if let Some((liveness_handle, authorization_handle)) = host.take() {
            let _ = ResetEvent(raw_handle(&parked));
            let reason = run_capture_session(
                &shutdown,
                &resume,
                liveness_handle,
                authorization_handle,
                &service,
                diagnostics,
            );
            let _ = ResetEvent(raw_handle(&shutdown));
            let _ = SetEvent(raw_handle(&parked));
            flush_hook_diagnostics();
            log_msg(&format!("state=parked reason={reason}"));
        }
        let outcome = WaitForMultipleObjects(&parked_handles, false, parked_wait);
        if outcome == WAIT_OBJECT_0 {
            let _ = ResetEvent(raw_handle(&resume));
            let _ = ResetEvent(raw_handle(&shutdown));
            let _ = SetEvent(raw_handle(&parked));
        } else if outcome == WAIT_TIMEOUT {
            // Staged declarations may be replayed after the park acknowledgement.
            flush_hook_diagnostics();
        } else if outcome.0 == WAIT_OBJECT_0.0 + 1 {
            host = open_hook_host(&service, &authorization, &liveness);
        } else {
            log_msg("state=retained_native_only reason=resume_wait_failed");
            std::mem::forget((resident, parked));
            return 1;
        }
    }
}

fn raw_handle(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

unsafe fn new_hook_event(name: String, manual_reset: bool) -> Option<OwnedHandle> {
    let name = wide_name(name);
    let security = fluent_core::ipc_security::LogonIpcSecurity::new(
        fluent_core::ipc_security::EVENT_CLIENT_ACCESS,
    )
    .ok()?;
    let attributes = security.attributes();
    let event = CreateEventW(
        Some(&attributes),
        manual_reset,
        false,
        PCWSTR(name.as_ptr()),
    )
    .ok()?;
    let existed = GetLastError() == ERROR_ALREADY_EXISTS;
    let event = OwnedHandle::from_raw_handle(event.0);
    (!existed).then_some(event)
}

unsafe fn open_hook_host(
    service: &[u16],
    authorization: &[u16],
    liveness: &[u16],
) -> Option<(OwnedHandle, OwnedHandle)> {
    let service_ready =
        OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(service.as_ptr())).ok()?;
    let service_ready = OwnedHandle::from_raw_handle(service_ready.0);
    if WaitForSingleObject(raw_handle(&service_ready), 0) != WAIT_OBJECT_0 {
        return None;
    }
    let authorization = OpenEventW(
        SYNCHRONIZATION_SYNCHRONIZE,
        false,
        PCWSTR(authorization.as_ptr()),
    )
    .ok()?;
    let authorization = OwnedHandle::from_raw_handle(authorization.0);
    if WaitForSingleObject(raw_handle(&authorization), 0) != WAIT_OBJECT_0 {
        return None;
    }
    let liveness = OpenMutexW(
        SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE,
        false,
        PCWSTR(liveness.as_ptr()),
    )
    .ok()?;
    Some((OwnedHandle::from_raw_handle(liveness.0), authorization))
}

unsafe fn run_capture_session(
    shutdown: &OwnedHandle,
    resume: &OwnedHandle,
    liveness: OwnedHandle,
    authorization: OwnedHandle,
    service: &[u16],
    diagnostics: bool,
) -> &'static str {
    let liveness = Arc::new(liveness);
    let handles = [raw_handle(shutdown), raw_handle(&liveness)];
    let authorization_handle = raw_handle(&authorization);
    if !lifecycle_allows_capture(&handles, authorization_handle) {
        return "lifecycle_changed_before_capture";
    }
    let Some(ready) = new_hook_event(ipc::hook_ready_event_name(std::process::id()), true) else {
        return "ready_event_failed";
    };
    file_operation::start_capture(authorization, Arc::clone(&liveness), service.to_vec());
    if !lifecycle_allows_capture(&handles, authorization_handle)
        || SetEvent(raw_handle(&ready)).is_err()
    {
        file_operation::stop_capture();
        return "ready_event_not_published";
    }
    trace_notice("hook_lifecycle state=ready");
    let signal = loop {
        let status = WaitForMultipleObjects(&handles, false, SESSION_CHECK_MS);
        // ResetEvent does not wake the shutdown/liveness wait. A cancelled
        // Windows session shutdown can revoke only the grant. Release our
        // handle so a new grant can be created without restarting Explorer.
        if let Some(signal) = session_wait_result(status.0, || {
            WaitForSingleObject(authorization_handle, 0) == WAIT_OBJECT_0
        }) {
            break signal;
        }
        if diagnostics {
            flush_hook_diagnostics();
        }
    };
    // A host-exit wait can have acquired the abandoned mutex. Stop new
    // claims before leaving the mutex unavailable during session cleanup.
    file_operation::retire_capture();
    // Discard stale resume requests before releasing the old authorization.
    // Once it is released, a resume can already belong to the next session.
    let _ = ResetEvent(raw_handle(resume));
    let _ = ResetEvent(raw_handle(&ready));
    file_operation::stop_capture();
    drop(ready);
    if signal == HookLifecycleSignal::HostEnded {
        let _ = ReleaseMutex(raw_handle(&liveness));
    }
    drop(liveness);
    match signal {
        HookLifecycleSignal::CooperativeShutdown => "cooperative_shutdown",
        HookLifecycleSignal::HostEnded => "host_ended",
        HookLifecycleSignal::AuthorizationRevoked => "authorization_revoked",
        HookLifecycleSignal::Unexpected => "lifecycle_wait_failed",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookLifecycleSignal {
    CooperativeShutdown,
    HostEnded,
    AuthorizationRevoked,
    Unexpected,
}

unsafe fn lifecycle_allows_capture(
    lifecycle_handles: &[windows::Win32::Foundation::HANDLE; 2],
    authorization: windows::Win32::Foundation::HANDLE,
) -> bool {
    let status = WaitForMultipleObjects(lifecycle_handles, false, 0);
    if classify_lifecycle_wait(status.0) == HookLifecycleSignal::HostEnded {
        let _ = ReleaseMutex(lifecycle_handles[1]);
    }
    status == WAIT_TIMEOUT && WaitForSingleObject(authorization, 0) == WAIT_OBJECT_0
}

fn session_wait_result(
    value: u32,
    authorized: impl FnOnce() -> bool,
) -> Option<HookLifecycleSignal> {
    if value == WAIT_TIMEOUT.0 {
        return (!authorized()).then_some(HookLifecycleSignal::AuthorizationRevoked);
    }
    Some(classify_lifecycle_wait(value))
}

fn classify_lifecycle_wait(value: u32) -> HookLifecycleSignal {
    if value == WAIT_OBJECT_0.0 {
        HookLifecycleSignal::CooperativeShutdown
    } else if value == WAIT_OBJECT_0.0 + 1 || value == WAIT_ABANDONED_0.0 + 1 {
        HookLifecycleSignal::HostEnded
    } else {
        HookLifecycleSignal::Unexpected
    }
}

fn wide_name(value: String) -> Vec<u16> {
    std::ffi::OsStr::new(&value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_can_be_enabled_before_injection_without_changing_explorer_environment() {
        assert!(should_enable_diagnostics(false, true));
        assert!(should_enable_diagnostics(true, false));
        assert!(!should_enable_diagnostics(false, false));
    }

    #[test]
    fn a_reset_grant_parks_even_if_no_shutdown_signal_arrives() {
        assert_eq!(session_wait_result(WAIT_TIMEOUT.0, || true), None);
        assert_eq!(
            session_wait_result(WAIT_TIMEOUT.0, || false),
            Some(HookLifecycleSignal::AuthorizationRevoked)
        );
        assert_eq!(
            session_wait_result(WAIT_ABANDONED_0.0 + 1, || panic!(
                "must release the mutex first"
            )),
            Some(HookLifecycleSignal::HostEnded)
        );
    }

    #[test]
    fn lifecycle_wait_distinguishes_shutdown_from_host_termination() {
        assert_eq!(
            classify_lifecycle_wait(WAIT_OBJECT_0.0),
            HookLifecycleSignal::CooperativeShutdown
        );
        assert_eq!(
            classify_lifecycle_wait(WAIT_OBJECT_0.0 + 1),
            HookLifecycleSignal::HostEnded
        );
        assert_eq!(
            classify_lifecycle_wait(WAIT_ABANDONED_0.0 + 1),
            HookLifecycleSignal::HostEnded
        );
        assert_eq!(
            classify_lifecycle_wait(u32::MAX),
            HookLifecycleSignal::Unexpected
        );
    }
}
