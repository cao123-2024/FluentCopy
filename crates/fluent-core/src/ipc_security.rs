//! Security for the same-logon Explorer/host boundary, including elevated hosts.
//! Session names alone do not grant a medium-integrity Explorer access to objects
//! created by a high-integrity host. Never solve this with a NULL or Everyone ACL.

use anyhow::{Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenLogonSid, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Read/write pipe data and attributes, synchronize; excludes CREATE_PIPE_INSTANCE.
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_019b;
pub const EVENT_CLIENT_ACCESS: u32 = 0x0010_0002;
pub const MUTEX_CLIENT_ACCESS: u32 = 0x0010_0001;

pub struct LogonIpcSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
}

impl LogonIpcSecurity {
    pub fn new(client_access: u32) -> Result<Self> {
        let sid = current_logon_sid()?;
        Self::from_sddl(&descriptor_sddl(&sid, client_access))
    }

    pub fn pipe() -> Result<Self> {
        // The unelevated server has the same token as Explorer and must be able
        // to create its worker instances. Elevated servers obtain that right
        // through BA only; medium clients cannot impersonate an elevated server.
        let access = if process_elevated()? {
            PIPE_CLIENT_ACCESS
        } else {
            PIPE_CLIENT_ACCESS | 0x4
        };
        Self::new(access)
    }

    fn from_sddl(sddl: &str) -> Result<Self> {
        let wide = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                1,
                &mut descriptor,
                None,
            )
        }
        .context("create same-logon IPC security descriptor")?;
        Ok(Self { descriptor })
    }

    /// Keep `self` alive through the Create* call. Handles never inherit.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for LogonIpcSecurity {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(HLOCAL(self.descriptor.0));
        }
    }
}

fn descriptor_sddl(logon_sid: &str, client_access: u32) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{client_access:08x};;;{logon_sid})S:(ML;;NW;;;ME)")
}

fn process_token() -> Result<HANDLE> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("open current token for IPC security")?;
    Ok(token)
}

fn process_elevated() -> Result<bool> {
    let token = process_token()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result.context("read token elevation for pipe ACL")?;
    Ok(elevation.TokenIsElevated != 0)
}

fn current_logon_sid() -> Result<String> {
    let token = process_token()?;
    let result = (|| -> Result<String> {
        let mut size = 0;
        unsafe {
            let _ = GetTokenInformation(token, TokenLogonSid, None, 0, &mut size);
        }
        anyhow::ensure!(size > 0, "logon SID token information is unavailable");
        // TOKEN_GROUPS contains a pointer; a byte buffer is not sufficiently aligned.
        let mut storage = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        unsafe {
            GetTokenInformation(
                token,
                TokenLogonSid,
                Some(storage.as_mut_ptr().cast()),
                size,
                &mut size,
            )
        }
        .context("read current logon SID")?;
        let groups = unsafe { &*storage.as_ptr().cast::<TOKEN_GROUPS>() };
        anyhow::ensure!(groups.GroupCount == 1, "expected exactly one logon SID");
        let mut text = PWSTR::null();
        unsafe { ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text) }
            .context("format current logon SID")?;
        let result = unsafe { text.to_string() }.context("decode logon SID");
        unsafe {
            let _ = LocalFree(HLOCAL(text.0.cast()));
        }
        result
    })();
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{
        CreateEventW, OpenEventW, SetEvent, WaitForSingleObject,
    };

    #[test]
    fn logon_event_allows_real_client_signal_and_wait() {
        let security = LogonIpcSecurity::new(EVENT_CLIENT_ACCESS).unwrap();
        let attributes = security.attributes();
        let name = format!("Local\\FluentCopySecurityTest-{}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        unsafe {
            let server =
                CreateEventW(Some(&attributes), true, false, PCWSTR(name.as_ptr())).unwrap();
            let client = OpenEventW(
                windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(
                    EVENT_CLIENT_ACCESS,
                ),
                false,
                PCWSTR(name.as_ptr()),
            )
            .unwrap();
            SetEvent(client).unwrap();
            assert_eq!(WaitForSingleObject(server, 0), WAIT_OBJECT_0);
            CloseHandle(client).unwrap();
            CloseHandle(server).unwrap();
        }
    }

    #[test]
    fn elevated_pipe_acl_does_not_grant_client_instance_creation() {
        assert_eq!(PIPE_CLIENT_ACCESS & 4, 0);
        let sid = current_logon_sid().unwrap();
        assert!(sid.starts_with("S-1-5-5-"));
        let sddl = descriptor_sddl(&sid, PIPE_CLIENT_ACCESS);
        assert!(!sddl.contains(";;;WD)"));
        assert!(sddl.ends_with("S:(ML;;NW;;;ME)"));
        LogonIpcSecurity::new(PIPE_CLIENT_ACCESS).unwrap();
    }

    #[test]
    fn real_pipe_client_can_open_with_only_explicit_data_rights() {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
        };
        use windows::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        let security = LogonIpcSecurity::pipe().unwrap();
        let attributes = security.attributes();
        let name = format!(r"\\.\pipe\FluentCopyAclTest-{}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        unsafe {
            let server = CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(3),
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                1024,
                1024,
                0,
                Some(&attributes),
            );
            assert_ne!(server, INVALID_HANDLE_VALUE);
            let client = CreateFileW(
                PCWSTR(name.as_ptr()),
                PIPE_CLIENT_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            );
            CloseHandle(server).unwrap();
            CloseHandle(client.expect("explicit client rights must open the host pipe")).unwrap();
        }
    }
}
