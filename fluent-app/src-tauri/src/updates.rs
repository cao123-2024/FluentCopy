//! Windows setup updates use the official release record as the trust root.
//! The renderer cannot supply a URL, path, command line or checksum.
mod http;
mod policy;
use policy::{Countdown, Mode, Policy};

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::Ordering, Mutex},
    time::{Duration, Instant},
};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{ipc::Channel, AppHandle, Manager, WebviewWindow};
use tauri_plugin_shell::ShellExt;
use windows::{
    core::{w, PCWSTR},
    Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ},
};

use super::{run_blocking_command, AppState};

const REPO: &str = "cao123-2024/FluentCopy";
const MAX_SETUP: u64 = 300 * 1024 * 1024;
const RECHECK: &str = "更新信息已变化，请重新检查。";
const VERIFY_FAILED: &str = "安装包大小或 SHA-256 校验失败，未启动安装。请重新检查并下载。";
const PORTABLE: &str = "当前程序与本机安装目录不一致，请从正式发布页获取更新。";

#[derive(Default)]
pub(super) struct Updater {
    offer: Mutex<Option<Offer>>,
    // Cancellation and revocation never queue behind a network request.
    countdown: Mutex<Option<Countdown>>,
}

#[derive(Serialize)]
pub(super) struct CheckResult {
    current: &'static str,
    installed: bool,
    elevated: bool,
    policy: Option<Policy>,
    policy_error: Option<String>,
    release: Option<UpdateInfo>,
}

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(super) enum InstallAction {
    Arm,
    Cancel,
    Automatic,
    Manual,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}
#[derive(Clone, Serialize)]
pub(super) struct UpdateInfo {
    version: String,
    installed: bool,
    size: u64,
    staged: bool,
}
#[derive(Clone, Serialize)]
pub(super) struct Progress {
    bytes: u64,
    total: u64,
}
struct Offer {
    info: UpdateInfo,
    sha256: String,
    path: String,
    checked: Instant,
}

fn select_offer(release: Release, current: &str, installed: bool) -> Result<Option<Offer>, String> {
    let version = release
        .tag_name
        .strip_prefix('v')
        .ok_or("无法识别正式版标签。")?;
    let parsed = Version::parse(version).map_err(|_| "无法识别正式版号。")?;
    if release.draft || release.prerelease || !parsed.pre.is_empty() || !parsed.build.is_empty() {
        return Err("发布记录不属于正式版，已跳过。".into());
    }
    if parsed <= Version::parse(current).map_err(|_| "无法识别本机版本。")? {
        return Ok(None);
    }
    let name = format!("FluentCopy-{version}-setup-x64.exe");
    let path = format!("/{REPO}/releases/download/v{version}/{name}");
    let mut matches = release.assets.into_iter().filter(|a| a.name == name);
    let asset = matches
        .next()
        .ok_or("新版本尚未提供 Windows x64 安装包。")?;
    if matches.next().is_some()
        || asset.state != "uploaded"
        || !(1..=MAX_SETUP).contains(&asset.size)
        || asset.browser_download_url != format!("https://github.com{path}")
    {
        return Err("发布文件信息不完整或下载地址异常，已停止更新。".into());
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("发布记录没有有效的 SHA-256 校验值，已停止更新。")?;
    Ok(Some(Offer {
        info: UpdateInfo {
            version: version.into(),
            installed,
            size: asset.size,
            staged: false,
        },
        sha256: sha256.to_ascii_lowercase(),
        path,
        checked: Instant::now(),
    }))
}

fn registration(key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut value = vec![0u16; 32768];
    let mut size = (value.len() * 2) as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    if size < 4 || size as usize > value.len() * 2 || size % 2 != 0 {
        return None;
    }
    let text = String::from_utf16(&value[..size as usize / 2 - 1]).ok()?;
    (!text.contains('\0')).then_some(text)
}

fn installed_here() -> bool {
    // Require agreement between NSIS's destination, uninstall record and the
    // running image. A leftover product key alone must not authorize setup.
    let Some(directory) = registration(w!("Software\\fluentcopy\\FluentCopy"), PCWSTR::null())
    else {
        return false;
    };
    let root = Path::new(&directory);
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\FluentCopy");
    if !root.is_absolute()
        || registration(key, w!("DisplayVersion")).as_deref() != Some(env!("CARGO_PKG_VERSION"))
        || !registration(key, w!("InstallLocation"))
            .is_some_and(|v| Path::new(v.trim_matches('"')) == root)
        || !registration(key, w!("MainBinaryName"))
            .is_some_and(|v| v.eq_ignore_ascii_case("FluentCopy.exe"))
        || !root
            .join("uninstall.exe")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
    {
        return false;
    }
    let Ok(current) = std::env::current_exe().and_then(fs::canonicalize) else {
        return false;
    };
    root.join("FluentCopy.exe")
        .canonicalize()
        .is_ok_and(|target| target == current)
}

fn setup_path(app: &AppHandle, offer: &Offer) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|_| "无法获取本地数据目录。")?
        .join("official-updates");
    fs::create_dir_all(&dir).map_err(|_| "无法创建更新缓存，请检查磁盘空间和权限。")?;
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0) {
        return Err("更新缓存目录异常，请检查本地数据目录。".into());
    }
    Ok(dir.join(format!(
        "FluentCopy-{}-{}.exe",
        offer.info.version,
        &offer.sha256[..16]
    )))
}

