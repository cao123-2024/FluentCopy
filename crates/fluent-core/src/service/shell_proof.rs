//! Safe undo is opt-in. Windows publishes items while a batch is still in
//! flight. A matching root File ID alone says nothing about later writes below
//! that root. Bind a copy to its pre-execution contents and the Shell receipt.
use super::*;
use crate::journal::{capture_recorded_object_until, TreeFingerprint};

struct CopySource {
    identity: FileIdentity,
    fingerprint: TreeFingerprint,
}

pub(super) struct CopySources(Vec<CopySource>);

impl CopySources {
    pub(super) fn capture(
        operations: &[ShellFileOperation],
        guarded: &mut HashMap<String, FileIdentity>,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Self> {
        let mut sources = Vec::new();
        let mut observed = HashMap::new();
        for path in operations.iter().flat_map(|op| &op.sources) {
            if cancelled() {
                return None;
            }
            let (fingerprint, identity) = capture_recorded_object_until(path, cancelled).ok()?;
            let identity = identity?;
            let key = normalized_destination_key(path);
            if guarded
                .get(&key)
                .is_some_and(|previous| *previous != identity)
                || observed
                    .insert(key, identity)
                    .is_some_and(|previous| previous != identity)
            {
                // Never weaken a stronger identity requirement set before a
                // conflict dialog. The Shell preflight still enforces it.
                return None;
            }
            sources.push(CopySource {
                identity,
                fingerprint,
            });
        }
        guarded.extend(observed);
        Some(Self(sources))
    }
}

fn same_contents(left: TreeFingerprint, right: TreeFingerprint) -> bool {
    // Filesystems may round timestamps differently. Record the actual target
    // metadata for future checks but compare names, kinds and bytes here.
    left.content_digest.is_some()
        && left.content_digest == right.content_digest
        && left.file_count == right.file_count
        && left.directory_count == right.directory_count
        && left.total_bytes == right.total_bytes
}

pub(super) fn capture_targets(
    command: FastCopyCmd,
    sources: Option<&CopySources>,
    targets: &mut [VerifiedTransferTarget],
    cancelled: &dyn Fn() -> bool,
) -> bool {
    if targets.is_empty()
        || (command == FastCopyCmd::Copy && sources.is_none_or(|s| s.0.len() != targets.len()))
    {
        return false;
    }
    let mut snapshots = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        if cancelled() {
            return false;
        }
        let Ok((fingerprint, Some(identity))) =
            capture_recorded_object_until(&target.path, cancelled)
        else {
            return false;
        };
        if identity != target.identity || fingerprint.content_digest.is_none() {
            return false;
        }
        if command == FastCopyCmd::Copy {
            let Some(source) = sources.and_then(|s| s.0.get(index)) else {
                return false;
            };
            if identity == source.identity || !same_contents(source.fingerprint, fingerprint) {
                return false;
            }
        } else if command != FastCopyCmd::Move {
            return false;
        }
        snapshots.push(fingerprint);
    }
    // An incomplete proof never authorizes undo of a subset of the batch.
    for (target, fingerprint) in targets.iter_mut().zip(snapshots) {
        target.verified_fingerprint = Some(fingerprint);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path: PathBuf) -> VerifiedTransferTarget {
        VerifiedTransferTarget {
            identity: collect_service_file_identity(&path).unwrap().unwrap(),
            path,
            verified_fingerprint: None,
        }
    }

    #[test]
    fn shell_copy_never_adopts_late_additions_or_same_size_edits() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("fc-shell-proof-{}-{nonce}", std::process::id()));
        let source = root.join("game");
        let copy = root.join("game (2)");
        for dir in [&source, &copy] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("file.bin"), b"abcd").unwrap();
        }
        let op = ShellFileOperation {
            cmd: FastCopyCmd::Copy,
            sources: vec![source.clone(), source.clone()],
            dest: root.clone(),
            target_name: None,
        };
        let mut guarded = HashMap::new();
        let proof =
            CopySources::capture(std::slice::from_ref(&op), &mut guarded, &|| false).unwrap();
        assert_eq!(guarded.len(), 1);
        let first = root.join("game (1)");
        std::fs::create_dir(&first).unwrap();
        std::fs::write(first.join("file.bin"), b"abcd").unwrap();
        let mut targets = [target(first), target(copy.clone())];
        let verify = |targets: &mut [VerifiedTransferTarget]| {
            capture_targets(FastCopyCmd::Copy, Some(&proof), targets, &|| false)
        };
        std::fs::write(copy.join("extra"), b"mine").unwrap();
        assert!(!verify(&mut targets));
        assert!(targets.iter().all(|t| t.verified_fingerprint.is_none()));
        assert_eq!(std::fs::read(copy.join("extra")).unwrap(), b"mine");
        std::fs::remove_file(copy.join("extra")).unwrap();
        std::fs::write(copy.join("file.bin"), b"ABCD").unwrap();
        std::fs::write(source.join("file.bin"), b"ABCD").unwrap();
        assert!(!verify(&mut targets));
        std::fs::write(copy.join("file.bin"), b"abcd").unwrap();
        assert!(!capture_targets(
            FastCopyCmd::Copy,
            None,
            &mut targets,
            &|| false
        ));
        assert!(!capture_targets(
            FastCopyCmd::Move,
            None,
            &mut targets,
            &|| true
        ));
        assert!(verify(&mut targets));
        assert!(targets.iter().all(|t| t.verified_fingerprint.is_some()));
        assert!(CopySources::capture(&[op], &mut guarded, &|| true).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
