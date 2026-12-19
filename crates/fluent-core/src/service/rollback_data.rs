//! A receipt and a File ID prove object identity, not that the user hasn't
//! edited the result in place. Read only on rollback, never on normal copies.
use super::{staged_identity_from_handle, FileIdentity};
use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
};

#[derive(Default)]
pub(super) struct Comparison {
    left: Vec<u8>,
    right: Vec<u8>,
}

impl Comparison {
    pub(super) fn same_prefix(
        &mut self,
        mut source: File,
        copy: &mut File,
        mut size: u64,
    ) -> Result<bool> {
        const BLOCK: usize = 256 * 1024;
        if size != 0 && self.left.is_empty() {
            self.left.resize(BLOCK, 0);
            self.right.resize(BLOCK, 0);
        }
        while size > 0 {
            let n = size.min(BLOCK as u64) as usize;
            source.read_exact(&mut self.left[..n])?;
            copy.read_exact(&mut self.right[..n])?;
            if self.left[..n] != self.right[..n] {
                return Ok(false);
            }
            size -= n as u64;
        }
        Ok(true)
    }

    /// A visible Shell copy must be complete, not merely a matching prefix.
    /// Keep the target handle until Shell returns to exclude new data writers.
    pub(super) fn guard_shell_copy(
        &mut self,
        source: &Path,
        target: &Path,
        identity: FileIdentity,
    ) -> Result<File> {
        let open = |path: &Path, share| -> Result<File> {
            let file = OpenOptions::new()
                .read(true)
                .share_mode(share)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(path)
                .with_context(|| format!("无法核对文件 {}", path.display()))?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            {
                bail!("只允许自动撤回普通文件");
            }
            Ok(file)
        };
        let original = open(source, FILE_SHARE_READ.0)?;
        let mut copy = open(target, (FILE_SHARE_READ | FILE_SHARE_DELETE).0)?;
        if staged_identity_from_handle(&copy)? != identity
            || staged_identity_from_handle(&original)? == identity
        {
            bail!("目标身份已变化或与源指向同一文件");
        }
        let size = original.metadata()?.len();
        if copy.metadata()?.len() != size || !self.same_prefix(original, &mut copy, size)? {
            bail!("副本内容与源文件不一致");
        }
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_id_and_size_do_not_authorize_recycling_an_edited_copy() {
        let root = std::env::temp_dir().join(format!("fc-edited-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("original");
        let target = root.join("copy");
        std::fs::write(&source, b"game").unwrap();
        std::fs::copy(&source, &target).unwrap();
        let identity = super::super::collect_service_file_identity(&target)
            .unwrap()
            .unwrap();
        let mut compare = Comparison::default();
        let pin = compare
            .guard_shell_copy(&source, &target, identity)
            .unwrap();
        assert!(std::fs::write(&target, b"save").is_err());
        drop(pin);
        std::fs::write(&target, b"save").unwrap();
        assert_eq!(
            super::super::collect_service_file_identity(&target).unwrap(),
            Some(identity)
        );
        assert!(compare
            .guard_shell_copy(&source, &target, identity)
            .is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"save");
        std::fs::remove_dir_all(root).unwrap();
    }
}
