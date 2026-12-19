//! Cleanup runs only after the engine and all workers have stopped. There is
//! no ownership proof for an arbitrary descendant of a staged folder. Check
//! the layout before cleanup, then delete only regular files whose data is a
//! prefix of a still-present source, using the very handle that was compared.
use super::super::rollback_data::Comparison;
use super::*;
use windows::Win32::Storage::FileSystem::DELETE;

pub(super) struct Cleanup {
    comparison: Comparison,
}

struct Directory {
    source: PathBuf,
    staged: PathBuf,
    // Both directories must stay pinned while descending below these paths.
    _original: File,
    copy: File,
    children: std::fs::ReadDir,
}

fn open(path: &Path, remove: bool) -> Result<(File, u64, bool)> {
    let mut access = FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY;
    if remove {
        access |= DELETE;
    }
    let file = OpenOptions::new()
        .access_mode(access.0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .with_context(|| format!("无法独立核对项目，已保留暂存内容：{}", path.display()))?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || !(metadata.is_file() || metadata.is_dir())
    {
        bail!("暂存清理不会跟随链接或特殊项目：{}", path.display());
    }
    Ok((file, metadata.len(), metadata.is_dir()))
}

impl Cleanup {
    pub(super) fn new() -> Self {
        Self {
            comparison: Comparison::default(),
        }
    }

    pub(super) fn walk(&mut self, source: &Path, staged: &Path, remove: bool) -> Result<()> {
        // Iterative, retaining two object handles and one iterator per depth,
        // not per file. Reopen with no write/delete sharing on both passes.
        let mut stack: Vec<Directory> = Vec::new();
        let mut next = Some((source.to_owned(), staged.to_owned()));
        loop {
            if let Some((source, staged)) = next.take() {
                let (original, source_len, original_dir) = open(&source, false)?;
                let (mut copy, copy_len, copy_dir) = open(&staged, remove)?;
                if original_dir != copy_dir || (!copy_dir && copy_len > source_len) {
                    bail!("暂存项目类型或大小与源不符，已保留：{}", staged.display());
                }
                if copy_dir {
                    let children = std::fs::read_dir(&staged)?;
                    stack.push(Directory {
                        source,
                        staged,
                        _original: original,
                        copy,
                        children,
                    });
                } else if remove {
                    if !self.comparison.same_prefix(original, &mut copy, copy_len)? {
                        bail!("暂存文件内容与源不符，未删除：{}", staged.display());
                    }
                    mark_for_deletion(&copy)
                        .with_context(|| format!("无法清理暂存文件：{}", staged.display()))?;
                }
            }
            let Some(parent) = stack.last_mut() else {
                break;
            };
            if let Some(entry) = parent.children.next() {
                let name = entry?.file_name();
                next = Some((parent.source.join(&name), parent.staged.join(name)));
            } else if let Some(finished) = stack.pop() {
                drop(finished.children);
                if remove {
                    // Windows refuses a nonempty directory. A late new entry
                    // is preserved instead of being swept up by recursive removal.
                    mark_for_deletion(&finished.copy).with_context(|| {
                        format!(
                            "暂存目录未清空，已保留供核对：{}",
                            finished.staged.display()
                        )
                    })?;
                }
            }
        }
        Ok(())
    }
}
