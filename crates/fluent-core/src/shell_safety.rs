//! Guards for identity-sensitive Shell history and Recycle Bin restores.
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{IShellItem, SIGDN_FILESYSPATH, TSF_OVERWRITE_EXIST};

fn filesystem_path(item: Option<&IShellItem>) -> windows::core::Result<PathBuf> {
    let item = item.ok_or_else(|| {
        windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_INVALID_PARAMETER.0))
    })?;
    let value = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }?;
    let path = PathBuf::from(OsString::from_wide(unsafe { value.as_wide() }));
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    Ok(path)
}

pub(crate) fn callback_destination(
    source: Option<&IShellItem>,
    destination: Option<&IShellItem>,
    new_name: &PCWSTR,
) -> windows::core::Result<PathBuf> {
    let folder = filesystem_path(destination)?;
    // Shell uses both NULL and an empty string to mean "keep the source name"
    // for recursively enumerated children.
    let name = if new_name.is_null() || unsafe { new_name.as_wide() }.is_empty() {
        filesystem_path(source)?
            .file_name()
            .map(|name| name.to_os_string())
            .ok_or_else(|| {
                windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_INVALID_PARAMETER.0))
            })?
    } else {
        OsString::from_wide(unsafe { new_name.as_wide() })
    };
    let name = std::path::Path::new(&name);
    if name.file_name() != Some(name.as_os_str()) {
        return Err(windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_INVALID_PARAMETER.0,
        )));
    }
    Ok(folder.join(name))
}

/// A failed PreMoveItem/PreCopyItem callback cancels the batch before writing.
/// Keep FOF_RENAMEONCOLLISION as a no-clobber fallback for races *after* this
/// callback; completion verification reports any such renamed result.
pub(crate) fn guard_history_destination(
    flags: u32,
    source: Option<&IShellItem>,
    destination: Option<&IShellItem>,
    new_name: &PCWSTR,
) -> windows::core::Result<()> {
    if flags & TSF_OVERWRITE_EXIST.0 as u32 != 0 {
        return Err(windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_ALREADY_EXISTS.0,
        )));
    }
    let target = callback_destination(source, destination, new_name)?;
    // exists() follows links and hides access errors. Occupied links and
    // unreadable targets must not be treated as free restore destinations.
    match std::fs::symlink_metadata(target) {
        Ok(_) => Err(windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_ALREADY_EXISTS.0,
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(windows::core::Error::from_hresult(HRESULT::from_win32(
            error.raw_os_error().unwrap_or(5) as u32,
        ))),
    }
}
