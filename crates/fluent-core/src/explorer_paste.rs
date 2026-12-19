//! Windows Explorer Ctrl+V broker.
//!
//! This integration deliberately avoids injecting code into explorer.exe. A low-level
//! keyboard hook observes only Ctrl+V, then a dedicated STA worker resolves the active
//! Explorer folder and reads the file clipboard. The hook is suppressed only after a
//! complete copy job has been prepared and committed; every uncertain case falls back
//! to Explorer's native paste behavior.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use url::Url;
use windows::core::{Interface, VARIANT};
use windows::Win32::Foundation::{HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_MOVE};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DragQueryFileW, IShellWindows, IWebBrowser2, ShellWindows, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::fastcopy::{
    destination_handoff_access, notify_shell_directory_changed, DestinationHandoffAccess, FastCopy,
    FastCopyCmd,
};
use crate::tasks::TaskRegistry;

const HOOK_RESPONSE_TIMEOUT: Duration = Duration::from_millis(220);
const COMMIT_TIMEOUT: Duration = Duration::from_millis(300);
const VK_V: u32 = 0x56;

static REQUEST_SENDER: OnceLock<Mutex<Option<SyncSender<PasteRequest>>>> = OnceLock::new();
static PASTE_KEY_DECIDED: AtomicBool = AtomicBool::new(false);
static PASTE_KEY_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Owns the native hook and the Shell/clipboard worker for the application lifetime.
pub struct ExplorerPasteBroker {
    request_sender: Option<SyncSender<PasteRequest>>,
    hook_thread_id: Arc<AtomicU32>,
    hook_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl ExplorerPasteBroker {
    pub fn start(config: Arc<RwLock<Config>>, tasks: TaskRegistry) -> Result<Self> {
        let (request_sender, request_receiver) = mpsc::sync_channel(1);
        let last_error = Arc::new(Mutex::new(None));

        let (worker_ready_tx, worker_ready_rx) = mpsc::sync_channel(1);
        let worker_error = Arc::clone(&last_error);
        let worker_thread = thread::Builder::new()
            .name("fluentcopy-explorer-paste-worker".to_string())
            .spawn(move || {
                worker_loop(
                    config,
                    tasks,
                    request_receiver,
                    worker_error,
                    worker_ready_tx,
                )
            })
            .map_err(|error| {
                Error::ProcessError(format!("start Explorer paste worker: {error}"))
            })?;

        match worker_ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                drop(request_sender);
                let _ = worker_thread.join();
                return Err(Error::ProcessError(error));
            }
            Err(error) => {
                drop(request_sender);
                let _ = worker_thread.join();
                return Err(Error::ProcessError(format!(
                    "Explorer paste worker did not initialize: {error}"
                )));
            }
        }

