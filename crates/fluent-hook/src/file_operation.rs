//! Explorer IFileOperation bridge.
//!
//! Explorer uses IFileOperation for paste, toolbar/menu actions and OLE drag/drop.
//! Copy/Move declarations are held until PerformOperations. At that point the whole
//! filesystem-only batch is offered to FluentCopy. If it is declined or IPC fails,
//! every held item is replayed into the original IFileOperation before Windows runs it.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsString};
use std::mem::ManuallyDrop;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, OwnedHandle as StdOwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use retour::GenericDetour;
use windows::core::{IUnknown, Interface, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BUSY, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    E_UNEXPECTED, HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_ABANDONED_0, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IDataObject, CLSCTX_INPROC_SERVER,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, OpenSemaphoreW, ReleaseMutex, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject, EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IShellItem, IShellItemArray, SHCreateItemFromParsingName,
    SHCreateShellItemArrayFromDataObject, FILEOPERATION_FLAGS, FOF_MULTIDESTFILES, FOF_NORECURSION,
    SIGDN_FILESYSPATH,
};

use fluent_core::fastcopy::FastCopyCmd;
use fluent_core::ipc::{
    self, IpcMessage, IpcMessagePayload, IpcRequest, IpcResponse, ShellFileOperation,
};

type AdviseFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
type OneObjectFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
type RenameItemFn =
    unsafe extern "system" fn(*mut c_void, *mut c_void, PCWSTR, *mut c_void) -> HRESULT;
type RenameItemsFn = unsafe extern "system" fn(*mut c_void, *mut c_void, PCWSTR) -> HRESULT;
type CopyItemFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *mut c_void,
    PCWSTR,
    *mut c_void,
) -> HRESULT;
type CopyItemsFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT;
type MoveItemFn = CopyItemFn;
type MoveItemsFn = CopyItemsFn;
type DeleteItemFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT;
type DeleteItemsFn = OneObjectFn;
type NewItemFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    PCWSTR,
    PCWSTR,
    *mut c_void,
) -> HRESULT;
type SetOperationFlagsFn = unsafe extern "system" fn(*mut c_void, FILEOPERATION_FLAGS) -> HRESULT;
type PerformOperationsFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;

static RELEASE_HOOK: OnceLock<GenericDetour<ReleaseFn>> = OnceLock::new();
static ADVISE_HOOK: OnceLock<GenericDetour<AdviseFn>> = OnceLock::new();
static SET_PROPERTIES_HOOK: OnceLock<GenericDetour<OneObjectFn>> = OnceLock::new();
static APPLY_PROPERTIES_ITEM_HOOK: OnceLock<GenericDetour<OneObjectFn>> = OnceLock::new();
static APPLY_PROPERTIES_ITEMS_HOOK: OnceLock<GenericDetour<OneObjectFn>> = OnceLock::new();
static RENAME_ITEM_HOOK: OnceLock<GenericDetour<RenameItemFn>> = OnceLock::new();
static RENAME_ITEMS_HOOK: OnceLock<GenericDetour<RenameItemsFn>> = OnceLock::new();
static COPY_ITEM_HOOK: OnceLock<GenericDetour<CopyItemFn>> = OnceLock::new();
static COPY_ITEMS_HOOK: OnceLock<GenericDetour<CopyItemsFn>> = OnceLock::new();
static MOVE_ITEM_HOOK: OnceLock<GenericDetour<MoveItemFn>> = OnceLock::new();
static MOVE_ITEMS_HOOK: OnceLock<GenericDetour<MoveItemsFn>> = OnceLock::new();
static DELETE_ITEM_HOOK: OnceLock<GenericDetour<DeleteItemFn>> = OnceLock::new();
static DELETE_ITEMS_HOOK: OnceLock<GenericDetour<DeleteItemsFn>> = OnceLock::new();
static NEW_ITEM_HOOK: OnceLock<GenericDetour<NewItemFn>> = OnceLock::new();
static SET_FLAGS_HOOK: OnceLock<GenericDetour<SetOperationFlagsFn>> = OnceLock::new();
static PERFORM_HOOK: OnceLock<GenericDetour<PerformOperationsFn>> = OnceLock::new();
static PENDING: OnceLock<Mutex<HashMap<usize, PendingBatch>>> = OnceLock::new();
static NATIVE_OPERATION_FLAGS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
static ACTIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static UNLOADING: AtomicBool = AtomicBool::new(false);
static CAPTURE_GENERATION: AtomicU64 = AtomicU64::new(1);
static SHELL_PROBE_CLOCK: OnceLock<Instant> = OnceLock::new();
const MAX_CONCURRENT_PROBES: usize = 8;
static PROBES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static CAPTURE_AUTHORIZATION: RwLock<Option<CaptureSession>> = RwLock::new(None);
static SERVICE_READY_NAME: OnceLock<Vec<u16>> = OnceLock::new();
static DETOUR_WAS_ENABLED: AtomicBool = AtomicBool::new(false);
static STATE_CAPACITY_FAIL_OPEN: AtomicBool = AtomicBool::new(false);
static IPC_SAFETY_FAIL_OPEN: AtomicBool = AtomicBool::new(false);
static IPC_DRAINING: AtomicBool = AtomicBool::new(false);
static IO_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static IO_REAPER: OnceLock<SyncSender<ManuallyDrop<PendingIo>>> = OnceLock::new();

