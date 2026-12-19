//! One unnamed, non-inheritable Job Object per tracked transfer. A console
//! launcher exiting (or being cancelled) is not proof its workers have exited.
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::IO_COUNTERS;

// The workspace enables Threading but not Win32_System_JobObjects. Keep the
// kernel32 ABI private here; all handles below are owned by this transfer.
const BASIC_ACCOUNTING: i32 = 1;
const EXTENDED_LIMITS: i32 = 9;
const KILL_ON_CLOSE: u32 = 0x2000;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    time_limits: [i64; 2],
    flags: u32,
    working_set: [usize; 2],
    active_limit: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: IO_COUNTERS,
    memory_limits_and_peaks: [usize; 4],
}

#[repr(C)]
#[derive(Default)]
struct Accounting {
    times: [i64; 4],
    page_faults: u32,
    total: u32,
    active: u32,
    terminated: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
    fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
    fn TerminateJobObject(job: RawHandle, exit_code: u32) -> i32;
    fn SetInformationJobObject(job: RawHandle, class: i32, info: *const c_void, size: u32) -> i32;
    fn QueryInformationJobObject(
        job: RawHandle,
        class: i32,
        info: *mut c_void,
        size: u32,
        returned: *mut u32,
    ) -> i32;
}

pub(super) struct ProcessGroup(OwnedHandle);

impl ProcessGroup {
    pub(super) fn new() -> io::Result<Self> {
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut limits = ExtendedLimits::default();
        limits.basic.flags = KILL_ON_CLOSE;
        if unsafe {
            SetInformationJobObject(
                raw,
                EXTENDED_LIMITS,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    pub(super) fn attach(&self, suspended: HANDLE) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), suspended.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn terminate(&self) {
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            log::debug!("TerminateJobObject: {}", io::Error::last_os_error());
        }
    }

    pub(super) fn wait_empty(
        &self,
        budget: Duration,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<(), String> {
        let start = Instant::now();
        loop {
            let mut counts = Accounting::default();
            if unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    BASIC_ACCOUNTING,
                    std::ptr::from_mut(&mut counts).cast(),
                    std::mem::size_of_val(&counts) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(format!(
                    "无法核对 FastCopy 子进程：{}",
                    io::Error::last_os_error()
                ));
            }
            let left = budget.saturating_sub(start.elapsed());
            let Some(delay) = drain_delay(counts.active, left, cancelled)? else {
                return Ok(());
            };
            std::thread::sleep(delay);
        }
    }
}

fn drain_delay(
    active: u32,
    left: Duration,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<Option<Duration>, String> {
    if active == 0 {
        return Ok(None);
    }
    if left.is_zero() || cancelled.is_some_and(|check| check()) {
        return Err(format!("FastCopy 仍有 {active} 个进程未退出"));
    }
    Ok(Some(left.min(Duration::from_millis(25))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_exit_is_insufficient_while_a_worker_is_active() {
        let left = Duration::from_millis(8);
        assert_eq!(drain_delay(1, left, None).unwrap(), Some(left));
        assert!(drain_delay(1, Duration::ZERO, None).is_err());
        assert!(drain_delay(2, left, Some(&|| true)).is_err());
        assert_eq!(drain_delay(0, Duration::ZERO, None).unwrap(), None);
    }

    #[test]
    fn job_struct_layout_matches_the_windows_abi() {
        assert_eq!(std::mem::size_of::<Accounting>(), 48);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<ExtendedLimits>(), 144);
    }
}
