//! fluent-injector: 将 fluent_hook.dll 注入到目标进程（默认 explorer.exe）
//!
//! 用法：
//!   fluent-injector.exe                        # 默认注入 explorer.exe
//!   fluent-injector.exe --pid 12345            # 注入指定 PID
//!   fluent-injector.exe --dll C:\path\to\hook.dll
//!   fluent-injector.exe --process notepad.exe
//!   fluent-injector.exe --eject                # 弹出 DLL
//!
//! 实现方式：原生 Win32 API（OpenProcess + VirtualAllocEx + WriteProcessMemory + CreateRemoteThread + LoadLibraryW）
//! 不使用 dll-syringe，避免 ntapi 0.3.7 与 Rust 1.97+ 的 packed struct alignment 编译错误。
//! 需要管理员权限（explorer.exe 是受保护进程）。

#![cfg(windows)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use windows::core::{HRESULT, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, ERROR_NO_MORE_FILES, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{
    CreateRemoteThread, OpenEventW, OpenProcess, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE, SYNCHRONIZATION_SYNCHRONIZE,
};

const REMOTE_THREAD_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EjectStrategy {
    CooperativeShutdown,
    RequiresExplorerRestart,
}

fn eject_strategy(shutdown_event_available: bool) -> EjectStrategy {
    if shutdown_event_available {
        EjectStrategy::CooperativeShutdown
    } else {
        EjectStrategy::RequiresExplorerRestart
    }
}

fn dll_file_is_required(eject: bool) -> bool {
    !eject
}

/// 远程线程入口函数签名（与 CreateRemoteThread 期望的类型一致）
type RemoteThreadFn = unsafe extern "system" fn(*mut c_void) -> u32;

#[derive(Parser, Debug)]
#[command(
    name = "fluent-injector",
    about = "Inject fluent_hook.dll into a target process (native Win32 API, no dll-syringe)"
)]
struct Args {
    /// Path to fluent_hook.dll (default: auto-detect next to this exe)
    #[arg(long)]
    dll: Option<PathBuf>,

    /// Process name to inject into (default: explorer.exe)
    #[arg(long, default_value = "explorer.exe")]
    process: String,

    /// PID to inject into (overrides --process)
    #[arg(long)]
    pid: Option<u32>,

    /// Require the exact Explorer instance selected by the desktop app.
    #[arg(long, requires = "pid")]
    explorer_instance: Option<u64>,

    /// Inject/eject every matching process (needed when Explorer runs folder windows separately).
    #[arg(long)]
    all: bool,

    /// Verbose logging
    #[arg(short, long)]
    verbose: bool,

    /// Request cooperative shutdown and check that capture is disabled.
    #[arg(long)]
    eject: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if args.verbose {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
    }

    // 1. 确定 DLL 路径（绝对路径，因为注入到目标进程后路径解析发生在目标进程上下文中）
    let dll_path = args.dll.unwrap_or_else(|| {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        exe_dir.join("fluent_hook.dll")
    });

    let dll_abs = if dll_path.is_absolute() {
        dll_path.clone()
    } else {
        std::env::current_dir()?.join(&dll_path)
    };

    println!("[fluent-injector] DLL: {}", dll_abs.display());

    if dll_file_is_required(args.eject) && !dll_abs.exists() {
        anyhow::bail!("DLL not found: {}", dll_abs.display());
    }

    // 2. 查找目标进程
    let pids = if let Some(pid) = args.pid {
        println!("[fluent-injector] Using PID {}", pid);
        vec![pid]
    } else {
        println!("[fluent-injector] Finding process: {}", args.process);
        let mut values = find_processes_by_name(&args.process);
        if values.is_empty() {
            anyhow::bail!("Process not found: {}", args.process);
        }
        if !args.all {
            values.truncate(1);
        }
        values
    };

