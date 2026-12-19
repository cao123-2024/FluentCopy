//! Opportunistic maintenance of the append-only operation log. A transfer
//! never waits for a scan or a flush. If a writer wins, discard the candidate.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

use super::{
    collect_file_identity, file_identity_from_handle, FileIdentity, JournalEnvelope,
    OperationJournal, OperationRecord, JOURNAL_SCHEMA,
};

const MIN_BYTES: u64 = 512 * 1024;
const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_RETAINED: usize = 32 * 1024 * 1024;

// Refuse an unfamiliar transaction format. Keep the original record values
// so optional fields from other releases aren't stripped by deserialization.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    schema: u16,
    record: Option<Value>,
    #[serde(default)]
    records: Vec<Value>,
    deleted_record_id: Option<u64>,
    #[serde(default)]
    deleted_record_ids: Vec<u64>,
}

#[derive(Default)]
struct Latest {
    highest: u64,
    bytes: usize,
    rows: BTreeMap<u64, Vec<u8>>,
}

impl Latest {
    fn forget(&mut self, id: u64) {
        self.highest = self.highest.max(id);
        if let Some(old) = self.rows.remove(&id) {
            self.bytes -= old.len();
        }
    }

    fn read(file: &File, size: u64) -> Result<Self> {
        let mut reader = BufReader::new(file.take(size));
        let mut latest = Self::default();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = Read::by_ref(&mut reader)
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            ensure!(
                n as u64 <= MAX_LINE && buf.ends_with(b"\n"),
                "oversized or incomplete transaction"
            );
            if buf.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let line: Line = serde_json::from_slice(&buf)?;
            ensure!(line.schema == JOURNAL_SCHEMA, "unsupported journal schema");
            for id in line
                .deleted_record_id
                .into_iter()
                .chain(line.deleted_record_ids)
            {
                latest.forget(id);
            }
            for raw in line.record.into_iter().chain(line.records) {
                let record: OperationRecord = serde_json::from_value(raw.clone())?;
                latest.forget(record.id);
                let mut bytes = serde_json::to_vec(&serde_json::json!({
                    "schema": JOURNAL_SCHEMA, "record": raw,
                }))?;
                bytes.push(b'\n');
                latest.bytes += bytes.len();
                ensure!(
                    latest.bytes <= MAX_RETAINED,
                    "maintenance memory budget exceeded"
                );
                latest.rows.insert(record.id, bytes);
            }
        }
        Ok(latest)
    }

    fn write_verified(&self, file: &mut File) -> Result<u64> {
        let mut output = BufWriter::new(&mut *file);
        let mut checksum = Sha256::new();
        // A deleted highest id is still reserved. Reopening an empty or
        // trimmed journal must never assign an old id to an unrelated task.
        if self.highest > 0 && !self.rows.contains_key(&self.highest) {
            let marker = super::journal_envelope_bytes(&JournalEnvelope {
                schema: JOURNAL_SCHEMA,
                record: None,
                records: vec![],
                deleted_record_id: Some(self.highest),
                deleted_record_ids: vec![],
            })?;
            output.write_all(&marker)?;
            checksum.update(&marker);
        }
        for bytes in self.rows.values() {
            output.write_all(bytes)?;
            checksum.update(bytes);
        }
        output.flush()?;
        drop(output);
        file.sync_all()?;
        file.rewind()?;
        let mut actual = Sha256::new();
        let size = std::io::copy(file, &mut actual)?;
        ensure!(
            actual.finalize() == checksum.finalize(),
            "maintenance output verification failed"
        );
        Ok(size)
    }
}

struct Temp {
    path: PathBuf,
    identity: FileIdentity,
    published: bool,
}

