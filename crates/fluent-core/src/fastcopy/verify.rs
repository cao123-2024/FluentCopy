//! Compare the finished tree before staging can be published. No preflight
//! walk, payload reads, per-file opens for regular children, or UTF-8 folding.
use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

use super::FastCopyCompletion;

fn check_cancel(cancelled: Option<&dyn Fn() -> bool>) -> Result<(), String> {
    if cancelled.is_some_and(|check| check()) {
        return Err("已取消 FastCopy 结果核验".into());
    }
    Ok(())
}

fn inspect(path: &Path) -> Result<Metadata, String> {
    fs::symlink_metadata(path).map_err(|error| format!("无法核对项目 {}：{error}", path.display()))
}

fn is_reparse(meta: &Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

#[derive(Default)]
struct Verification {
    pending: Vec<(PathBuf, PathBuf)>,
    bytes: u64,
    files: u64,
    has_links: bool,
}

impl Verification {
    fn compare(
        &mut self,
        source: &Path,
        target: &Path,
        mut original: Metadata,
        copied: Metadata,
        reparse: bool,
    ) -> Result<(), String> {
        if is_reparse(&original)
            && !reparse
            && original.is_symlink()
            && original.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 == 0
        {
            // Dereferencing an individual file is supported. Never follow a
            // directory link into a different tree (or a cycle).
            original = fs::metadata(source)
                .map_err(|error| format!("无法核对源文件链接 {}：{error}", source.display()))?;
            if !original.is_file() {
                return Err(format!("源文件链接类型已变化：{}", source.display()));
            }
        }
        if is_reparse(&original) || is_reparse(&copied) {
            let link = |path: &Path| {
                fs::read_link(path)
                    .map_err(|error| format!("无法核对重解析点 {}：{error}", path.display()))
            };
            if !reparse
                || !is_reparse(&original)
                || !is_reparse(&copied)
                || (original.file_attributes() ^ copied.file_attributes())
                    & FILE_ATTRIBUTE_DIRECTORY.0
                    != 0
                || link(source)?.as_os_str() != link(target)?.as_os_str()
            {
                return Err(format!("无法确认重解析点一致：{}", target.display()));
            }
            self.has_links = true;
        } else if original.is_dir() && copied.is_dir() {
            self.pending.push((source.to_owned(), target.to_owned()));
        } else if original.is_file() && copied.is_file() {
            if original.len() != copied.len() {
                return Err(format!(
                    "目标文件大小不完整：{}（期望 {} 字节，实际 {} 字节）",
                    target.display(),
                    original.len(),
                    copied.len()
                ));
            }
            self.bytes = self
                .bytes
                .checked_add(copied.len())
                .ok_or("文件总大小溢出")?;
            self.files = self.files.checked_add(1).ok_or("文件总数溢出")?;
        } else {
            return Err(format!("源和目标项目类型不一致：{}", target.display()));
        }
        Ok(())
    }

    fn compare_directory(
        &mut self,
        source: &Path,
        target: &Path,
        reparse: bool,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<(), String> {
        // On Windows DirEntry::metadata uses the enumeration result and
        // doesn't follow links. Keep only one directory's file index at a time.
        let mut copied = HashMap::new();
        for (index, entry) in entries(target)?.enumerate() {
            if index % 64 == 0 {
                check_cancel(cancelled)?;
            }
            let (name, meta) = entry?;
            if copied.insert(name, meta).is_some() {
                return Err(format!("目标目录核验期间发生变化：{}", target.display()));
            }
        }
        for (index, entry) in entries(source)?.enumerate() {
            if index % 64 == 0 {
                check_cancel(cancelled)?;
            }
            let (name, original) = entry?;
            let result = copied
                .remove(&name)
                .ok_or_else(|| format!("目标缺少源项目：{}", target.join(&name).display()))?;
            self.compare(
                &source.join(&name),
                &target.join(name),
                original,
                result,
                reparse,
            )?;
        }
        if let Some(name) = copied.keys().next() {
            return Err(format!("目标包含额外项目：{}", target.join(name).display()));
        }
        Ok(())
    }
}

fn entries(
    path: &Path,
) -> Result<impl Iterator<Item = Result<(std::ffi::OsString, Metadata), String>> + '_, String> {
    // A queued directory may have been replaced since its parent was listed.
    // Recheck before enumeration; never intentionally descend into a junction.
    let current = inspect(path)?;
    if !current.is_dir() || is_reparse(&current) {
        return Err(format!(
            "待核验目录已变化或成为重解析点：{}",
            path.display()
        ));
    }
    let failure = move |error| format!("无法核对目录 {}：{error}", path.display());
    Ok(fs::read_dir(path).map_err(failure)?.map(move |entry| {
        let entry = entry.map_err(failure)?;
        Ok((entry.file_name(), entry.metadata().map_err(failure)?))
    }))
}

pub(super) fn copy(
    sources: &[PathBuf],
    destination: &Path,
    reparse: bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<FastCopyCompletion, String> {
    let mut state = Verification::default();
    for source in sources {
        check_cancel(cancelled)?;
        let name = source
            .file_name()
            .ok_or_else(|| format!("无法确定源项目名称：{}", source.display()))?;
        let target = destination.join(name);
        state.compare(
            source,
            &target,
            inspect(source)?,
            inspect(&target)?,
            reparse,
        )?;
        while let Some((source, target)) = state.pending.pop() {
            check_cancel(cancelled)?;
            state.compare_directory(&source, &target, reparse, cancelled)?;
        }
    }
    check_cancel(cancelled)?;
    Ok(FastCopyCompletion {
        written_bytes: (!state.has_links).then_some(state.bytes),
        verified_files: (!state.has_links).then_some(state.files),
    })
}
