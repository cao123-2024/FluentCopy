//! Windows 登录启动项管理。

#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS,
    REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_BINARY,
};

use crate::error::{Error, Result};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVAL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const VALUE_NAME: &str = "FluentCopy";

/// Read Windows' separate per-user startup decision without changing it.
/// Missing or unfamiliar records aren't evidence that Windows disabled startup.
pub fn windows_startup_is_disabled() -> bool {
    let key = wide(STARTUP_APPROVAL_KEY);
    let name = wide(VALUE_NAME);
    let mut data = [0u8; 12];
    let mut size = data.len() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    status.is_ok() && size as usize == data.len() && startup_approval_is_disabled(&data)
}

fn startup_approval_is_disabled(data: &[u8; 12]) -> bool {
    let state = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    matches!(state, 3 | 7)
}

/// Initialize a missing entry without moving a previously selected startup
/// target when a user opens another installation or an unpacked portable copy.
pub fn register_autostart_if_missing(executable: &Path, start_minimized: bool) -> Result<()> {
    if windows_startup_is_disabled() {
        return Ok(());
    }
    let key = RunKey::open(KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    if key.read()?.is_none() {
        let entry = StartupValue::for_executable(executable, start_minimized);
        key.write(Some(&entry))?;
    }
    Ok(())
}

/// Updates the Run entry, returning the state needed to roll it back if saving
/// the application settings subsequently fails.
pub fn apply_autostart_change(
    enabled: bool,
    executable: &Path,
    start_minimized: bool,
) -> Result<StartupRollback> {
    let key = RunKey::open(KEY_SET_VALUE | KEY_QUERY_VALUE)?;
    let previous = key.read()?;
    let applied = enabled.then(|| StartupValue::for_executable(executable, start_minimized));
    if previous != applied {
        key.write(applied.as_ref())?;
    }
    Ok(StartupRollback {
        key,
        previous,
        applied,
    })
}

pub struct StartupRollback {
    key: RunKey,
    previous: Option<StartupValue>,
    applied: Option<StartupValue>,
}

impl StartupRollback {
    pub fn restore(self) -> Result<()> {
        if self.previous == self.applied {
            return Ok(());
        }
        let current = self.key.read()?;
        if current == self.previous {
            return Ok(());
        }
        if current != self.applied {
            return Err(Error::Config(
                "Windows startup entry was changed by another application".to_string(),
            ));
        }
        self.key.write(self.previous.as_ref())
    }
}

#[derive(PartialEq, Eq)]
struct StartupValue {
    kind: REG_VALUE_TYPE,
    bytes: Vec<u8>,
}

impl StartupValue {
    fn for_executable(executable: &Path, start_minimized: bool) -> Self {
        let command = startup_command(executable, start_minimized);
        Self {
            kind: REG_SZ,
            bytes: wide(&command)
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }
}

struct RunKey(HKEY);

impl RunKey {
    fn open(access: REG_SAM_FLAGS) -> Result<Self> {
        let key_path = wide(RUN_KEY);
        let mut key = HKEY::default();
        let result = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key_path.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut key,
                None,
            )
        };
        result.ok().map_err(|error| {
            Error::Config(format!("open Windows startup registry key failed: {error}"))
        })?;
        Ok(Self(key))
    }

    fn read(&self) -> Result<Option<StartupValue>> {
        let value_name = wide(VALUE_NAME);
        let mut bytes = vec![0; 512];
        for _ in 0..3 {
            let mut kind = REG_VALUE_TYPE::default();
            let mut length = bytes.len() as u32;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    PCWSTR(value_name.as_ptr()),
                    None,
                    Some(&mut kind),
                    Some(bytes.as_mut_ptr()),
                    Some(&mut length),
                )
            };
            if status.is_ok() {
                bytes.truncate(length as usize);
                return Ok(Some(StartupValue { kind, bytes }));
            }
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status != ERROR_MORE_DATA || length as usize <= bytes.len() {
                return Err(Error::Config(format!(
                    "read Windows startup entry failed: {}",
                    status.0
                )));
            }
            let required = length as usize;
            bytes
                .try_reserve_exact(required - bytes.len())
                .map_err(|error| {
                    Error::Config(format!("read Windows startup entry failed: {error}"))
                })?;
            bytes.resize(required, 0);
        }
        Err(Error::Config(
            "Windows startup entry kept changing while reading".to_string(),
        ))
    }

    fn write(&self, entry: Option<&StartupValue>) -> Result<()> {
        let value_name = wide(VALUE_NAME);
        let name = PCWSTR(value_name.as_ptr());
        let status = unsafe {
            match entry {
                Some(entry) => RegSetValueExW(self.0, name, 0, entry.kind, Some(&entry.bytes)),
                None => RegDeleteValueW(self.0, name),
            }
        };
        if status.is_ok() || (entry.is_none() && status == ERROR_FILE_NOT_FOUND) {
            return Ok(());
        }
        Err(Error::Config(format!(
            "update Windows startup entry failed: {}",
            status.0
        )))
    }
}

impl Drop for RunKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn startup_command(executable: &Path, start_minimized: bool) -> String {
    let executable = format!("\"{}\"", executable.display());
    if start_minimized {
        format!("{executable} --background")
    } else {
        executable
    }
}

fn wide(value: &str) -> Vec<u16> {
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_approval_recognizes_known_disabled_states_only() {
        let mut approval = [0; 12];
        for state in [0, 2, 6, 9] {
            approval[0] = state;
            assert!(!startup_approval_is_disabled(&approval));
        }
        for state in [3, 7] {
            approval[0] = state;
            approval[4..].fill(22);
            assert!(startup_approval_is_disabled(&approval));
        }
        approval[1] = 1;
        assert!(!startup_approval_is_disabled(&approval));
    }

    #[test]
    fn startup_command_is_quoted_and_backgrounded() {
        let executable = Path::new(r"C:\Program Files\FluentCopy\FluentCopy.exe");
        assert_eq!(
            startup_command(executable, true),
            r#""C:\Program Files\FluentCopy\FluentCopy.exe" --background"#
        );
        assert_eq!(
            startup_command(executable, false),
            r#""C:\Program Files\FluentCopy\FluentCopy.exe""#
        );
    }
}