// Covers one normally scheduled desktop frame while remaining far below the former
// 80-200 ms stalls that made Explorer feel blocked. Every pipe stage shares this one
// deadline; there is no per-stage multiplication.
const IPC_TOTAL_BUDGET: Duration = Duration::from_millis(20);
const SLOW_SHELL_PROBE: Duration = Duration::from_millis(100);
const SHELL_PROBE_COOLDOWN_MS: u64 = 30_000;
// Empty untainted bookkeeping can expire, but captured file paths must never expire: a
// delayed PerformOperations would otherwise be suppressed after its staged
// declarations were silently discarded. IUnknown::Release removes state when
// the actual IFileOperation lifetime ends, eliminating pointer-reuse leakage.
const PENDING_MAX_AGE: Duration = Duration::from_secs(5);
// Native-only markers describe declarations already in the live COM object's
// native queue. Only PerformOperations/final Release may clear them, not time.
// The state capacity limits below keep abandoned objects bounded and fail open.
const MAX_PENDING_BATCHES: usize = 128;
const MAX_NATIVE_ONLY_STATES: usize = 128;
const MAX_OPERATIONS_PER_BATCH: usize = 2048;
const MAX_SOURCES_PER_BATCH: usize = 4096;
const UNSUPPORTED_OPERATION_FLAGS: u32 = FOF_MULTIDESTFILES.0 | FOF_NORECURSION.0;
const HOOK_COUNT: usize = 16;
const IO_REAPER_CAPACITY: usize = 64;
const IO_REAPER_GRACE: Duration = Duration::from_millis(500);
// IUnknown owns slots 0..=2. SetProperties is IFileOperation method index 5;
// windows 0.58 keeps that slot private unless its PropertiesSystem feature is
// enabled, but the generated repr(C) vtable still contains it as a pointer-sized
// field. The adjacent public slots are SetProgressDialog (5) and SetOwnerWindow
// (7), confirming this stable COM slot without changing Cargo features.
const SET_PROPERTIES_VTABLE_SLOT: usize = 3 + 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeConnectAction {
    FailFast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoStart {
    Completed,
    Pending,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelPoll {
    Finished,
    Reap,
}

#[derive(Debug)]
struct EnableSequenceError {
    failed_index: usize,
    cause: String,
    rollback_failures: Vec<(usize, String)>,
}

impl std::fmt::Display for EnableSequenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "hook {} could not be enabled: {}",
            self.failed_index, self.cause
        )?;
        if !self.rollback_failures.is_empty() {
            write!(
                formatter,
                "; rollback failed for {:?}",
                self.rollback_failures
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for EnableSequenceError {}

#[derive(Debug)]
pub struct HookInstallFailure {
    message: String,
    safe_to_unload: bool,
}

impl HookInstallFailure {
    pub fn safe_to_unload(&self) -> bool {
        self.safe_to_unload
    }
}

impl std::fmt::Display for HookInstallFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HookInstallFailure {}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        (handle != INVALID_HANDLE_VALUE && !handle.is_invalid()).then(|| Self(handle))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

// One exchange issues at most one operation at a time. Reserve its possible
// handoff before opening the pipe, including entries already being reaped.
struct IoPermit(&'static AtomicUsize);

impl IoPermit {
    fn try_acquire(counter: &'static AtomicUsize) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < IO_REAPER_CAPACITY).then(|| count + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for IoPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct PipeLease {
    handle: OwnedHandle,
    _permit: IoPermit,
}

struct PipeSession(Option<PipeLease>);

impl PipeSession {
    fn new(handle: OwnedHandle, permit: IoPermit) -> Self {
        Self(Some(PipeLease {
            handle,
            _permit: permit,
        }))
    }

    fn raw(&self) -> Option<HANDLE> {
        self.0.as_ref().map(|pipe| pipe.handle.raw())
    }
}

enum PendingBuffer {
    Read(Box<[u8]>),
    Write(Box<[u8]>),
}

struct ActiveIo {
    event: OwnedHandle,
    overlapped: Box<OVERLAPPED>,
    buffer: PendingBuffer,
}

impl ActiveIo {
    fn read(length: usize) -> Option<Self> {
        Self::new(PendingBuffer::Read(vec![0; length].into_boxed_slice()))
    }

    fn write(buffer: &[u8]) -> Option<Self> {
        Self::new(PendingBuffer::Write(buffer.to_vec().into_boxed_slice()))
    }

    fn new(buffer: PendingBuffer) -> Option<Self> {
        let event =
            OwnedHandle::new(unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok()? })?;
        let overlapped = Box::new(OVERLAPPED {
            hEvent: event.raw(),
            ..Default::default()
        });
        Some(Self {
            event,
            overlapped,
            buffer,
        })
    }

    fn wait_for_completion(&self, timeout_ms: u32) -> bool {
        (unsafe { WaitForSingleObject(self.event.raw(), timeout_ms) }) == WAIT_OBJECT_0
    }
}

struct PendingIo {
    pipe: PipeLease,
    active: ActiveIo,
    since: Instant,
}

// Every pointer reachable by OVERLAPPED is owned by PendingIo, remains heap-stable
// while it crosses the channel, and is touched by only the reaper after hand-off.
unsafe impl Send for PendingIo {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct PendingBatch {
    updated: Instant,
    generation: u64,
    mode: BatchMode,
    operations: Vec<ShellFileOperation>,
    source_count: usize,
    path_bytes: usize,
    drain: DrainState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainState {
    Idle,
    Resolving,
    Bridge,
    Finalizing,
    NativePerform,
}

impl DrainState {
    fn blocks_declarations(self) -> bool {
        matches!(self, Self::Resolving | Self::Bridge)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    Capturing,
    NativeOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureDecision {
    Captured,
    NativeOnly,
}

#[derive(Clone, Copy)]
struct DeclarationRoom {
    sources: usize,
    path_bytes: usize,
}

impl PendingBatch {
    fn capturing(now: Instant) -> Self {
        Self {
            updated: now,
            generation: CAPTURE_GENERATION.load(Ordering::Acquire),
            mode: BatchMode::Capturing,
            operations: Vec::new(),
            source_count: 0,
            path_bytes: 0,
            drain: DrainState::Idle,
        }
    }

    fn native_only(now: Instant) -> Self {
        let mut batch = Self::capturing(now);
        batch.require_native(now);
        batch
    }

    fn room_for(&self, cmd: FastCopyCmd) -> Option<DeclarationRoom> {
        if self.is_native_only()
            || self.operations.len() >= MAX_OPERATIONS_PER_BATCH
            || self.source_count >= MAX_SOURCES_PER_BATCH
            || self.path_bytes >= ipc::MAX_IPC_FRAME_BYTES
            || self
                .operations
                .first()
                .is_some_and(|first| first.cmd != cmd)
        {
            return None;
        }
        Some(DeclarationRoom {
            sources: MAX_SOURCES_PER_BATCH - self.source_count,
            path_bytes: ipc::MAX_IPC_FRAME_BYTES - self.path_bytes,
        })
    }

    fn capture(&mut self, operation: ShellFileOperation, now: Instant) -> CaptureDecision {
        self.updated = now;
        // A Shell callback may have re-entered since preflight. Never acknowledge
        // an overflow item: flush the prefix, then forward the original arguments.
        let new_sources = operation.sources.len();
        if new_sources == 0
            || self
                .room_for(operation.cmd)
                .is_none_or(|room| new_sources > room.sources)
            || self
                .operations
                .first()
                .is_some_and(|first| first.dest != operation.dest)
        {
            self.require_native(now);
            return CaptureDecision::NativeOnly;
        }

        // Path bytes alone are a lower bound on the JSON frame. Do not keep
        // accumulating, cloning and serializing a batch that cannot be offered.
        let path_bytes = operation.sources.iter().fold(
            operation
                .dest
                .as_os_str()
                .len()
                .saturating_add(operation.target_name.as_ref().map_or(0, String::len)),
            |total, source| total.saturating_add(source.as_os_str().len()),
        );
        if self.path_bytes.saturating_add(path_bytes) > ipc::MAX_IPC_FRAME_BYTES {
            self.require_native(now);
            return CaptureDecision::NativeOnly;
        }
        self.path_bytes += path_bytes;

        self.source_count += new_sources;
        self.operations.push(operation);
        CaptureDecision::Captured
    }

    fn require_native(&mut self, now: Instant) {
        self.updated = now;
        self.mode = BatchMode::NativeOnly;
    }

    fn is_native_only(&self) -> bool {
        self.drain != DrainState::Idle || self.mode == BatchMode::NativeOnly
    }

    fn is_expired_at(&self, now: Instant) -> bool {
        if !self.operations.is_empty() || self.is_native_only() {
            return false;
        }
        now.saturating_duration_since(self.updated) > PENDING_MAX_AGE
    }
}

struct HookCallGuard(u64);

impl HookCallGuard {
    fn enter() -> Self {
        // Count every callback before consulting the shutdown state. A callback
        // that was already redirected while detours are being disabled must
        // still keep the DLL resident until its original call returns.
        ACTIVE_CALLS.fetch_add(1, Ordering::AcqRel);
        Self(CAPTURE_GENERATION.load(Ordering::Acquire))
    }

    fn interception_allowed(&self) -> bool {
        !UNLOADING.load(Ordering::Acquire) && self.0 == CAPTURE_GENERATION.load(Ordering::Acquire)
    }

    fn try_capture(
        &self,
        this: *mut c_void,
        command: FastCopyCmd,
        invalid_arguments: bool,
        has_sink: bool,
        resolve: impl FnOnce(DeclarationRoom) -> Option<ShellFileOperation>,
    ) -> bool {
        self.interception_allowed()
            && capture_operation_when_ready(
                invalid_arguments || ipc_unavailable(),
                || capture_endpoint_ready(self.0),
                || item_capture_allowed(has_sink, || operation_flags_supported(this)),
                || Some(resolve_declaration(this, command, self.0, resolve)),
            ) == Some(CaptureDecision::Captured)
    }
}

impl Drop for HookCallGuard {
    fn drop(&mut self) {
        ACTIVE_CALLS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn install_hooks() -> Result<(), HookInstallFailure> {
    install_hooks_inner().map_err(|error| HookInstallFailure {
        message: error.to_string(),
        safe_to_unload: failed_install_is_safe_to_unload(
            DETOUR_WAS_ENABLED.load(Ordering::Acquire),
            enabled_hook_count(),
            ACTIVE_CALLS.load(Ordering::Acquire),
            staged_operation_count(),
        ),
    })
}

fn install_hooks_inner() -> Result<(), Box<dyn std::error::Error>> {
    if installed_hook_count() != 0 {
        return Err("IFileOperation hooks were already initialized".into());
    }
    // Detours are enabled one at a time. Keep every callback in native
    // fail-open mode until the complete set has committed successfully.
    UNLOADING.store(true, Ordering::Release);
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }?;
    let vtable = Interface::vtable(&operation);
    let set_properties_method =
        unsafe { set_properties_vtable_method(vtable as *const _ as *const c_void) };
    let mut targets = [
        vtable.base__.Release as usize,
        vtable.Advise as usize,
        set_properties_method as usize,
        vtable.ApplyPropertiesToItem as usize,
        vtable.ApplyPropertiesToItems as usize,
        vtable.RenameItem as usize,
        vtable.RenameItems as usize,
        vtable.MoveItem as usize,
        vtable.MoveItems as usize,
        vtable.CopyItem as usize,
        vtable.CopyItems as usize,
        vtable.DeleteItem as usize,
        vtable.DeleteItems as usize,
        vtable.NewItem as usize,
        vtable.SetOperationFlags as usize,
        vtable.PerformOperations as usize,
    ];
    targets.sort_unstable();
    if targets.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("IFileOperation methods share a detour target; keeping Windows native".into());
    }

    let release = unsafe { GenericDetour::new(vtable.base__.Release, hooked_release)? };
    let advise = unsafe { GenericDetour::new(vtable.Advise, hooked_advise)? };
    let set_properties =
        unsafe { GenericDetour::new(set_properties_method, hooked_set_properties)? };
    let apply_properties_item = unsafe {
        GenericDetour::new(
            vtable.ApplyPropertiesToItem,
            hooked_apply_properties_to_item,
        )?
    };
    let apply_properties_items = unsafe {
        GenericDetour::new(
            vtable.ApplyPropertiesToItems,
            hooked_apply_properties_to_items,
        )?
    };
    let rename_item = unsafe { GenericDetour::new(vtable.RenameItem, hooked_rename_item)? };
    let rename_items = unsafe { GenericDetour::new(vtable.RenameItems, hooked_rename_items)? };
    let copy_item = unsafe { GenericDetour::new(vtable.CopyItem, hooked_copy_item)? };
    let copy_items = unsafe { GenericDetour::new(vtable.CopyItems, hooked_copy_items)? };
    let move_item = unsafe { GenericDetour::new(vtable.MoveItem, hooked_move_item)? };
    let move_items = unsafe { GenericDetour::new(vtable.MoveItems, hooked_move_items)? };
    let delete_item = unsafe { GenericDetour::new(vtable.DeleteItem, hooked_delete_item)? };
    let delete_items = unsafe { GenericDetour::new(vtable.DeleteItems, hooked_delete_items)? };
    let new_item = unsafe { GenericDetour::new(vtable.NewItem, hooked_new_item)? };
    let set_flags =
        unsafe { GenericDetour::new(vtable.SetOperationFlags, hooked_set_operation_flags)? };
    let perform =
        unsafe { GenericDetour::new(vtable.PerformOperations, hooked_perform_operations)? };

    RELEASE_HOOK
        .set(release)
        .map_err(|_| "IUnknown::Release hook already installed")?;
    ADVISE_HOOK
        .set(advise)
        .map_err(|_| "Advise hook already installed")?;
    SET_PROPERTIES_HOOK
        .set(set_properties)
        .map_err(|_| "SetProperties hook already installed")?;
    APPLY_PROPERTIES_ITEM_HOOK
        .set(apply_properties_item)
        .map_err(|_| "ApplyPropertiesToItem hook already installed")?;
    APPLY_PROPERTIES_ITEMS_HOOK
        .set(apply_properties_items)
        .map_err(|_| "ApplyPropertiesToItems hook already installed")?;
    RENAME_ITEM_HOOK
        .set(rename_item)
        .map_err(|_| "RenameItem hook already installed")?;
    RENAME_ITEMS_HOOK
        .set(rename_items)
        .map_err(|_| "RenameItems hook already installed")?;
    MOVE_ITEM_HOOK
        .set(move_item)
        .map_err(|_| "MoveItem hook already installed")?;
    MOVE_ITEMS_HOOK
        .set(move_items)
        .map_err(|_| "MoveItems hook already installed")?;
    COPY_ITEM_HOOK
        .set(copy_item)
        .map_err(|_| "CopyItem hook already installed")?;
    COPY_ITEMS_HOOK
        .set(copy_items)
        .map_err(|_| "CopyItems hook already installed")?;
    DELETE_ITEM_HOOK
        .set(delete_item)
        .map_err(|_| "DeleteItem hook already installed")?;
    DELETE_ITEMS_HOOK
        .set(delete_items)
        .map_err(|_| "DeleteItems hook already installed")?;
    NEW_ITEM_HOOK
        .set(new_item)
        .map_err(|_| "NewItem hook already installed")?;
    SET_FLAGS_HOOK
        .set(set_flags)
        .map_err(|_| "SetOperationFlags hook already installed")?;
    PERFORM_HOOK
        .set(perform)
        .map_err(|_| "PerformOperations hook already installed")?;

    if let Err(error) = enable_sequence(
        HOOK_COUNT,
        |index| {
            unsafe { enable_hook_at(index) }.map_err(|error| error.to_string())?;
            DETOUR_WAS_ENABLED.store(true, Ordering::Release);
            Ok(())
        },
        |index| unsafe { disable_hook_at(index).map_err(|error| error.to_string()) },
    ) {
        // If even rollback could not restore every target, callbacks must remain
        // fail-open to the original methods and the DLL must stay resident.
        UNLOADING.store(true, Ordering::Release);
        return Err(Box::new(error));
    }
    if let Err(error) = ensure_io_reaper() {
        for index in rollback_order(HOOK_COUNT) {
            if hook_is_installed(index) {
                let _ = unsafe { disable_hook_at(index) };
            }
        }
        return Err(error.into());
    }
    Ok(())
}

struct CaptureSession {
    grant: StdOwnedHandle,
    host_liveness: Arc<StdOwnedHandle>,
    probes: Arc<ProbeWindow>,
}

pub fn start_capture(
    grant: StdOwnedHandle,
    host_liveness: Arc<StdOwnedHandle>,
    service_ready_name: Vec<u16>,
) {
    let _ = SERVICE_READY_NAME.set(service_ready_name);
    let mut current = CAPTURE_AUTHORIZATION
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel);
    *current = Some(CaptureSession {
        grant,
        host_liveness,
        probes: Arc::default(),
    });
    UNLOADING.store(false, Ordering::Release);
}

pub fn retire_capture() {
    UNLOADING.store(true, Ordering::Release);
}

pub fn stop_capture() {
    retire_capture();
    let mut current = CAPTURE_AUTHORIZATION
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel);
    let authorization = current.take();
    drop(current);
    drop(authorization);
}

fn capture_is_authorized_for(generation: u64) -> bool {
    capture_authorization_for(generation).is_some()
}

fn capture_authorization_for(
    generation: u64,
) -> Option<RwLockReadGuard<'static, Option<CaptureSession>>> {
    // Explorer never waits for the lifecycle worker to replace its session.
    let authorization = CAPTURE_AUTHORIZATION.try_read().ok()?;
    if UNLOADING.load(Ordering::Acquire) || generation != CAPTURE_GENERATION.load(Ordering::Acquire)
    {
        return None;
    }
    let event = &authorization.as_ref()?.grant;
    let enabled = unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), 0) } == WAIT_OBJECT_0;
    enabled.then_some(authorization)
}

unsafe fn set_properties_vtable_method(vtable: *const c_void) -> OneObjectFn {
    let slot = (vtable as *const *const c_void)
        .add(SET_PROPERTIES_VTABLE_SLOT)
        .read();
    std::mem::transmute::<*const c_void, OneObjectFn>(slot)
}

fn ipc_unavailable() -> bool {
    IPC_SAFETY_FAIL_OPEN.load(Ordering::Acquire)
        || IPC_DRAINING.load(Ordering::Acquire)
        || IO_IN_FLIGHT.load(Ordering::Acquire) >= IO_REAPER_CAPACITY
}

fn ensure_io_reaper() -> Result<(), String> {
    let (sender, receiver) = sync_channel::<ManuallyDrop<PendingIo>>(IO_REAPER_CAPACITY);
    std::thread::Builder::new()
        .name("fluentcopy-ipc-reaper".to_string())
        .spawn(move || {
            let mut pending = Vec::with_capacity(IO_REAPER_CAPACITY);
            loop {
                let next = if pending.is_empty() {
                    let Ok(next) = receiver.recv() else { break };
                    Some(next)
                } else {
                    // New cancellations always wake this wait, even while an older
                    // request is overdue. Never wait serially on individual pipes.
                    let interval = if IPC_DRAINING.load(Ordering::Acquire) {
                        IO_REAPER_GRACE
                    } else {
                        Duration::from_millis(20)
                    };
                    match receiver.recv_timeout(interval) {
                        Ok(next) => Some(next),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                };
                if let Some(next) = next {
                    cancel_pending_io(next, &mut pending);
                }
                let overdue = drain_completed_io(&mut pending, Instant::now());
                if IPC_DRAINING.swap(overdue, Ordering::AcqRel) != overdue {
                    super::trace_notice(if overdue {
                        "hook_lifecycle state=ipc_draining reason=cancel_pending"
                    } else {
                        "hook_lifecycle state=ipc_recovered reason=cancel_completed"
                    });
                }
            }
        })
        .map_err(|error| format!("IPC reaper could not start: {error}"))?;
    IO_REAPER
        .set(sender)
        .map_err(|_| "IPC reaper was already initialized".to_string())
}

fn cancel_pending_io(next: ManuallyDrop<PendingIo>, pending: &mut Vec<ManuallyDrop<PendingIo>>) {
    // This worker cannot claim a capability or replay any operation. It only
    // owns a timed-out pipe and its heap-stable I/O storage.
    let pipe = next.pipe.handle.raw();
    let overlapped = next.active.overlapped.as_ref();
    let mut transferred = 0;
    let poll = unsafe {
        let _ = CancelIoEx(pipe, Some(overlapped));
        GetOverlappedResultEx(pipe, overlapped, &mut transferred, 0, false)
    };
    if classify_cancel_poll(poll) == CancelPoll::Finished {
        drop(ManuallyDrop::into_inner(next));
    } else {
        pending.push(next);
    }
}

fn drain_completed_io(pending: &mut Vec<ManuallyDrop<PendingIo>>, now: Instant) -> bool {
    let mut overdue = false;
    for index in (0..pending.len()).rev() {
        // A private manual-reset event also signals terminal I/O errors.
        // Neither a wait failure nor the grace period proves completion.
        if pending[index].active.wait_for_completion(0) {
            drop(ManuallyDrop::into_inner(pending.swap_remove(index)));
        } else if now.saturating_duration_since(pending[index].since) >= IO_REAPER_GRACE {
            overdue = true;
        }
    }
    overdue
}

fn installed_hook_count() -> usize {
    (0..HOOK_COUNT)
        .filter(|index| hook_is_installed(*index))
        .count()
}

fn enabled_hook_count() -> usize {
    (0..HOOK_COUNT)
        .filter(|index| hook_is_enabled(*index))
        .count()
}

fn failed_install_is_safe_to_unload(
    detour_was_enabled: bool,
    enabled_hooks: usize,
    active_calls: usize,
    staged_operations: usize,
) -> bool {
    // A thread redirected before rollback may not have reached HookCallGuard.
    !detour_was_enabled && enabled_hooks == 0 && active_calls == 0 && staged_operations == 0
}

fn hook_is_enabled(index: usize) -> bool {
    match index {
        0 => RELEASE_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        1 => ADVISE_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        2 => SET_PROPERTIES_HOOK
            .get()
            .is_some_and(|hook| hook.is_enabled()),
        3 => APPLY_PROPERTIES_ITEM_HOOK
            .get()
            .is_some_and(|hook| hook.is_enabled()),
        4 => APPLY_PROPERTIES_ITEMS_HOOK
            .get()
            .is_some_and(|hook| hook.is_enabled()),
        5 => RENAME_ITEM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        6 => RENAME_ITEMS_HOOK
            .get()
            .is_some_and(|hook| hook.is_enabled()),
        7 => MOVE_ITEM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        8 => MOVE_ITEMS_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        9 => COPY_ITEM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        10 => COPY_ITEMS_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        11 => DELETE_ITEM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        12 => DELETE_ITEMS_HOOK
            .get()
            .is_some_and(|hook| hook.is_enabled()),
        13 => NEW_ITEM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        14 => SET_FLAGS_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        15 => PERFORM_HOOK.get().is_some_and(|hook| hook.is_enabled()),
        _ => false,
    }
}

fn hook_is_installed(index: usize) -> bool {
    match index {
        0 => RELEASE_HOOK.get().is_some(),
        1 => ADVISE_HOOK.get().is_some(),
        2 => SET_PROPERTIES_HOOK.get().is_some(),
        3 => APPLY_PROPERTIES_ITEM_HOOK.get().is_some(),
        4 => APPLY_PROPERTIES_ITEMS_HOOK.get().is_some(),
        5 => RENAME_ITEM_HOOK.get().is_some(),
        6 => RENAME_ITEMS_HOOK.get().is_some(),
        7 => MOVE_ITEM_HOOK.get().is_some(),
        8 => MOVE_ITEMS_HOOK.get().is_some(),
        9 => COPY_ITEM_HOOK.get().is_some(),
        10 => COPY_ITEMS_HOOK.get().is_some(),
        11 => DELETE_ITEM_HOOK.get().is_some(),
        12 => DELETE_ITEMS_HOOK.get().is_some(),
        13 => NEW_ITEM_HOOK.get().is_some(),
        14 => SET_FLAGS_HOOK.get().is_some(),
        15 => PERFORM_HOOK.get().is_some(),
        _ => false,
    }
}

unsafe fn enable_hook_at(index: usize) -> retour::Result<()> {
    match index {
        0 => RELEASE_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        1 => ADVISE_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        2 => SET_PROPERTIES_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        3 => APPLY_PROPERTIES_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        4 => APPLY_PROPERTIES_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        5 => RENAME_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        6 => RENAME_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        7 => MOVE_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        8 => MOVE_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        9 => COPY_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        10 => COPY_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        11 => DELETE_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        12 => DELETE_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        13 => NEW_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        14 => SET_FLAGS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        15 => PERFORM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .enable(),
        _ => Err(retour::Error::NotExecutable),
    }
}

unsafe fn disable_hook_at(index: usize) -> retour::Result<()> {
    match index {
        0 => RELEASE_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        1 => ADVISE_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        2 => SET_PROPERTIES_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        3 => APPLY_PROPERTIES_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        4 => APPLY_PROPERTIES_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        5 => RENAME_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        6 => RENAME_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        7 => MOVE_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        8 => MOVE_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        9 => COPY_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        10 => COPY_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        11 => DELETE_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        12 => DELETE_ITEMS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        13 => NEW_ITEM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        14 => SET_FLAGS_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        15 => PERFORM_HOOK
            .get()
            .ok_or(retour::Error::NotExecutable)?
            .disable(),
        _ => Err(retour::Error::NotExecutable),
    }
}

fn enable_sequence(
    count: usize,
    mut enable: impl FnMut(usize) -> Result<(), String>,
    mut disable: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), EnableSequenceError> {
    for index in 0..count {
        if let Err(cause) = enable(index) {
            let rollback_failures = rollback_order(index)
                .into_iter()
                .filter_map(|enabled_index| {
                    disable(enabled_index)
                        .err()
                        .map(|error| (enabled_index, error))
                })
                .collect();
            return Err(EnableSequenceError {
                failed_index: index,
                cause,
                rollback_failures,
            });
        }
    }
    Ok(())
}

fn rollback_order(enabled_count: usize) -> Vec<usize> {
    (0..enabled_count).rev().collect()
}

#[cfg(test)]
fn clear_runtime_state() {
    STATE_CAPACITY_FAIL_OPEN.store(false, Ordering::Release);
    if let Some(pending) = PENDING.get() {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
    if let Some(flags) = NATIVE_OPERATION_FLAGS.get() {
        flags
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

fn staged_operation_count() -> usize {
    PENDING
        .get()
        .map(|pending| {
            pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values()
                .map(|batch| batch.operations.len())
                .sum()
        })
        .unwrap_or(0)
}

fn forget_object_state(this: *mut c_void) {
    let key = this as usize;
    if let Some(pending) = PENDING.get() {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }
    if let Some(flags) = NATIVE_OPERATION_FLAGS.get() {
        flags
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }
}

fn enter_state_capacity_fail_open() {
    if !STATE_CAPACITY_FAIL_OPEN.swap(true, Ordering::AcqRel) {
        super::trace_notice("IFileOperation state capacity reached; using native semantics");
    }
}

fn forward_after_native_prepare(
    prepared: Result<(), HRESULT>,
    original: impl FnOnce() -> HRESULT,
) -> HRESULT {
    match prepared {
        Ok(()) => original(),
        Err(error) => error,
    }
}

unsafe extern "system" fn hooked_release(this: *mut c_void) -> u32 {
    let _call = HookCallGuard::enter();
    let remaining = RELEASE_HOOK.get().map(|hook| hook.call(this)).unwrap_or(1);
    if remaining == 0 {
        // The object memory is gone, but the pointer value remains a safe map key.
        // Removing state here prevents a future IFileOperation allocated at the same
        // address from inheriting paths or flags from the released object.
        forget_object_state(this);
    }
    remaining
}

unsafe extern "system" fn hooked_advise(
    this: *mut c_void,
    progress_sink: *mut c_void,
    cookie: *mut u32,
) -> HRESULT {
    let _call = HookCallGuard::enter();
    // Explorer normally registers a global progress sink before every ordinary
    // CopyItem/MoveItem batch. Advise is therefore lifecycle plumbing, not a
    // mixed file operation, and must never taint an otherwise interceptable
    // batch. Per-item sinks are still rejected by item_capture_allowed so Shell
    // extensions that require their own callback semantics remain native.
    ADVISE_HOOK
        .get()
        .map(|hook| hook.call(this, progress_sink, cookie))
        .unwrap_or_else(|| HRESULT::from_win32(1))
}

unsafe extern "system" fn hooked_set_properties(
    this: *mut c_void,
    properties: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        SET_PROPERTIES_HOOK
            .get()
            .map(|hook| hook.call(this, properties))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_apply_properties_to_item(
    this: *mut c_void,
    item: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        APPLY_PROPERTIES_ITEM_HOOK
            .get()
            .map(|hook| hook.call(this, item))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_apply_properties_to_items(
    this: *mut c_void,
    items: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        APPLY_PROPERTIES_ITEMS_HOOK
            .get()
            .map(|hook| hook.call(this, items))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_rename_item(
    this: *mut c_void,
    item: *mut c_void,
    new_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        RENAME_ITEM_HOOK
            .get()
            .map(|hook| hook.call(this, item, new_name, sink))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_rename_items(
    this: *mut c_void,
    items: *mut c_void,
    new_name: PCWSTR,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        RENAME_ITEMS_HOOK
            .get()
            .map(|hook| hook.call(this, items, new_name))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_delete_item(
    this: *mut c_void,
    item: *mut c_void,
    sink: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        DELETE_ITEM_HOOK
            .get()
            .map(|hook| hook.call(this, item, sink))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_delete_items(this: *mut c_void, items: *mut c_void) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        DELETE_ITEMS_HOOK
            .get()
            .map(|hook| hook.call(this, items))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_new_item(
    this: *mut c_void,
    destination: *mut c_void,
    attributes: u32,
    name: PCWSTR,
    template_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    let call = HookCallGuard::enter();
    let original = || {
        NEW_ITEM_HOOK
            .get()
            .map(|hook| hook.call(this, destination, attributes, name, template_name, sink))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    };
    if !call.interception_allowed() {
        return forward_after_native_prepare(prepare_native_bypass(this), original);
    }
    forward_after_native_prepare(prepare_native_bypass(this), original)
}

unsafe extern "system" fn hooked_set_operation_flags(
    this: *mut c_void,
    flags: FILEOPERATION_FLAGS,
) -> HRESULT {
    let _call = HookCallGuard::enter();
    if declaration_blocked(this) {
        return reentrant_declaration_error();
    }
    let result = SET_FLAGS_HOOK
        .get()
        .map(|hook| hook.call(this, flags))
        .unwrap_or_else(|| HRESULT::from_win32(1));
    if result.is_ok() {
        // This setting belongs to the COM object and can outlive a capture session.
        remember_operation_flags(this, flags);
        if flags_require_native(flags) {
            if let Err(error) = prepare_native_bypass(this) {
                return error;
            }
        }
    }
    result
}

unsafe extern "system" fn hooked_copy_item(
    this: *mut c_void,
    source: *mut c_void,
    destination: *mut c_void,
    copy_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    let deadline = Instant::now() + IPC_TOTAL_BUDGET;
    let call = HookCallGuard::enter();
    if call.try_capture(
        this,
        FastCopyCmd::Copy,
        source.is_null() || destination.is_null(),
        !sink.is_null(),
        |_| operation_from_single(FastCopyCmd::Copy, source, destination, copy_name, deadline),
    ) {
        return S_OK;
    }
    forward_after_native_prepare(prepare_native_bypass(this), || {
        call_original_copy_item(this, source, destination, copy_name, sink)
    })
}

unsafe extern "system" fn hooked_copy_items(
    this: *mut c_void,
    sources: *mut c_void,
    destination: *mut c_void,
) -> HRESULT {
    let deadline = Instant::now() + IPC_TOTAL_BUDGET;
    let call = HookCallGuard::enter();
    if call.try_capture(
        this,
        FastCopyCmd::Copy,
        sources.is_null() || destination.is_null(),
        false,
        |room| operation_from_many(FastCopyCmd::Copy, sources, destination, room, deadline),
    ) {
        return S_OK;
    }
    forward_after_native_prepare(prepare_native_bypass(this), || {
        COPY_ITEMS_HOOK
            .get()
            .map(|hook| hook.call(this, sources, destination))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    })
}

unsafe extern "system" fn hooked_move_item(
    this: *mut c_void,
    source: *mut c_void,
    destination: *mut c_void,
    new_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    let deadline = Instant::now() + IPC_TOTAL_BUDGET;
    let call = HookCallGuard::enter();
    if call.try_capture(
        this,
        FastCopyCmd::Move,
        source.is_null() || destination.is_null(),
        !sink.is_null(),
        |_| operation_from_single(FastCopyCmd::Move, source, destination, new_name, deadline),
    ) {
        return S_OK;
    }
    forward_after_native_prepare(prepare_native_bypass(this), || {
        call_original_move_item(this, source, destination, new_name, sink)
    })
}

unsafe extern "system" fn hooked_move_items(
    this: *mut c_void,
    sources: *mut c_void,
    destination: *mut c_void,
) -> HRESULT {
    let deadline = Instant::now() + IPC_TOTAL_BUDGET;
    let call = HookCallGuard::enter();
    if call.try_capture(
        this,
        FastCopyCmd::Move,
        sources.is_null() || destination.is_null(),
        false,
        |room| operation_from_many(FastCopyCmd::Move, sources, destination, room, deadline),
    ) {
        return S_OK;
    }
    forward_after_native_prepare(prepare_native_bypass(this), || {
        MOVE_ITEMS_HOOK
            .get()
            .map(|hook| hook.call(this, sources, destination))
            .unwrap_or_else(|| HRESULT::from_win32(1))
    })
}

unsafe extern "system" fn hooked_perform_operations(this: *mut c_void) -> HRESULT {
    let deadline = Instant::now() + IPC_TOTAL_BUDGET;
    let call = HookCallGuard::enter();
    let Ok(batch) = begin_perform(this) else {
        super::trace_notice("hook_lifecycle state=perform_busy reason=reentrant_perform");
        return HRESULT::from_win32(ERROR_BUSY.0);
    };
    let Some((_drain, batch)) = batch else {
        super::trace_notice("IFileOperation PerformOperations had no captured filesystem items");
        return perform_native(this);
    };
    if batch.operations.is_empty() {
        // A native-only queue can pump messages. Keep its marker alive through
        // the original call so re-entrant declarations cannot start an offer.
        return perform_native(this);
    }
    let native_only = batch.is_native_only() || batch.generation != call.0;
    let operations = batch.operations;
    let count = operations.len();

    if native_only
        || !call.interception_allowed()
        || !operation_flags_supported(this)
        || STATE_CAPACITY_FAIL_OPEN.load(Ordering::Acquire)
        || !has_one_command_and_destination(&operations)
    {
        let reason = if batch.generation != call.0 || !call.interception_allowed() {
            "session_changed"
        } else {
            "native_semantics"
        };
        return replay_and_perform(this, operations, batch.generation, reason);
    }

    let timing = super::trace_stage("ipc.handoff");
    let accepted = send_shell_batch(&operations, deadline, call.0);
    if let Some(timing) = timing {
        timing.finish(if accepted { "claimed" } else { "native" });
    }
    if accepted {
        super::trace_decision("claimed", "ownership_token", count, batch.generation);
        // The service owns the declarations. The original call may report an
        // empty native queue because none of those declarations were forwarded.
        begin_native_finalize(this);
        return claimed_perform_result(call_original_perform(this, "claimed.native_finalize"));
    }

    replay_and_perform(this, operations, batch.generation, "ipc_not_claimed")
}

unsafe fn replay_and_perform(
    this: *mut c_void,
    operations: Vec<ShellFileOperation>,
    generation: u64,
    reason: &'static str,
) -> HRESULT {
    let count = operations.len();
    if let Err(error) = replay_batch_into_native(this, operations) {
        super::trace_decision("replay_failed", reason, count, generation);
        return error;
    }
    super::trace_decision("native_queued", reason, count, generation);
    begin_native_finalize(this);
    perform_native(this)
}

fn has_one_command_and_destination(operations: &[ShellFileOperation]) -> bool {
    operations.split_first().is_some_and(|(first, rest)| {
        rest.iter()
            .all(|operation| operation.cmd == first.cmd && operation.dest == first.dest)
    })
}

fn claimed_perform_result(native_result: HRESULT) -> HRESULT {
    if native_result == E_UNEXPECTED {
        S_OK
    } else {
        native_result
    }
}

fn capture_operation_when_ready<T>(
    circuit_open: bool,
    service_ready: impl FnOnce() -> Option<Arc<ProbeWindow>>,
    eligible: impl FnOnce() -> bool,
    capture: impl FnOnce() -> Option<T>,
) -> Option<T> {
    // Do not call Shell COM merely to discover at PerformOperations that the
    // daemon is absent. This is only an early fail-open gate: the final IPC
    // ownership handshake still rechecks service readiness and its deadline.
    if circuit_open {
        return None;
    }
    let window = service_ready()?;
    if !eligible() {
        return None;
    }
    let Some(_probe) = window.reserve(&PROBES_IN_FLIGHT, probe_time_ms()) else {
        super::trace_notice("hook_lifecycle state=native_bypass reason=shell_probe_busy");
        return None;
    };
    capture()
}

fn probe_time_ms() -> u64 {
    let clock = SHELL_PROBE_CLOCK.get_or_init(Instant::now);
    (clock.elapsed().as_millis() as u64).saturating_add(1)
}

// Stuck calls still count against the process-wide limit after a restart.
// Their age and late cooldown, however, belong only to their original grant.
// Keep no authorization handle or lifecycle lock across Shell calls.
#[derive(Default)]
struct ProbeWindow {
    starts: [AtomicU64; MAX_CONCURRENT_PROBES],
    cooldown_until: AtomicU64,
}

impl ProbeWindow {
    fn cooling_down(&self, now_ms: u64) -> bool {
        now_ms < self.cooldown_until.load(Ordering::Acquire)
    }

    fn reserve<'a>(&'a self, total: &'a AtomicUsize, now_ms: u64) -> Option<ProbeSlot<'a>> {
        if self.starts.iter().any(|slot| {
            let start = slot.load(Ordering::Acquire);
            start != 0 && now_ms.saturating_sub(start) >= SLOW_SHELL_PROBE.as_millis() as u64
        }) || self.cooling_down(now_ms)
        {
            return None;
        }
        total
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CONCURRENT_PROBES).then_some(n + 1)
            })
            .ok()?;
        for slot in &self.starts {
            if slot
                .compare_exchange(0, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(ProbeSlot {
                    window: self,
                    slot,
                    total,
                    start: now_ms,
                });
            }
        }
        total.fetch_sub(1, Ordering::AcqRel);
        None
    }
}

struct ProbeSlot<'a> {
    window: &'a ProbeWindow,
    slot: &'a AtomicU64,
    total: &'a AtomicUsize,
    start: u64,
}

impl ProbeSlot<'_> {
    fn note_elapsed(&self, now_ms: u64) {
        // Include QueryInterface, enumeration and COM releases in the same
        // slow-call decision, including a late return after a budget expiry.
        if now_ms.saturating_sub(self.start) >= SLOW_SHELL_PROBE.as_millis() as u64 {
            self.window.cooldown_until.fetch_max(
                now_ms.saturating_add(SHELL_PROBE_COOLDOWN_MS),
                Ordering::AcqRel,
            );
            if CAPTURE_AUTHORIZATION.try_read().is_ok_and(|guard| {
                guard
                    .as_ref()
                    .is_some_and(|session| std::ptr::eq(session.probes.as_ref(), self.window))
            }) {
                super::trace_notice("hook_lifecycle state=native_cooldown reason=slow_shell_probe");
            }
        }
    }
}

impl Drop for ProbeSlot<'_> {
    fn drop(&mut self) {
        self.note_elapsed(probe_time_ms());
        self.slot.store(0, Ordering::Release);
        self.total.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe fn operation_from_single(
    command: FastCopyCmd,
    source: *mut c_void,
    destination: *mut c_void,
    target_name: PCWSTR,
    deadline: Instant,
) -> Option<ShellFileOperation> {
    let target_name = pcwstr_text(target_name, deadline)?;
    Some(ShellFileOperation {
        cmd: command,
        sources: vec![shell_item_path(
            source,
            "com.source.GetDisplayName",
            deadline,
        )?],
        dest: shell_item_path(destination, "com.destination.GetDisplayName", deadline)?,
        target_name,
    })
}

unsafe fn pcwstr_text(value: PCWSTR, deadline: Instant) -> Option<Option<String>> {
    if Instant::now() >= deadline {
        return None;
    }
    if value.is_null() || *value.as_ptr() == 0 {
        return Some(None);
    }
    let length = utf16_len_until(value.as_ptr(), deadline)?;
    // The IPC target name is a String. Let Shell handle names it cannot encode.
    let text = String::from_utf16(std::slice::from_raw_parts(value.as_ptr(), length)).ok()?;
    (Instant::now() < deadline).then_some(Some(text))
}

unsafe fn utf16_len_until(value: *const u16, deadline: Instant) -> Option<usize> {
    for index in 0usize.. {
        // Read one code unit at a time to respect the terminator, but avoid
        // querying the clock for every character in a long path.
        if index % 32 == 0 && Instant::now() >= deadline {
            return None;
        }
        if *value.add(index) == 0 {
            return Some(index);
        }
    }
    None
}

unsafe fn operation_from_many(
    command: FastCopyCmd,
    sources: *mut c_void,
    destination: *mut c_void,
    mut room: DeclarationRoom,
    deadline: Instant,
) -> Option<ShellFileOperation> {
    let destination = shell_item_path(destination, "com.destination.GetDisplayName", deadline)?;
    room.path_bytes = room.path_bytes.checked_sub(destination.as_os_str().len())?;
    let source_paths = shell_item_paths(sources, room, deadline)?;
    (!source_paths.is_empty()).then_some(ShellFileOperation {
        cmd: command,
        sources: source_paths,
        dest: destination,
        target_name: None,
    })
}

unsafe fn shell_item_path(
    raw: *mut c_void,
    stage: &'static str,
    deadline: Instant,
) -> Option<PathBuf> {
    let item = IShellItem::from_raw_borrowed(&raw)?;
    shell_item_path_ref(item, stage, deadline)
}

fn shell_probe<T>(
    stage: &'static str,
    deadline: Instant,
    call: impl FnOnce() -> windows::core::Result<T>,
) -> Option<windows::core::Result<T>> {
    if Instant::now() >= deadline {
        return None;
    }
    let timing = super::trace_stage(stage);
    if timing.is_some() && Instant::now() >= deadline {
        if let Some(timing) = timing {
            timing.finish("skipped_budget");
        }
        return None;
    }
    let result = call();
    let finished = Instant::now();
    let within_budget = finished < deadline;
    if let Some(timing) = timing {
        let outcome = if !within_budget {
            "over_budget"
        } else if result.is_ok() {
            "ok"
        } else {
            "error"
        };
        timing.finish(outcome);
    }
    within_budget.then_some(result)
}

struct ShellAllocatedName {
    value: PWSTR,
}

impl Drop for ShellAllocatedName {
    fn drop(&mut self) {
        if !self.value.is_null() {
            unsafe { CoTaskMemFree(Some(self.value.0.cast::<c_void>().cast_const())) };
        }
    }
}

unsafe fn shell_item_path_ref(
    item: &IShellItem,
    stage: &'static str,
    deadline: Instant,
) -> Option<PathBuf> {
    let value = shell_probe(stage, deadline, || {
        item.GetDisplayName(SIGDN_FILESYSPATH)
            .map(|value| ShellAllocatedName { value })
    })?
    .ok()?;
    if value.value.is_null() {
        return None;
    }
    let length = utf16_len_until(value.value.0, deadline)?;
    let name = OsString::from_wide(std::slice::from_raw_parts(value.value.0, length));
    let path = PathBuf::from(name);
    // Preserve the caller's original item if its file-system path cannot be
    // expressed as an absolute path in the handoff. Reinterpreting the name
    // would lose the original Shell item's context.
    if !path.is_absolute() || path.to_str().is_none() || Instant::now() >= deadline {
        return None;
    }
    Some(path)
}

unsafe fn shell_item_paths(
    raw: *mut c_void,
    room: DeclarationRoom,
    deadline: Instant,
) -> Option<Vec<PathBuf>> {
    let unknown = IUnknown::from_raw_borrowed(&raw)?;
    if let Ok(array) = shell_probe("com.QueryInterface.IShellItemArray", deadline, || {
        unknown.cast::<IShellItemArray>()
    })? {
        return paths_from_array(&array, room, deadline);
    }
    if let Ok(data_object) = shell_probe("com.QueryInterface.IDataObject", deadline, || {
        unknown.cast::<IDataObject>()
    })? {
        let array: IShellItemArray =
            shell_probe("com.CreateArrayFromDataObject", deadline, || {
                SHCreateShellItemArrayFromDataObject(&data_object)
            })?
            .ok()?;
        return paths_from_array(&array, room, deadline);
    }
    let item = shell_probe("com.QueryInterface.IShellItem", deadline, || {
        unknown.cast::<IShellItem>()
    })?
    .ok()?;
    Some(vec![shell_item_path_ref(
        &item,
        "com.source.GetDisplayName",
        deadline,
    )?])
}

unsafe fn paths_from_array(
    array: &IShellItemArray,
    room: DeclarationRoom,
    deadline: Instant,
) -> Option<Vec<PathBuf>> {
    let count = shell_probe("com.array.GetCount", deadline, || array.GetCount())?.ok()?;
    let mut bytes = 0usize;
    collect_bounded_items_until(count, room.sources, deadline, |index| {
        let item = shell_probe("com.array.GetItemAt", deadline, || array.GetItemAt(index))?.ok()?;
        let path = shell_item_path_ref(&item, "com.source.GetDisplayName", deadline)?;
        bytes = bytes.saturating_add(path.as_os_str().len());
        (bytes <= room.path_bytes).then_some(path)
    })
}

fn collect_bounded_items_until<T>(
    count: u32,
    remaining_sources: usize,
    deadline: Instant,
    mut item_at: impl FnMut(u32) -> Option<T>,
) -> Option<Vec<T>> {
    let count = count as usize;
    if count > remaining_sources || Instant::now() >= deadline {
        return None;
    }
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        if Instant::now() >= deadline {
            return None;
        }
        let item = item_at(index as u32)?;
        if Instant::now() >= deadline {
            return None;
        }
        items.push(item);
    }
    Some(items)
}

#[cfg(test)]
fn queue_operation(this: *mut c_void, operation: ShellFileOperation) -> CaptureDecision {
    queue_operation_in_generation(this, operation, CAPTURE_GENERATION.load(Ordering::Acquire))
}

#[cfg(test)]
fn queue_operation_in_generation(
    this: *mut c_void,
    operation: ShellFileOperation,
    generation: u64,
) -> CaptureDecision {
    resolve_declaration(this, operation.cmd, generation, |_| Some(operation))
}

// GetDisplayName, array enumeration and even releasing temporary Shell items
// may pump messages. Reserve this object before the first COM call so a nested
// declaration or Perform cannot overtake this one. Never hold the map across COM.
fn resolve_declaration(
    this: *mut c_void,
    command: FastCopyCmd,
    generation: u64,
    resolve: impl FnOnce(DeclarationRoom) -> Option<ShellFileOperation>,
) -> CaptureDecision {
    let key = this as usize;
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new()));
    let room = {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        if !can_stage(generation) || (!pending.contains_key(&key) && !has_batch_capacity(&pending))
        {
            return CaptureDecision::NativeOnly;
        }
        let batch = pending
            .entry(key)
            .or_insert_with(|| PendingBatch::capturing(Instant::now()));
        if batch.generation != generation {
            return CaptureDecision::NativeOnly;
        }
        let Some(room) = batch.room_for(command) else {
            return CaptureDecision::NativeOnly;
        };
        batch.drain = DrainState::Resolving;
        room
    };
    let operation = resolve(room);
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    let Some(batch) = pending.get_mut(&key) else {
        return CaptureDecision::NativeOnly;
    };
    if batch.drain != DrainState::Resolving || batch.generation != generation {
        return CaptureDecision::NativeOnly;
    }
    batch.drain = DrainState::Idle;
    let now = Instant::now();
    if let Some(operation) = operation.filter(|_| can_stage(generation)) {
        batch.capture(operation, now)
    } else {
        batch.require_native(now);
        CaptureDecision::NativeOnly
    }
}

fn can_stage(generation: u64) -> bool {
    !UNLOADING.load(Ordering::Acquire)
        && !STATE_CAPACITY_FAIL_OPEN.load(Ordering::Acquire)
        && generation == CAPTURE_GENERATION.load(Ordering::Acquire)
}

fn native_batch(
    pending: &mut HashMap<usize, PendingBatch>,
    key: usize,
) -> Option<&mut PendingBatch> {
    let now = Instant::now();
    pending.retain(|_, batch| !batch.is_expired_at(now));
    if !pending.contains_key(&key) && pending.len() >= MAX_PENDING_BATCHES + MAX_NATIVE_ONLY_STATES
    {
        enter_state_capacity_fail_open();
        return None;
    }
    Some(
        pending
            .entry(key)
            .and_modify(|batch| batch.require_native(now))
            .or_insert_with(|| PendingBatch::native_only(now)),
    )
}

fn mark_native_only(this: *mut c_void) {
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    let _ = native_batch(&mut pending, this as usize);
}

fn has_batch_capacity(pending: &HashMap<usize, PendingBatch>) -> bool {
    pending.len() < MAX_PENDING_BATCHES + MAX_NATIVE_ONLY_STATES
        && (pending.len() < MAX_PENDING_BATCHES
            || pending
                .values()
                .filter(|b| b.drain == DrainState::Resolving || !b.is_native_only())
                .count()
                < MAX_PENDING_BATCHES)
}

// Shell can re-enter while a declaration is being reconstructed, or while
// PerformOperations pumps messages. Keep the object native during that gap.
// No map lock spans a COM call or IPC. The outer owner alone drains the queue.
struct BatchDrain(usize);

impl Drop for BatchDrain {
    fn drop(&mut self) {
        let Some(pending) = PENDING.get() else { return };
        let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(batch) = pending
            .get_mut(&self.0)
            .filter(|batch| batch.drain != DrainState::Idle)
        {
            batch.drain = DrainState::Idle;
            // A nested declaration, failed native Perform, or partially
            // replayed suffix leaves a native-only marker for the next call.
            if !batch.is_native_only() && batch.operations.is_empty() {
                pending.remove(&self.0);
            }
        }
    }
}

fn begin_perform(this: *mut c_void) -> Result<Option<(BatchDrain, PendingBatch)>, ()> {
    let Some(pending) = PENDING.get() else {
        return Ok(None);
    };
    let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
    let key = this as usize;
    let Some(batch) = pending.get_mut(&key) else {
        return Ok(None);
    };
    match batch.drain {
        DrainState::Resolving | DrainState::Bridge | DrainState::Finalizing => return Err(()),
        // Windows still decides whether its own native Perform may re-enter.
        // The outer guard remains in place until that call has returned.
        DrainState::NativePerform => return Ok(None),
        DrainState::Idle => {}
    }
    let mut marker = PendingBatch::capturing(Instant::now());
    marker.drain = if batch.operations.is_empty() {
        DrainState::NativePerform
    } else {
        DrainState::Bridge
    };
    Ok(Some((BatchDrain(key), std::mem::replace(batch, marker))))
}

#[cfg(test)]
fn take_batch(this: *mut c_void) -> Option<PendingBatch> {
    PENDING
        .get()?
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&(this as usize))
}

fn declaration_blocked(this: *mut c_void) -> bool {
    PENDING.get().is_some_and(|pending| {
        pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(this as usize))
            .is_some_and(|batch| batch.drain.blocks_declarations())
    })
}

fn reentrant_declaration_error() -> HRESULT {
    super::trace_notice("hook_lifecycle state=declaration_busy reason=reentrant_declaration");
    HRESULT::from_win32(ERROR_BUSY.0)
}

fn begin_native_finalize(this: *mut c_void) {
    if let Some(pending) = PENDING.get() {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(batch) = pending.get_mut(&(this as usize)) {
            // Native Perform can enqueue more work. It may not drain the
            // bridge a second time, but new declarations stay with Windows.
            batch.drain = DrainState::Finalizing;
        }
    }
}

fn take_staged_operations(
    this: *mut c_void,
) -> Result<Option<(BatchDrain, u64, Vec<ShellFileOperation>)>, HRESULT> {
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    let key = this as usize;
    if pending
        .get(&key)
        .is_some_and(|batch| batch.drain.blocks_declarations())
    {
        return Err(reentrant_declaration_error());
    }
    let Some(batch) = native_batch(&mut pending, key) else {
        return Ok(None);
    };
    if batch.drain != DrainState::Idle || batch.operations.is_empty() {
        return Ok(None);
    }
    batch.drain = DrainState::Bridge;
    batch.source_count = 0;
    batch.path_bytes = 0;
    Ok(Some((
        BatchDrain(this as usize),
        batch.generation,
        std::mem::take(&mut batch.operations),
    )))
}

fn restore_staged_operations(this: *mut c_void, mut operations: Vec<ShellFileOperation>) {
    if operations.is_empty() {
        return;
    }
    let source_count = operations
        .iter()
        .map(|operation| operation.sources.len())
        .sum();
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending = pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let batch = pending
        .entry(this as usize)
        .or_insert_with(|| PendingBatch::capturing(now));
    batch.require_native(now);
    operations.append(&mut batch.operations);
    batch.operations = operations;
    batch.source_count = batch.source_count.saturating_add(source_count);
}

unsafe fn prepare_native_bypass(this: *mut c_void) -> Result<(), HRESULT> {
    let timing = super::trace_stage("native.prepare");
    let result = prepare_native_bypass_with(this, |operations| replay_operations(this, operations));
    if let Some(timing) = timing {
        timing.finish(if result.is_ok() { "ok" } else { "error" });
    }
    result
}

fn prepare_native_bypass_with(
    this: *mut c_void,
    replay: impl FnOnce(&[ShellFileOperation]) -> Result<(), (usize, usize, HRESULT)>,
) -> Result<(), HRESULT> {
    // Flush declarations that were previously held before the current method
    // is queued through the original vtable. This preserves declaration order
    // when a per-item sink, path conversion failure, or capacity boundary
    // forces the whole IFileOperation instance back to native semantics.
    let Some((_drain, generation, operations)) = take_staged_operations(this)? else {
        return Ok(());
    };
    let count = operations.len();
    if let Err((operation_index, source_index, error)) = replay(&operations) {
        restore_unreplayed_batch(this, operations, operation_index, source_index);
        super::trace_decision("replay_failed", "early_bypass", count, generation);
        return Err(error);
    }
    super::trace_decision("native_queued", "early_bypass", count, generation);
    Ok(())
}

#[cfg(test)]
fn replay_units(operations: Vec<ShellFileOperation>) -> Vec<ShellFileOperation> {
    let mut units = Vec::new();
    for operation in operations {
        for source in operation.sources {
            units.push(ShellFileOperation {
                cmd: operation.cmd,
                sources: vec![source],
                dest: operation.dest.clone(),
                target_name: operation.target_name.clone(),
            });
        }
    }
    units
}

fn remember_operation_flags(this: *mut c_void, flags: FILEOPERATION_FLAGS) {
    let requires_native = flags_require_native(flags);
    let states = if requires_native {
        NATIVE_OPERATION_FLAGS.get_or_init(|| Mutex::new(HashSet::new()))
    } else if let Some(states) = NATIVE_OPERATION_FLAGS.get() {
        states
    } else {
        return;
    };
    let mut states = states
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = this as usize;
    if !requires_native {
        states.remove(&key);
    } else if states.len() >= MAX_PENDING_BATCHES + MAX_NATIVE_ONLY_STATES && !states.contains(&key)
    {
        enter_state_capacity_fail_open();
    } else {
        states.insert(key);
    }
}

fn flags_require_native(flags: FILEOPERATION_FLAGS) -> bool {
    flags.0 & UNSUPPORTED_OPERATION_FLAGS != 0
}

fn item_capture_allowed(has_per_item_sink: bool, flags_supported: impl FnOnce() -> bool) -> bool {
    !has_per_item_sink && flags_supported()
}

fn operation_flags_supported(this: *mut c_void) -> bool {
    NATIVE_OPERATION_FLAGS.get().is_none_or(|states| {
        !states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&(this as usize))
    })
}

unsafe fn replay_batch_into_native(
    this: *mut c_void,
    operations: Vec<ShellFileOperation>,
) -> Result<(), HRESULT> {
    let timing = super::trace_stage("native.replay");
    let replay = replay_operations(this, &operations);
    if let Some(timing) = timing {
        timing.finish(if replay.is_ok() { "ok" } else { "error" });
    }
    if let Err((operation_index, source_index, error)) = replay {
        restore_unreplayed_batch(this, operations, operation_index, source_index);
        return Err(error);
    }
    Ok(())
}

fn restore_unreplayed_batch(
    this: *mut c_void,
    mut operations: Vec<ShellFileOperation>,
    operation_index: usize,
    source_index: usize,
) {
    // The native queue owns every preceding successful item. Keep only the
    // failed item and the untouched suffix for a later PerformOperations.
    operations.drain(..operation_index);
    operations[0].sources.drain(..source_index);
    restore_staged_operations(this, operations);
}

// Keep only the current destination, on this stack and in this apartment.
// Compare exact spellings. Never sort, merge sources or retain COM across retries.
fn replay_in_order<T>(
    operations: &[ShellFileOperation],
    mut destination_for: impl FnMut(&Path) -> Result<T, HRESULT>,
    mut enqueue: impl FnMut(&ShellFileOperation, &T) -> Result<(), (usize, HRESULT)>,
) -> Result<(), (usize, usize, HRESULT)> {
    let mut index = 0;
    for group in operations.chunk_by(|a, b| a.dest.as_os_str() == b.dest.as_os_str()) {
        let destination = destination_for(&group[0].dest).map_err(|error| (index, 0, error))?;
        for operation in group {
            enqueue(operation, &destination)
                .map_err(|(source_index, error)| (index, source_index, error))?;
            index += 1;
        }
    }
    Ok(())
}

unsafe fn replay_operations(
    this: *mut c_void,
    operations: &[ShellFileOperation],
) -> Result<(), (usize, usize, HRESULT)> {
    replay_in_order(
        operations,
        |path| create_shell_item(path),
        |operation, destination| {
            let target_name = operation.target_name.as_ref().map(|name| {
                name.encode_utf16()
                    .chain(std::iter::once(0))
                    .collect::<Vec<_>>()
            });
            let target_name = target_name
                .as_ref()
                .map(|value| PCWSTR(value.as_ptr()))
                .unwrap_or_else(PCWSTR::null);
            for (source_index, source_path) in operation.sources.iter().enumerate() {
                let source =
                    create_shell_item(source_path).map_err(|error| (source_index, error))?;
                let result = match operation.cmd {
                    FastCopyCmd::Copy => call_original_copy_item(
                        this,
                        source.as_raw(),
                        destination.as_raw(),
                        target_name,
                        std::ptr::null_mut(),
                    ),
                    FastCopyCmd::Move => call_original_move_item(
                        this,
                        source.as_raw(),
                        destination.as_raw(),
                        target_name,
                        std::ptr::null_mut(),
                    ),
                    _ => return Err((source_index, HRESULT::from_win32(1))),
                };
                if result.is_err() {
                    return Err((source_index, result));
                }
            }
            Ok(())
        },
    )
}

unsafe fn create_shell_item(path: &Path) -> Result<IShellItem, HRESULT> {
    let path_w = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    SHCreateItemFromParsingName(PCWSTR(path_w.as_ptr()), None).map_err(|error| error.code())
}

unsafe fn call_original_copy_item(
    this: *mut c_void,
    source: *mut c_void,
    destination: *mut c_void,
    copy_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    COPY_ITEM_HOOK
        .get()
        .map(|hook| hook.call(this, source, destination, copy_name, sink))
        .unwrap_or_else(|| HRESULT::from_win32(1))
}

unsafe fn call_original_move_item(
    this: *mut c_void,
    source: *mut c_void,
    destination: *mut c_void,
    new_name: PCWSTR,
    sink: *mut c_void,
) -> HRESULT {
    MOVE_ITEM_HOOK
        .get()
        .map(|hook| hook.call(this, source, destination, new_name, sink))
        .unwrap_or_else(|| HRESULT::from_win32(1))
}

unsafe fn call_original_perform(this: *mut c_void, stage: &'static str) -> HRESULT {
    let timing = super::trace_stage(stage);
    let result = PERFORM_HOOK
        .get()
        .map(|hook| hook.call(this))
        .unwrap_or_else(|| HRESULT::from_win32(1));
    if let Some(timing) = timing {
        timing.finish(if result.is_ok() { "ok" } else { "error" });
    }
    result
}

unsafe fn perform_native(this: *mut c_void) -> HRESULT {
    let result = call_original_perform(this, "native.PerformOperations");
    if result.is_err() {
        // A failed Perform does not tell the hook that Windows discarded its
        // queue. Keep later declarations on this object native until a retry
        // completes or the object is released.
        mark_native_only(this);
    }
    result
}

fn send_shell_batch(operations: &[ShellFileOperation], deadline: Instant, generation: u64) -> bool {
    if Instant::now() >= deadline {
        super::trace_notice("IPC declined: entry budget expired before request construction");
        return false;
    }
    match send_request(operations, deadline, generation) {
        Some(IpcResponse::ShellFileOperationResult { handled: true, .. }) => true,
        Some(IpcResponse::ShellFileOperationResult {
            handled: false,
            error,
        }) => {
            super::trace_notice(if error.is_some() {
                "IPC declined by service: error reported"
            } else {
                "IPC declined by service policy"
            });
            false
        }
        Some(_) => {
            super::trace_notice("IPC declined: unexpected service response");
            false
        }
        None => false,
    }
}

fn send_request(
    operations: &[ShellFileOperation],
    deadline: Instant,
    generation: u64,
) -> Option<IpcResponse> {
    if ipc_unavailable() {
        super::trace_notice("IPC declined: safety circuit breaker is open");
        return None;
    }
    if Instant::now() >= deadline {
        super::trace_notice("IPC declined: entry budget expired before service readiness check");
        return None;
    }
    if !capture_is_authorized_for(generation) || !service_ready() {
        super::trace_notice("IPC skipped: capture authorization or service readiness is absent");
        return None;
    }

    if Instant::now() >= deadline {
        super::trace_notice("IPC declined: entry budget expired during service readiness check");
        return None;
    }
    let permit = IoPermit::try_acquire(&IO_IN_FLIGHT)?;
    let request = IpcRequest::ShellFileOperationBatch {
        operations: operations.to_vec(),
    };
    let request_id = next_request_id();
    let message = IpcMessage {
        id: request_id,
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: IpcMessagePayload::Request(request),
    };
    let frame = match ipc::encode(&message) {
        Ok(frame) => frame,
        Err(_) => {
            super::trace_notice("IPC declined: request serialization failed");
            return None;
        }
    };
    if frame.len() > ipc::MAX_IPC_FRAME_BYTES || Instant::now() >= deadline {
        super::trace_notice("IPC declined: request exceeded frame size or 20ms total budget");
        return None;
    }

    let pipe_name = std::ffi::OsStr::new(&ipc::current_shell_pipe_name())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    if Instant::now() >= deadline {
        super::trace_notice("IPC declined: entry budget expired before pipe open");
        return None;
    }
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(pipe_name.as_ptr()),
            fluent_core::ipc_security::PIPE_CLIENT_ACCESS,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0 | FILE_FLAG_OVERLAPPED.0),
            None,
        )
    } {
        Ok(handle) => OwnedHandle::new(handle)?,
        Err(error) => {
            let win32_error = if error.code() == HRESULT::from_win32(ERROR_PIPE_BUSY.0) {
                ERROR_PIPE_BUSY
            } else {
                WIN32_ERROR(0)
            };
            match pipe_connect_action(win32_error) {
                PipeConnectAction::FailFast => {
                    super::trace_notice("IPC declined: named pipe unavailable or busy");
                    return None;
                }
            }
        }
    };

    let response = exchange_frame(
        PipeSession::new(handle, permit),
        &frame,
        request_id,
        exchange_deadline(deadline),
        generation,
    );
    if response.is_none() {
        super::trace_notice("IPC declined: response exchange failed or exceeded 20ms total budget");
    }
    response
}