    // 3. 注入所有目标进程。已经加载的实例不会重复增加 DLL 引用计数。
    let mut completed = 0usize;
    for pid in pids {
        println!("[fluent-injector] Target PID: {}", pid);
        let process = match open_process(pid) {
            Ok(process) => process,
            Err(error) if args.all => {
                eprintln!("[fluent-injector] PID {} skipped: {}", pid, error);
                continue;
            }
            Err(error) => return Err(error),
        };

        let result = (|| {
            if let Some(expected) = args.explorer_instance {
                let actual = fluent_core::shell_hook::explorer_instance_marker(process);
                if actual != Some(expected) {
                    anyhow::bail!(
                        "Explorer PID {pid} no longer matches the selected process instance"
                    );
                }
            }
            if args.eject {
                eject_dll(process, &dll_abs)
            } else if is_dll_loaded(process, &dll_abs)? {
                resume_loaded_bridge(pid)
            } else {
                let staged = fluent_core::shell_hook::stage_resident_hook(&dll_abs)
                    .map_err(|error| anyhow::anyhow!(error))?;
                inject_dll(process, &staged)
            }
        })();
        unsafe {
            let _ = CloseHandle(process);
        }
        match result {
            Ok(()) => completed += 1,
            Err(error) if args.all => {
                eprintln!("[fluent-injector] PID {} failed: {}", pid, error)
            }
            Err(error) => return Err(error),
        }
    }

    if completed == 0 {
        anyhow::bail!("No matching process could be updated");
    }
    println!("[fluent-injector] Updated {} process(es)", completed);
    println!("[fluent-injector] Check %TEMP%\\fluentcopy-hook.log for hook status");

    Ok(())
}

fn resume_loaded_bridge(pid: u32) -> anyhow::Result<()> {
    if !bridge_event_signaled(fluent_core::ipc::hook_resident_event_name(pid)) {
        println!("[fluent-injector] PID {pid} already has the legacy module loaded");
        return Ok(());
    }
    let name = fluent_core::ipc::hook_resume_event_name(pid)
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) }
        .map_err(|_| anyhow::anyhow!("Explorer has a different or incomplete bridge; restart Explorer before switching builds"))?;
    let result = unsafe { SetEvent(handle) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    result?;
    println!("[fluent-injector] Requested resume for the resident bridge in Explorer PID {pid}");
    Ok(())
}

/// 通过进程名查找 PID（使用 ToolHelp32 快照）
fn find_processes_by_name(name: &str) -> Vec<u32> {
    unsafe {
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

        let target_lower = name.to_lowercase();
        let target_no_ext = target_lower.trim_end_matches(".exe").to_string();

        let mut matches = Vec::new();
        loop {
            let exe_name = String::from_utf16_lossy(
                &entry
                    .szExeFile
                    .iter()
                    .take_while(|c| **c != 0)
                    .copied()
                    .collect::<Vec<u16>>(),
            );
            let exe_lower = exe_name.to_lowercase();
            if exe_lower == target_lower || exe_lower == format!("{}.exe", target_no_ext) {
                matches.push(entry.th32ProcessID);
            }

            if Process32NextW(snapshot, &mut entry).is_err() {
                break;
            }
        }

        let _ = CloseHandle(snapshot);
        matches
    }
}

fn is_dll_loaded(process: HANDLE, dll_path: &Path) -> anyhow::Result<bool> {
    let name = dll_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid DLL path"))?
        .to_string_lossy();
    Ok(find_remote_module(process, &name)?.is_some())
}

#[cfg(test)]
fn verify_unloaded_sequence(loaded_states: &[bool]) -> bool {
    loaded_states.last().is_some_and(|loaded| !loaded)
}

/// 仅申请加载 DLL 所需的线程、查询和虚拟内存权限。
fn open_process(pid: u32) -> anyhow::Result<HANDLE> {
    unsafe {
        let access = PROCESS_CREATE_THREAD
            | PROCESS_QUERY_INFORMATION
            | PROCESS_VM_OPERATION
            | PROCESS_VM_READ
            | PROCESS_VM_WRITE;
        match OpenProcess(access, false, pid) {
            Ok(h) => Ok(h),
            Err(e) => anyhow::bail!(
                "OpenProcess(pid={}) failed: {}. 需要管理员权限，且目标进程不能是受保护的系统进程。",
                pid, e
            ),
        }
    }
}

