use super::{run_blocking_command, AppState};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use tauri::WebviewWindow;
use windows::core::{HRESULT, HSTRING};
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_NO_UNICODE_TRANSLATION, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

fn require_panel(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "panel" {
        return Err("请在控制面板发起传输。".into());
    }
    Ok(())
}

#[tauri::command]
pub(super) async fn submit_panel_transfer(
    window: WebviewWindow,
    state: tauri::State<'_, AppState>,
    sources: Vec<String>,
    destination: String,
    moving: bool,
) -> Result<u64, String> {
    require_panel(&window)?;
    if state.shutdown.is_shutting_down()
        || state.startup_warning.is_some()
        || state.config_restore_pending_restart.load(Ordering::Acquire)
    {
        return Err("请先恢复设置并重新启动 FluentCopy。".into());
    }
    if sources.iter().any(|path| path.contains('\0')) || destination.contains('\0') {
        return Err("所选路径无效，请重新选择。".into());
    }
    let sender = state
        .service
        .lock()
        .map_err(|_| "服务正在关闭。")?
        .as_ref()
        .map(|service| service.panel_transfers())
        .ok_or("本地服务未启动，请在安全诊断查看原因。")?;
    run_blocking_command("新建传输", move || {
        sender.submit(
            sources.into_iter().map(PathBuf::from).collect(),
            destination.into(),
            moving,
        )
    })
    .await
}

#[tauri::command]
pub(super) async fn choose_transfer_items(
    window: WebviewWindow,
    folders: bool,
) -> Result<Vec<String>, String> {
    require_panel(&window)?;
    let owner = window.hwnd().map_err(|error| error.to_string())?.0 as isize;
    let (reply, response) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("fluentcopy-source-picker".into())
        .spawn(move || {
            let result = pick_sources(HWND(owner as *mut _), folders)
                .map_err(|error| format!("无法选择项目：{error}"));
            let _ = reply.send(result);
        })
        .map_err(|error| format!("无法打开选择窗口：{error}"))?;
    response.await.map_err(|_| "选择窗口已关闭。".to_string())?
}

fn pick_sources(owner: HWND, folders: bool) -> windows::core::Result<Vec<String>> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let result = show_picker(owner, folders);
    unsafe { CoUninitialize() };
    result
}

fn show_picker(owner: HWND, folders: bool) -> windows::core::Result<Vec<String>> {
    unsafe {
        let picker: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let flags = if folders {
            FOS_PICKFOLDERS
        } else {
            FOS_FILEMUSTEXIST
        };
        picker.SetOptions(
            picker.GetOptions()?
                | flags
                | FOS_ALLOWMULTISELECT
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_DONTADDTORECENT,
        )?;
        picker.SetTitle(&HSTRING::from(if folders {
            "选择要传输的文件夹"
        } else {
            "选择要传输的文件"
        }))?;
        if let Err(error) = picker.Show(owner) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(Vec::new());
            }
            return Err(error);
        }
        let results = picker.GetResults()?;
        let mut paths = Vec::new();
        for i in 0..results.GetCount()?.min(1025) {
            let raw = results.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let text = raw.to_string();
            CoTaskMemFree(Some(raw.0.cast()));
            paths.push(text.map_err(|_| {
                windows::core::Error::from_hresult(HRESULT::from_win32(
                    ERROR_NO_UNICODE_TRANSLATION.0,
                ))
            })?);
        }
        Ok(paths)
    }
}