        let sender_slot = REQUEST_SENDER.get_or_init(|| Mutex::new(None));
        *sender_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request_sender.clone());

        let hook_thread_id = Arc::new(AtomicU32::new(0));
        let hook_thread_id_clone = Arc::clone(&hook_thread_id);
        let (hook_ready_tx, hook_ready_rx) = mpsc::sync_channel(1);
        let hook_thread = match thread::Builder::new()
            .name("fluentcopy-explorer-paste-hook".to_string())
            .spawn(move || hook_loop(hook_thread_id_clone, hook_ready_tx))
        {
            Ok(thread) => thread,
            Err(error) => {
                clear_request_sender();
                drop(request_sender);
                let _ = worker_thread.join();
                return Err(Error::ProcessError(format!(
                    "start Explorer paste hook: {error}"
                )));
            }
        };

        match hook_ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(Self {
                request_sender: Some(request_sender),
                hook_thread_id,
                hook_thread: Some(hook_thread),
                worker_thread: Some(worker_thread),
                last_error,
            }),
            Ok(Err(error)) => {
                clear_request_sender();
                drop(request_sender);
                let _ = hook_thread.join();
                let _ = worker_thread.join();
                Err(Error::ProcessError(error))
            }
            Err(error) => {
                clear_request_sender();
                drop(request_sender);
                let thread_id = hook_thread_id.load(Ordering::Acquire);
                if thread_id != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
                let _ = hook_thread.join();
                let _ = worker_thread.join();
                Err(Error::ProcessError(format!(
                    "Explorer paste hook did not initialize: {error}"
                )))
            }
        }
    }

    pub fn is_ready(&self) -> bool {
        self.hook_thread_id.load(Ordering::Acquire) != 0
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for ExplorerPasteBroker {
    fn drop(&mut self) {
        clear_request_sender();
        PASTE_KEY_DECIDED.store(false, Ordering::Release);
        PASTE_KEY_CLAIMED.store(false, Ordering::Release);

        let thread_id = self.hook_thread_id.swap(0, Ordering::AcqRel);
        if thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(thread) = self.hook_thread.take() {
            let _ = thread.join();
        }

        self.request_sender.take();
        if let Some(thread) = self.worker_thread.take() {
            let _ = thread.join();
        }
    }
}

struct PasteRequest {
    explorer_hwnd: isize,
    response: SyncSender<PrepareResponse>,
}

enum PrepareResponse {
    Prepared(SyncSender<()>),
    Bypass,
}

struct PreparedPaste {
    fastcopy: FastCopy,
    sources: Vec<PathBuf>,
    destination: PathBuf,
    options: crate::fastcopy::FastCopyOptions,
    shell_refresh_enabled: bool,
}

struct ClipboardSnapshot {
    sources: Vec<PathBuf>,
    preferred_effect: u32,
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn clear_request_sender() {
    if let Some(sender) = REQUEST_SENDER.get() {
        *sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

fn hook_loop(thread_id: Arc<AtomicU32>, ready: SyncSender<std::result::Result<(), String>>) {
    unsafe {
        thread_id.store(GetCurrentThreadId(), Ordering::Release);
        let module = match GetModuleHandleW(None) {
            Ok(module) => module,
            Err(error) => {
                thread_id.store(0, Ordering::Release);
                let _ = ready.send(Err(format!("GetModuleHandleW failed: {error}")));
                return;
            }
        };
        let hook = match SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_hook_proc),
            HINSTANCE(module.0),
            0,
        ) {
            Ok(hook) => hook,
            Err(error) => {
                thread_id.store(0, Ordering::Release);
                let _ = ready.send(Err(format!("SetWindowsHookExW failed: {error}")));
                return;
            }
        };

        let _ = ready.send(Ok(()));
        let mut message = MSG::default();
        while GetMessageW(&mut message, HWND::default(), 0, 0).0 > 0 {}
        let _ = UnhookWindowsHookEx(hook);
        thread_id.store(0, Ordering::Release);
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 || lparam.0 == 0 {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let keyboard = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    if keyboard.vkCode != VK_V {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let message = wparam.0 as u32;
    if message == WM_KEYUP || message == WM_SYSKEYUP {
        PASTE_KEY_DECIDED.store(false, Ordering::Release);
        PASTE_KEY_CLAIMED.store(false, Ordering::Release);
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    if message != WM_KEYDOWN && message != WM_SYSKEYDOWN {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    if keyboard.flags.contains(LLKHF_INJECTED)
        || GetAsyncKeyState(VK_CONTROL.0 as i32) >= 0
        || GetAsyncKeyState(VK_SHIFT.0 as i32) < 0
        || GetAsyncKeyState(VK_MENU.0 as i32) < 0
        || GetAsyncKeyState(VK_LWIN.0 as i32) < 0
        || GetAsyncKeyState(VK_RWIN.0 as i32) < 0
    {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    if PASTE_KEY_DECIDED.swap(true, Ordering::AcqRel) {
        if PASTE_KEY_CLAIMED.load(Ordering::Acquire) {
            return LRESULT(1);
        }
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let foreground = GetForegroundWindow();
    if foreground.0.is_null() {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let sender = REQUEST_SENDER.get().and_then(|slot| {
        slot.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    });
    let Some(sender) = sender else {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    };

    let (response_tx, response_rx) = mpsc::sync_channel(1);
    if sender
        .try_send(PasteRequest {
            explorer_hwnd: foreground.0 as isize,
            response: response_tx,
        })
        .is_err()
    {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    match response_rx.recv_timeout(HOOK_RESPONSE_TIMEOUT) {
        Ok(PrepareResponse::Prepared(commit)) if commit.send(()).is_ok() => {
            PASTE_KEY_CLAIMED.store(true, Ordering::Release);
            LRESULT(1)
        }
        _ => CallNextHookEx(HHOOK::default(), code, wparam, lparam),
    }
}

fn worker_loop(
    config: Arc<RwLock<Config>>,
    tasks: TaskRegistry,
    requests: Receiver<PasteRequest>,
    last_error: Arc<Mutex<Option<String>>>,
    ready: SyncSender<std::result::Result<(), String>>,
) {
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if initialized.is_err() {
        let _ = ready.send(Err(format!("CoInitializeEx failed: {initialized:?}")));
        return;
    }
    let shell_windows: IShellWindows =
        match unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) } {
            Ok(windows) => windows,
            Err(error) => {
                let _ = ready.send(Err(format!("create ShellWindows failed: {error}")));
                unsafe { CoUninitialize() };
                return;
            }
        };
    let _ = ready.send(Ok(()));

    while let Ok(request) = requests.recv() {
        let config_snapshot = config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match prepare_paste(request.explorer_hwnd, &shell_windows, &config_snapshot) {
            Ok(Some(prepared)) => {
                let Ok(admission) = tasks.try_admit_work() else {
                    let _ = request.response.send(PrepareResponse::Bypass);
                    continue;
                };
                let (commit_tx, commit_rx) = mpsc::sync_channel(1);
                let operation_error = Arc::clone(&last_error);
                let operation_tasks = tasks.clone();
                let launcher = thread::Builder::new()
                    .name("fluentcopy-fastcopy-job".to_string())
                    .spawn(move || {
                        let _admission = admission;
                        if commit_rx.recv_timeout(COMMIT_TIMEOUT).is_ok() {
                            launch_prepared_paste(prepared, operation_error, operation_tasks);
                        }
                    });
                if let Err(error) = launcher {
                    *last_error
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(format!("start FastCopy job: {error}"));
                    let _ = request.response.send(PrepareResponse::Bypass);
                    continue;
                }
                if request
                    .response
                    .send(PrepareResponse::Prepared(commit_tx))
                    .is_err()
                {
                    continue;
                }
            }
            Ok(None) => {
                let _ = request.response.send(PrepareResponse::Bypass);
            }
            Err(error) => {
                log::warn!("Explorer paste preparation failed; falling back: {error}");
                *last_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
                let _ = request.response.send(PrepareResponse::Bypass);
            }
        }
    }

    unsafe { CoUninitialize() };
}

fn prepare_paste(
    explorer_hwnd: isize,
    shell_windows: &IShellWindows,
    config: &Config,
) -> std::result::Result<Option<PreparedPaste>, String> {
    if !config.explorer_paste_enabled
        || !config.operation_enabled(FastCopyCmd::Copy)
        || !config.should_use_fastcopy(&[])
    {
        return Ok(None);
    }

    let Some(destination) = explorer_folder_for_window(shell_windows, explorer_hwnd)? else {
        return Ok(None);
    };
    let Some(clipboard) = read_file_clipboard()? else {
        return Ok(None);
    };
    if config.destination_preflight_enabled {
        match destination_handoff_access(&destination, &clipboard.sources) {
            Ok(DestinationHandoffAccess::Direct) => {}
            // This legacy keyboard broker is deliberately disabled in production and cannot
            // host the managed UAC flow. The active IFileOperation hook handles this case.
            Ok(DestinationHandoffAccess::RequiresElevation) | Err(_) => return Ok(None),
        }
    }
    if !is_unambiguous_copy_effect(clipboard.preferred_effect)
        || clipboard.sources.is_empty()
        || clipboard
            .sources
            .iter()
            .any(|source| source.parent() == Some(destination.as_path()))
    {
        return Ok(None);
    }

    let source_strings: Vec<String> = clipboard
        .sources
        .iter()
        .map(|source| source.to_string_lossy().into_owned())
        .collect();
    if !config.should_use_fastcopy_for_transfer(&source_strings, &destination.to_string_lossy()) {
        return Ok(None);
    }

    // Never suppress the original paste for an absent or GUI-only accelerator.
    let Ok(fastcopy) = FastCopy::resolve_background(config.fastcopy_exe.as_deref()) else {
        return Ok(None);
    };

    Ok(Some(PreparedPaste {
        fastcopy,
        sources: clipboard.sources,
        destination,
        options: config.fastcopy_options.clone(),
        shell_refresh_enabled: config.shell_refresh_enabled,
    }))
}

fn launch_prepared_paste(
    prepared: PreparedPaste,
    last_error: Arc<Mutex<Option<String>>>,
    tasks: TaskRegistry,
) {
    let mut job = match prepared.fastcopy.spawn_background_job(
        FastCopyCmd::Copy,
        &prepared.sources,
        &prepared.destination,
        &prepared.options,
    ) {
        Ok(job) => job,
        Err(error) => {
            *last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
            return;
        }
    };
    let task_id = tasks.start_with_process_handle(
        FastCopyCmd::Copy,
        &prepared.sources,
        &prepared.destination,
        job.process_id(),
        job.process_handle(),
        crate::tasks::TaskDetailMode::Immediate,
    );
    match job.wait() {
        Ok(completion) => {
            if prepared.shell_refresh_enabled {
                notify_shell_directory_changed(&prepared.destination);
            }
            tasks.complete_with_bytes(task_id, completion.written_bytes);
            *last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        Err(error) => {
            tasks.fail(task_id, &error);
            *last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
        }
    }
}

fn explorer_folder_for_window(
    shell_windows: &IShellWindows,
    explorer_hwnd: isize,
) -> std::result::Result<Option<PathBuf>, String> {
    let count = unsafe { shell_windows.Count() }.map_err(|error| error.to_string())?;
    for index in 0..count {
        let dispatch = match unsafe { shell_windows.Item(&VARIANT::from(index)) } {
            Ok(dispatch) => dispatch,
            Err(_) => continue,
        };
        let browser: IWebBrowser2 = match dispatch.cast() {
            Ok(browser) => browser,
            Err(_) => continue,
        };
        let hwnd = match unsafe { browser.HWND() } {
            Ok(hwnd) => hwnd.0,
            Err(_) => continue,
        };
        if hwnd != explorer_hwnd {
            continue;
        }
        let location = unsafe { browser.LocationURL() }.map_err(|error| error.to_string())?;
        return Ok(file_url_to_path(&location.to_string()));
    }
    Ok(None)
}

fn file_url_to_path(location: &str) -> Option<PathBuf> {
    let url = Url::parse(location).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

fn read_file_clipboard() -> std::result::Result<Option<ClipboardSnapshot>, String> {
    unsafe {
        if OpenClipboard(HWND::default()).is_err() {
            return Ok(None);
        }
        let _guard = ClipboardGuard;

        let file_handle = match GetClipboardData(CF_HDROP.0 as u32) {
            Ok(handle) => handle,
            Err(_) => return Ok(None),
        };
        let drop = HDROP(file_handle.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut sources = Vec::with_capacity(count as usize);
        for index in 0..count {
            let length = DragQueryFileW(drop, index, None);
            if length == 0 {
                continue;
            }
            let mut buffer = vec![0u16; length as usize + 1];
            let written = DragQueryFileW(drop, index, Some(&mut buffer));
            if written != 0 {
                sources.push(PathBuf::from(OsString::from_wide(
                    &buffer[..written as usize],
                )));
            }
        }

        let effect_format = RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect"));
        if effect_format == 0 {
            return Ok(None);
        }
        let effect_handle = match GetClipboardData(effect_format) {
            Ok(handle) => HGLOBAL(handle.0),
            Err(_) => return Ok(None),
        };
        if GlobalSize(effect_handle) < std::mem::size_of::<u32>() {
            return Ok(None);
        }
        let effect_ptr = GlobalLock(effect_handle);
        if effect_ptr.is_null() {
            return Ok(None);
        }
        let preferred_effect = *(effect_ptr as *const u32);
        let _ = GlobalUnlock(effect_handle);

        Ok(Some(ClipboardSnapshot {
            sources,
            preferred_effect,
        }))
    }
}

fn is_unambiguous_copy_effect(effect: u32) -> bool {
    effect & DROPEFFECT_COPY.0 != 0 && effect & DROPEFFECT_MOVE.0 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn broker_can_be_managed_as_shared_application_state() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ExplorerPasteBroker>();
    }

    #[test]
    fn accepts_copy_but_never_move() {
        assert!(is_unambiguous_copy_effect(DROPEFFECT_COPY.0));
        assert!(!is_unambiguous_copy_effect(DROPEFFECT_MOVE.0));
        assert!(!is_unambiguous_copy_effect(
            DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0
        ));
        assert!(!is_unambiguous_copy_effect(0));
    }

    #[test]
    fn converts_local_and_unc_file_urls() {
        assert_eq!(
            file_url_to_path("file:///C:/Users/Test/My%20Files"),
            Some(PathBuf::from(r"C:\Users\Test\My Files"))
        );
        assert_eq!(
            file_url_to_path("file://server/share/My%20Files"),
            Some(PathBuf::from(r"\\server\share\My Files"))
        );
        assert_eq!(file_url_to_path("shell:Downloads"), None);
    }

    #[test]
    fn same_folder_copy_is_left_to_explorer() {
        let destination = Path::new(r"C:\data");
        assert_eq!(Path::new(r"C:\data\a.txt").parent(), Some(destination));
    }
}