/// 注入 DLL：经典 CreateRemoteThread + LoadLibraryW 方法
fn inject_dll(process: HANDLE, dll_path: &Path) -> anyhow::Result<()> {
    // DLL 路径转 UTF-16（含 NUL 终止符）
    let path_w: Vec<u16> = dll_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let path_size = path_w.len() * 2; // u16 -> bytes

    // 在目标进程分配内存
    let remote_buf = unsafe {
        VirtualAllocEx(
            process,
            None,
            path_size,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        )
    };

    if remote_buf.is_null() {
        anyhow::bail!("VirtualAllocEx failed");
    }

    println!(
        "[fluent-injector] Allocated remote memory at {:p}",
        remote_buf
    );

    // 写入 DLL 路径
    let mut written = 0usize;
    let write_ok = unsafe {
        WriteProcessMemory(
            process,
            remote_buf,
            path_w.as_ptr() as *const c_void,
            path_size,
            Some(&mut written),
        )
    };

    if !write_ok.as_bool() || written != path_size {
        unsafe {
            let _ = VirtualFreeEx(process, remote_buf, 0, MEM_RELEASE);
        }
        anyhow::bail!("WriteProcessMemory failed");
    }

    println!("[fluent-injector] Wrote DLL path ({} bytes)", written);

    // 获取 LoadLibraryW 地址（kernel32.dll 在所有进程中加载在相同地址）
    let load_library_addr = match get_proc_addr("kernel32.dll", "LoadLibraryW") {
        Ok(address) => address,
        Err(error) => {
            unsafe {
                let _ = VirtualFreeEx(process, remote_buf, 0, MEM_RELEASE);
            }
            return Err(error);
        }
    };
    let load_library_fn: RemoteThreadFn = unsafe { std::mem::transmute(load_library_addr) };
    println!("[fluent-injector] LoadLibraryW @ 0x{:x}", load_library_addr);

    // 创建远程线程调用 LoadLibraryW(remote_buf)
    let thread_handle = match unsafe {
        CreateRemoteThread(
            process,
            None,
            0,
            Some(load_library_fn),
            Some(remote_buf),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("CreateRemoteThread failed: {}", e))
    } {
        Ok(thread) => thread,
        Err(error) => {
            unsafe {
                let _ = VirtualFreeEx(process, remote_buf, 0, MEM_RELEASE);
            }
            return Err(error);
        }
    };

    println!("[fluent-injector] Remote thread created, waiting for completion...");

    // 远程加载不得无限阻塞管理器。超时时线程仍可能读取 remote_buf，不能释放该缓冲区。
    let completed = match wait_for_remote_thread(thread_handle) {
        Ok(completed) => completed,
        Err(error) => {
            unsafe {
                let _ = CloseHandle(thread_handle);
            }
            return Err(error);
        }
    };
    if !completed {
        unsafe {
            let _ = CloseHandle(thread_handle);
        }
        anyhow::bail!(
            "LoadLibraryW remote thread timed out after {} ms; the final load outcome is unknown. The small remote path buffer was retained for thread safety, and the DLL will self-unload unless the versioned bridge authorization event is still active",
            REMOTE_THREAD_TIMEOUT.as_millis()
        );
    }

    // 获取线程退出码（即 LoadLibraryW 的返回值，也就是 HMODULE）
    let mut exit_code: u32 = 0;
    unsafe {
        let _ = windows::Win32::System::Threading::GetExitCodeThread(thread_handle, &mut exit_code);
        let _ = CloseHandle(thread_handle);
    }

    // 释放远程内存（DLL 已加载，路径字符串不再需要）
    unsafe {
        let _ = VirtualFreeEx(process, remote_buf, 0, MEM_RELEASE);
    }

    if exit_code == 0 {
        anyhow::bail!(
            "LoadLibraryW returned NULL (exit_code=0). DLL 加载失败 —— 可能是架构不匹配（32-bit vs 64-bit）或 DLL 缺少依赖。"
        );
    }

    println!(
        "[fluent-injector] LoadLibraryW returned HMODULE = 0x{:x}",
        exit_code
    );
    Ok(())
}

