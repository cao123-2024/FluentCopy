//! Windows 磁盘容量快照。

#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE,
    PDH_FMT_DOUBLE,
};

use crate::error::{Error, Result};

const DRIVE_REMOVABLE_VALUE: u32 = 2;
const DRIVE_FIXED_VALUE: u32 = 3;
const PDH_SUCCESS: u32 = 0;

static DISK_ACTIVITY: OnceLock<Mutex<Option<DiskActivitySampler>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiskUsage {
    pub root: String,
    pub label: String,
    pub file_system: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub used_percent: f32,
}

pub fn disk_usage() -> Vec<DiskUsage> {
    let required = unsafe { GetLogicalDriveStringsW(None) } as usize;
    if required == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; required + 1];
    let written = unsafe { GetLogicalDriveStringsW(Some(&mut buffer)) } as usize;
    if written == 0 || written > buffer.len() {
        return Vec::new();
    }

    let mut disks = Vec::new();
    let mut start = 0usize;
    while start < written {
        let Some(relative_end) = buffer[start..written].iter().position(|value| *value == 0) else {
            break;
        };
        let end = start + relative_end;
        if end == start {
            break;
        }
        let mut root_wide = buffer[start..end].to_vec();
        root_wide.push(0);
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
        if drive_type == DRIVE_FIXED_VALUE || drive_type == DRIVE_REMOVABLE_VALUE {
            if let Some(usage) = read_disk_usage(&root_wide) {
                disks.push(usage);
            }
        }
        start = end + 1;
    }
    disks.sort_by(|left, right| left.root.cmp(&right.root));
    disks
}

/// Aggregate physical-disk active time, comparable to Task Manager's disk activity.
/// A successful first sample primes the rate counter and returns `None`.
/// Later calls return 0–100 or report an unavailable counter.
pub fn disk_activity_percent() -> Result<Option<f32>> {
    let sampler = DISK_ACTIVITY.get_or_init(|| Mutex::new(DiskActivitySampler::new()));
    let mut sampler = sampler
        .lock()
        .map_err(|_| Error::Windows("disk activity sampler is unavailable".to_string()))?;
    sampler
        .as_mut()
        .ok_or_else(|| {
            Error::Windows("physical disk performance counter is unavailable".to_string())
        })?
        .sample()
}

struct DiskActivitySampler {
    query: isize,
    counter: isize,
    primed: bool,
}

impl DiskActivitySampler {
    fn new() -> Option<Self> {
        let mut query = 0isize;
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != PDH_SUCCESS {
            return None;
        }
        let counter_path = "\\PhysicalDisk(_Total)\\% Disk Time"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut counter = 0isize;
        if unsafe { PdhAddEnglishCounterW(query, PCWSTR(counter_path.as_ptr()), 0, &mut counter) }
            != PDH_SUCCESS
        {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return None;
        }
        Some(Self {
            query,
            counter,
            primed: false,
        })
    }

    fn sample(&mut self) -> Result<Option<f32>> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != PDH_SUCCESS {
            return Err(Error::Windows(format!(
                "failed to sample disk activity: {status}"
            )));
        }
        if !self.primed {
            self.primed = true;
            return Ok(None);
        }
        let mut value = PDH_FMT_COUNTERVALUE::default();
        if unsafe { PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, None, &mut value) }
            != PDH_SUCCESS
            || !matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
        {
            return Err(Error::Windows(
                "disk activity counter did not return data".to_string(),
            ));
        }
        normalize_activity_percent(unsafe { value.Anonymous.doubleValue })
            .map(Some)
            .ok_or_else(|| {
                Error::Windows("disk activity counter returned a non-finite value".to_string())
            })
    }
}

impl Drop for DiskActivitySampler {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// Space currently available to this user at the selected directory.
pub(crate) fn available_bytes_for_directory(path: &Path) -> std::io::Result<u64> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }
        .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xffff))?;
    Ok(available)
}

fn read_disk_usage(root_wide: &[u16]) -> Option<DiskUsage> {
    let mut total_bytes = 0u64;
    let mut free_bytes = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(root_wide.as_ptr()),
            None,
            Some(&mut total_bytes),
            Some(&mut free_bytes),
        )
    }
    .ok()?;
    let mut label = vec![0u16; 261];
    let mut file_system = vec![0u16; 64];
    let _ = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_wide.as_ptr()),
            Some(&mut label),
            None,
            None,
            None,
            Some(&mut file_system),
        )
    };
    let root = wide_text(root_wide);
    let label = wide_text(&label);
    let file_system = wide_text(&file_system);
    let used_bytes = total_bytes.saturating_sub(free_bytes);
    Some(DiskUsage {
        root,
        label,
        file_system,
        total_bytes,
        used_bytes,
        free_bytes,
        used_percent: used_percent(total_bytes, free_bytes),
    })
}

fn wide_text(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|item| *item == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

fn used_percent(total_bytes: u64, free_bytes: u64) -> f32 {
    if total_bytes == 0 {
        return 0.0;
    }
    let used = total_bytes.saturating_sub(free_bytes);
    ((used as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
}

fn normalize_activity_percent(value: f64) -> Option<f32> {
    value.is_finite().then(|| value.clamp(0.0, 100.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_percent_is_stable_for_empty_and_normal_volumes() {
        assert_eq!(used_percent(0, 0), 0.0);
        assert_eq!(used_percent(100, 25), 75.0);
        assert_eq!(used_percent(100, 120), 0.0);
    }

    #[test]
    fn snapshot_reports_valid_local_volume_capacity() {
        let disks = disk_usage();
        assert!(!disks.is_empty());
        assert!(disks.iter().all(|disk| {
            !disk.root.is_empty()
                && disk.total_bytes > 0
                && disk.used_bytes <= disk.total_bytes
                && disk.free_bytes <= disk.total_bytes
                && (0.0..=100.0).contains(&disk.used_percent)
        }));
    }

    #[test]
    fn activity_percentage_is_finite_and_bounded() {
        assert_eq!(normalize_activity_percent(-4.0), Some(0.0));
        assert_eq!(normalize_activity_percent(48.5), Some(48.5));
        assert_eq!(normalize_activity_percent(170.0), Some(100.0));
        assert_eq!(normalize_activity_percent(f64::NAN), None);
    }

    #[test]
    #[ignore = "samples the live Windows PhysicalDisk performance counter"]
    fn live_activity_sampler_reports_a_bounded_value() {
        let _ = disk_activity_percent();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let value = disk_activity_percent()
            .expect("physical disk activity counter unavailable")
            .expect("the disk activity counter should be primed");
        assert!((0.0..=100.0).contains(&value));
    }
}
