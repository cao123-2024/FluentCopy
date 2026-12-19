use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fluent_core::rehearsal::{self, RehearsalReport, ScanProgress};
use tauri::ipc::Channel;
use tauri::WebviewWindow;
use windows::core::{HRESULT, HSTRING};
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_NO_UNICODE_TRANSLATION, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

static ACTIVE_SCAN: Mutex<Option<(u32, Arc<AtomicBool>)>> = Mutex::new(None);

struct ScanLease(Arc<AtomicBool>);

impl ScanLease {
    fn acquire(id: u32) -> Result<Self, String> {
        let mut slot = ACTIVE_SCAN.lock().map_err(|error| error.to_string())?;
        if slot.is_some() {
            return Err("上一次彩排正在扫描或正在停止。".to_string());
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        *slot = Some((id, Arc::clone(&cancelled)));
        Ok(Self(cancelled))
    }
}

impl Drop for ScanLease {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_SCAN.lock() {
            *slot = None;
        }
    }
}

fn require_panel(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "panel" {
        return Err("请在 FluentCopy 控制面板中使用传输彩排。".to_string());
    }
    Ok(())
}

#[tauri::command]
pub async fn preview_transfer_rehearsal(
    window: WebviewWindow,
    source: String,
    destination: String,
    progress: Channel<ScanProgress>,
) -> Result<RehearsalReport, String> {
    require_panel(&window)?;
    let lease = ScanLease::acquire(progress.id())?;
    tauri::async_runtime::spawn_blocking(move || {
        let active_scan = lease;
        let _ = progress.send(ScanProgress::default());
        rehearsal::preview(
            &PathBuf::from(source),
            &PathBuf::from(destination),
            &active_scan.0,
            |state| {
                let _ = progress.send(state);
            },
        )
    })
    .await
    .map_err(|error| format!("彩排扫描未能完成：{error}"))?
}

#[tauri::command]
pub fn cancel_transfer_rehearsal(window: WebviewWindow, scan_id: u32) -> Result<bool, String> {
    require_panel(&window)?;
    let slot = ACTIVE_SCAN.lock().map_err(|error| error.to_string())?;
    if let Some((_, cancelled)) = slot.as_ref().filter(|(id, _)| *id == scan_id) {
        cancelled.store(true, Ordering::Relaxed);
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
pub async fn choose_rehearsal_directory(
    window: WebviewWindow,
    source: bool,
) -> Result<Option<String>, String> {
    require_panel(&window)?;
    let owner = window.hwnd().map_err(|error| error.to_string())?.0 as isize;
    let title = if source {
        "选择要复制的源文件夹"
    } else {
        "选择目标目录"
    };
    let (reply, response) = tokio::sync::oneshot::channel();
    // The native picker owns an STA message loop while the Tauri event loop stays responsive.
    std::thread::Builder::new()
        .name("fluentcopy-rehearsal-picker".into())
        .spawn(move || {
            let result = pick_directory(HWND(owner as *mut _), title)
                .map_err(|error| format!("无法选择文件夹：{error}"));
            let _ = reply.send(result);
        })
        .map_err(|error| format!("无法打开文件夹选择器：{error}"))?;
    response
        .await
        .map_err(|error| format!("文件夹选择器已关闭：{error}"))?
}

fn pick_directory(owner: HWND, title: &str) -> windows::core::Result<Option<String>> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let result = show_picker(owner, title);
    unsafe { CoUninitialize() };
    result
}

fn show_picker(owner: HWND, title: &str) -> windows::core::Result<Option<String>> {
    unsafe {
        let picker: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        picker.SetOptions(
            picker.GetOptions()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_DONTADDTORECENT,
        )?;
        picker.SetTitle(&HSTRING::from(title))?;
        match picker.Show(owner) {
            Ok(()) => {
                let path = picker.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
                let text = path.to_string();
                CoTaskMemFree(Some(path.0.cast()));
                text.map(Some).map_err(|_| {
                    windows::core::Error::from_hresult(HRESULT::from_win32(
                        ERROR_NO_UNICODE_TRANSLATION.0,
                    ))
                })
            }
            Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