fn pipe_connect_action(_error: WIN32_ERROR) -> PipeConnectAction {
    // Explorer's UI thread must never wait for a pipe instance to become free.
    PipeConnectAction::FailFast
}

fn capture_endpoint_ready(generation: u64) -> Option<Arc<ProbeWindow>> {
    let probes = {
        let guard = capture_authorization_for(generation)?;
        Arc::clone(&guard.as_ref()?.probes)
    };
    (!probes.cooling_down(probe_time_ms()) && service_ready()).then_some(probes)
}

fn service_ready() -> bool {
    let Some(name) = SERVICE_READY_NAME.get() else {
        return false;
    };
    let Ok(event) =
        (unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) })
    else {
        return false;
    };
    let ready = unsafe { WaitForSingleObject(event, 0) } == WAIT_OBJECT_0;
    unsafe {
        let _ = CloseHandle(event);
    }
    ready
}

fn exchange_deadline(entry_deadline: Instant) -> Instant {
    entry_deadline
}

fn exchange_frame(
    handle: PipeSession,
    frame: &[u8],
    request_id: u64,
    deadline: Instant,
    generation: u64,
) -> Option<IpcResponse> {
    let mut session = handle;
    write_all(&mut session, frame, deadline)?;

    let mut length_bytes = [0u8; 4];
    read_exact(&mut session, &mut length_bytes, deadline)?;
    let length = u32::from_be_bytes(length_bytes) as usize;
    if length == 0 || length > ipc::MAX_IPC_FRAME_BYTES || Instant::now() >= deadline {
        return None;
    }

    let mut body = vec![0u8; length];
    read_exact(&mut session, &mut body, deadline)?;
    if Instant::now() >= deadline {
        return None;
    }
    let message: IpcMessage = serde_json::from_slice(&body).ok()?;
    let response = response_payload_for_request(message, request_id)?;
    if matches!(
        response,
        IpcResponse::ShellFileOperationResult { handled: true, .. }
    ) {
        // The request byte only asks the service to durably prepare ownership. It
        // does not authorize execution and cannot suppress Explorer by itself.
        write_all(&mut session, &[ipc::SHELL_COMMIT_REQUEST], deadline)?;
        let mut capability = [0u8; ipc::SHELL_OWNERSHIP_CAPABILITY_BYTES];
        read_exact(&mut session, &mut capability, deadline)?;
        // Once the complete capability arrives inside the hot-path deadline, make
        // one non-blocking kernel decision. Consuming the claim token transfers
        // ownership to the service; SetEvent only wakes its waiter.
        if !commit_ownership_for_generation(capability, deadline, generation) {
            return None;
        }
    }
    Some(response)
}

