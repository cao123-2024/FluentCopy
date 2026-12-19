//! Read-only, bounded preview of copying one folder into another directory.

use std::fs::{self, File, Metadata, OpenOptions, ReadDir};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetFinalPathNameByHandleW, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, VOLUME_NAME_GUID,
};

const ENTRY_LIMIT: u32 = 100_000;
const TIME_LIMIT: Duration = Duration::from_secs(12);
const DEPTH_LIMIT: usize = 96;
const CONFLICT_LIMIT: usize = 120;
const ISSUE_LIMIT: usize = 12;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ScanProgress {
    pub entries: u32,
    pub files: u32,
    pub directories: u32,
    pub logical_bytes: u64,
    pub conflict_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Directory,
    ReparsePoint,
    Other,
}

#[derive(Debug, Serialize)]
pub struct RehearsalConflict {
    pub relative_path: String,
    pub source_kind: EntryKind,
    pub target_kind: EntryKind,
}

#[derive(Debug, Serialize)]
pub struct RehearsalIssue {
    pub relative_path: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStop {
    Cancelled,
    EntryLimit,
    TimeLimit,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    SameDirectory,
    DestinationInsideSource,
    WritesBackToSource,
}

#[derive(Debug, Serialize)]
pub struct RehearsalReport {
    pub planned_path: String,
    pub available_bytes: Option<u64>,
    pub exceeds_available_space: bool,
    pub progress: ScanProgress,
    pub conflicts: Vec<RehearsalConflict>,
    pub issue_count: u32,
    pub issues: Vec<RehearsalIssue>,
    pub stop: Option<ScanStop>,
    pub blocked: Option<BlockedReason>,
}

impl RehearsalReport {
    fn issue(&mut self, path: &Path, message: impl Into<String>) {
        self.issue_count += 1;
        if self.issues.len() < ISSUE_LIMIT {
            self.issues.push(RehearsalIssue {
                relative_path: path.to_string_lossy().into_owned(),
                message: message.into(),
            });
        }
    }

    fn conflict(&mut self, path: &Path, source_kind: EntryKind, target_kind: EntryKind) {
        self.progress.conflict_count += 1;
        if self.conflicts.len() < CONFLICT_LIMIT {
            self.conflicts.push(RehearsalConflict {
                relative_path: path.to_string_lossy().into_owned(),
                source_kind,
                target_kind,
            });
        }
    }
}

struct Folder {
    path: PathBuf,
    relative: PathBuf,
    entries: ReadDir,
    target: Option<PathBuf>,
}

pub fn preview(
    source: &Path,
    destination: &Path,
    cancelled: &AtomicBool,
    mut publish: impl FnMut(ScanProgress),
) -> Result<RehearsalReport, String> {
    let started = Instant::now();
    let display_name = source
        .file_name()
        .ok_or("请选择要复制的文件夹，不能以整个磁盘作为源。")?;
    let source = resolve_local_directory(source, "源位置")?;
    let destination_resolved = resolve_local_directory(destination, "目标位置")?;
    let mut report = RehearsalReport {
        planned_path: destination
            .join(display_name)
            .to_string_lossy()
            .into_owned(),
        available_bytes: None,
        exceeds_available_space: false,
        progress: ScanProgress::default(),
        conflicts: Vec::new(),
        issue_count: 0,
        issues: Vec::new(),
        stop: None,
        blocked: None,
    };
    report.blocked = if destination_resolved == source {
        Some(BlockedReason::SameDirectory)
    } else if destination_resolved.starts_with(&source) {
        Some(BlockedReason::DestinationInsideSource)
    } else {
        None
    };
    if report.blocked.is_some() {
        return Ok(report);
    }
    if cancelled.load(Ordering::Relaxed) {
        report.stop = Some(ScanStop::Cancelled);
        return Ok(report);
    }

    let top = PathBuf::from(display_name);
    let projected = destination_resolved.join(display_name);
    let mapped_root = match target_kind(&projected, &top, &mut report) {
        Some(kind) => {
            report.conflict(&top, EntryKind::Directory, kind);
            target_subdirectory(&projected, &top, kind, &mut report)
        }
        None => None,
    };
    if mapped_root.as_ref() == Some(&source) {
        report.blocked = Some(BlockedReason::WritesBackToSource);
        return Ok(report);
    }

    report.available_bytes =
        crate::storage::available_bytes_for_directory(&destination_resolved).ok();
    report.progress.directories = 1;
    let mut pending = Vec::new();
    push_folder(&mut pending, source, top, mapped_root, &mut report);
    let mut last_update = started;
    while let Some(folder) = pending.last_mut() {
        report.stop = if cancelled.load(Ordering::Relaxed) {
            Some(ScanStop::Cancelled)
        } else if report.progress.entries >= ENTRY_LIMIT {
            Some(ScanStop::EntryLimit)
        } else if started.elapsed() >= TIME_LIMIT {
            Some(ScanStop::TimeLimit)
        } else {
            None
        };
        if report.stop.is_some() {
            break;
        }
        let Some(entry) = folder.entries.next() else {
            pending.pop();
            continue;
        };
        report.progress.entries += 1;
        if last_update.elapsed() >= PROGRESS_INTERVAL {
            publish(report.progress);
            last_update = Instant::now();
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.issue(&folder.relative, format!("无法枚举源目录：{error}"));
                pending.pop();
                continue;
            }
        };
        let name = entry.file_name();
        let relative = folder.relative.join(&name);
        let path = folder.path.join(&name);
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                report.issue(&relative, format!("无法读取源项目：{error}"));
                continue;
            }
        };
        let kind = entry_kind(&metadata);
        let target_directory = if let Some(parent) = &folder.target {
            let target_path = parent.join(&name);
            target_kind(&target_path, &relative, &mut report).and_then(|target| {
                report.conflict(&relative, kind, target);
                if kind == EntryKind::Directory {
                    target_subdirectory(&target_path, &relative, target, &mut report)
                } else {
                    None
                }
            })
        } else {
            None
        };
        match kind {
            EntryKind::File => {
                report.progress.files += 1;
                match report.progress.logical_bytes.checked_add(metadata.len()) {
                    Some(bytes) => report.progress.logical_bytes = bytes,
                    None => {
                        report.progress.logical_bytes = u64::MAX;
                        report.issue(&relative, "文件大小合计超出可表示范围。");
                    }
                }
            }
            EntryKind::Directory => {
                report.progress.directories += 1;
                if pending.len() >= DEPTH_LIMIT {
                    report.issue(&relative, "达到目录深度上限，未继续检查。");
                } else {
                    push_folder(&mut pending, path, relative, target_directory, &mut report);
                }
            }
            EntryKind::ReparsePoint => {
                report.issue(&relative, "跳过源目录联接、符号链接或其他重解析点。")
            }
            EntryKind::Other => report.issue(&relative, "跳过无法识别的源项目类型。"),
        }
    }
    report.exceeds_available_space = report
        .available_bytes
        .is_some_and(|free| report.progress.logical_bytes > free);
    Ok(report)
}

