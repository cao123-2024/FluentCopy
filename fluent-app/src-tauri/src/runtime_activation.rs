//! Same-logon activation avoids WM_COPYDATA being blocked by UIPI after UAC.
//! This channel can only show the panel or request normal shutdown; no paths,
//! command strings or file operations can be supplied by a client.

use fluent_core::ipc_security::{LogonIpcSecurity, EVENT_CLIENT_ACCESS};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForMultipleObjects, EVENT_MODIFY_STATE,
};

struct Event(usize);
impl Event {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle());
        }
    }
}

fn name(action: &str) -> Result<Vec<u16>, String> {
    let path = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    super::normalized_executable_path(&path).hash(&mut hash);
    Ok(format!(
        "Local\\FluentCopyActivation-{}-{}-{:016x}-{action}",
        env!("CARGO_PKG_VERSION"),
        fluent_core::ipc::current_session_id(),
        hash.finish()
    )
    .encode_utf16()
    .chain(Some(0))
    .collect())
}

pub fn signal_existing(shutdown: bool, background: bool) -> bool {
    let Ok(name) = name(if shutdown { "quit" } else { "show" }) else {
        return false;
    };
    let Ok(event) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) })
    else {
        return false;
    };
    let signaled = background && !shutdown || unsafe { SetEvent(event) }.is_ok();
    unsafe {
        let _ = CloseHandle(event);
    }
    signaled
}

pub struct RuntimeActivation {
    stop: Arc<Event>,
}
impl Drop for RuntimeActivation {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop.handle());
        }
    }
}

impl RuntimeActivation {
    pub fn start(app: tauri::AppHandle) -> Result<Self, String> {
        let security = LogonIpcSecurity::new(EVENT_CLIENT_ACCESS).map_err(|e| e.to_string())?;
        let attributes = security.attributes();
        let create = |action: &str| -> Result<Arc<Event>, String> {
            let name = name(action)?;
            unsafe { CreateEventW(Some(&attributes), false, false, PCWSTR(name.as_ptr())) }
                .map(|handle| Arc::new(Event(handle.0 as usize)))
                .map_err(|e| e.to_string())
        };
        let show = create("show")?;
        let quit = create("quit")?;
        let stop = Arc::new(Event(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| e.to_string())?
                .0 as usize,
        ));
        let worker_stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("fluentcopy-activation".into())
            .spawn(move || {
                let handles = [worker_stop.handle(), show.handle(), quit.handle()];
                loop {
                    let result = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                    if result == WAIT_OBJECT_0 {
                        break;
                    }
                    if result.0 == WAIT_OBJECT_0.0 + 1 {
                        let target = app.clone();
                        let _ = app.run_on_main_thread(move || super::show_control_panel(&target));
                    } else if result.0 == WAIT_OBJECT_0.0 + 2 {
                        app.exit(0);
                        break;
                    } else {
                        log::error!("event=activation_wait_failed result={}", result.0);
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { stop })
    }
}
