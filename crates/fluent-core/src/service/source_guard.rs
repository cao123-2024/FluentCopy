//! Bind destructive work to the top-level objects observed after ownership,
//! before a user decision or volume wait. Never inspect the source tree here.
use super::*;

#[derive(Default)]
pub(super) struct SourceSnapshot(HashMap<String, Option<FileIdentity>>);

impl SourceSnapshot {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn capture(paths: &[PathBuf], cancelled: impl Fn() -> bool) -> Self {
        let mut seen = HashMap::with_capacity(paths.len());
        for path in paths {
            if cancelled() {
                break;
            }
            let id = collect_service_file_identity(path).ok().flatten();
            seen.entry(normalized_destination_key(path))
                .and_modify(|previous| {
                    if *previous != id {
                        // A case-sensitive folder may contain two objects that
                        // look identical to a case-insensitive Shell callback.
                        *previous = None;
                    }
                })
                .or_insert(id);
        }
        Self(seen)
    }

    /// Resolve only the surviving selection. A conflict skipped by the user
    /// must not prevent a different, unchanged file from being moved.
    pub(super) fn selected(
        &self,
        operations: &[ShellFileOperation],
    ) -> Result<HashMap<String, FileIdentity>> {
        let mut result = HashMap::new();
        for path in operations.iter().flat_map(|op| &op.sources) {
            let key = normalized_destination_key(path);
            let Some(Some(id)) = self.0.get(&key) else {
                anyhow::bail!(
                    "无法确认排队前的源项目身份，未开始写入。请重新选择源项目：{}",
                    path.display()
                );
            };
            result.insert(key, *id);
        }
        Ok(result)
    }
}

pub(super) fn recheck(
    operations: &[ShellFileOperation],
    expected: &HashMap<String, FileIdentity>,
    cancellation: &ShellCancellation,
) -> Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    for path in operations.iter().flat_map(|op| &op.sources) {
        if cancellation.is_cancelled() {
            anyhow::bail!("源项目核对期间已停止，未开始写入");
        }
        let expected_id = expected.get(&normalized_destination_key(path));
        if expected_id.is_none()
            || collect_service_file_identity(path).ok().flatten().as_ref() != expected_id
        {
            anyhow::bail!(
                "等待期间源项目已被替换、移走或无法核验，未开始写入。请检查后重新选择：{}",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_source_during_a_conflict_wait_blocks_direct_and_shell_moves() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-source-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dest = root.join("target");
        std::fs::create_dir_all(&dest).unwrap();
        let source = root.join("same-name.txt");
        std::fs::write(&source, b"original").unwrap();
        let paths = vec![source.clone(), root.join("skipped-missing")];
        let captured = SourceSnapshot::capture(&paths, || false);
        let operations = [ShellFileOperation {
            cmd: FastCopyCmd::Move,
            sources: vec![source.clone()],
            dest: dest.clone(),
            target_name: None,
        }];
        let ids = captured.selected(&operations).unwrap();
        recheck(&operations, &ids, &ShellCancellation::Never).unwrap();
        std::fs::rename(&source, root.join("saved-original")).unwrap();
        std::fs::write(&source, b"original").unwrap();
        assert!(recheck(&operations, &ids, &ShellCancellation::Never).is_err());
        assert!(try_same_volume_move(&operations[0], &ShellCancellation::Never, &ids).is_none());
        assert!(source.exists());
        assert!(!dest.join("same-name.txt").exists());
        assert!(SourceSnapshot::default().selected(&operations).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
