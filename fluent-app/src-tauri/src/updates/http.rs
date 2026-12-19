//! Small synchronous WinHTTP transport. Called only from blocking workers.
//! No default credentials, cookies, HTTPS downgrades or transparent redirects.
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR},
    Win32::Networking::WinHttp::*,
};

struct Handle(*mut c_void);
impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, String> {
        if raw.is_null() {
            Err(network_error(windows::core::Error::from_win32()))
        } else {
            Ok(Self(raw))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn network_error(error: windows::core::Error) -> String {
    format!(
        "无法连接 GitHub 更新服务（{}）。请检查网络后重试。",
        error.code()
    )
}

fn release_target(location: &str) -> Result<(&str, &str), String> {
    let Some((host, path)) = location
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
    else {
        return Err("更新地址无效，已停止下载。".into());
    };
    if !matches!(
        host,
        "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
    ) || path.is_empty()
        || !path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'#'))
    {
        return Err("下载地址不属于 GitHub 发布服务，已停止下载。".into());
    }
    Ok((host, path))
}

pub(super) fn get(
    host: &'static str,
    path: &str,
    is_asset: bool,
    limit: u64,
    mut consume: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<u64, String> {
    let deadline = Instant::now() + Duration::from_secs(if is_asset { 600 } else { 25 });
    let mut target = (host.to_owned(), path.to_owned());
    // Each handle outlives every child and every buffer remains live through
    // its synchronous call. Null async context makes no callbacks after return.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("FluentCopy-Desktop-Updater"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(
            session.0,
            5000,
            6000,
            8000,
            if is_asset { 20000 } else { 9000 },
        )
        .map_err(network_error)?;
        for hop in 0..=2 {
            let host = super::super::wide(&target.0);
            let path = super::super::wide(&target.1);
            let connection = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), 443, 0))?;
            let request = Handle::new(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
            ))?;
            let disabled = WINHTTP_DISABLE_REDIRECTS
                | WINHTTP_DISABLE_COOKIES
                | WINHTTP_DISABLE_AUTHENTICATION;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_DISABLE_FEATURE,
                Some(&disabled.to_ne_bytes()),
            )
            .map_err(network_error)?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(network_error)?;
            WinHttpReceiveResponse(request.0, ptr::null_mut()).map_err(network_error)?;
            let mut status = 0u32;
            let mut size = 4;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(ptr::addr_of_mut!(status).cast()),
                &mut size,
                ptr::null_mut(),
            )
            .map_err(network_error)?;
            match status {
                200 => (),
                301 | 302 | 303 | 307 | 308 if is_asset && hop < 2 => {
                    let mut location = vec![0u16; 8192];
                    let mut size = (location.len() * 2) as u32;
                    WinHttpQueryHeaders(
                        request.0,
                        WINHTTP_QUERY_LOCATION,
                        PCWSTR::null(),
                        Some(location.as_mut_ptr().cast()),
                        &mut size,
                        ptr::null_mut(),
                    )
                    .map_err(network_error)?;
                    let location = String::from_utf16(&location[..size as usize / 2])
                        .map_err(|_| "无法识别更新地址")?;
                    let (server, path) = release_target(&location)?;
                    target = (server.to_owned(), format!("/{path}"));
                    continue;
                }
                403 | 429 => return Err("GitHub 暂时限制了访问，请稍后再试。".into()),
                _ => return Err(format!("GitHub 更新服务返回 HTTP {status}，未应用更新。")),
            }
            let mut received = 0u64;
            let mut buffer = vec![0u8; 65536];
            loop {
                if Instant::now() > deadline {
                    return Err("更新请求超时，请稍后重试。".into());
                }
                let mut read = 0;
                WinHttpReadData(
                    request.0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut read,
                )
                .map_err(network_error)?;
                if read == 0 {
                    return Ok(received);
                }
                received += read as u64;
                if received > limit {
                    return Err("更新数据超出预期大小，下载已停止。".into());
                }
                consume(&buffer[..read as usize])?;
            }
        }
    }
    Err("更新重定向次数过多。".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_asset_queries_are_preserved_only_on_pinned_https_hosts() {
        assert_eq!(
            release_target("https://release-assets.githubusercontent.com/a?sig=%2B")
                .unwrap()
                .1,
            "a?sig=%2B"
        );
        for url in [
            "http://objects.githubusercontent.com/a",
            "https://objects.githubusercontent.com.fake/a",
            "https://objects.githubusercontent.com@evil.test/a",
            "https://objects.githubusercontent.com/a\r\nbad",
            "https://objects.githubusercontent.com/",
        ] {
            assert!(release_target(url).is_err());
        }
    }
}