fn entry_kind(metadata: &Metadata) -> EntryKind {
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        EntryKind::ReparsePoint
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else if metadata.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

fn push_folder(
    stack: &mut Vec<Folder>,
    path: PathBuf,
    relative: PathBuf,
    target: Option<PathBuf>,
    report: &mut RehearsalReport,
) {
    // Recheck the directory at descent, even when enumeration supplied cached metadata.
    let entries = open_regular_directory(&path).and_then(|_| fs::read_dir(&path));
    match entries {
        Ok(entries) => stack.push(Folder {
            path,
            relative,
            entries,
            target,
        }),
        Err(error) => report.issue(&relative, format!("无法扫描源目录：{error}")),
    }
}

fn target_kind(path: &Path, relative: &Path, report: &mut RehearsalReport) -> Option<EntryKind> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let kind = entry_kind(&meta);
            if kind == EntryKind::ReparsePoint {
                report.issue(
                    relative,
                    "目标有目录联接、符号链接或其他重解析点，已跳过其内容。",
                );
            }
            Some(kind)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            report.issue(relative, format!("无法检查目标同名项：{error}"));
            None
        }
    }
}

fn target_subdirectory(
    path: &Path,
    relative: &Path,
    kind: EntryKind,
    report: &mut RehearsalReport,
) -> Option<PathBuf> {
    if kind != EntryKind::Directory {
        return None;
    }
    match open_regular_directory(path).and_then(|file| volume_path(&file)) {
        Ok(path) => Some(path),
        Err(error) => {
            report.issue(relative, format!("无法检查目标目录内容：{error}"));
            None
        }
    }
}

fn resolve_local_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(format!("{label}必须为 Windows 本地磁盘上的绝对路径。"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || parts.next() != Some(Component::RootDir)
    {
        return Err(format!("{label}必须为 Windows 本地磁盘上的绝对路径。"));
    }
    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let mut current = PathBuf::from(root);
    let root_wide: Vec<u16> = current.as_os_str().encode_wide().chain(Some(0)).collect();
    // DRIVE_REMOVABLE, DRIVE_FIXED and DRIVE_RAMDISK. Reject mapped network drives before traversal.
    if !matches!(
        unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) },
        2 | 3 | 6
    ) {
        return Err(format!("{label}不在可读取的本地磁盘上。"));
    }
    if parts.clone().count() > DEPTH_LIMIT {
        return Err(format!("{label}目录层级过深。"));
    }
    let open = |path: &Path| {
        open_regular_directory(path)
            .map_err(|error| format!("无法打开{label} {}：{error}", path.display()))
    };
    let mut directory = open(&current)?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(format!("{label}包含无法解析的相对路径。"));
        };
        current.push(name);
        directory = open(&current)?;
    }
    volume_path(&directory).map_err(|error| format!("无法确认{label}的实际路径：{error}"))
}

fn open_regular_directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    match entry_kind(&file.metadata()?) {
        EntryKind::Directory => Ok(file),
        EntryKind::ReparsePoint => Err(io::Error::other("该目录是联接、符号链接或其他重解析点")),
        _ => Err(io::Error::other("该位置不是文件夹")),
    }
}

fn volume_path(file: &File) -> io::Result<PathBuf> {
    // A normalized volume GUID path also compares aliases of the same local volume.
    let handle = HANDLE(file.as_raw_handle());
    let mut name = vec![0u16; 512];
    loop {
        let length =
            unsafe { GetFinalPathNameByHandleW(handle, &mut name, VOLUME_NAME_GUID) } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < name.len() {
            return Ok(std::ffi::OsString::from_wide(&name[..length]).into());
        }
        name.resize(length + 1, 0);
    }
}