#[cfg(test)]
fn commit_ownership_capability(
    capability: [u8; ipc::SHELL_OWNERSHIP_CAPABILITY_BYTES],
    deadline: Instant,
) -> bool {
    commit_ownership_for_generation(
        capability,
        deadline,
        CAPTURE_GENERATION.load(Ordering::Acquire),
    )
}

fn commit_ownership_for_generation(
    capability: [u8; ipc::SHELL_OWNERSHIP_CAPABILITY_BYTES],
    deadline: Instant,
    generation: u64,
) -> bool {
    let capability = u128::from_be_bytes(capability);
    if capability == 0 || Instant::now() >= deadline || !capture_is_authorized_for(generation) {
        return false;
    }
    let event_name = ipc::shell_ownership_event_name(capability)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let Ok(event) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr())) })
    else {
        return false;
    };
    let claim_name = ipc::shell_ownership_claim_name(capability)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let Ok(claim) = (unsafe {
        OpenSemaphoreW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(claim_name.as_ptr()),
        )
    }) else {
        unsafe {
            let _ = CloseHandle(event);
        }
        return false;
    };

    // Waiting with a zero timeout atomically consumes the one-shot claim token.
    // The service consumes the same token when its deadline expires. Therefore
    // a Hook descheduled on either side of this call cannot commit late after the
    // service has revoked the request, and a Hook that did win cannot be mistaken
    // for a native fallback merely because SetEvent itself is delayed.
    let claimed = capture_authorization_for(generation)
        .is_some_and(|guard| claim_while_authorized(guard.as_ref(), claim, deadline));
    unsafe {
        let _ = CloseHandle(claim);
    }
    if !claimed {
        unsafe {
            let _ = CloseHandle(event);
        }
        return false;
    }
    unsafe {
        let _ = SetEvent(event);
        let _ = CloseHandle(event);
    }
    true
}