fn verify(path: &Path, offer: &Offer) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ only
        .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)
        .map_err(|_| "无法读取安装包，请重新检查更新。")?;
    let metadata = file.metadata().map_err(|_| VERIFY_FAILED)?;
    if !metadata.is_file()
        || metadata.file_attributes() & 0x400 != 0
        || metadata.len() != offer.info.size
    {
        return Err(VERIFY_FAILED.into());
    }
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    let mut source = &file;
    loop {
        let n = source.read(&mut buffer).map_err(|_| VERIFY_FAILED)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if format!("{:x}", hash.finalize()) != offer.sha256 {
        return Err(VERIFY_FAILED.into());
    }
    Ok(file)
}

fn stage(path: &Path, offer: &Offer, progress: Channel<Progress>) -> Result<(), String> {
    if verify(path, offer).is_ok() {
        return Ok(());
    }
    // A crashed previous download must never be treated as an installer.
    let part = path.with_extension("part");
    if part
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
    {
        let _ = fs::remove_file(&part);
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&part)
        .map_err(|_| "无法创建临时安装包，请检查更新目录和可用空间。")?;
    let result = (|| -> Result<(), String> {
        let mut bytes = 0;
        let total = offer.info.size;
        let mut notified = Instant::now();
        let count = http::get("github.com", &offer.path, true, total, |data| {
            output
                .write_all(data)
                .map_err(|_| "写入更新失败，请检查磁盘空间。")?;
            bytes += data.len() as u64;
            if bytes == total || notified.elapsed() >= Duration::from_millis(150) {
                let _ = progress.send(Progress { bytes, total });
                notified = Instant::now();
            }
            Ok(())
        })?;
        if count != total {
            return Err(VERIFY_FAILED.into());
        }
        output.sync_all().map_err(|_| "无法保存安装包。")?;
        drop(output);
        verify(&part, offer)?;
        fs::rename(&part, path).map_err(|_| "无法保存已校验的更新，请关闭占用安装包的程序。")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

fn from_panel(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "panel" {
        return Err("请从控制面板进行更新。".into());
    }
    Ok(())
}

fn with_offer<T>(
    app: &AppHandle,
    version: &str,
    f: impl FnOnce(&mut Offer, PathBuf) -> Result<T, String>,
) -> Result<T, String> {
    let updater = app.state::<Updater>();
    let mut lock = updater.offer.try_lock().map_err(|_| "更新操作正在进行。")?;
    let offer = lock
        .as_mut()
        .filter(|offer| {
            offer.info.version == version && offer.checked.elapsed() < Duration::from_secs(86400)
        })
        .ok_or(RECHECK)?;
    if !offer.info.installed || !installed_here() {
        return Err(PORTABLE.into());
    }
    let path = setup_path(app, offer)?;
    f(offer, path)
}

fn latest(installed: bool) -> Result<Option<Offer>, String> {
    let mut body = Vec::new();
    http::get(
        "api.github.com",
        &format!("/repos/{REPO}/releases/latest"),
        false,
        1024 * 1024,
        |data| {
            body.extend_from_slice(data);
            Ok(())
        },
    )?;
    let release: Release =
        serde_json::from_slice(&body).map_err(|_| "无法识别 GitHub 返回的发布信息。")?;
    select_offer(release, env!("CARGO_PKG_VERSION"), installed)
}

const ELEVATED: &str = "请以普通用户身份重新打开 FluentCopy 再更新。";
const CANCELLED: &str = "自动安装已取消或任务状态已变化，请稍后手动安装。";

// Local reads and explicit preference writes never contact GitHub.
#[tauri::command]
pub(super) async fn check_for_update(
    window: WebviewWindow,
    app: AppHandle,
    local_only: Option<bool>,
    mode: Option<Mode>,
) -> Result<CheckResult, String> {
    from_panel(&window)?;
    run_blocking_command("检查更新", move || -> Result<_, String> {
        let updater = app.state::<Updater>();
        let installed = installed_here();
        let elevated = super::current_process_is_elevated()?;
        let mut result = CheckResult {
            current: env!("CARGO_PKG_VERSION"),
            installed,
            elevated,
            policy: None,
            policy_error: None,
            release: None,
        };
        if local_only == Some(true) {
            let mut timer = updater.countdown.lock().map_err(|_| CANCELLED)?;
            if let Some(mode) = mode {
                *timer = None;
                if mode == Mode::Automatic {
                    if elevated {
                        return Err(ELEVATED.into());
                    }
                    if !installed {
                        return Err(PORTABLE.into());
                    }
                }
                let attempted = Policy::load(&app).ok().flatten().and_then(|p| p.attempted);
                Policy { mode, attempted }.save(&app)?;
            }
            match Policy::load(&app) {
                Ok(p) => result.policy = p,
                Err(e) => result.policy_error = Some(e),
            }
            return Ok(result);
        }
        let mut lock = updater.offer.try_lock().map_err(|_| "更新操作正在进行。")?;
        *lock = None;
        let mut selected = latest(installed)?;
        if let Some(ref mut offer) = selected {
            if installed && !elevated {
                offer.info.staged = verify(&setup_path(&app, offer)?, offer).is_ok();
            }
        }
        result.release = selected.as_ref().map(|offer| offer.info.clone());
        *lock = selected;
        Ok(result)
    })
    .await
}

#[tauri::command]
pub(super) async fn download_update(
    window: WebviewWindow,
    app: AppHandle,
    version: String,
    progress: Channel<Progress>,
) -> Result<UpdateInfo, String> {
    from_panel(&window)?;
    run_blocking_command("下载更新", move || {
        if super::current_process_is_elevated()? {
            return Err(ELEVATED.into());
        }
        with_offer(&app, &version, |offer, path| {
            stage(&path, offer, progress)?;
            offer.info.staged = true;
            Ok(offer.info.clone())
        })
    })
    .await
}

fn panel_visible(window: &WebviewWindow) -> bool {
    window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
}

fn idle(state: &AppState) -> bool {
    !state.shutdown.is_shutting_down()
        && state.tasks.active_count() == 0
        && state.conflict_decisions.list().is_empty()
}

fn automatic_allowed(state: &AppState) -> bool {
    state.startup_warning.is_none()
        && state.service_start_error.is_none()
        && !state.config_restore_pending_restart.load(Ordering::Acquire)
}

#[tauri::command]
pub(super) async fn install_update(
    window: WebviewWindow,
    app: AppHandle,
    version: String,
    action: InstallAction,
) -> Result<bool, String> {
    from_panel(&window)?;
    if action == InstallAction::Cancel {
        *app.state::<Updater>()
            .countdown
            .lock()
            .map_err(|_| CANCELLED)? = None;
        return Ok(true);
    }
    run_blocking_command("安装更新", move || {
        let updater = app.state::<Updater>();
        let state = app.state::<AppState>();
        with_offer(&app, &version, |offer, path| {
            if !offer.info.staged {
                return Err(RECHECK.into());
            }
            if super::current_process_is_elevated()? {
                return Err(ELEVATED.into());
            }
            let auto = action != InstallAction::Manual;
            if auto && !automatic_allowed(&state) {
                return Err("请先处理启动或配置异常，再手动安装。".into());
            }
            if action == InstallAction::Arm {
                if !idle(&state) || !panel_visible(&window) {
                    return Ok(false);
                }
                let mut timer = updater.countdown.lock().map_err(|_| CANCELLED)?;
                if !Policy::load(&app)?.is_some_and(|p| p.allows(&version)) {
                    return Err(CANCELLED.into());
                }
                *timer = Some(Countdown {
                    version: version.clone(),
                    digest: offer.sha256.clone(),
                    started: Instant::now(),
                    revision: state.tasks.revision(),
                });
                return Ok(true);
            }
            if !idle(&state) {
                return Err("正在退出或处理文件，请稍后再试。".into());
            }

            // Re-fetch the official release. A withdrawn or replaced asset
            // cannot inherit the user's confirmation for an older digest.
            let latest = latest(true)?.ok_or(RECHECK)?;
            if latest.info.version != version
                || latest.sha256 != offer.sha256
                || latest.info.size != offer.info.size
            {
                return Err(RECHECK.into());
            }
            let _verified = verify(&path, offer)?;
            if !installed_here() {
                return Err(PORTABLE.into());
            }
            if !idle(&state) {
                return Err("有新任务或正在退出，已停止安装。".into());
            }
            if auto && !panel_visible(&window) {
                return Err(CANCELLED.into());
            }
            let mut timer = updater.countdown.lock().map_err(|_| CANCELLED)?;
            let permit = timer.take();
            if auto {
                let mut policy = Policy::load(&app)?.ok_or(CANCELLED)?;
                if !policy.allows(&version)
                    || !automatic_allowed(&state)
                    || !permit.is_some_and(|t| {
                        t.ready(
                            &version,
                            &offer.sha256,
                            state.tasks.revision(),
                            Instant::now(),
                        )
                    })
                {
                    return Err(CANCELLED.into());
                }
                // Persist before launch: a cancelled setup, crash or relaunch
                // of the old version never causes another automatic attempt.
                policy.attempted = Some(version.clone());
                policy.save(&app)?;
            } else if let Ok(Some(mut policy)) = Policy::load(&app) {
                if policy.allows(&version) {
                    policy.attempted = Some(version.clone());
                    policy.save(&app)?;
                }
            }
            state
                .tasks
                .try_reserve_update()
                .map_err(|e| e.to_string())?;
            if state.shutdown.is_shutting_down() {
                state.tasks.release_update();
                return Err("FluentCopy 正在退出，已停止安装。".into());
            }
            if let Err(error) = Command::new(&path).args(["/UPDATE", "/P", "/R"]).spawn() {
                state.tasks.release_update();
                return Err(format!("未能启动安装向导，当前程序仍可使用。{error}"));
            }
            drop(timer);
            app.exit(0);
            Ok(true)
        })
    })
    .await
}

#[tauri::command]
#[allow(deprecated)]
pub(super) fn open_update_page(window: WebviewWindow, app: AppHandle) -> Result<(), String> {
    from_panel(&window)?;
    app.shell()
        .open(format!("https://github.com/{REPO}/releases/latest"), None)
        .map_err(|_| "无法打开 GitHub 发布页，请检查默认浏览器。".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(version: &str) -> Release {
        let name = format!("FluentCopy-{version}-setup-x64.exe");
        Release {
            tag_name: format!("v{version}"),
            prerelease: false,
            draft: false,
            assets: vec![Asset {
                browser_download_url: format!(
                    "https://github.com/{REPO}/releases/download/v{version}/{name}"
                ),
                state: "uploaded".into(),
                size: 42,
                name,
                digest: Some(format!("sha256:{}", "ac".repeat(32))),
            }],
        }
    }
    #[test]
    fn newer_stable_version_only() {
        for tag in ["1.0.8", "1.0.9"] {
            assert!(select_offer(release(tag), "1.0.9", true).unwrap().is_none());
        }
        let next = select_offer(release("1.0.10"), "1.0.9", false)
            .unwrap()
            .unwrap();
        assert!(!next.info.installed && !next.info.staged);
        for tag in ["preview", "2.0.0-rc.1", "2.0.0+other"] {
            assert!(select_offer(release(tag), "1.0.9", true).is_err());
        }
    }
    #[test]
    fn invalid_release_records_never_offer_execution() {
        for edit in [
            (|r: &mut Release| r.draft = true) as fn(&mut Release),
            |r| r.prerelease = true,
            |r| r.assets[0].digest = None,
            |r| r.assets[0].digest = Some("sha256:abcd".into()),
            |r| r.assets[0].browser_download_url.push_str("?redirect=other"),
            |r| r.assets[0].size = MAX_SETUP + 1,
            |r| r.assets[0].name = "other.exe".into(),
            |r| r.assets[0].state = "open".into(),
        ] {
            let mut r = release("2.0.0");
            edit(&mut r);
            assert!(select_offer(r, "1.0.0", true).is_err());
        }
    }
}
