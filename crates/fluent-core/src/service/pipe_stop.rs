//! A persistent per-service stop event closes the gap between checking
//! 'running' and issuing ConnectNamedPipe. Waking a snapshot of pipe names
//! could miss late workers and could connect to a replacement service.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE};

#[derive(Clone)]
pub(super) struct PipeStop(Arc<OwnedHandle>);

impl PipeStop {
    pub(super) fn create() -> Result<Self> {
        // Manual reset, initially unsignalled. Each service gets a private
        // unnamed event, never reset or shared with a future instance.
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .context("create local service shutdown event")?;
        // SAFETY: CreateEvent returned a new owned handle on success.
        Ok(Self(Arc::new(unsafe {
            OwnedHandle::from_raw_handle(handle.0)
        })))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    pub(super) fn signal(&self) {
        if let Err(error) = unsafe { SetEvent(self.handle()) } {
            log::error!("failed to signal local service shutdown: {error}");
        }
    }

    pub(super) fn connected(&self, connect_event: HANDLE) -> bool {
        // The first signalled index wins if both events are set. On shutdown
        // or wait failure the caller cancels and drains OVERLAPPED before drop.
        let events = [self.handle(), connect_event];
        let result = unsafe { WaitForMultipleObjects(&events, false, INFINITE) };
        result.0 == WAIT_OBJECT_0.0 + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_is_sticky_for_late_accepts_and_wins_a_simultaneous_connection() {
        let stop = PipeStop::create().unwrap();
        let late = stop.clone();
        stop.signal();
        drop(stop);
        let connect = PipeStop::create().unwrap();
        assert!(!late.connected(connect.handle()));
        connect.signal();
        assert!(!late.connected(connect.handle()));
        let restarted = PipeStop::create().unwrap();
        assert!(restarted.connected(connect.handle()));
    }
}
