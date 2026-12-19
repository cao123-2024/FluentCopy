//! Keep one open directory per level, not two full paths per pending child.
//! The order and relative paths must stay compatible with existing digests.
use std::collections::{btree_map, BTreeMap};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::error::{Error, Result};

struct Directory {
    path: PathBuf,
    relative: PathBuf,
    pin: File,
    modified: u64,
    children: btree_map::IntoValues<(String, usize), OsString>,
}

pub(super) struct Walk {
    root: Option<PathBuf>,
    parents: Vec<Directory>,
}

impl Walk {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: Some(root.to_owned()),
            parents: Vec::new(),
        }
    }

    pub(super) fn next_path(&mut self) -> Result<Option<(PathBuf, PathBuf)>> {
        if let Some(root) = self.root.take() {
            return Ok(Some((root, PathBuf::from("."))));
        }
        while let Some(parent) = self.parents.last_mut() {
            if let Some(name) = parent.children.next() {
                return Ok(Some((parent.path.join(&name), parent.relative.join(name))));
            }
            let after = parent.pin.metadata()?;
            if after.last_write_time() != parent.modified
                || after.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            {
                return Err(Error::Other(
                    "核验过程中目录有变化，未建立安全撤销摘要".into(),
                ));
            }
            self.parents.pop();
        }
        Ok(None)
    }

    pub(super) fn descend(
        &mut self,
        path: PathBuf,
        relative: PathBuf,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        // Avoid exhausting handles or growing an unbounded directory stack.
        if self.parents.len() >= 256 {
            return Err(Error::Other("目录层级过深，无法安全核验".into()));
        }
        // Share reads and writes, but reject a rename of an ancestor while
        // opening descendants by path. Never follow a newly substituted link.
        let pin = OpenOptions::new()
            .access_mode((FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(&path)?;
        let metadata = pin.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Error::Other("核验目录已被替换或变为链接".into()));
        }
        let mut names = BTreeMap::new();
        // Incremental ordering keeps stop requests observable during both
        // enumeration and ordering. Equal lowercase keys retain their original
        // enumeration order, just like the previous stable cached-key sort.
        for (index, entry) in std::fs::read_dir(&path)?.enumerate() {
            if index % 32 == 0 && cancelled() {
                return Err(Error::Other("已停止核对目录内容".into()));
            }
            let name = entry?.file_name();
            let key = name
                .to_str()
                .ok_or_else(|| Error::Other("文件名无法无损编码，未建立安全撤销快照".into()))?
                .to_lowercase();
            names.insert((key, index), name);
        }
        self.parents.push(Directory {
            path,
            relative,
            pin,
            modified: metadata.last_write_time(),
            children: names.into_values(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_inside_a_directory_releases_handles_and_preserves_digest_order() {
        let root = std::env::temp_dir().join(format!(
            "fc-digest-walk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a").join("z"), b"child").unwrap();
        for n in 0..70 {
            std::fs::write(root.join(format!("B{n:02}")), b"data").unwrap();
        }
        let mut walk = Walk::new(&root);
        let (path, relative) = walk.next_path().unwrap().unwrap();
        let polls = std::cell::Cell::new(0);
        assert!(walk
            .descend(path, relative, &|| {
                polls.set(polls.get() + 1);
                polls.get() == 2
            })
            .is_err());
        assert!(walk.parents.is_empty());
        assert_eq!(polls.get(), 2);
        let mut walk = Walk::new(&root);
        let mut found = Vec::new();
        while let Some((path, relative)) = walk.next_path().unwrap() {
            found.push(relative.clone());
            if path.is_dir() {
                walk.descend(path, relative, &|| false).unwrap();
            }
        }
        assert_eq!(found.len(), 73);
        assert_eq!(found[0], Path::new("."));
        assert_eq!(found[2], Path::new(r".\a\z"));
        assert_eq!(found[3], Path::new(r".\B00"));
        assert_eq!(found[72], Path::new(r".\B69"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