fn claim_while_authorized(
    session: Option<&CaptureSession>,
    claim: HANDLE,
    deadline: Instant,
) -> bool {
    let Some(session) = session else {
        return false;
    };
    // A dead host cannot reset the grant. Our own open event and semaphore
    // handles may outlive it. Probe the existing session mutex without waiting
    // for the worker to notice; this cannot guarantee survival after the probe.
    let host = HANDLE(session.host_liveness.as_raw_handle());
    match unsafe { WaitForSingleObject(host, 0) } {
        WAIT_TIMEOUT => {}
        WAIT_OBJECT_0 | WAIT_ABANDONED_0 => {
            retire_capture();
            unsafe {
                let _ = ReleaseMutex(host);
            }
            super::trace_notice("IPC declined: host ended before claim");
            return false;
        }
        _ => return false,
    }
    // The read guard pins this generation, but the host can still ResetEvent
    // from another process. Wait-all tests that manual-reset event and consumes
    // the semaphore together. A prior revocation leaves the token untouched.
    // No fallible post-claim check may send the batch back to Windows.
    let handles = [HANDLE(session.grant.as_raw_handle()), claim];
    !UNLOADING.load(Ordering::Acquire)
        && Instant::now() < deadline
        && unsafe { WaitForMultipleObjects(&handles, true, 0) } == WAIT_OBJECT_0
}

fn response_payload_for_request(message: IpcMessage, request_id: u64) -> Option<IpcResponse> {
    if message.id != request_id {
        return None;
    }
    match message.payload {
        IpcMessagePayload::Response(response) => Some(response),
        _ => None,
    }
}

fn read_exact(session: &mut PipeSession, buffer: &mut [u8], deadline: Instant) -> Option<()> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let read = timed_read(session, &mut buffer[offset..], deadline)?;
        if read == 0 {
            return None;
        }
        offset += read as usize;
    }
    Some(())
}

fn write_all(session: &mut PipeSession, buffer: &[u8], deadline: Instant) -> Option<()> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let written = timed_write(session, &buffer[offset..], deadline)?;
        if written == 0 {
            return None;
        }
        offset += written as usize;
    }
    Some(())
}

fn timed_read(session: &mut PipeSession, destination: &mut [u8], deadline: Instant) -> Option<u32> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut active = ActiveIo::read(destination.len())?;
    if Instant::now() >= deadline {
        return None;
    }
    let handle = session.raw()?;
    let start = match &mut active.buffer {
        PendingBuffer::Read(buffer) => unsafe {
            ReadFile(
                handle,
                Some(buffer.as_mut()),
                None,
                Some(active.overlapped.as_mut()),
            )
        },
        PendingBuffer::Write(_) => return None,
    };
    if classify_io_start(start) == IoStart::Failed {
        return None;
    }
    let (transferred, active) = complete_or_reap(session, active, deadline)?;
    let transferred = usize::try_from(transferred).ok()?.min(destination.len());
    let PendingBuffer::Read(buffer) = active.buffer else {
        return None;
    };
    destination[..transferred].copy_from_slice(&buffer[..transferred]);
    u32::try_from(transferred).ok()
}

fn timed_write(session: &mut PipeSession, source: &[u8], deadline: Instant) -> Option<u32> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut active = ActiveIo::write(source)?;
    if Instant::now() >= deadline {
        return None;
    }
    let handle = session.raw()?;
    let start = match &mut active.buffer {
        PendingBuffer::Write(buffer) => unsafe {
            WriteFile(
                handle,
                Some(buffer.as_ref()),
                None,
                Some(active.overlapped.as_mut()),
            )
        },
        PendingBuffer::Read(_) => return None,
    };
    if classify_io_start(start) == IoStart::Failed {
        return None;
    }
    complete_or_reap(session, active, deadline).map(|(transferred, _)| transferred)
}

fn complete_or_reap(
    session: &mut PipeSession,
    active: ActiveIo,
    deadline: Instant,
) -> Option<(u32, ActiveIo)> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        handoff_cancelled_io(session, active);
        return None;
    }
    let mut transferred = 0u32;
    let wait_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
    if unsafe {
        GetOverlappedResultEx(
            session.raw()?,
            active.overlapped.as_ref(),
            &mut transferred,
            wait_ms,
            false,
        )
    }
    .is_err()
    {
        handoff_cancelled_io(session, active);
        return None;
    }
    Some((transferred, active))
}