/// Request the resident worker to park, or wait for a legacy module to unload.
fn eject_dll(process: HANDLE, dll_path: &Path) -> anyhow::Result<()> {
    // 获取 DLL 文件名（不带路径）
    let dll_name = dll_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid dll path"))?
        .to_string_lossy()
        .to_string();

    // 已经不在目标进程中时，卸载是幂等成功；这让应用退出清理可靠可重试。
    let Some(hmodule) = find_remote_module(process, &dll_name)? else {
        println!("[fluent-injector] DLL '{}' is already unloaded", dll_name);
        return Ok(());
    };

    println!(
        "[fluent-injector] Found module HMODULE = 0x{:x}",
        hmodule as usize
    );

    let process_id = unsafe { windows::Win32::System::Threading::GetProcessId(process) };
    let event_name = fluent_core::ipc::hook_shutdown_event_name(process_id)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    if let Ok(event) = unsafe {
        OpenEventW(
            EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(event_name.as_ptr()),
        )
    } {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        // Keep this exact request event until the worker consumes it. A
        // parked marker left over from a previous session is not an ack.
        let _request = unsafe { OwnedHandle::from_raw_handle(event.0) };
        unsafe { SetEvent(event) }
            .map_err(|error| anyhow::anyhow!("signal hook shutdown event: {error}"))?;
        if bridge_event_signaled(fluent_core::ipc::hook_resident_event_name(process_id)) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if stop_acknowledged(
                    unsafe { WaitForSingleObject(event, 0) },
                    bridge_event_signaled(fluent_core::ipc::hook_parked_event_name(process_id)),
                ) {
                    println!(
                        "[fluent-injector] Capture is stopped; Explorer uses native operations"
                    );
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            anyhow::bail!("Explorer did not acknowledge that capture stopped");
        }
        drop(_request);
        if wait_until_unloaded(process, &dll_name, Duration::from_secs(2))? {
            println!("[fluent-injector] Hook acknowledged shutdown and unloaded itself");
            return Ok(());
        }
        anyhow::bail!(
            "hook shutdown event was signaled but '{}' stayed loaded",
            dll_name
        );
    }

    debug_assert_eq!(
        eject_strategy(false),
        EjectStrategy::RequiresExplorerRestart
    );
    anyhow::bail!(
        "requires Explorer restart: '{}' has no cooperative shutdown event; remote FreeLibrary is intentionally blocked because it could leave live detours pointing at unloaded code",
        dll_name
    )
}

fn stop_acknowledged(request_state: windows::Win32::Foundation::WAIT_EVENT, parked: bool) -> bool {
    request_state == WAIT_TIMEOUT && parked
}

fn bridge_event_signaled(name: String) -> bool {
    let name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    unsafe {
        let Ok(event) = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr()))
        else {
            return false;
        };
        let signaled = WaitForSingleObject(event, 0) == WAIT_OBJECT_0;
        let _ = CloseHandle(event);
        signaled
    }
}

fn wait_for_remote_thread(thread: HANDLE) -> anyhow::Result<bool> {
    let result = unsafe { WaitForSingleObject(thread, REMOTE_THREAD_TIMEOUT.as_millis() as u32) };
    if result == WAIT_OBJECT_0 {
        Ok(true)
    } else if result == WAIT_TIMEOUT {
        Ok(false)
    } else {
        anyhow::bail!("WaitForSingleObject(remote thread) failed: {result:?}")
    }
}

