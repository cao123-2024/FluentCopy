//! The stage name alone is never evidence that this transfer owns a directory.
mod private_cleanup;

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FileDispositionInfo, SetFileInformationByHandle, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

use super::{
    collect_service_file_identity, open_staged_identity_handle, staged_identity_from_handle,
    FileIdentity, PublishedStagedEntry,
};

/// A retained DELETE handle conflicts with the journal's deny-delete digest
/// reader. Keep a read pin instead and allow renames by identity.
/// The lack of FILE_SHARE_WRITE protects regular files during publication.
pub(super) fn publication_handles(path: &Path) -> Result<(File, File, FileIdentity)> {
    let guard = OpenOptions::new()
        // FILE_READ_DATA and FILE_LIST_DIRECTORY share the same access bit.
        // Attribute-only opens cannot enforce a deny-write sharing contract.
        .access_mode((FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let id = staged_identity_from_handle(&guard)?;
    let rename = open_staged_identity_handle(path)?;
    if staged_identity_from_handle(&rename)? != id {
        bail!("发布前暂存项目身份已变化，未改名");
    }
    Ok((guard, rename, id))
}

pub(super) fn require_retractable(item: &PublishedStagedEntry) -> Result<()> {
    let meta = item.identity_handle.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        bail!(
            "无法核对已发布目录内每一项的归属，已保留目标供检查：{}",
            item.target.display()
        );
    }
    Ok(())
}

struct DirectoryLease {
    identity: FileIdentity,
    // Prevent rename/deletion of the directory itself, while allowing the
    // engine to create files inside it. Released before handle-bound removal.
    handle: Option<File>,
    removed: bool,
}

pub(super) struct StageDirectory {
    lease: Mutex<DirectoryLease>,
}

fn pin(path: &Path) -> Result<DirectoryLease> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_LIST_DIRECTORY.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        bail!("暂存位置不是普通目录，已停止操作");
    }
    Ok(DirectoryLease {
        identity: staged_identity_from_handle(&file)?,
        handle: Some(file),
        removed: false,
    })
}

impl StageDirectory {
    pub(super) fn create(path: &Path) -> Result<Self> {
        std::fs::create_dir(path)
            .with_context(|| format!("无法创建暂存目录 {}", path.display()))?;
        // If opening the new directory fails we cannot prove ownership. Do
        // not perform even an empty-directory deletion based on its name.
        let lease = pin(path).with_context(|| format!("无法锁定暂存目录 {}", path.display()))?;
        Ok(Self {
            lease: Mutex::new(lease),
        })
    }

    pub(super) fn verify(&self, path: &Path) -> Result<()> {
        let lease = self.lease.lock().unwrap_or_else(|e| e.into_inner());
        if lease.handle.is_none() || collect_service_file_identity(path)? != Some(lease.identity) {
            bail!(
                "暂存目录身份已变化，请保留现有文件并核对 {}",
                path.display()
            );
        }
        Ok(())
    }

    pub(super) fn prepare_revert(&self, path: &Path) -> Result<()> {
        let mut lease = self.lease.lock().unwrap_or_else(|e| e.into_inner());
        match std::fs::symlink_metadata(path) {
            Ok(_) if lease.removed => {
                bail!("已清理的暂存路径再次出现，未操作同名目录");
            }
            Ok(_) => {
                let reopened = pin(path)?;
                if lease.identity != reopened.identity {
                    bail!("暂存目录已被更换，未移动已发布的文件");
                }
                *lease = reopened;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && lease.handle.is_none() => {
                std::fs::create_dir(path)?;
                *lease = pin(path)?;
            }
            Err(error) => return Err(error.into()),
        }
        if std::fs::read_dir(path)?.next().is_some() {
            bail!("暂存目录包含其他项目，已保留现场，未撤回已发布的文件");
        }
        Ok(())
    }

    /// FileDispositionInfo cannot remove a nonempty directory. Opening and
    /// comparing the handle after releasing the lease closes the path race
    /// without needing DELETE access while FastCopy is running.
    pub(super) fn remove_empty(&self, path: &Path) -> io::Result<()> {
        let mut lease = self.lease.lock().unwrap_or_else(|e| e.into_inner());
        drop(lease.handle.take());
        let handle = open_staged_identity_handle(path).map_err(io::Error::other)?;
        if staged_identity_from_handle(&handle).map_err(io::Error::other)? != lease.identity {
            return Err(io::Error::other("暂存目录身份已变化，未移除目录"));
        }
        mark_for_deletion(&handle)?;
        lease.removed = true;
        Ok(())
    }

    pub(super) fn rollback(
        &self,
        path: &Path,
        entries: &[(PathBuf, PathBuf)],
        sources: &[PathBuf],
        published: &mut Vec<PublishedStagedEntry>,
    ) -> Result<()> {
        self.verify(path)?;
        let expected: HashMap<_, _> = entries
            .iter()
            .zip(sources)
            .map(|((staged, _), source)| (staged.as_path(), source))
            .collect();
        let mut cleanup = private_cleanup::Cleanup::new();
        let returned = published
            .iter()
            .map(|entry| (entry.staged.as_path(), entry.identity))
            .collect::<std::collections::HashMap<_, _>>();
        let mut returned_handles = Vec::with_capacity(returned.len());
        let mut owned = Vec::new();
        // Check every name before touching the first item. Unknown temporary
        // engine files also need inspection. Never recurse from the stage root.
        for child in std::fs::read_dir(path)? {
            let child = child?.path();
            let metadata = std::fs::symlink_metadata(&child)?;
            if !expected.contains_key(child.as_path())
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            {
                bail!(
                    "暂存目录内有未确认的项目，已保留内容供核对：{}",
                    child.display()
                );
            }
            if let Some(expected_id) = returned.get(child.as_path()) {
                let handle = open_staged_identity_handle(&child)?;
                if staged_identity_from_handle(&handle)? != *expected_id || !metadata.is_file() {
                    bail!("撤回的文件被替换，未清理暂存区：{}", child.display());
                }
                returned_handles.push(handle);
            } else {
                let source = expected[child.as_path()];
                cleanup.walk(source, &child, false)?;
                owned.push((source, child));
            }
        }
        if returned_handles.len() != returned.len() {
            bail!("无法确认所有撤回的文件，未清理暂存区");
        }
        for handle in &returned_handles {
            mark_for_deletion(handle)?;
        }
        // A pending delete is not complete until the retained handles close.
        // Close them before requesting deletion of the empty parent directory.
        drop(returned_handles);
        published.clear();
        for (source, child) in owned {
            cleanup.walk(source, &child, true)?;
        }
        self.remove_empty(path)?;
        Ok(())
    }
}

fn mark_for_deletion(handle: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    // SAFETY: the owned handle remains open for the whole call, and the
    // buffer and size describe one FILE_DISPOSITION_INFO.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(handle.as_raw_handle()),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(io::Error::other)?;
    Ok(())
}