fn handoff_cancelled_io(session: &mut PipeSession, active: ActiveIo) {
    // The caller just issued I/O on this lease. Never free kernel-visible
    // storage on a broken invariant, channel failure or worker unwind.
    let Some(pipe) = session.0.take() else {
        IPC_SAFETY_FAIL_OPEN.store(true, Ordering::Release);
        std::mem::forget(active);
        return;
    };
    let pending = ManuallyDrop::new(PendingIo {
        pipe,
        active,
        since: Instant::now(),
    });
    // Each lease reserves one channel slot. A full queue would indicate a
    // broken invariant. Retain the lease permanently in that case.
    if !IO_REAPER
        .get()
        .is_some_and(|sender| sender.try_send(pending).is_ok())
    {
        IPC_SAFETY_FAIL_OPEN.store(true, Ordering::Release);
    }
}

fn classify_cancel_poll(result: windows::core::Result<()>) -> CancelPoll {
    match result {
        Ok(()) => CancelPoll::Finished,
        Err(error) if error.code() == HRESULT::from_win32(ERROR_OPERATION_ABORTED.0) => {
            CancelPoll::Finished
        }
        // Unknown errors are not proof that the kernel is finished with the
        // OVERLAPPED or its buffer. Quarantine them on the reaper as well.
        Err(_) => CancelPoll::Reap,
    }
}

fn classify_io_start(result: windows::core::Result<()>) -> IoStart {
    match result {
        Ok(()) => IoStart::Completed,
        Err(error) if error.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => IoStart::Pending,
        Err(_) => IoStart::Failed,
    }
}

