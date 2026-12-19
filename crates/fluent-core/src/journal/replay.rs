//! A missing update may be a tombstone, an ownership change or a rollback.
//! Never reconstruct history by guessing across a gap in the durable log.
use super::{
    preserve_incomplete_tail, read_unterminated_tail, Error, JournalData, JournalEnvelope, Result,
    JOURNAL_SCHEMA,
};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::Path;

#[derive(Default)]
struct Replay {
    data: JournalData,
    highest: u64,
    line: usize,
}

fn invalid(line: usize, reason: &str) -> Error {
    Error::Other(format!(
        "操作日志第 {line} 行{reason}，已暂停接管并保留原文件"
    ))
}

impl Replay {
    fn apply(&mut self, bytes: &[u8]) -> Result<()> {
        self.line += 1;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        // Avoid echoing paths or user content from a malformed JSON value.
        let row: JournalEnvelope = serde_json::from_slice(bytes)
            .map_err(|e| invalid(self.line, &format!("无法解析（第 {} 列）", e.column())))?;
        if row.schema != JOURNAL_SCHEMA {
            return Err(invalid(
                self.line,
                &format!("使用了不支持的格式版本 {}", row.schema),
            ));
        }
        let ids = row
            .deleted_record_id
            .iter()
            .chain(&row.deleted_record_ids)
            .copied()
            .chain(
                row.record
                    .iter()
                    .chain(&row.records)
                    .map(|record| record.id),
            );
        // Most transactions contain a single snapshot. Avoid a hash table
        // allocation for every line during startup in that common case.
        let count = row.deleted_record_ids.len()
            + row.records.len()
            + usize::from(row.deleted_record_id.is_some())
            + usize::from(row.record.is_some());
        let mut seen = HashSet::new();
        for id in ids {
            if id == 0 || id == u64::MAX || (count > 1 && !seen.insert(id)) {
                return Err(invalid(self.line, "有无效或重复的记录编号"));
            }
            self.highest = self.highest.max(id);
        }
        if count == 0 {
            return Err(invalid(self.line, "没有可识别的操作"));
        }
        for id in row
            .deleted_record_id
            .into_iter()
            .chain(row.deleted_record_ids)
        {
            self.data.records.remove(&id);
        }
        for record in row.record.into_iter().chain(row.records) {
            if record.items.is_empty() {
                return Err(invalid(self.line, "存在空的操作记录"));
            }
            self.data.records.insert(record.id, record);
        }
        Ok(())
    }

    fn prefix(&mut self, input: impl Read, length: u64) -> Result<()> {
        let mut reader = BufReader::new(input.take(length));
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let read = reader
                .read_until(b'\n', &mut bytes)
                .map_err(|_| invalid(self.line + 1, "读取失败"))?;
            if read == 0 {
                break;
            }
            if !bytes.ends_with(b"\n") {
                return Err(invalid(self.line + 1, "意外截断"));
            }
            self.apply(&bytes)?;
        }
        if reader.get_ref().limit() != 0 {
            return Err(invalid(self.line + 1, "读取不完整"));
        }
        Ok(())
    }
}

pub(super) fn load(path: &Path, file: &mut File) -> Result<(JournalData, u64)> {
    let length = file.metadata()?.len();
    let tail = read_unterminated_tail(file)?;
    file.rewind()?;
    let mut replay = Replay::default();
    replay.prefix(
        &mut *file,
        tail.as_ref().map_or(length, |(offset, _)| *offset),
    )?;

    // Validate the prefix before ANY repair. A complete but unsupported final
    // transaction is not a torn write, even when the last newline is absent.
    if let Some((offset, bytes)) = tail {
        if !bytes.iter().all(u8::is_ascii_whitespace)
            && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err_and(|e| e.is_eof())
        {
            preserve_incomplete_tail(path, file, offset, &bytes)?;
        } else {
            replay.apply(&bytes)?;
            file.seek(std::io::SeekFrom::End(0))?;
            file.write_all(b"\n")?;
            file.sync_data()?;
        }
    }
    // apply rejects MAX and the allocator refuses to wrap, even with racing
    // writers or a compacted journal whose last entry is a deleted id.
    Ok((replay.data, replay.highest + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fastcopy::FastCopyCmd;
    use crate::journal::OperationJournal;
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fc-replay-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir.join("operations.jsonl")
    }

    #[test]
    fn never_repair_past_a_gap_or_hide_an_unknown_final_transaction() {
        let path = fixture();
        let prefix = b"{\"schema\":1,\"deleted_record_id\":5}\r\n";
        for bad in [
            b"{\"schema\":1,\"record\":\"sensitive-path\"}\n{\"schema\":1,".as_slice(),
            b"\xff\n{\"schema\":1,\"deleted_record_id\":8}\n",
            b"{\"schema\":2,\"deleted_record_id\":6}",
            b"{\"schema\":1,\"future\":[],\"deleted_record_id\":6}",
            b"{\"schema\":1,\"record\":null}",
            b"{\"schema\":1,\"deleted_record_ids\":[6,6]}",
            b"{\"schema\":1,\"deleted_record_id\":0}",
            b"{\"schema\":1,\"deleted_record_id\":18446744073709551615}",
            b"{\"schema\":1,\"deleted_record_id\":9}junk",
        ] {
            let original = [prefix.as_slice(), bad].concat();
            std::fs::write(&path, &original).unwrap();
            let message = OperationJournal::open(&path).err().unwrap().to_string();
            assert!(message.contains("第 2 行"), "{message}");
            assert!(!message.contains("sensitive-path"));
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(
                std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
                1
            );
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn missing_newline_reserves_the_tombstone_and_does_not_wrap_ids() {
        let path = fixture();
        std::fs::write(
            &path,
            b"\n{\"schema\":1,\"deleted_record_id\":18446744073709551613}",
        )
        .unwrap();
        let journal = OperationJournal::open(&path).unwrap();
        assert!(std::fs::read(&path).unwrap().ends_with(b"}\n"));
        assert_eq!(journal.allocate_record_id().unwrap(), u64::MAX - 1);
        let paths = [(path.with_extension("a"), path.with_extension("b"))];
        assert!(journal
            .try_prepare_shell_handoff(2, FastCopyCmd::Copy, &paths, &path)
            .is_err());
        assert!(journal
            .begin_resolved(3, FastCopyCmd::Copy, &paths, &path)
            .is_err());
        assert_eq!(journal.inner.next_id.load(Ordering::Relaxed), u64::MAX);
        drop(journal);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn short_or_failed_reads_cannot_be_mistaken_for_clean_eof() {
        let prefix = b"{\"schema\":1,\"deleted_record_id\":6}\n";
        assert!(Replay::default()
            .prefix(prefix.as_slice(), prefix.len() as u64 + 1)
            .is_err());
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected"))
            }
        }
        assert!(Replay::default()
            .prefix(prefix.as_slice().chain(Failing), 100)
            .is_err());
    }
}