fn wait_until_unloaded(process: HANDLE, dll_name: &str, timeout: Duration) -> anyhow::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if find_remote_module(process, dll_name)?.is_none() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// 通过 ToolHelp32 在目标进程中查找已加载模块（仅模块名匹配，路径忽略）
/// 返回 HMODULE（以 *mut c_void 表示）
fn find_remote_module(process: HANDLE, dll_name: &str) -> anyhow::Result<Option<*mut c_void>> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
    };

    let pid = unsafe { windows::Win32::System::Threading::GetProcessId(process) };
    if pid == 0 {
        anyhow::bail!("GetProcessId failed: {}", std::io::Error::last_os_error());
    }

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
            .map_err(|e| anyhow::anyhow!("CreateToolhelp32Snapshot(modules) failed: {}", e))?;

        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };

        if let Err(error) = Module32FirstW(snapshot, &mut entry) {
            let _ = CloseHandle(snapshot);
            anyhow::bail!("could not start module enumeration for PID {pid}: {error}");
        }
        let target_lower = dll_name.to_lowercase();
        let result = loop {
            let mod_name = String::from_utf16_lossy(
                &entry
                    .szModule
                    .iter()
                    .take_while(|c| **c != 0)
                    .copied()
                    .collect::<Vec<u16>>(),
            );
            if mod_name.to_lowercase() == target_lower {
                // HMODULE 在 windows-rs 中是 newtype 包装，用 as usize 取原始值再转指针
                break Ok(Some(entry.hModule.0));
            }
            if let Err(error) = Module32NextW(snapshot, &mut entry) {
                // An incomplete snapshot never proves the DLL is absent.
                if error.code() == HRESULT::from_win32(ERROR_NO_MORE_FILES.0) {
                    break Ok(None);
                }
                break Err(anyhow::anyhow!(
                    "module enumeration for PID {pid} failed: {error}"
                ));
            }
        };

        let _ = CloseHandle(snapshot);
        result
    }
}

/// 获取本进程中某模块某函数的地址（kernel32.dll 在所有进程中加载在相同地址，可直接复用）
fn get_proc_addr(module: &str, func: &str) -> anyhow::Result<usize> {
    let module_w: Vec<u16> = std::ffi::OsStr::new(module)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let func_cstr =
        std::ffi::CString::new(func).map_err(|e| anyhow::anyhow!("CString new failed: {}", e))?;

    unsafe {
        let hmodule = GetModuleHandleW(PCWSTR(module_w.as_ptr()))
            .map_err(|e| anyhow::anyhow!("GetModuleHandleW({}) failed: {}", module, e))?;

        let addr = GetProcAddress(hmodule, PCSTR(func_cstr.as_ptr() as *const u8))
            .ok_or_else(|| anyhow::anyhow!("GetProcAddress({}!{}) returned NULL", module, func))?;

        Ok(addr as usize)
    }
}

// WriteProcessMemory 来自 windows::Win32::System::Diagnostics::Debug
// 返回 BOOL（FFI-safe），不是 windows::core::Result
extern "system" {
    fn WriteProcessMemory(
        hprocess: HANDLE,
        lpbaseaddress: *const c_void,
        lpbuffer: *const c_void,
        nsize: usize,
        lpnumberofbyteswritten: Option<&mut usize>,
    ) -> BOOL;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_parked_state_does_not_acknowledge_a_pending_stop() {
        assert!(!stop_acknowledged(WAIT_OBJECT_0, true));
        assert!(!stop_acknowledged(
            windows::Win32::Foundation::WAIT_FAILED,
            true
        ));
        assert!(!stop_acknowledged(WAIT_TIMEOUT, false));
        assert!(stop_acknowledged(WAIT_TIMEOUT, true));
    }

    #[test]
    fn eject_does_not_require_the_dll_to_remain_on_disk() {
        assert!(!dll_file_is_required(true));
        assert!(dll_file_is_required(false));
    }

    #[test]
    fn legacy_hook_without_shutdown_event_requires_explorer_restart() {
        assert_eq!(
            eject_strategy(false),
            EjectStrategy::RequiresExplorerRestart
        );
        assert_eq!(eject_strategy(true), EjectStrategy::CooperativeShutdown);
    }

    #[test]
    fn remote_threads_have_a_hard_wait_limit() {
        assert!(REMOTE_THREAD_TIMEOUT >= Duration::from_millis(100));
        assert!(REMOTE_THREAD_TIMEOUT <= Duration::from_secs(5));
    }

    #[test]
    fn unload_verification_requires_module_to_disappear() {
        assert!(verify_unloaded_sequence(&[true, true, false]));
        assert!(!verify_unloaded_sequence(&[true, true, true]));
        assert!(verify_unloaded_sequence(&[false]));
    }
}