fn next_request_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::System::Threading::ResetEvent;
    use windows::Win32::UI::Shell::FOF_RENAMEONCOLLISION;

    static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_runtime_state() -> std::sync::MutexGuard<'static, ()> {
        let guard = RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clear_runtime_state();
        UNLOADING.store(false, Ordering::Release);
        guard
    }

    struct TestCaptureAuthorization {
        _runtime: std::sync::MutexGuard<'static, ()>,
        event: HANDLE,
    }

    // A non-signaled waitable models a mutex held by a live host thread.
    fn live_host_for_test() -> Arc<StdOwnedHandle> {
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap();
        Arc::new(unsafe { StdOwnedHandle::from_raw_handle(event.0) })
    }

    impl TestCaptureAuthorization {
        fn new() -> Self {
            let runtime = lock_runtime_state();
            let event = unsafe { CreateEventW(None, true, true, PCWSTR::null()) }.unwrap();
            let authorization = unsafe { StdOwnedHandle::from_raw_handle(event.0) };
            start_capture(
                authorization,
                live_host_for_test(),
                crate::wide_name(ipc::service_ready_event_name()),
            );
            Self {
                _runtime: runtime,
                event,
            }
        }
    }

    impl Drop for TestCaptureAuthorization {
        fn drop(&mut self) {
            stop_capture();
        }
    }

    fn test_ownership_capability() -> u128 {
        (u128::from(std::process::id()) << 64) | u128::from(next_request_id())
    }

    fn test_operation(index: usize) -> ShellFileOperation {
        ShellFileOperation {
            cmd: FastCopyCmd::Copy,
            sources: vec![PathBuf::from(format!(r"C:\source\{index}"))],
            dest: PathBuf::from(r"D:\target"),
            target_name: None,
        }
    }

    fn is_native_only(this: *mut c_void) -> bool {
        PENDING.get().is_some_and(|pending| {
            pending
                .lock()
                .unwrap()
                .get(&(this as usize))
                .is_some_and(|batch| {
                    batch.is_native_only()
                        || batch.generation != CAPTURE_GENERATION.load(Ordering::Acquire)
                })
        })
    }

    #[test]
    fn replay_reuses_only_consecutive_identical_destinations_and_reports_exact_failure() {
        let mut ops: Vec<_> = (0..5).map(test_operation).collect();
        ops[2].dest = PathBuf::from(r"D:\TARGET");
        ops[3].sources.extend(test_operation(33).sources);
        let mut opened = Vec::new();
        let mut queued = Vec::new();
        let result = replay_in_order(
            &ops,
            |path| {
                opened.push(path.to_owned());
                Ok(path.to_owned())
            },
            |op, dest| {
                assert_eq!(op.dest.as_os_str(), dest.as_os_str());
                queued.push(op.sources[0].clone());
                if op.sources.len() == 2 {
                    Err((1, HRESULT::from_win32(ERROR_BUSY.0)))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err((3, 1, HRESULT::from_win32(ERROR_BUSY.0))));
        assert_eq!(
            opened,
            vec![
                ops[0].dest.clone(),
                ops[2].dest.clone(),
                ops[3].dest.clone()
            ]
        );
        assert_eq!(
            queued,
            ops[..4]
                .iter()
                .map(|op| op.sources[0].clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            replay_in_order(
                &ops,
                |path| {
                    if path == ops[2].dest {
                        Err(E_UNEXPECTED)
                    } else {
                        Ok(())
                    }
                },
                |_, _| Ok(())
            ),
            Err((2, 0, E_UNEXPECTED))
        );
    }

    #[test]
    fn nested_calls_cannot_overtake_a_declaration_being_resolved() {
        let _runtime = lock_runtime_state();
        let mut tokens = [0u8; 2];
        let object = tokens.as_mut_ptr().cast::<c_void>();
        let other = std::ptr::from_mut(&mut tokens[1]).cast::<c_void>();
        let generation = CAPTURE_GENERATION.load(Ordering::Acquire);
        let busy = HRESULT::from_win32(ERROR_BUSY.0);
        assert_eq!(
            queue_operation(object, test_operation(1)),
            CaptureDecision::Captured
        );
        let decision = resolve_declaration(object, FastCopyCmd::Copy, generation, |_| {
            assert_eq!(unsafe { hooked_perform_operations(object) }, busy);
            assert_eq!(
                unsafe { hooked_delete_items(object, std::ptr::null_mut()) },
                busy
            );
            assert_eq!(
                unsafe { hooked_set_operation_flags(object, FOF_NORECURSION) },
                busy
            );
            assert_eq!(
                resolve_declaration(object, FastCopyCmd::Copy, generation, |_| panic!(
                    "nested COM probe"
                )),
                CaptureDecision::NativeOnly
            );
            assert_eq!(
                queue_operation(other, test_operation(3)),
                CaptureDecision::Captured
            );
            Some(test_operation(2))
        });
        assert_eq!(decision, CaptureDecision::Captured);
        assert_eq!(
            take_batch(other).unwrap().operations,
            vec![test_operation(3)]
        );
        prepare_native_bypass_with(object, |items| {
            assert_eq!(items, &[test_operation(1), test_operation(2)]);
            assert_eq!(
                unsafe { hooked_delete_items(object, std::ptr::null_mut()) },
                busy
            );
            Ok(())
        })
        .unwrap();
        assert!(take_batch(object).unwrap().operations.is_empty());
    }

    #[test]
    fn retired_resolution_replays_only_the_acknowledged_prefix_after_resume() {
        let _session = TestCaptureAuthorization::new();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        let generation = CAPTURE_GENERATION.load(Ordering::Acquire);
        assert_eq!(
            queue_operation(object, test_operation(1)),
            CaptureDecision::Captured
        );
        let old = Arc::clone(
            &capture_authorization_for(generation)
                .unwrap()
                .as_ref()
                .unwrap()
                .probes,
        );
        let decision = resolve_declaration(object, FastCopyCmd::Copy, generation, |_| {
            stop_capture();
            let grant = unsafe { CreateEventW(None, true, true, PCWSTR::null()) }.unwrap();
            start_capture(
                unsafe { StdOwnedHandle::from_raw_handle(grant.0) },
                live_host_for_test(),
                crate::wide_name(ipc::service_ready_event_name()),
            );
            let current =
                capture_authorization_for(CAPTURE_GENERATION.load(Ordering::Acquire)).unwrap();
            assert!(!Arc::ptr_eq(&old, &current.as_ref().unwrap().probes));
            assert!(begin_perform(object).is_err());
            Some(test_operation(2))
        });
        assert_eq!(decision, CaptureDecision::NativeOnly);
        let mut order = Vec::new();
        let prepared = prepare_native_bypass_with(object, |items| {
            order.extend_from_slice(items);
            Ok(())
        });
        assert_eq!(
            forward_after_native_prepare(prepared, || {
                order.push(test_operation(2));
                S_OK
            }),
            S_OK
        );
        assert_eq!(order, vec![test_operation(1), test_operation(2)]);
        assert!(take_batch(object).unwrap().operations.is_empty());
    }

    #[test]
    fn a_stalled_probe_stops_new_probes_before_the_call_returns() {
        let total = AtomicUsize::new(0);
        let old = ProbeWindow::default();
        let new = ProbeWindow::default();
        let start = probe_time_ms();
        let active = old.reserve(&total, start).unwrap();
        assert!(old.reserve(&total, start + 99).is_some());
        assert!(old.reserve(&total, start + 100).is_none());
        let slots: Vec<_> = (1..MAX_CONCURRENT_PROBES)
            .map(|_| new.reserve(&total, start + 100).unwrap())
            .collect();
        assert!(new.reserve(&total, start + 100).is_none());
        active.note_elapsed(start + 101);
        drop(active);
        assert!(old.cooling_down(start + 102));
        assert!(!new.cooling_down(start + 102));
        assert!(new.reserve(&total, start + 102).is_some());
        drop(slots);
        assert_eq!(total.load(Ordering::Acquire), 0);
    }

    #[test]
    fn impossible_frame_falls_back_before_retaining_the_overflowing_declaration() {
        let now = Instant::now();
        let mut batch = PendingBatch::capturing(now);
        assert_eq!(
            batch.capture(test_operation(1), now),
            CaptureDecision::Captured
        );
        batch.path_bytes = ipc::MAX_IPC_FRAME_BYTES - 1;
        assert_eq!(
            batch.capture(test_operation(2), now),
            CaptureDecision::NativeOnly
        );
        assert!(batch.is_native_only());
        assert_eq!(batch.operations, vec![test_operation(1)]);
    }

    #[test]
    fn draining_an_object_blocks_nested_perform_and_keeps_reentrant_declarations_native() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        assert_eq!(
            queue_operation(object, test_operation(1)),
            CaptureDecision::Captured
        );
        let (drain, batch) = begin_perform(object).unwrap().unwrap();
        assert_eq!(batch.operations, vec![test_operation(1)]);
        assert!(is_native_only(object));
        assert!(begin_perform(object).is_err());
        assert_eq!(
            prepare_native_bypass_with(object, |_| panic!("nested replay")),
            Err(HRESULT::from_win32(ERROR_BUSY.0))
        );
        begin_native_finalize(object);
        assert!(begin_perform(object).is_err());
        assert_eq!(
            queue_operation(object, test_operation(2)),
            CaptureDecision::NativeOnly
        );
        prepare_native_bypass_with(object, |_| panic!("nothing to replay")).unwrap();
        drop(drain);
        assert!(is_native_only(object));
        let (native, batch) = begin_perform(object).unwrap().unwrap();
        assert!(batch.operations.is_empty());
        drop(native);
        assert!(take_batch(object).is_none());
    }

    #[test]
    fn native_perform_retains_its_marker_while_windows_pumps_messages() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        mark_native_only(object);
        let (outer, batch) = begin_perform(object).unwrap().unwrap();
        assert!(batch.operations.is_empty());
        assert!(
            begin_perform(object).unwrap().is_none(),
            "native recursion passes through"
        );
        assert!(is_native_only(object));
        assert_eq!(
            queue_operation(object, test_operation(1)),
            CaptureDecision::NativeOnly
        );
        prepare_native_bypass_with(object, |_| panic!("nothing to replay")).unwrap();
        drop(outer);
        assert!(
            is_native_only(object),
            "a nested declaration may still be queued by Windows"
        );
        let (retry, _) = begin_perform(object).unwrap().unwrap();
        drop(retry);
        assert!(
            take_batch(object).is_none(),
            "a clean native return clears the marker"
        );
    }

    #[test]
    fn partial_replay_cannot_run_the_prefix_from_a_nested_perform() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        for index in 0..2 {
            assert_eq!(
                queue_operation(object, test_operation(index)),
                CaptureDecision::Captured
            );
        }
        let busy = HRESULT::from_win32(ERROR_BUSY.0);
        let result = prepare_native_bypass_with(object, |items| {
            assert_eq!(items.len(), 2);
            assert!(begin_perform(object).is_err());
            Err((1, 0, busy))
        });
        assert_eq!(result, Err(busy));
        let (_retry, batch) = begin_perform(object).unwrap().unwrap();
        assert!(batch.is_native_only());
        assert_eq!(batch.operations, vec![test_operation(1)]);
    }

    #[test]
    fn failed_grouped_replay_retains_only_unqueued_items_for_native_retry() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        let mut grouped = test_operation(2);
        grouped.sources.extend(test_operation(3).sources);
        grouped.sources.extend(test_operation(4).sources);

        let operations = vec![test_operation(1), grouped, test_operation(5)];
        for operation in &operations {
            assert_eq!(
                queue_operation(object, operation.clone()),
                CaptureDecision::Captured
            );
        }
        let result = prepare_native_bypass_with(object, |staged| {
            assert_eq!(staged, operations.as_slice());
            Err((1, 1, E_UNEXPECTED))
        });
        assert_eq!(result, Err(E_UNEXPECTED));

        let batch = take_batch(object).expect("unqueued entries must remain staged");
        assert!(batch.is_native_only());
        assert_eq!(batch.source_count, 3);
        assert_eq!(
            replay_units(batch.operations),
            vec![test_operation(3), test_operation(4), test_operation(5)]
        );
    }

    #[test]
    fn a_failed_native_perform_keeps_later_declarations_native() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        mark_native_only(object);

        // No detour is installed. The original Perform is unavailable, which
        // must leave the same conservative state as any failed native Perform.
        assert!(unsafe { hooked_perform_operations(object) }.is_err());
        assert_eq!(
            queue_operation(object, test_operation(1)),
            CaptureDecision::NativeOnly
        );
        let batch = take_batch(object).unwrap();
        assert!(batch.is_native_only());
        assert!(batch.operations.is_empty());
    }

    #[test]
    fn changed_destination_does_not_stage_the_original_declaration_twice() {
        let now = Instant::now();
        let mut batch = PendingBatch::capturing(now);
        let first = test_operation(1);
        let mut changed = test_operation(2);
        changed.dest = PathBuf::from(r"E:\different");
        assert_eq!(batch.capture(first.clone(), now), CaptureDecision::Captured);
        assert_eq!(batch.capture(changed, now), CaptureDecision::NativeOnly);
        assert_eq!(
            batch.capture(test_operation(3), now),
            CaptureDecision::NativeOnly
        );
        assert_eq!(batch.operations, vec![first]);
        assert_eq!(batch.source_count, 1);
    }

    #[test]
    fn mixed_commands_or_destinations_stay_out_of_the_offer() {
        let first = test_operation(1);
        let mut second = test_operation(2);
        assert!(has_one_command_and_destination(&[
            first.clone(),
            second.clone()
        ]));

        second.cmd = FastCopyCmd::Move;
        assert!(!has_one_command_and_destination(&[
            first.clone(),
            second.clone()
        ]));

        second.cmd = FastCopyCmd::Copy;
        second.dest = PathBuf::from(r"D:\different");
        assert!(!has_one_command_and_destination(&[first, second]));
    }

    #[test]
    fn owned_declarations_accept_an_empty_native_queue_without_masking_other_errors() {
        let other_error = HRESULT::from_win32(1);
        assert_eq!(claimed_perform_result(E_UNEXPECTED), S_OK);
        assert_eq!(claimed_perform_result(other_error), other_error);
    }

    fn collect_with_entry_budget_for_test<T>(
        count: u32,
        deadline: Instant,
        item_at: impl FnMut(u32) -> Option<T>,
    ) -> Option<Vec<T>> {
        collect_bounded_items_until(count, MAX_SOURCES_PER_BATCH, deadline, item_at)
    }

    #[test]
    fn unloading_gate_rejects_a_capture_before_shutdown_counts_pending_state() {
        let _runtime = lock_runtime_state();
        let previous = UNLOADING.swap(true, Ordering::AcqRel);
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();

        let decision = queue_operation(operation, test_operation(90));

        assert_eq!(decision, CaptureDecision::NativeOnly);
        assert!(take_batch(operation).is_none());
        UNLOADING.store(previous, Ordering::Release);
    }

    #[test]
    fn unloading_gate_is_rechecked_after_an_in_flight_capture_passes_the_entry_check() {
        use std::sync::{Arc, Barrier};

        let _runtime = lock_runtime_state();
        let reached_interleave = Arc::new(Barrier::new(2));
        let resume_capture = Arc::new(Barrier::new(2));
        let mut token = 0u8;
        let operation_key = std::ptr::from_mut(&mut token).cast::<c_void>() as usize;

        let capture_reached = Arc::clone(&reached_interleave);
        let capture_resume = Arc::clone(&resume_capture);
        let capture = std::thread::spawn(move || {
            resolve_declaration(
                operation_key as *mut c_void,
                FastCopyCmd::Copy,
                CAPTURE_GENERATION.load(Ordering::Acquire),
                |_| {
                    capture_reached.wait();
                    capture_resume.wait();
                    Some(test_operation(91))
                },
            )
        });

        reached_interleave.wait();
        stop_capture();
        resume_capture.wait();

        assert_eq!(capture.join().unwrap(), CaptureDecision::NativeOnly);
        let batch = take_batch(operation_key as *mut c_void).unwrap();
        assert!(batch.operations.is_empty() && batch.is_native_only());
    }

    #[test]
    fn shutdown_with_acknowledged_declarations_keeps_new_captures_native_only() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        assert_eq!(
            queue_operation(operation, test_operation(92)),
            CaptureDecision::Captured
        );

        stop_capture();
        assert_eq!(staged_operation_count(), 1);
        assert!(UNLOADING.load(Ordering::Acquire));
        let mut other_token = 0u8;
        let other_operation = std::ptr::from_mut(&mut other_token).cast::<c_void>();
        assert_eq!(
            queue_operation(other_operation, test_operation(94)),
            CaptureDecision::NativeOnly
        );
        assert!(take_batch(other_operation).is_none());
        let preserved = take_batch(operation).expect("acknowledged batch must remain replayable");
        assert_eq!(preserved.operations, vec![test_operation(92)]);
    }

    #[test]
    fn resuming_capture_never_claims_a_declaration_from_the_previous_session() {
        let _runtime = lock_runtime_state();
        let mut old_token = 0_u8;
        let old = std::ptr::from_mut(&mut old_token).cast::<c_void>();
        let generation = CAPTURE_GENERATION.load(Ordering::Acquire);
        assert_eq!(
            queue_operation(old, test_operation(96)),
            CaptureDecision::Captured
        );

        stop_capture();
        UNLOADING.store(false, Ordering::Release);
        assert!(is_native_only(old));
        assert_ne!(generation, CAPTURE_GENERATION.load(Ordering::Acquire));
        assert_eq!(
            queue_operation_in_generation(old, test_operation(97), generation),
            CaptureDecision::NativeOnly
        );
        let preserved = take_batch(old).unwrap();
        assert_eq!(preserved.operations, vec![test_operation(96)]);

        let mut fresh_token = 0_u8;
        let fresh = std::ptr::from_mut(&mut fresh_token).cast::<c_void>();
        assert_eq!(
            queue_operation(fresh, test_operation(98)),
            CaptureDecision::Captured
        );
        assert!(!is_native_only(fresh));
    }

    #[test]
    fn shutdown_native_bypass_replays_staged_work_before_the_new_native_declaration() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        let staged = test_operation(93);
        let native_during_shutdown = test_operation(94);
        assert_eq!(
            queue_operation(operation, staged.clone()),
            CaptureDecision::Captured
        );

        let mut native_queue = Vec::new();
        prepare_native_bypass_with(operation, |items| {
            native_queue.extend_from_slice(items);
            Ok(())
        })
        .unwrap();
        // This models the original vtable call made by the callback that entered
        // after UNLOADING closed the capture gate.
        native_queue.push(native_during_shutdown.clone());

        assert_eq!(native_queue, vec![staged, native_during_shutdown]);
        let batch = take_batch(operation).expect("native taint remains until Perform/Release");
        assert!(batch.is_native_only());
        assert!(batch.operations.is_empty());
    }

    #[test]
    fn io_reservations_bound_the_queue_and_release_on_early_return() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let mut held: Vec<_> = (0..IO_REAPER_CAPACITY)
            .map(|_| IoPermit::try_acquire(&COUNT).unwrap())
            .collect();
        assert!(IoPermit::try_acquire(&COUNT).is_none());
        assert_eq!(COUNT.load(Ordering::Acquire), IO_REAPER_CAPACITY);
        drop(held.pop());
        assert!(IoPermit::try_acquire(&COUNT).is_some());
        drop(held);
        assert_eq!(COUNT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn late_completion_is_reaped_without_blocking_newer_cancellations() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let since = Instant::now();
        let make_pending = || {
            ManuallyDrop::new(PendingIo {
                pipe: PipeLease {
                    // Only completion events are polled. No pipe I/O is issued.
                    handle: OwnedHandle::new(unsafe {
                        CreateEventW(None, true, false, PCWSTR::null()).unwrap()
                    })
                    .unwrap(),
                    _permit: IoPermit::try_acquire(&COUNT).unwrap(),
                },
                active: ActiveIo::read(16).unwrap(),
                since,
            })
        };
        let mut pending = vec![make_pending(), make_pending()];
        assert!(!drain_completed_io(&mut pending, since));
        assert_eq!(COUNT.load(Ordering::Acquire), 2);
        unsafe { SetEvent(pending[1].active.event.raw()) }.unwrap();
        let late = since + IO_REAPER_GRACE + Duration::from_millis(1);
        assert!(drain_completed_io(&mut pending, late));
        assert_eq!(COUNT.load(Ordering::Acquire), 1);
        unsafe { SetEvent(pending[0].active.event.raw()) }.unwrap();
        assert!(!drain_completed_io(&mut pending, late));
        assert!(pending.is_empty());
        assert_eq!(COUNT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn reaper_waits_for_the_private_completion_event() {
        assert!(IO_REAPER_GRACE <= Duration::from_millis(500));
        let active = ActiveIo::read(16).unwrap();
        assert!(!active.wait_for_completion(0));
        unsafe { SetEvent(active.event.raw()) }.unwrap();
        assert!(active.wait_for_completion(0));
    }

    #[test]
    fn entry_budget_stops_multi_item_enumeration_before_the_remaining_items_are_touched() {
        let mut enumerated = 0usize;
        let deadline = Instant::now() + Duration::from_millis(2);

        let result = collect_with_entry_budget_for_test(4, deadline, |index| {
            enumerated += 1;
            if index == 0 {
                std::thread::sleep(Duration::from_millis(4));
            }
            Some(index)
        });

        assert!(result.is_none());
        assert_eq!(enumerated, 1);
    }

    #[test]
    fn oversized_shell_item_array_is_rejected_before_enumeration() {
        let mut enumerated = 0usize;
        let result = collect_bounded_items_until(
            (MAX_SOURCES_PER_BATCH + 1) as u32,
            MAX_SOURCES_PER_BATCH,
            Instant::now() + Duration::from_secs(1),
            |_| {
                enumerated += 1;
                Some(PathBuf::from(r"C:\must-not-be-read"))
            },
        );

        assert!(result.is_none());
        assert_eq!(enumerated, 0);
    }

    #[test]
    fn grouped_items_use_remaining_batch_capacity_before_resolving_any_source() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let object = std::ptr::from_mut(&mut token).cast::<c_void>();
        let generation = CAPTURE_GENERATION.load(Ordering::Acquire);
        let first = test_operation(1);
        assert_eq!(
            queue_operation(object, first.clone()),
            CaptureDecision::Captured
        );
        assert_eq!(
            resolve_declaration(object, FastCopyCmd::Move, generation, |_| panic!(
                "mixed command must bypass COM"
            )),
            CaptureDecision::NativeOnly
        );
        let decision = resolve_declaration(object, FastCopyCmd::Copy, generation, |room| {
            assert_eq!(room.sources, MAX_SOURCES_PER_BATCH - 1);
            assert_eq!(
                room.path_bytes,
                ipc::MAX_IPC_FRAME_BYTES
                    - first.dest.as_os_str().len()
                    - first.sources[0].as_os_str().len()
            );
            let result: Option<Vec<PathBuf>> = collect_bounded_items_until(
                MAX_SOURCES_PER_BATCH as u32,
                room.sources,
                Instant::now() + Duration::from_secs(1),
                |_| panic!("overflow must bypass GetItemAt"),
            );
            assert!(result.is_none());
            let mut overflow = test_operation(2);
            overflow
                .sources
                .resize(MAX_SOURCES_PER_BATCH, PathBuf::from(r"C:\other"));
            Some(overflow)
        });
        assert_eq!(decision, CaptureDecision::NativeOnly);
        prepare_native_bypass_with(object, |items| {
            assert_eq!(items, &[first]);
            Ok(())
        })
        .unwrap();
        assert!(take_batch(object).unwrap().operations.is_empty());
    }

    #[test]
    fn native_transition_retains_the_staged_batch_for_ordered_replay() {
        let now = Instant::now();
        let mut batch = PendingBatch::capturing(now);
        assert_eq!(
            batch.capture(test_operation(1), now),
            CaptureDecision::Captured
        );

        batch.require_native(now);

        assert_eq!(
            batch.capture(test_operation(2), now),
            CaptureDecision::NativeOnly
        );

        assert!(batch.is_native_only());
        assert_eq!(batch.operations.len(), 1);
        assert_eq!(batch.source_count, 1);
    }

    #[test]
    fn per_item_progress_sink_forces_native_semantics() {
        assert!(item_capture_allowed(false, || true));
        assert!(!item_capture_allowed(true, || panic!("sink needs native")));
        assert!(!item_capture_allowed(false, || false));
    }

    #[test]
    fn queue_overflow_atomically_switches_the_whole_batch_to_native() {
        let now = Instant::now();
        let mut batch = PendingBatch::capturing(now);
        batch.operations = (0..MAX_OPERATIONS_PER_BATCH).map(test_operation).collect();
        batch.source_count = MAX_OPERATIONS_PER_BATCH;

        assert_eq!(
            batch.capture(test_operation(MAX_OPERATIONS_PER_BATCH), now),
            CaptureDecision::NativeOnly
        );
        assert!(batch.is_native_only());
        assert_eq!(batch.operations.len(), MAX_OPERATIONS_PER_BATCH);
    }

    #[test]
    fn empty_idle_state_expires_but_staged_paths_survive_until_release() {
        assert!(PENDING_MAX_AGE <= Duration::from_secs(5));
        let old = Instant::now() - PENDING_MAX_AGE - Duration::from_millis(1);
        let mut empty = PendingBatch::capturing(old);
        assert!(empty.is_expired_at(Instant::now()));
        empty.operations.push(test_operation(1));
        empty.source_count = 1;
        assert!(!empty.is_expired_at(Instant::now()));
    }

    #[test]
    fn empty_native_taint_outlives_capture_state_without_carrying_paths() {
        let now = Instant::now();
        let recently_tainted =
            PendingBatch::native_only(now - PENDING_MAX_AGE - Duration::from_millis(1));
        assert!(!recently_tainted.is_expired_at(now));
        assert!(recently_tainted.operations.is_empty());

        let stale_taint = PendingBatch::native_only(now - Duration::from_secs(61));
        assert!(
            !stale_taint.is_expired_at(now),
            "an idle timer cannot prove that the COM object's native queue is empty"
        );
    }

    #[test]
    fn delayed_copy_cannot_reclaim_a_live_native_batch() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        mark_native_only(operation);
        {
            let mut pending = PENDING.get().unwrap().lock().unwrap();
            pending.get_mut(&(operation as usize)).unwrap().updated =
                Instant::now() - Duration::from_secs(61);
        }
        assert!(is_native_only(operation));
        assert_eq!(
            queue_operation(operation, test_operation(80)),
            CaptureDecision::NativeOnly
        );
        forget_object_state(operation);
        assert!(
            !is_native_only(operation),
            "final Release clears the marker"
        );
    }

    #[test]
    fn pending_batches_are_isolated_by_file_operation_instance() {
        let _runtime = lock_runtime_state();
        let mut first_token = 0u8;
        let mut second_token = 0u8;
        let first = std::ptr::from_mut(&mut first_token).cast::<c_void>();
        let second = std::ptr::from_mut(&mut second_token).cast::<c_void>();
        assert_eq!(
            queue_operation(
                first,
                ShellFileOperation {
                    cmd: FastCopyCmd::Copy,
                    sources: vec![PathBuf::from(r"C:\one")],
                    dest: PathBuf::from(r"D:\target"),
                    target_name: None,
                },
            ),
            CaptureDecision::Captured
        );
        assert_eq!(
            queue_operation(
                second,
                ShellFileOperation {
                    cmd: FastCopyCmd::Move,
                    sources: vec![PathBuf::from(r"C:\two")],
                    dest: PathBuf::from(r"D:\target"),
                    target_name: None,
                },
            ),
            CaptureDecision::Captured
        );
        assert_eq!(take_batch(first).expect("first batch").operations.len(), 1);
        assert_eq!(
            take_batch(second).expect("second batch").operations.len(),
            1
        );
        assert!(take_batch(first).is_none());
    }

    #[test]
    fn full_shell_batches_bypass_probes_and_replay_only_the_acknowledged_prefix() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        for index in 0..MAX_OPERATIONS_PER_BATCH {
            assert_eq!(
                queue_operation(
                    operation,
                    ShellFileOperation {
                        cmd: FastCopyCmd::Copy,
                        sources: vec![PathBuf::from(format!(r"C:\source\{index}"))],
                        dest: PathBuf::from(r"D:\target"),
                        target_name: None,
                    },
                ),
                CaptureDecision::Captured
            );
        }
        assert_eq!(
            resolve_declaration(
                operation,
                FastCopyCmd::Copy,
                CAPTURE_GENERATION.load(Ordering::Acquire),
                |_| panic!("full batch must bypass COM")
            ),
            CaptureDecision::NativeOnly
        );
        prepare_native_bypass_with(operation, |items| {
            assert_eq!(items.len(), MAX_OPERATIONS_PER_BATCH);
            assert_eq!(items.first(), Some(&test_operation(0)));
            assert_eq!(
                items.last(),
                Some(&test_operation(MAX_OPERATIONS_PER_BATCH - 1))
            );
            Ok(())
        })
        .unwrap();
        prepare_native_bypass_with(operation, |_| panic!("prefix must not replay twice")).unwrap();
        let batch = take_batch(operation).expect("native-only batch remains tracked");
        assert!(batch.is_native_only());
        assert!(batch.operations.is_empty());
    }

    #[test]
    fn normal_explorer_collision_flag_remains_handoff_eligible() {
        let _runtime = lock_runtime_state();
        let operation = 3usize as *mut c_void;
        remember_operation_flags(operation, FOF_RENAMEONCOLLISION);
        assert!(operation_flags_supported(operation));
        forget_object_state(operation);
        assert!(operation_flags_supported(operation));
    }

    #[test]
    fn structural_flags_still_require_native_replay() {
        let _runtime = lock_runtime_state();
        let operation = 4usize as *mut c_void;
        remember_operation_flags(operation, FOF_MULTIDESTFILES);
        assert!(!operation_flags_supported(operation));
        remember_operation_flags(operation, FOF_NORECURSION);
        assert!(!operation_flags_supported(operation));
    }

    #[test]
    fn structural_flags_survive_a_native_perform_while_capture_is_parked() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        stop_capture();
        remember_operation_flags(operation, FOF_NORECURSION);

        // With no native detour installed, this exercises only the bridge's
        // local bookkeeping. The original call would be made in Explorer.
        assert!(unsafe { hooked_perform_operations(operation) }.is_err());
        assert!(!operation_flags_supported(operation));

        forget_object_state(operation);
        assert!(operation_flags_supported(operation));
    }

    #[test]
    fn replacing_capture_authorization_retires_the_old_generation() {
        let _authorization = TestCaptureAuthorization::new();
        let previous_generation = CAPTURE_GENERATION.load(Ordering::Acquire);
        assert!(capture_is_authorized_for(previous_generation));

        let event = unsafe { CreateEventW(None, true, true, PCWSTR::null()) }.unwrap();
        let authorization = unsafe { StdOwnedHandle::from_raw_handle(event.0) };
        start_capture(
            authorization,
            live_host_for_test(),
            crate::wide_name(ipc::service_ready_event_name()),
        );

        assert!(!capture_is_authorized_for(previous_generation));
        assert!(capture_is_authorized_for(
            CAPTURE_GENERATION.load(Ordering::Acquire)
        ));
    }

    #[test]
    fn reads_explicit_explorer_collision_name() {
        let wide = "1 - 副本.txt"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        assert_eq!(
            unsafe {
                pcwstr_text(
                    PCWSTR(wide.as_ptr()),
                    Instant::now() + Duration::from_secs(1),
                )
            },
            Some(Some("1 - 副本.txt".to_string()))
        );
        assert_eq!(
            unsafe { pcwstr_text(PCWSTR::null(), Instant::now() + Duration::from_secs(1),) },
            Some(None)
        );
        assert_eq!(
            unsafe { pcwstr_text(PCWSTR::null(), Instant::now() - Duration::from_millis(1)) },
            None
        );
    }

    #[test]
    fn explicit_name_that_cannot_be_encoded_is_left_to_shell() {
        let wide = [0xd800, 0];
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(unsafe { pcwstr_text(PCWSTR(wide.as_ptr()), deadline) }.is_none());
    }

    #[test]
    fn explorer_hot_path_budget_is_fail_fast() {
        assert!(IPC_TOTAL_BUDGET >= Duration::from_millis(16));
        assert!(IPC_TOTAL_BUDGET <= Duration::from_millis(20));
    }

    #[test]
    fn unavailable_service_never_resolves_shell_items_on_explorer_thread() {
        use std::cell::Cell;

        let checks = Cell::new(0);
        let eligibility = Cell::new(0);
        let resolutions = Cell::new(0);
        let ready = || {
            checks.set(checks.get() + 1);
            None
        };
        let eligible = || {
            eligibility.set(eligibility.get() + 1);
            true
        };
        let resolve = || {
            resolutions.set(resolutions.get() + 1);
            Some(1)
        };

        assert_eq!(
            capture_operation_when_ready(true, ready, eligible, resolve),
            None
        );
        assert_eq!(
            checks.get(),
            0,
            "an open circuit does not even query the service"
        );
        assert_eq!(eligibility.get(), 0);
        assert_eq!(resolutions.get(), 0);

        assert_eq!(
            capture_operation_when_ready(false, ready, eligible, resolve),
            None
        );
        assert_eq!(checks.get(), 1);
        assert_eq!(eligibility.get(), 0);
        assert_eq!(
            resolutions.get(),
            0,
            "no Shell COM path conversion after daemon exit"
        );

        assert_eq!(
            capture_operation_when_ready(false, || Some(Arc::default()), eligible, resolve),
            Some(1)
        );
        assert_eq!(eligibility.get(), 1);
        assert_eq!(
            resolutions.get(),
            1,
            "a healthy service keeps the ordinary capture path"
        );
    }

    #[test]
    fn service_loss_replays_prior_capture_before_the_current_native_item() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        let first = test_operation(101);
        let second = test_operation(102);
        let current = test_operation(103);
        assert_eq!(
            queue_operation(operation, first.clone()),
            CaptureDecision::Captured
        );
        assert_eq!(
            queue_operation(operation, second.clone()),
            CaptureDecision::Captured
        );

        let offered =
            capture_operation_when_ready(false, || None, || true, || Some(current.clone()));
        assert!(
            offered.is_none(),
            "a vanished daemon must not take ownership"
        );
        let mut native = Vec::new();
        prepare_native_bypass_with(operation, |items| {
            native.extend_from_slice(items);
            Ok(())
        })
        .unwrap();
        native.push(current.clone()); // the original method receives the current item last

        assert_eq!(native, vec![first, second, current]);
        let batch = take_batch(operation).expect("native-only marker survives until Perform");
        assert!(batch.is_native_only());
        assert!(batch.operations.is_empty());
    }

    #[test]
    fn service_health_check_uses_a_versioned_kernel_event() {
        assert!(ipc::service_ready_event_name().starts_with("Local\\FluentCopyServiceReady-"));
    }

    #[test]
    fn response_id_must_match_the_request_id() {
        let response = IpcMessage {
            id: 91,
            timestamp_ms: 0,
            payload: IpcMessagePayload::Response(IpcResponse::ShellFileOperationResult {
                handled: true,
                error: None,
            }),
        };

        assert!(response_payload_for_request(response.clone(), 91).is_some());
        assert!(response_payload_for_request(response, 92).is_none());
    }

    #[test]
    fn ended_host_cannot_claim_with_still_open_grant_and_semaphore() {
        use windows::Win32::System::Threading::{CreateMutexW, CreateSemaphoreW};
        let _runtime = lock_runtime_state();
        for abandoned in [false, true] {
            let host = std::thread::spawn(move || {
                let mutex = unsafe { CreateMutexW(None, true, PCWSTR::null()) }.unwrap();
                if !abandoned {
                    unsafe { ReleaseMutex(mutex) }.unwrap();
                }
                Arc::new(unsafe { StdOwnedHandle::from_raw_handle(mutex.0) })
            })
            .join()
            .unwrap();
            let grant = unsafe { CreateEventW(None, true, true, PCWSTR::null()) }.unwrap();
            let claim =
                OwnedHandle::new(unsafe { CreateSemaphoreW(None, 1, 1, PCWSTR::null()) }.unwrap())
                    .unwrap();
            start_capture(
                unsafe { StdOwnedHandle::from_raw_handle(grant.0) },
                Arc::clone(&host),
                crate::wide_name(ipc::service_ready_event_name()),
            );
            let generation = CAPTURE_GENERATION.load(Ordering::Acquire);
            let guard = capture_authorization_for(generation).unwrap();
            assert!(!claim_while_authorized(
                guard.as_ref(),
                claim.raw(),
                Instant::now() + Duration::from_secs(1)
            ));
            drop(guard);
            assert!(!capture_is_authorized_for(generation));
            assert_eq!(
                unsafe { WaitForSingleObject(claim.raw(), 0) },
                WAIT_OBJECT_0
            );
            stop_capture();
            // A separate waiter must be able to observe the exit too.
            std::thread::spawn(move || {
                let mutex = HANDLE(host.as_raw_handle());
                assert_eq!(unsafe { WaitForSingleObject(mutex, 0) }, WAIT_OBJECT_0);
                unsafe { ReleaseMutex(mutex) }.unwrap();
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn host_revocation_after_the_local_authorization_check_preserves_the_claim() {
        let session = TestCaptureAuthorization::new();
        let guard = capture_authorization_for(CAPTURE_GENERATION.load(Ordering::Acquire)).unwrap();
        let claim = OwnedHandle::new(unsafe {
            windows::Win32::System::Threading::CreateSemaphoreW(None, 1, 1, PCWSTR::null()).unwrap()
        })
        .unwrap();
        unsafe { ResetEvent(session.event) }.unwrap();
        assert!(!claim_while_authorized(
            guard.as_ref(),
            claim.raw(),
            Instant::now() + Duration::from_secs(1)
        ));
        assert_eq!(
            unsafe { WaitForSingleObject(claim.raw(), 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(unsafe { WaitForSingleObject(claim.raw(), 0) }, WAIT_TIMEOUT);
    }

    #[test]
    fn accepted_offer_requires_the_shared_kernel_ownership_event() {
        let authorization = TestCaptureAuthorization::new();
        let capability = test_ownership_capability();
        let event_name = ipc::shell_ownership_event_name(capability)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let event =
            unsafe { CreateEventW(None, true, false, PCWSTR(event_name.as_ptr())) }.unwrap();
        let claim_name = ipc::shell_ownership_claim_name(capability)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let claim = unsafe {
            windows::Win32::System::Threading::CreateSemaphoreW(
                None,
                1,
                1,
                PCWSTR(claim_name.as_ptr()),
            )
        }
        .unwrap();

        unsafe { ResetEvent(authorization.event) }.unwrap();
        assert!(!commit_ownership_capability(
            capability.to_be_bytes(),
            Instant::now() + Duration::from_secs(1)
        ));
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_TIMEOUT);
        unsafe { SetEvent(authorization.event) }.unwrap();

        assert!(commit_ownership_capability(
            capability.to_be_bytes(),
            Instant::now() + Duration::from_secs(1)
        ));
        assert_eq!(
            unsafe { windows::Win32::System::Threading::WaitForSingleObject(event, 0) },
            windows::Win32::Foundation::WAIT_OBJECT_0
        );
        assert!(
            !commit_ownership_capability(
                capability.to_be_bytes(),
                Instant::now() + Duration::from_secs(1)
            ),
            "the ownership claim must be consumable exactly once"
        );
        unsafe {
            let _ = CloseHandle(event);
            let _ = CloseHandle(claim);
        }
        assert!(!commit_ownership_capability(
            [0; 16],
            Instant::now() + Duration::from_secs(1)
        ));
    }

    #[test]
    fn expired_ownership_capability_cannot_signal_or_consume_the_claim() {
        let _authorization = TestCaptureAuthorization::new();
        let capability = test_ownership_capability();
        let event_name = ipc::shell_ownership_event_name(capability)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let event =
            unsafe { CreateEventW(None, true, false, PCWSTR(event_name.as_ptr())) }.unwrap();
        let claim_name = ipc::shell_ownership_claim_name(capability)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let claim = unsafe {
            windows::Win32::System::Threading::CreateSemaphoreW(
                None,
                1,
                1,
                PCWSTR(claim_name.as_ptr()),
            )
        }
        .unwrap();

        assert!(!commit_ownership_capability(
            capability.to_be_bytes(),
            Instant::now() - Duration::from_millis(1)
        ));
        assert_eq!(
            unsafe { WaitForSingleObject(event, 0) },
            windows::Win32::Foundation::WAIT_TIMEOUT
        );
        assert_eq!(
            unsafe { WaitForSingleObject(claim, 0) },
            windows::Win32::Foundation::WAIT_OBJECT_0,
            "the service must still be able to revoke an expired capability"
        );
        unsafe {
            let _ = CloseHandle(event);
            let _ = CloseHandle(claim);
        }
    }

    #[test]
    fn every_exchange_stage_keeps_the_entry_deadline() {
        let entry = Instant::now();
        let deadline = entry + IPC_TOTAL_BUDGET;
        let stage_deadline = exchange_deadline(deadline);

        assert_eq!(stage_deadline, deadline);
        assert!(stage_deadline.duration_since(entry) <= IPC_TOTAL_BUDGET);
    }

    #[test]
    fn pipe_busy_is_an_immediate_native_fallback() {
        assert_eq!(
            pipe_connect_action(windows::Win32::Foundation::ERROR_PIPE_BUSY),
            PipeConnectAction::FailFast
        );
    }

    #[test]
    fn timed_io_immediate_failure_does_not_wait_or_cancel() {
        assert_eq!(
            classify_io_start(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(5)
            ))),
            IoStart::Failed
        );
    }

    #[test]
    fn timed_io_pending_start_requires_completion_drain() {
        assert_eq!(
            classify_io_start(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(windows::Win32::Foundation::ERROR_IO_PENDING.0)
            ))),
            IoStart::Pending
        );
    }

    #[test]
    fn incomplete_cancel_is_handed_to_the_prestarted_reaper_without_waiting() {
        assert_eq!(
            classify_cancel_poll(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_IO_INCOMPLETE.0,
                ),
            ))),
            CancelPoll::Reap,
        );
        assert_eq!(
            classify_cancel_poll(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_OPERATION_ABORTED.0,
                ),
            ))),
            CancelPoll::Finished,
        );
    }

    #[test]
    fn install_rollback_is_reverse_order_and_only_untouched_code_can_be_released() {
        assert_eq!(rollback_order(4), [3, 2, 1, 0]);
        assert!(failed_install_is_safe_to_unload(false, 0, 0, 0));
        assert!(!failed_install_is_safe_to_unload(true, 0, 0, 0));
        assert!(!failed_install_is_safe_to_unload(false, 1, 0, 0));
        assert!(!failed_install_is_safe_to_unload(false, 0, 1, 0));
        assert!(!failed_install_is_safe_to_unload(false, 0, 0, 1));
    }

    #[test]
    fn partial_install_failure_rolls_back_only_enabled_hooks_in_reverse_order() {
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        let error = enable_sequence(
            HOOK_COUNT,
            |index| {
                if index == 3 {
                    Err("injected enable failure".to_string())
                } else {
                    enabled.push(index);
                    Ok(())
                }
            },
            |index| {
                disabled.push(index);
                Ok(())
            },
        )
        .expect_err("the injected fourth enable must fail");

        assert_eq!(enabled, [0, 1, 2]);
        assert_eq!(disabled, [2, 1, 0]);
        assert_eq!(error.failed_index, 3);
        assert!(error.rollback_failures.is_empty());
    }

    #[test]
    fn every_lifecycle_and_mixed_semantics_method_is_part_of_one_transaction() {
        assert_eq!(HOOK_COUNT, 16);
        assert_eq!(SET_PROPERTIES_VTABLE_SLOT, 8);
        assert_eq!(rollback_order(HOOK_COUNT).first(), Some(&(HOOK_COUNT - 1)));
        assert_eq!(rollback_order(HOOK_COUNT).last(), Some(&0));
    }

    #[test]
    fn native_semantics_forwarding_preserves_the_original_hresult() {
        let expected = HRESULT(0x8004_1234u32 as i32);
        let mut called = false;
        let actual = forward_after_native_prepare(Ok(()), || {
            called = true;
            expected
        });

        assert!(called);
        assert_eq!(actual, expected);
    }

    #[test]
    fn native_semantics_forwarding_never_reorders_after_failed_replay() {
        let mut called = false;
        let actual = forward_after_native_prepare(Err(HRESULT::from_win32(1)), || {
            called = true;
            S_OK
        });

        assert!(!called);
        assert!(actual.is_err());
    }

    #[test]
    fn callbacks_entering_during_shutdown_are_still_counted_until_drop() {
        let _runtime = lock_runtime_state();
        UNLOADING.store(true, Ordering::Release);
        let before = ACTIVE_CALLS.load(Ordering::Acquire);
        {
            let call = HookCallGuard::enter();
            assert!(!call.interception_allowed());
            assert_eq!(ACTIVE_CALLS.load(Ordering::Acquire), before + 1);
        }
        assert_eq!(ACTIVE_CALLS.load(Ordering::Acquire), before);
        UNLOADING.store(false, Ordering::Release);
    }

    #[test]
    fn final_release_removes_staged_paths_and_flags_for_pointer_reuse() {
        let _runtime = lock_runtime_state();
        let mut token = 0u8;
        let operation = std::ptr::from_mut(&mut token).cast::<c_void>();
        assert_eq!(
            queue_operation(operation, test_operation(77)),
            CaptureDecision::Captured
        );
        remember_operation_flags(operation, FOF_MULTIDESTFILES);
        assert!(!operation_flags_supported(operation));
        assert!(take_batch(operation).is_some());

        queue_operation(operation, test_operation(78));
        forget_object_state(operation);
        assert!(take_batch(operation).is_none());
        assert!(operation_flags_supported(operation));
    }
}