impl Temp {
    fn new(path: &Path) -> Result<(Self, File)> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = path.with_file_name(format!(
            ".fluentcopy-compact-{}-{nonce}.tmp",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
            .open(&path)?;
        let identity = file_identity_from_handle(&file)?;
        Ok((
            Self {
                path,
                identity,
                published: false,
            },
            file,
        ))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.published
            && collect_file_identity(&self.path).ok().flatten() == Some(self.identity)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl OperationJournal {
    /// Only invoked after retention maintenance. This never removes a live
    /// record or changes whether it can be undone.
    pub fn schedule_compaction(&self) {
        if self.inner.compacting.swap(true, Ordering::AcqRel) {
            return;
        }
        let journal = self.clone();
        let spawned = std::thread::Builder::new()
            .name("fluentcopy-history-maintenance".into())
            .spawn(move || {
                match journal.compact_if_idle(MIN_BYTES, || {}) {
                    Ok(Some((before, after))) => {
                        log::info!("event=journal_compacted before={before} after={after}")
                    }
                    Ok(None) => {}
                    Err(error) => log::warn!("event=journal_compaction_skipped reason={error}"),
                }
                journal.inner.compacting.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.inner.compacting.store(false, Ordering::Release);
        }
    }

    fn compact_if_idle(
        &self,
        minimum: u64,
        before_swap: impl FnOnce(),
    ) -> Result<Option<(u64, u64)>> {
        let path = &self.inner.path;
        let input = File::open(path)?;
        let size = input.metadata()?.len();
        if size < minimum {
            return Ok(None);
        }
        let identity = file_identity_from_handle(&input)?;
        {
            let Ok(data) = self.inner.data.try_lock() else {
                return Ok(None);
            };
            if data
                .records
                .values()
                .any(|record| record.state.is_interrupted())
            {
                return Ok(None);
            }
        }
        let latest = Latest::read(&input, size)?;
        if latest.bytes as u64 >= size - size / 4 {
            return Ok(None);
        }
        let (mut candidate, mut file) = Temp::new(path)?;
        let after = latest.write_verified(&mut file)?;
        if after >= size - size / 4 {
            return Ok(None);
        }
        // Validate semantics, including recovery and entire multi-item chains.
        // Acquire only per record. Activity or a new append cancels the swap.
        for (id, bytes) in &latest.rows {
            let row: JournalEnvelope = serde_json::from_slice(bytes)?;
            let Ok(data) = self.inner.data.try_lock() else {
                return Ok(None);
            };
            if data.records.get(id) != row.record.as_ref() {
                return Ok(None);
            }
        }
        before_swap();
        let Ok(data) = self.inner.data.try_lock() else {
            return Ok(None);
        };
        let Ok(mut writer) = self.inner.writer.try_lock() else {
            return Ok(None);
        };
        writer.ensure_ready()?;
        if writer.file.metadata()?.len() != size || data.records.len() != latest.rows.len() {
            return Ok(None);
        }
        if file_identity_from_handle(&writer.file)? != identity
            || collect_file_identity(path)? != Some(identity)
            || collect_file_identity(&candidate.path)? != Some(candidate.identity)
        {
            bail!("journal or candidate replaced during maintenance");
        }
        // Same directory, no truncate or delete first. Both files retain an
        // exclusive writer throughout the replacement, even on rename failure.
        std::fs::rename(&candidate.path, path)?;
        candidate.published = true;
        writer.file = file;
        Ok(Some((size, after)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fastcopy::FastCopyCmd;
    use crate::journal::{JournalState, RetentionPeriod};

    fn fixture() -> (PathBuf, OperationJournal) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("fluentcopy-compact-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("operations.jsonl");
        let journal = OperationJournal::open(&path).unwrap();
        (path, journal)
    }

    fn finished(journal: &OperationJournal, path: &Path, task_id: u64) -> u64 {
        let root = path.parent().unwrap();
        let record = journal
            .begin_resolved(
                task_id,
                FastCopyCmd::Copy,
                &[(root.join("a"), root.join("b"))],
                root,
            )
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        journal
            .transition(record.id, JournalState::Failed, Some("fixture".into()))
            .unwrap();
        record.id
    }

    #[test]
    fn maintenance_preserves_recovery_and_highest_deleted_id() {
        let (path, journal) = fixture();
        let root = path.parent().unwrap();
        let pending = journal
            .try_prepare_shell_handoff(
                1,
                FastCopyCmd::Copy,
                &[(root.join("a"), root.join("b"))],
                root,
            )
            .unwrap();
        let last = finished(&journal, &path, 2);
        assert!(journal
            .compact_if_idle(0, || panic!("active handoff"))
            .unwrap()
            .is_none());
        drop(journal);
        let journal = OperationJournal::open(&path).unwrap();
        let recovery = journal.get(pending).unwrap();
        assert_eq!(recovery.state, JournalState::NeedsAttention);
        journal
            .prune_terminal_records_with_limit(RetentionPeriod::Forever, 0, 0)
            .unwrap();
        let (before, after) = journal.compact_if_idle(0, || {}).unwrap().unwrap();
        assert!(after < before);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), after);
        let following = finished(&journal, &path, 3);
        assert!(following > last);
        drop(journal);
        let journal = OperationJournal::open(&path).unwrap();
        assert_eq!(journal.get(pending), Some(recovery));
        assert!(journal.get(last).is_none());
        assert_eq!(journal.get(following).unwrap().state, JournalState::Failed);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn maintenance_never_replaces_a_newer_append() {
        let (path, journal) = fixture();
        let first = finished(&journal, &path, 1);
        let mut second = 0;
        let result = journal
            .compact_if_idle(0, || second = finished(&journal, &path, 2))
            .unwrap();
        assert!(result.is_none());
        assert!(second > first);
        drop(journal);
        let reopened = OperationJournal::open(&path).unwrap();
        assert!(reopened.get(first).is_some());
        assert!(reopened.get(second).is_some());
        drop(reopened);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn unknown_or_damaged_transactions_cannot_be_compacted_away() {
        for suffix in [
            b"broken\n".as_slice(),
            b"{\"schema\":2}\n",
            b"{\"schema\":1,\"future\":true}\n",
        ] {
            let (path, journal) = fixture();
            finished(&journal, &path, 1);
            drop(journal);
            OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(suffix)
                .unwrap();
            let original = std::fs::read(&path).unwrap();
            let input = File::open(&path).unwrap();
            assert!(Latest::read(&input, original.len() as u64).is_err());
            drop(input);
            assert!(OperationJournal::open(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}
