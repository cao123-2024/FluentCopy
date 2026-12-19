//! Crash-tolerant operation ownership journal.
//!
//! Each line is a complete record snapshot. A process crash can leave only the final
//! line truncated; reopening keeps every earlier durable snapshot and ignores that tail.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

use crate::error::{Error, Result};
use crate::fastcopy::FastCopyCmd;
use crate::timing::TransferClock;
pub use crate::timing::TransferTiming;

const JOURNAL_SCHEMA: u16 = 1;

mod compact;
mod digest_walk;
mod replay;
mod lineage;
pub use lineage::HistoryRow;
use lineage::{history_endpoints, resolved_journal_items, MoveSources};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Prepared,
    Running,
    Verifying,
    Completed,
    RollingBack,
    RolledBack,
    Undoing,
    Undone,
    Redoing,
    Failed,
    NeedsAttention,
}

impl JournalState {
    fn can_transition_to(self, next: Self) -> bool {
        use JournalState::*;
        matches!(
            (self, next),
            (Prepared, Running | RollingBack | Failed | NeedsAttention)
                | (Running, Verifying | RollingBack | Failed | NeedsAttention)
                | (Verifying, Completed | RollingBack | Failed | NeedsAttention)
                | (Completed, Undoing | RollingBack | NeedsAttention)
                | (RollingBack, RolledBack | Failed | NeedsAttention)
                | (Undoing, Undone | Completed | Failed | NeedsAttention)
                | (Undone, Redoing | NeedsAttention)
                | (Redoing, Completed | Undone | Failed | NeedsAttention)
                | (NeedsAttention, RollingBack | Undoing | Failed)
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::RolledBack | Self::Undone | Self::Failed
        )
    }

    fn is_interrupted(self) -> bool {
        matches!(
            self,
            Self::Prepared
                | Self::Running
                | Self::Verifying
                | Self::RollingBack
                | Self::Undoing
                | Self::Redoing
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    InspectAndRollback,
    InspectInterruptedUndo,
    InspectInterruptedRestore,
    InspectReplacement,
    InspectHandoff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryMetadata {
    pub interrupted_state: JournalState,
    pub detected_at_ms: u64,
    pub action: RecoveryAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryItem {
    pub record_id: u64,
    pub interrupted_state: JournalState,
    pub detected_at_ms: u64,
    pub action: RecoveryAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionPeriod {
    OneDay,
    SevenDays,
    ThirtyDays,
    NinetyDays,
    Forever,
}

impl RetentionPeriod {
    fn duration_ms(self) -> Option<u64> {
        let days = match self {
            Self::OneDay => 1,
            Self::SevenDays => 7,
            Self::ThirtyDays => 30,
            Self::NinetyDays => 90,
            Self::Forever => return None,
        };
        Some(days * 24 * 60 * 60 * 1_000)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub removed_ids: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalItem {
    pub lineage_id: String,
    /// Set when this leg's source differs from the original lineage path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    pub original_path: PathBuf,
    pub current_path: PathBuf,
    pub target_path: PathBuf,
    pub previous_record_id: Option<u64>,
    /// A later completed leg was removed by retention. This is not a live endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continuation_pruned: bool,
    #[serde(default)]
    pub fingerprint: Option<TreeFingerprint>,
    #[serde(default)]
    pub file_identity: Option<FileIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeFingerprint {
    pub file_count: u64,
    pub directory_count: u64,
    pub total_bytes: u64,
    pub metadata_digest: u64,
    /// Missing on older records: never treat metadata alone as safe for destructive undo.
    #[serde(default)]
    pub content_digest: Option<[u8; 32]>,
}

/// Stable Windows filesystem identity queried from an open file/directory handle.
///
/// The path and tree fingerprint protect content, while this value prevents a different
/// object recreated at the same path from being mistaken for the managed target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub volume_serial_number: u64,
    pub file_id: [u8; 16],
}

pub(crate) struct VerifiedTransferTarget {
    pub path: PathBuf,
    pub identity: FileIdentity,
    /// Bound before publication for staged copies, or checked against the
    /// original content and Shell receipt for Windows copies. Never substitute
    /// a fresh snapshot of an already visible directory for this proof.
    pub verified_fingerprint: Option<TreeFingerprint>,
}

/// Distinguish the actual write path from the configured engine and from
/// the backend implementation used to coordinate cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEngine {
    FastCopy,
    WindowsSemantic,
    SameVolumeMove,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionInfo {
    pub engine: Option<ExecutionEngine>,
    pub reason: String,
    pub fallback: bool,
}

impl ExecutionInfo {
    pub(crate) fn selected(engine: ExecutionEngine, reason: &str) -> Self {
        Self {
            engine: Some(engine),
            reason: reason.into(),
            fallback: false,
        }
    }

    pub(crate) fn fallback(engine: ExecutionEngine, reason: &str) -> Self {
        Self {
            engine: Some(engine),
            reason: reason.into(),
            fallback: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: u64,
    pub task_id: u64,
    pub command: FastCopyCmd,
    pub destination: PathBuf,
    pub items: Vec<JournalItem>,
    pub state: JournalState,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub error: Option<String>,
    #[serde(default)]
    pub recovery: Option<RecoveryMetadata>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff_pending: bool,
    #[serde(default)]
    pub replacement_risk: bool,
    /// Proposed before the first write. Recovery may display this, never
    /// infer ownership or authorize deletion from a path in a journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_stage: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TransferTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UndoAction {
    RemoveCopy {
        path: PathBuf,
        lineage_id: String,
    },
    RestoreMove {
        from: PathBuf,
        to: PathBuf,
        lineage_id: String,
    },
    ReapplyCopy {
        from: PathBuf,
        to: PathBuf,
        lineage_id: String,
    },
    ReapplyMove {
        from: PathBuf,
        to: PathBuf,
        lineage_id: String,
    },
}

impl UndoAction {
    pub(crate) fn is_stationary_move(&self) -> bool {
        matches!(
            self,
            Self::RestoreMove { from, to, .. } | Self::ReapplyMove { from, to, .. }
                if from == to
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryDirection {
    Undo,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoConflictKind {
    RecordNotCompleted,
    ChainInterrupted,
    OriginalOccupied,
    ContentChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoConflict {
    pub lineage_id: Option<String>,
    pub kind: UndoConflictKind,
    pub path: Option<PathBuf>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoPlan {
    pub record_id: u64,
    pub direction: HistoryDirection,
    pub actions: Vec<UndoAction>,
    pub conflicts: Vec<UndoConflict>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEnvelope {
    schema: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<OperationRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    records: Vec<OperationRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deleted_record_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deleted_record_ids: Vec<u64>,
}

#[derive(Default)]
struct JournalData {
    records: BTreeMap<u64, OperationRecord>,
}

struct JournalWriter {
    file: File,
    needs_recovery: bool,
}

impl JournalWriter {
    fn ensure_ready(&self) -> Result<()> {
        if self.needs_recovery {
            return Err(Error::Other(
                "operation journal must be reopened after a failed append".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct OperationJournal {
    inner: Arc<JournalInner>,
}

struct JournalInner {
    path: PathBuf,
    compacting: std::sync::atomic::AtomicBool,
    /// Serialize envelopes and retain the writable handle for the life of the journal.
    writer: Mutex<JournalWriter>,
    data: Mutex<JournalData>,
    next_id: AtomicU64,
}

static OPEN_JOURNALS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<JournalInner>>>> = OnceLock::new();

impl OperationJournal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| Error::Other("operation journal path requires a filename".into()))?;
        std::fs::create_dir_all(parent)?;
        let mut journals = OPEN_JOURNALS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = match std::fs::canonicalize(path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::canonicalize(parent)?.join(name)
            }
            Err(error) => return Err(error.into()),
        };
        journals.retain(|_, journal| journal.strong_count() != 0);
        if let Some(inner) = journals.get(&path).and_then(Weak::upgrade) {
            return Ok(Self { inner });
        }
        // Acquire the sole writer before recovery. Another service may inspect
        // the file, but must not rewrite a running transfer's journal.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
            .open(&path)?;
        let (data, next_id) = replay::load(&path, &mut file)?;
        let journal = Self {
            inner: Arc::new(JournalInner {
                path: path.clone(),
                compacting: std::sync::atomic::AtomicBool::new(false),
                writer: Mutex::new(JournalWriter {
                    file,
                    needs_recovery: false,
                }),
                data: Mutex::new(data),
                next_id: AtomicU64::new(next_id),
            }),
        };
        journal.converge_interrupted_records()?;
        journals.insert(path, Arc::downgrade(&journal.inner));
        Ok(journal)
    }

    fn allocate_record_id(&self) -> Result<u64> {
        self.inner
            .next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| next.checked_add(1))
            .map_err(|_| Error::Other("操作日志编号已耗尽，无法安全创建新记录".into()))
    }

    pub fn begin(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        sources: &[PathBuf],
        destination: &Path,
    ) -> Result<OperationRecord> {
        let resolved = sources
            .iter()
            .map(|source| {
                let name = source.file_name().ok_or_else(|| {
                    Error::InvalidSource(format!(
                        "source has no final path component: {}",
                        source.display()
                    ))
                })?;
                Ok((source.clone(), destination.join(name)))
            })
            .collect::<Result<Vec<_>>>()?;
        self.begin_resolved(task_id, command, &resolved, destination)
    }

    pub fn begin_resolved(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        resolved: &[(PathBuf, PathBuf)],
        destination: &Path,
    ) -> Result<OperationRecord> {
        self.begin_resolved_with_sync(task_id, command, resolved, destination, true)
    }

    /// Prepare an ownership record without forcing a physical disk flush on the
    /// caller's thread. The bytes are already handed to the Windows file cache,
    /// so a process crash remains recoverable. Call `sync_storage` before
    /// starting file work that requires the record to survive power loss.
    pub fn begin_resolved_buffered(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        resolved: &[(PathBuf, PathBuf)],
        destination: &Path,
    ) -> Result<OperationRecord> {
        self.begin_resolved_with_sync(task_id, command, resolved, destination, false)
    }

    /// Record the requested paths before the Shell can claim the batch. Do not
    /// wait for journal locks, probe files or force a disk flush on this path.
    pub fn try_prepare_shell_handoff(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        requested: &[(PathBuf, PathBuf)],
        destination: &Path,
    ) -> Result<u64> {
        validate_operation_paths(command, requested)?;
        let id = self.allocate_record_id()?;
        let now = now_ms();
        let mut data = self.inner.data.try_lock().map_err(|_| {
            Error::Other("operation journal is busy; leave the request with Windows".into())
        })?;
        let record = OperationRecord {
            id,
            task_id,
            command,
            destination: destination.to_path_buf(),
            items: requested
                .iter()
                .enumerate()
                .map(|(index, (source, target))| new_journal_item(id, index, source, target))
                .collect(),
            state: JournalState::Prepared,
            created_at_ms: now,
            updated_at_ms: now,
            error: None,
            recovery: None,
            handoff_pending: true,
            replacement_risk: false,
            planned_stage: None,
            timing: None,
            execution: None,
        };
        let bytes = journal_envelope_bytes(&JournalEnvelope {
            schema: JOURNAL_SCHEMA,
            record: Some(record.clone()),
            records: Vec::new(),
            deleted_record_id: None,
            deleted_record_ids: Vec::new(),
        })?;
        let mut writer = self.inner.writer.try_lock().map_err(|_| {
            Error::Other("operation journal writer is busy; leave the request with Windows".into())
        })?;
        writer.append(|file| file.write_all(&bytes))?;
        data.records.insert(id, record);
        Ok(id)
    }

    /// Replace the provisional paths after conflict resolution. The resolved
    /// operation must reach stable storage before any file transfer may start.
    pub fn confirm_shell_handoff(
        &self,
        id: u64,
        resolved: &[(PathBuf, PathBuf)],
    ) -> Result<()> {
        self.confirm_resolved_handoff(id, resolved, false)
    }

    pub(crate) fn confirm_resolved_handoff(
        &self,
        id: u64,
        resolved: &[(PathBuf, PathBuf)],
        replacement_risk: bool,
    ) -> Result<()> {
        let command = {
            let data = self.inner.data.lock().unwrap_or_else(|error| error.into_inner());
            pending_handoff(&data, id)?.command
        };
        validate_operation_paths(command, resolved)?;
        let sources = if replacement_risk {
            MoveSources::default()
        } else {
            self.move_sources(command, resolved)
        };
        let mut data = self.inner.data.lock().unwrap_or_else(|error| error.into_inner());
        let mut record = pending_handoff(&data, id)?.clone();
        record.replacement_risk = replacement_risk;
        // No earlier or later move may undo across a merge without a backup.
        record.items = resolved_journal_items(&data.records, id, sources, resolved);
        record.handoff_pending = false;
        record.updated_at_ms = now_ms();
        self.append_snapshot(&record)?;
        data.records.insert(id, record);
        Ok(())
    }

    pub fn discard_shell_handoff(&self, id: u64) -> Result<()> {
        let mut data = self.inner.data.lock().unwrap_or_else(|error| error.into_inner());
        pending_handoff(&data, id)?;
        self.append_tombstones(&[id])?;
        data.records.remove(&id);
        Ok(())
    }

    fn begin_resolved_with_sync(
        &self,
        task_id: u64,
        command: FastCopyCmd,
        resolved: &[(PathBuf, PathBuf)],
        destination: &Path,
        sync_data: bool,
    ) -> Result<OperationRecord> {
        validate_operation_paths(command, resolved)?;
        let sources = self.move_sources(command, resolved);
        let id = self.allocate_record_id()?;
        let now = now_ms();
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let items = resolved_journal_items(&data.records, id, sources, resolved);
        let record = OperationRecord {
            id,
            task_id,
            command,
            destination: destination.to_path_buf(),
            items,
            state: JournalState::Prepared,
            created_at_ms: now,
            updated_at_ms: now,
            error: None,
            recovery: None,
            handoff_pending: false,
            replacement_risk: false,
            planned_stage: None,
            timing: None,
            execution: None,
        };
        self.append_snapshot_with_sync(&record, sync_data)?;
        data.records.insert(id, record.clone());
        Ok(record)
    }

    /// Force every previously buffered journal append to stable storage. This is
    /// intentionally called only after Explorer has transferred ownership.
    pub fn sync_storage(&self) -> Result<()> {
        let writer = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writer.ensure_ready()?;
        writer.file.sync_data()?;
        Ok(())
    }

    pub(crate) fn start_transfer(&self, id: u64, stage: Option<&Path>) -> Result<()> {
        self.begin_stage_step(id, stage, JournalState::Running)
    }

    /// A stop can win the task lock just after Completed was persisted and
    /// cleared planned_stage. Re-record the proposed path in the rollback
    /// intent itself, before the directory can be recreated or reused.
    pub(crate) fn start_staged_rollback(&self, id: u64, stage: &Path) -> Result<()> {
        self.begin_stage_step(id, Some(stage), JournalState::RollingBack)
    }

    fn begin_stage_step(&self, id: u64, stage: Option<&Path>, next_state: JournalState) -> Result<()> {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let record = data
            .records
            .get_mut(&id)
            .ok_or_else(|| Error::Other(format!("missing transfer record {id}")))?;
        let allowed = match next_state {
            JournalState::Running => record.state == JournalState::Prepared,
            JournalState::RollingBack => {
                record.state == JournalState::Completed
                    || (record.state == JournalState::Verifying
                        && record.planned_stage.as_deref() == stage)
            }
            _ => false,
        };
        if !allowed || record.handoff_pending {
            return Err(Error::Other("当前传输记录无法开始所请求的操作".into()));
        }
        if let Some(stage) = stage {
            if record.command != FastCopyCmd::Copy
                || record.replacement_risk
                || stage.parent() != Some(record.destination.as_path())
                || !stage
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".fluentcopy-stage-"))
            {
                return Err(Error::Other("无法确认本次任务的私有暂存计划".into()));
            }
        }
        let mut next = record.clone();
        next.state = next_state;
        next.planned_stage = stage.map(Path::to_owned);
        next.updated_at_ms = now_ms();
        // Store the recovery path in the existing pre-write durable snapshot.
        self.append_snapshot(&next)?;
        *record = next;
        Ok(())
    }

    pub fn transition(
        &self,
        id: u64,
        next: JournalState,
        error: Option<String>,
    ) -> Result<OperationRecord> {
        self.transition_with_undo_capture(id, next, error, true, None, None)
    }

    /// Completes an initial transfer while letting the caller avoid the recursive
    /// tree fingerprint when safe undo is disabled. A cheap File ID is still kept
    /// so later managed moves cannot attach an unrelated object to this lineage.
    pub fn transition_completed(
        &self,
        id: u64,
        capture_undo_material: bool,
    ) -> Result<OperationRecord> {
        self.transition_with_undo_capture(
            id,
            JournalState::Completed,
            None,
            capture_undo_material,
            None,
            None,
        )
    }

    /// Completes a managed transfer only if its verified outputs still occupy
    /// the recorded paths. Never adopt a different object as an undo target.
    pub(crate) fn transition_verified_completion(
        &self,
        id: u64,
        capture_undo_material: bool,
        targets: &[VerifiedTransferTarget],
        clock: Option<TransferClock>,
    ) -> Result<OperationRecord> {
        self.transition_with_undo_capture(
            id,
            JournalState::Completed,
            None,
            capture_undo_material,
            Some(targets),
            clock,
        )
    }

    fn transition_with_undo_capture(
        &self,
        id: u64,
        next: JournalState,
        error: Option<String>,
        capture_undo_material: bool,
        verified_targets: Option<&[VerifiedTransferTarget]>,
        clock: Option<TransferClock>,
    ) -> Result<OperationRecord> {
        let data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current =
            data.records.get(&id).cloned().ok_or_else(|| {
                Error::Other(format!("operation journal record {id} was not found"))
            })?;
        if !current.state.can_transition_to(next)
            || (current.handoff_pending
                && !matches!(next, JournalState::NeedsAttention | JournalState::Failed))
        {
            return Err(Error::Other(format!(
                "journal record {id} cannot transition from {:?} to {next:?}",
                current.state
            )));
        }
        let related_ids = if matches!(current.state, JournalState::Undoing | JournalState::Redoing)
            && matches!(next, JournalState::Failed | JournalState::NeedsAttention)
        {
            related_chain_record_ids(&data.records, &current, current.state)
        } else {
            vec![id]
        };
        let mut originals = Vec::with_capacity(related_ids.len());
        for related_id in related_ids {
            let related = data.records.get(&related_id).cloned().ok_or_else(|| {
                Error::Other(format!(
                    "operation journal record {related_id} disappeared during transition"
                ))
            })?;
            if !related.state.can_transition_to(next) {
                return Err(Error::Other(format!(
                    "journal record {related_id} cannot transition from {:?} to {next:?}",
                    related.state
                )));
            }
            originals.push(related);
        }
        // Content capture can read gigabytes or wait for a network filesystem.
        // Never hold the process-wide journal lock while doing that optional work.
        drop(data);
        let mut candidates = Vec::with_capacity(originals.len());
        for original in &originals {
            candidates.push(transition_candidate(
                original.clone(),
                next,
                error.clone(),
                now_ms(),
                FileSnapshotUpdate::Refresh {
                    capture_undo_material,
                    verified_targets,
                },
            )?);
        }
        let timestamp = now_ms();
        for candidate in &mut candidates {
            if let Some(clock) = clock {
                candidate.timing = clock.snapshot();
            }
            candidate.updated_at_ms = timestamp;
        }
        self.commit_transition_snapshots(&originals, &candidates)?;
        candidates
            .into_iter()
            .find(|candidate| candidate.id == id)
            .ok_or_else(|| Error::Other(format!("journal transition lost record {id}")))
    }

    fn commit_transition_snapshots(
        &self,
        originals: &[OperationRecord],
        candidates: &[OperationRecord],
    ) -> Result<()> {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(original) = originals
            .iter()
            .find(|record| data.records.get(&record.id) != Some(*record))
        {
            return Err(Error::Other(format!(
                "journal record {} changed while preparing its transition; stale state was not committed",
                original.id
            )));
        }
        self.append_snapshots(candidates)?;
        for candidate in candidates {
            data.records.insert(candidate.id, candidate.clone());
        }
        Ok(())
    }

    /// Replaces the planned destination names with the objects that the managed Shell
    /// operation actually created.  Windows may choose a collision-safe name such as
    /// `name (2).txt`; persisting that path before `Completed` prevents a later undo from
    /// touching an older object that already occupied the requested name.
    pub fn replace_resolved_targets(
        &self,
        id: u64,
        resolved_targets: &[PathBuf],
    ) -> Result<OperationRecord> {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current =
            data.records.get(&id).cloned().ok_or_else(|| {
                Error::Other(format!("operation journal record {id} was not found"))
            })?;
        if !matches!(
            current.state,
            JournalState::Running | JournalState::Verifying
        ) {
            return Err(Error::Other(format!(
                "journal record {id} cannot resolve targets while {:?}",
                current.state
            )));
        }
        if current.items.len() != resolved_targets.len() {
            return Err(Error::Other(format!(
                "journal record {id} expected {} resolved targets, received {}",
                current.items.len(),
                resolved_targets.len()
            )));
        }
        if resolved_targets.iter().any(|path| !path.is_absolute()) {
            return Err(Error::Other(
                "resolved journal targets must be absolute paths".to_string(),
            ));
        }

        let mut normalized = std::collections::BTreeSet::new();
        for path in resolved_targets {
            let key = path.to_string_lossy().replace('/', "\\").to_lowercase();
            if !normalized.insert(key) {
                return Err(Error::Other(
                    "resolved journal targets contain duplicate paths".to_string(),
                ));
            }
        }

        let mut updated = current;
        for (item, resolved_target) in updated.items.iter_mut().zip(resolved_targets) {
            item.target_path = resolved_target.clone();
        }
        updated.updated_at_ms = now_ms();
        self.append_snapshot(&updated)?;
        data.records.insert(id, updated.clone());
        Ok(updated)
    }

    /// Attach the observed route to the next normal journal snapshot. During
    /// an abrupt exit a running record can lack this optional information.
    /// Never issue an extra flush in the transfer path for display metadata.
    pub(crate) fn note_execution(&self, id: u64, execution: &ExecutionInfo) {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(record) = data.records.get_mut(&id) {
            if record.state == JournalState::Running && !record.handoff_pending {
                record.execution = Some(execution.clone());
            }
        }
    }

    pub fn get(&self, id: u64) -> Option<OperationRecord> {
        self.inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .get(&id)
            .cloned()
    }

    pub fn records(&self) -> Vec<OperationRecord> {
        self.inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .values()
            .rev()
            .cloned()
            .collect()
    }

    /// Returns the records changed together by a history action at their current state.
    pub fn related_history_record_ids(&self, record_id: u64) -> Result<Vec<u64>> {
        let data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let selected = data.records.get(&record_id).ok_or_else(|| {
            Error::Other(format!(
                "operation journal record {record_id} was not found"
            ))
        })?;
        Ok(related_chain_record_ids(
            &data.records,
            selected,
            selected.state,
        ))
    }

    pub fn recovery_items(&self) -> Vec<RecoveryItem> {
        self.inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .values()
            .filter_map(|record| {
                record.recovery.as_ref().map(|recovery| RecoveryItem {
                    record_id: record.id,
                    interrupted_state: recovery.interrupted_state,
                    detected_at_ms: recovery.detected_at_ms,
                    action: recovery.action,
                })
            })
            .collect()
    }

    pub fn prune_terminal_records(
        &self,
        retention: RetentionPeriod,
        current_time_ms: u64,
    ) -> Result<PruneReport> {
        self.prune_terminal_records_with_limit(retention, current_time_ms, usize::MAX)
    }

    pub fn prune_terminal_records_with_limit(
        &self,
        retention: RetentionPeriod,
        current_time_ms: u64,
        maximum_terminal_records: usize,
    ) -> Result<PruneReport> {
        let cutoff = retention
            .duration_ms()
            .map(|duration_ms| current_time_ms.saturating_sub(duration_ms));
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut terminal = data
            .records
            .iter()
            .filter(|(_, record)| record.state.is_terminal())
            .map(|(id, record)| (*id, record.updated_at_ms))
            .collect::<Vec<_>>();
        terminal.sort_by_key(|(id, updated_at)| (*updated_at, *id));
        let excess = terminal.len().saturating_sub(maximum_terminal_records);
        let mut removed_ids = terminal
            .iter()
            .enumerate()
            .filter_map(|(index, (id, updated_at))| {
                (index < excess || cutoff.is_some_and(|cutoff| *updated_at <= cutoff))
                    .then_some(*id)
            })
            .collect::<Vec<_>>();
        removed_ids.sort_unstable();
        removed_ids.dedup();
        let updates = lineage::cut_parents(&data.records, &removed_ids);
        if updates.is_empty() {
            self.append_tombstones(&removed_ids)?;
        } else {
            let envelope = JournalEnvelope {
                schema: JOURNAL_SCHEMA,
                record: None,
                records: updates,
                deleted_record_id: None,
                deleted_record_ids: removed_ids.clone(),
            };
            self.append_envelope(&envelope, true)?;
            for record in envelope.records {
                data.records.insert(record.id, record);
            }
        }
        for id in &removed_ids {
            data.records.remove(id);
        }
        Ok(PruneReport { removed_ids })
    }

    fn history_records(&self, record_id: u64) -> Result<BTreeMap<u64, OperationRecord>> {
        let data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let selected = data.records.get(&record_id).ok_or_else(|| {
            Error::Other(format!(
                "operation journal record {record_id} was not found"
            ))
        })?;
        if !matches!(selected.command, FastCopyCmd::Copy | FastCopyCmd::Move)
            || selected.items.is_empty()
        {
            return Err(Error::Other(
                "这条历史记录缺少可核验的复制或移动项目".into(),
            ));
        }
        // File checks may block on removable drives. Clone only the affected
        // chain and release the journal lock before any filesystem access.
        Ok(
            related_chain_record_ids(&data.records, selected, selected.state)
                .into_iter()
                .map(|id| (id, data.records[&id].clone()))
                .collect(),
        )
    }

    pub fn plan_undo(&self, record_id: u64) -> Result<UndoPlan> {
        let records = self.history_records(record_id)?;
        Self::build_undo_plan(&records, record_id, HistoryCheck::Preview)
    }

    fn build_undo_plan(
        records: &BTreeMap<u64, OperationRecord>,
        record_id: u64,
        check: HistoryCheck,
    ) -> Result<UndoPlan> {
        let record = &records[&record_id];
        if record.replacement_risk {
            return Err(Error::Other("替换或合并未保存原件备份，不能安全撤销或恢复".into()));
        }
        let direction = match (record.state, check) {
            (JournalState::Completed, _) | (JournalState::Undoing, HistoryCheck::Execution) => {
                HistoryDirection::Undo
            }
            (JournalState::Undone, _) | (JournalState::Redoing, HistoryCheck::Execution) => {
                HistoryDirection::Restore
            }
            _ => {
                return Ok(UndoPlan {
                    record_id,
                    direction: HistoryDirection::Undo,
                    actions: Vec::new(),
                    conflicts: vec![UndoConflict {
                        lineage_id: None,
                        kind: UndoConflictKind::RecordNotCompleted,
                        path: None,
                        message: "这条记录当前无法执行，请刷新后再操作".to_string(),
                    }],
                });
            }
        };
        let mut plan = UndoPlan {
            record_id,
            direction,
            actions: Vec::with_capacity(record.items.len()),
            conflicts: Vec::new(),
        };
        if let Some(conflict) = mixed_lineage_batch_conflict(records, record, record.state) {
            plan.conflicts.push(conflict);
            return Ok(plan);
        }
        let endpoints = match history_endpoints(records, record) {
            Ok(endpoints) => endpoints,
            Err(conflict) => {
                plan.conflicts.push(conflict);
                return Ok(plan);
            }
        };
        let mut seen = HashSet::new();
        for item in &record.items {
            if !seen.insert(&item.lineage_id) {
                return Err(Error::Other("历史操作中存在重复项目".into()));
            }
            let endpoint = endpoints[item.lineage_id.as_str()];
            let action = claimed_history_action(record.command, direction, endpoint);
            // A confirmed preview gets a full file check in the worker immediately
            // before Shell execution. Claiming it only compares the durable route.
            if check != HistoryCheck::Confirm {
                if let Some(conflict) = history_path_conflict(endpoint, &action) {
                    plan.conflicts.push(conflict);
                    continue;
                }
            }
            plan.actions.push(action);
        }
        Ok(plan)
    }

    /// Rebuild the complete route from the journal at the execution boundary.
    /// No client-supplied source, target or subset can be executed directly.
    pub fn validate_undo_for_execution(&self, plan: &UndoPlan) -> Result<UndoPlan> {
        if !plan.conflicts.is_empty() {
            return Ok(plan.clone());
        }
        let records = self.history_records(plan.record_id)?;
        let checked = Self::build_undo_plan(&records, plan.record_id, HistoryCheck::Execution)?;
        if checked.conflicts.is_empty() && checked != *plan {
            return Err(Error::Other(
                "执行前历史操作路径或方向已变更，请重新预览".into(),
            ));
        }
        Ok(checked)
    }

    /// The service supplies Shell receipts. Journal-only callers can still
    /// verify a completed action against its recorded paths and content.
    pub fn verify_history_action_result(&self, plan: &UndoPlan) -> Result<()> {
        self.history_result(plan.record_id, Some(plan), None)
            .map(|_| ())
    }

    fn history_result(
        &self,
        record_id: u64,
        plan: Option<&UndoPlan>,
        receipts: Option<&[Option<FileIdentity>]>,
    ) -> Result<(Vec<OperationRecord>, Vec<OperationRecord>)> {
        let records = self.history_records(record_id)?;
        let selected = &records[&record_id];
        let (direction, next) = match selected.state {
            JournalState::Undoing => (HistoryDirection::Undo, JournalState::Undone),
            JournalState::Redoing => (HistoryDirection::Restore, JournalState::Completed),
            state => {
                return Err(Error::Other(format!(
                    "历史记录 {record_id} 状态已变更为 {state:?}"
                )))
            }
        };
        if selected.items.is_empty()
            || plan.is_some_and(|plan| {
                !plan.conflicts.is_empty()
                    || plan.direction != direction
                    || plan.actions.len() != selected.items.len()
            })
        {
            return Err(Error::Other("历史操作与已确认的计划不一致".into()));
        }

        // Each lineage has exactly one live endpoint. Intermediate paths can
        // now belong to unrelated files. Never inspect or adopt those paths.
        let latest = history_endpoints(&records, selected)
            .map_err(|conflict| Error::Other(conflict.message))?;
        let mut results = BTreeMap::new();
        let mut callbacks = receipts.map(|items| items.iter());
        for (index, item) in selected.items.iter().enumerate() {
            let endpoint = latest[item.lineage_id.as_str()];
            let action = claimed_history_action(selected.command, direction, endpoint);
            if plan.is_some_and(|plan| plan.actions[index] != action) {
                return Err(Error::Other("历史操作路径与已确认的计划不一致".into()));
            }
            let receipt = match &mut callbacks {
                Some(items) if !action.is_stationary_move() => Some(
                    *items
                        .next()
                        .ok_or_else(|| Error::Other("Windows 未返回所有历史操作的结果".into()))?,
                ),
                _ => None,
            };
            let result = capture_history_result(endpoint, &action, receipt)?;
            if results.insert(&item.lineage_id, result).is_some() {
                return Err(Error::Other("历史操作中存在重复项目".into()));
            }
        }
        if callbacks.is_some_and(|mut items| items.next().is_some()) {
            return Err(Error::Other("Windows 返回了计划以外的操作结果".into()));
        }

        let timestamp = now_ms();
        let mut candidates = Vec::with_capacity(records.len());
        for original in records.values() {
            let mut candidate = transition_candidate(
                original.clone(),
                next,
                None,
                timestamp,
                FileSnapshotUpdate::Preserve,
            )?;
            for item in &mut candidate.items {
                let result = results
                    .get(&item.lineage_id)
                    .ok_or_else(|| Error::Other("同批历史记录包含未核验的项目".into()))?;
                item.current_path.clone_from(&result.path);
                item.fingerprint = result.fingerprint;
                item.file_identity = result.identity;
            }
            candidates.push(candidate);
        }
        Ok((records.into_values().collect(), candidates))
    }

    pub fn begin_undo(&self, record_id: u64) -> Result<UndoPlan> {
        self.begin_matching_undo(record_id, None)
    }

    pub(crate) fn begin_matching_undo(
        &self,
        record_id: u64,
        expected_plan: Option<&UndoPlan>,
    ) -> Result<UndoPlan> {
        let records = self.history_records(record_id)?;
        let check = if expected_plan.is_some() {
            HistoryCheck::Confirm
        } else {
            HistoryCheck::Preview
        };
        let plan = Self::build_undo_plan(&records, record_id, check)?;
        if !plan.conflicts.is_empty() {
            return Ok(plan);
        }
        if expected_plan.is_some_and(|expected| *expected != plan) {
            return Err(Error::Other(
                "确认期间操作方向或文件路径已变化，请重新预览".into(),
            ));
        }
        if plan.actions.is_empty() {
            return Err(Error::Other("这条记录没有可执行的文件操作".into()));
        }

        // Recheck membership as well as individual records. A new B -> C link
        // can finish while the user is confirming an older A -> B preview.
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let selected = &records[&record_id];
        let related = related_chain_record_ids(&data.records, selected, selected.state);
        if related.len() != records.len()
            || records
                .iter()
                .any(|(id, record)| data.records.get(id) != Some(record))
        {
            return Err(Error::Other("核验期间传输记录已变化，请重新预览".into()));
        }
        let next = match plan.direction {
            HistoryDirection::Undo => JournalState::Undoing,
            HistoryDirection::Restore => JournalState::Redoing,
        };
        let timestamp = now_ms();
        let claimed = records
            .into_values()
            .map(|record| {
                transition_candidate(record, next, None, timestamp, FileSnapshotUpdate::Preserve)
            })
            .collect::<Result<Vec<_>>>()?;
        self.append_snapshots(&claimed)?;
        for record in claimed {
            data.records.insert(record.id, record);
        }
        Ok(plan)
    }

    pub fn complete_undo(&self, record_id: u64) -> Result<()> {
        let (originals, candidates) = self.history_result(record_id, None, None)?;
        self.commit_transition_snapshots(&originals, &candidates)
    }

    pub(crate) fn history_source_identities(&self, plan: &UndoPlan) -> Result<Vec<FileIdentity>> {
        let records = self.history_records(plan.record_id)?;
        let record = &records[&plan.record_id];
        let endpoints = history_endpoints(&records, record)
            .map_err(|conflict| Error::Other(conflict.message))?;
        let mut identities = Vec::new();
        for item in &record.items {
            let endpoint = endpoints[item.lineage_id.as_str()];
            let action = claimed_history_action(record.command, plan.direction, endpoint);
            if !action.is_stationary_move() {
                identities.push(
                    endpoint
                        .file_identity
                        .ok_or_else(|| Error::Other("无法确认历史操作的源文件身份".into()))?,
                );
            }
        }
        Ok(identities)
    }

    pub(crate) fn complete_shell_history(
        &self,
        plan: &UndoPlan,
        receipts: &[Option<FileIdentity>],
    ) -> Result<()> {
        let (originals, candidates) =
            self.history_result(plan.record_id, Some(plan), Some(receipts))?;
        self.commit_transition_snapshots(&originals, &candidates)
    }

    pub fn abort_history_action(
        &self,
        record_id: u64,
        direction: HistoryDirection,
        filesystem_unchanged: bool,
        error: String,
    ) -> Result<()> {
        let (expected, stable) = match direction {
            HistoryDirection::Undo => (JournalState::Undoing, JournalState::Completed),
            HistoryDirection::Restore => (JournalState::Redoing, JournalState::Undone),
        };
        let next = if filesystem_unchanged {
            stable
        } else {
            JournalState::NeedsAttention
        };
        // Failure may precede any of our writes. Re-reading the paths here
        // would adopt the external edits that made execution unsafe.
        self.transition_related_chain(
            record_id,
            expected,
            next,
            Some(error),
            FileSnapshotUpdate::Preserve,
        )?;
        Ok(())
    }

    fn transition_related_chain(
        &self,
        record_id: u64,
        expected: JournalState,
        next: JournalState,
        error: Option<String>,
        files: FileSnapshotUpdate<'_>,
    ) -> Result<Vec<u64>> {
        let data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let selected = data.records.get(&record_id).ok_or_else(|| {
            Error::Other(format!(
                "operation journal record {record_id} was not found"
            ))
        })?;
        if selected.state != expected {
            return Err(Error::Other(format!(
                "operation journal record {record_id} is {:?}, expected {expected:?}",
                selected.state
            )));
        }
        let related = related_chain_record_ids(&data.records, selected, expected);
        if related.is_empty() {
            return Err(Error::Other(format!(
                "operation journal record {record_id} has no related records in {expected:?}"
            )));
        }
        let mut originals = Vec::with_capacity(related.len());
        for related_id in &related {
            let record = data.records.get(related_id).cloned().ok_or_else(|| {
                Error::Other(format!(
                    "operation journal record {related_id} disappeared during chain transition"
                ))
            })?;
            if !record.state.can_transition_to(next) {
                return Err(Error::Other(format!(
                    "journal record {related_id} cannot transition from {:?} to {next:?}",
                    record.state
                )));
            }
            originals.push(record);
        }
        drop(data);
        let mut candidates = Vec::with_capacity(originals.len());
        for original in &originals {
            candidates.push(transition_candidate(
                original.clone(),
                next,
                error.clone(),
                now_ms(),
                files,
            )?);
        }
        let timestamp = now_ms();
        for candidate in &mut candidates {
            candidate.updated_at_ms = timestamp;
        }
        self.commit_transition_snapshots(&originals, &candidates)?;
        Ok(related)
    }

    fn converge_interrupted_records(&self) -> Result<()> {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let detected_at_ms = now_ms();
        let candidates = data
            .records
            .values()
            .filter(|record| record.state.is_interrupted())
            .cloned()
            .map(|mut record| {
                let interrupted_state = record.state;
                let action = match interrupted_state {
                    _ if record.handoff_pending => RecoveryAction::InspectHandoff,
                    _ if record.replacement_risk => RecoveryAction::InspectReplacement,
                    JournalState::Undoing => RecoveryAction::InspectInterruptedUndo,
                    JournalState::Redoing => RecoveryAction::InspectInterruptedRestore,
                    _ => RecoveryAction::InspectAndRollback,
                };
                record.state = JournalState::NeedsAttention;
                record.updated_at_ms = detected_at_ms;
                record.error = Some(match action {
                    RecoveryAction::InspectHandoff =>
                        "上次退出发生在传输接管或准备期间。请核对源文件和预定目标，再决定是否重试。",
                    RecoveryAction::InspectReplacement =>
                        "替换或合并期间退出，原件没有备份。请先核对两边的内容，不能自动还原。",
                    RecoveryAction::InspectAndRollback =>
                        "上次传输未完成，请核对源文件及目标，确认前保留现有文件。",
                    RecoveryAction::InspectInterruptedUndo =>
                        "FluentCopy 上次退出时撤销尚未结束；请检查首尾位置后继续处理",
                    RecoveryAction::InspectInterruptedRestore =>
                        "FluentCopy 上次退出时恢复传输尚未结束；请检查首尾位置后继续处理",
                }.to_string());
                record.recovery = Some(RecoveryMetadata {
                    interrupted_state,
                    detected_at_ms,
                    action,
                });
                record
            })
            .collect::<Vec<_>>();
        self.append_snapshots(&candidates)?;
        for candidate in candidates {
            data.records.insert(candidate.id, candidate);
        }
        Ok(())
    }

    fn append_snapshot(&self, record: &OperationRecord) -> Result<()> {
        self.append_snapshots(std::slice::from_ref(record))
    }

    fn append_snapshot_with_sync(&self, record: &OperationRecord, sync_data: bool) -> Result<()> {
        self.append_snapshots_with_sync(std::slice::from_ref(record), sync_data)
    }

    fn append_snapshots(&self, records: &[OperationRecord]) -> Result<()> {
        self.append_snapshots_with_sync(records, true)
    }

    fn append_snapshots_with_sync(
        &self,
        records: &[OperationRecord],
        sync_data: bool,
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let envelope = JournalEnvelope {
            schema: JOURNAL_SCHEMA,
            record: (records.len() == 1).then(|| records[0].clone()),
            records: if records.len() > 1 {
                records.to_vec()
            } else {
                Vec::new()
            },
            deleted_record_id: None,
            deleted_record_ids: Vec::new(),
        };
        self.append_envelope(&envelope, sync_data)
    }

    fn append_tombstones(&self, record_ids: &[u64]) -> Result<()> {
        if record_ids.is_empty() {
            return Ok(());
        }
        let envelope = JournalEnvelope {
            schema: JOURNAL_SCHEMA,
            record: None,
            records: Vec::new(),
            deleted_record_id: None,
            deleted_record_ids: record_ids.to_vec(),
        };
        self.append_envelope(&envelope, true)
    }

    fn append_envelope(&self, envelope: &JournalEnvelope, sync_data: bool) -> Result<()> {
        let bytes = journal_envelope_bytes(envelope)?;
        self.write_envelope_with(|file| {
            file.write_all(&bytes)?;
            file.flush()?;
            if sync_data {
                file.sync_data()?;
            }
            Ok(())
        })
    }

    fn write_envelope_with(
        &self,
        write: impl FnOnce(&mut File) -> std::io::Result<()>,
    ) -> Result<()> {
        let mut writer = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writer.append(write)
    }
}

fn journal_envelope_bytes(envelope: &JournalEnvelope) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    serde_json::to_writer(&mut bytes, envelope)
        .map_err(|error| Error::Other(format!("serialize operation journal: {error}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

impl JournalWriter {
    fn append(&mut self, write: impl FnOnce(&mut File) -> std::io::Result<()>) -> Result<()> {
        self.ensure_ready()?;
        let offset = self.file.seek(SeekFrom::End(0))?;
        if let Err(write_error) = write(&mut self.file) {
            // A later successful append must start on a new line. Keep the
            // earlier records intact even when this batch wrote some bytes.
            if let Err(repair_error) = self
                .file
                .set_len(offset)
                .and_then(|()| self.file.sync_data())
            {
                self.needs_recovery = true;
                return Err(Error::Other(format!(
                    "append operation journal failed: {write_error}; restore the original journal tail failed: {repair_error}"
                )));
            }
            return Err(write_error.into());
        }
        Ok(())
    }
}

fn validate_operation_paths(command: FastCopyCmd, paths: &[(PathBuf, PathBuf)]) -> Result<()> {
    if !matches!(command, FastCopyCmd::Copy | FastCopyCmd::Move) {
        return Err(Error::Other("only copy and move operations can be journaled".into()));
    }
    if paths.is_empty() {
        return Err(Error::InvalidSource(
            "an operation journal record requires at least one source".into(),
        ));
    }
    Ok(())
}

fn pending_handoff(data: &JournalData, id: u64) -> Result<&OperationRecord> {
    data.records
        .get(&id)
        .filter(|record| record.handoff_pending && record.state == JournalState::Prepared)
        .ok_or_else(|| Error::Other(format!("pending Shell handoff record {id} was not found")))
}

fn new_journal_item(id: u64, index: usize, source: &Path, target: &Path) -> JournalItem {
    JournalItem {
        lineage_id: format!("{id}:{index}"),
        source_path: None,
        original_path: source.to_path_buf(),
        current_path: source.to_path_buf(),
        target_path: target.to_path_buf(),
        previous_record_id: None,
        continuation_pruned: false,
        fingerprint: None,
        file_identity: None,
    }
}

fn preserve_incomplete_tail(path: &Path, file: &mut File, tail_start: u64, tail: &[u8]) -> Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("operations.jsonl");
    let backup = path.with_file_name(format!("{file_name}.corrupt-tail-{timestamp}"));
    let mut backup_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&backup)?;
    backup_file.write_all(tail)?;
    backup_file.flush()?;
    backup_file.sync_data()?;

    file.set_len(tail_start)?;
    file.sync_data()?;
    log::warn!(
        "operation journal discarded an incomplete EOF tail after preserving it at {}",
        backup.display()
    );
    Ok(())
}

fn read_unterminated_tail(
    file: &mut (impl Read + Seek),
) -> std::io::Result<Option<(u64, Vec<u8>)>> {
    let end = file.seek(SeekFrom::End(0))?;
    if end == 0 {
        return Ok(None);
    }
    let mut block = [0; 8192];
    let mut cursor = end;
    let start = loop {
        let size = cursor.min(block.len() as u64) as usize;
        cursor -= size as u64;
        file.seek(SeekFrom::Start(cursor))?;
        let bytes = &mut block[..size];
        file.read_exact(bytes)?;
        if let Some(index) = bytes.iter().rposition(|byte| *byte == b'\n') {
            break cursor + index as u64 + 1;
        }
        if cursor == 0 {
            break 0;
        }
    };
    if start == end {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(end - start).read_to_end(&mut tail)?;
    if tail.len() as u64 != end - start {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    Ok(Some((start, tail)))
}

#[derive(Clone, Copy)]
enum FileSnapshotUpdate<'a> {
    Preserve,
    Refresh {
        capture_undo_material: bool,
        verified_targets: Option<&'a [VerifiedTransferTarget]>,
    },
}

fn transition_candidate(
    mut record: OperationRecord,
    next: JournalState,
    error: Option<String>,
    timestamp: u64,
    files: FileSnapshotUpdate<'_>,
) -> Result<OperationRecord> {
    let interrupted_state = record.state;
    record.state = next;
    if next.is_terminal() {
        record.planned_stage = None;
    }
    record.updated_at_ms = timestamp;
    record.error = error;
    record.recovery = (record.handoff_pending && next == JournalState::NeedsAttention)
        .then_some(RecoveryMetadata {
            interrupted_state,
            detected_at_ms: timestamp,
            action: RecoveryAction::InspectHandoff,
        });
    let FileSnapshotUpdate::Refresh {
        capture_undo_material,
        verified_targets,
    } = files
    else {
        return Ok(record);
    };
    if next == JournalState::Completed {
        if let Some(targets) = verified_targets {
            if targets.len() != record.items.len() || targets.is_empty() {
                return Err(Error::Other(format!(
                    "journal record {} does not match the verified target count",
                    record.id
                )));
            }
            for (item, target) in record.items.iter_mut().zip(targets) {
                if !paths_equal(&item.target_path, &target.path) {
                    return Err(Error::Other(format!(
                        "verified target did not match the journal path {}",
                        item.target_path.display()
                    )));
                }
                refresh_completed_item(item, false, Some(target.identity))?;
                if capture_undo_material {
                    item.fingerprint = Some(target.verified_fingerprint
                        .filter(|proof| proof.content_digest.is_some())
                        .ok_or_else(|| Error::Other("缺少已核验的撤销摘要".into()))?);
                }
            }
        } else {
            for item in &mut record.items {
                refresh_completed_item(item, capture_undo_material, None)?;
            }
        }
    } else if matches!(next, JournalState::RolledBack | JournalState::Undone) {
        for item in &mut record.items {
            item.current_path = item.original_path.clone();
            if next == JournalState::Undone {
                if let Ok((fingerprint, identity)) = capture_recorded_object(&item.original_path) {
                    item.fingerprint = Some(fingerprint);
                    item.file_identity = identity;
                } else {
                    item.fingerprint = None;
                    item.file_identity = None;
                }
            }
        }
    }
    Ok(record)
}

fn refresh_completed_item(
    item: &mut JournalItem,
    capture_undo_material: bool,
    expected_identity: Option<FileIdentity>,
) -> Result<()> {
    let path = &item.target_path;
    let target_changed = || {
        Error::Other(format!(
            "目标文件在传输完成登记前已移动、替换或无法核验：{}",
            path.display()
        ))
    };
    let identity = if expected_identity.is_some() || !capture_undo_material {
        collect_file_identity(path).ok().flatten()
    } else {
        None
    };
    if expected_identity.is_some() && identity != expected_identity {
        return Err(target_changed());
    }
    item.fingerprint = None;
    item.file_identity = identity;
    if capture_undo_material {
        match capture_recorded_object(path) {
            Ok((fingerprint, captured_identity)) => {
                if expected_identity.is_some() && captured_identity != expected_identity {
                    return Err(target_changed());
                }
                item.fingerprint = Some(fingerprint);
                item.file_identity = captured_identity;
            }
            Err(_) => {
                if expected_identity.is_some()
                    && collect_file_identity(path).ok().flatten() != expected_identity
                {
                    return Err(target_changed());
                }
                item.file_identity = None;
            }
        }
    }
    item.current_path = path.clone();
    Ok(())
}

fn related_chain_record_ids(
    records: &BTreeMap<u64, OperationRecord>,
    selected: &OperationRecord,
    state: JournalState,
) -> Vec<u64> {
    if selected.command == FastCopyCmd::Copy {
        return vec![selected.id];
    }
    let lineages = selected
        .items
        .iter()
        .map(|item| item.lineage_id.as_str())
        .collect::<HashSet<_>>();
    records
        .iter()
        .filter_map(|(id, record)| {
            (record.command == FastCopyCmd::Move
                && record.state == state
                && record
                    .items
                    .iter()
                    .any(|item| lineages.contains(&item.lineage_id.as_str())))
            .then_some(*id)
        })
        .collect()
}

fn mixed_lineage_batch_conflict(
    records: &BTreeMap<u64, OperationRecord>,
    selected: &OperationRecord,
    state: JournalState,
) -> Option<UndoConflict> {
    if selected.command == FastCopyCmd::Copy {
        return None;
    }
    let selected_lineages = selected
        .items
        .iter()
        .map(|item| item.lineage_id.as_str())
        .collect::<HashSet<_>>();
    records.values().find_map(|record| {
        if record.command != FastCopyCmd::Move || record.state != state {
            return None;
        }
        let shares_selected_lineage = record
            .items
            .iter()
            .any(|item| selected_lineages.contains(&item.lineage_id.as_str()));
        let also_contains_independent_lineage = record
            .items
            .iter()
            .any(|item| !selected_lineages.contains(&item.lineage_id.as_str()));
        (shares_selected_lineage && also_contains_independent_lineage).then(|| UndoConflict {
            lineage_id: None,
            kind: UndoConflictKind::ChainInterrupted,
            path: None,
            message: format!(
                "记录 {} 的同批次还包含独立文件；当前日志只能按整条记录提交状态，为避免把未撤销文件误标为已撤销，本次操作已停止",
                record.id
            ),
        })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryCheck {
    Preview,
    Confirm,
    Execution,
}

fn history_path_conflict(item: &JournalItem, action: &UndoAction) -> Option<UndoConflict> {
    let conflict = |kind, path: &Path, message: &str| UndoConflict {
        lineage_id: Some(item.lineage_id.clone()),
        kind,
        path: Some(path.to_path_buf()),
        message: message.to_string(),
    };
    let current = &item.current_path;
    if path_confirmed_missing(current) {
        return Some(conflict(
            UndoConflictKind::ChainInterrupted,
            current,
            "记录位置已不存在，文件可能已被其他程序移动或删除",
        ));
    }
    if !matches_recorded_object(current, item.fingerprint, item.file_identity) {
        return Some(conflict(
            UndoConflictKind::ContentChanged,
            current,
            "文件内容、身份已变化或无法核验，已停止操作以保护现有文件",
        ));
    }
    let target = match action {
        UndoAction::RemoveCopy { .. } => return None,
        UndoAction::RestoreMove { to, .. }
        | UndoAction::ReapplyMove { to, .. }
        | UndoAction::ReapplyCopy { to, .. } => to,
    };
    if !action.is_stationary_move() && paths_equal(current, target) {
        return Some(conflict(
            UndoConflictKind::OriginalOccupied,
            target,
            "路径仅大小写不同，无法安全地自动恢复名称，请手动核对",
        ));
    }
    if !action.is_stationary_move() && !path_confirmed_missing(target) {
        return Some(conflict(
            UndoConflictKind::OriginalOccupied,
            target,
            "目标位置已被占用或无法确认空闲，请检查同名项目和目录权限",
        ));
    }
    None
}

pub(crate) fn path_confirmed_missing(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == ErrorKind::NotFound)
}

fn matches_recorded_object(
    path: &Path,
    expected_fingerprint: Option<TreeFingerprint>,
    expected_identity: Option<FileIdentity>,
) -> bool {
    if expected_fingerprint
        .and_then(|value| value.content_digest)
        .is_none()
    {
        return false;
    }
    let Ok((actual_fingerprint, actual_identity)) = capture_recorded_object(path) else {
        return false;
    };
    if Some(actual_fingerprint) != expected_fingerprint {
        return false;
    }

    #[cfg(windows)]
    {
        expected_identity.is_some() && actual_identity == expected_identity
    }

    #[cfg(not(windows))]
    {
        let _ = expected_identity;
        true
    }
}

struct HistoryResult {
    path: PathBuf,
    fingerprint: Option<TreeFingerprint>,
    identity: Option<FileIdentity>,
}

fn claimed_history_action(
    command: FastCopyCmd,
    direction: HistoryDirection,
    item: &JournalItem,
) -> UndoAction {
    let lineage_id = item.lineage_id.clone();
    let from = item.current_path.clone();
    match (command, direction) {
        (FastCopyCmd::Copy, HistoryDirection::Undo) => UndoAction::RemoveCopy {
            path: from,
            lineage_id,
        },
        (FastCopyCmd::Copy, HistoryDirection::Restore) => UndoAction::ReapplyCopy {
            from,
            to: item.target_path.clone(),
            lineage_id,
        },
        (_, HistoryDirection::Undo) => UndoAction::RestoreMove {
            from,
            to: item.original_path.clone(),
            lineage_id,
        },
        (_, HistoryDirection::Restore) => UndoAction::ReapplyMove {
            from,
            to: item.target_path.clone(),
            lineage_id,
        },
    }
}

fn capture_history_result(
    item: &JournalItem,
    action: &UndoAction,
    shell_receipt: Option<Option<FileIdentity>>,
) -> Result<HistoryResult> {
    let path = match action {
        UndoAction::RemoveCopy { path, .. } => {
            if !path_confirmed_missing(path) {
                return Err(Error::Other(format!(
                    "无法确认副本已经撤回：{}",
                    path.display()
                )));
            }
            // Undo can succeed even when the original was removed or edited.
            // A later restore is allowed only from the same recorded content.
            let source =
                capture_recorded_object(&item.original_path)
                    .ok()
                    .filter(|(fingerprint, _)| {
                        fingerprint.content_digest.is_some()
                            && fingerprint.content_digest
                                == item.fingerprint.and_then(|old| old.content_digest)
                    });
            return Ok(HistoryResult {
                path: item.original_path.clone(),
                fingerprint: source.map(|(fingerprint, _)| fingerprint),
                identity: source.and_then(|(_, identity)| identity),
            });
        }
        UndoAction::RestoreMove { from, to, .. } | UndoAction::ReapplyMove { from, to, .. } => {
            if !action.is_stationary_move() && !path_confirmed_missing(from) {
                return Err(Error::Other(format!(
                    "无法确认项目已移出：{}",
                    from.display()
                )));
            }
            to
        }
        UndoAction::ReapplyCopy { from, to, .. } => {
            if item.file_identity.is_none() || collect_file_identity(from)? != item.file_identity {
                return Err(Error::Other(format!(
                    "恢复时复制源已改变：{}",
                    from.display()
                )));
            }
            to
        }
    };
    let (fingerprint, identity) = capture_recorded_object(path)?;
    let same_volume_replacement = !matches!(action, UndoAction::ReapplyCopy { .. })
        && item
            .file_identity
            .zip(identity)
            .is_some_and(|(before, after)| {
                before.volume_serial_number == after.volume_serial_number && before != after
            });
    if identity.is_none()
        || item.file_identity.is_none()
        || shell_receipt.is_some_and(|receipt| receipt != identity)
        || same_volume_replacement
        || Some(fingerprint) != item.fingerprint
    {
        return Err(Error::Other(format!(
            "历史操作结果的文件身份或内容不一致：{}",
            path.display()
        )));
    }
    Ok(HistoryResult {
        path: path.clone(),
        fingerprint: Some(fingerprint),
        identity,
    })
}

pub(crate) fn capture_recorded_object(
    path: &Path,
) -> Result<(TreeFingerprint, Option<FileIdentity>)> {
    capture_recorded_object_until(path, &|| false)
}

pub(crate) fn capture_recorded_object_until(
    path: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(TreeFingerprint, Option<FileIdentity>)> {
    let identity_before = collect_file_identity(path)?;
    let fingerprint = collect_tree_fingerprint(path, cancelled)?;
    let identity_after = collect_file_identity(path)?;

    #[cfg(windows)]
    if identity_before.is_none() || identity_before != identity_after {
        return Err(Error::Other(format!(
            "file identity changed while fingerprinting {}",
            path.display()
        )));
    }

    #[cfg(not(windows))]
    let _ = identity_after;

    Ok((fingerprint, identity_before))
}

#[cfg(windows)]
fn collect_file_identity(path: &Path) -> Result<Option<FileIdentity>> {
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_WRITE,
    };

    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    file_identity_from_handle(&handle).map(Some)
}

fn file_identity_from_handle(handle: &File) -> Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `handle` remains open for the call and `info` points to a correctly sized,
    // writable FILE_ID_INFO buffer. No pointer escapes the call.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .map_err(|error| {
            Error::Other(format!(
                "query file identity for journal or transfer object: {error}"
            ))
        })?;
    }
    Ok(FileIdentity {
        volume_serial_number: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

#[cfg(not(windows))]
fn collect_file_identity(_path: &Path) -> Result<Option<FileIdentity>> {
    Ok(None)
}

fn collect_tree_fingerprint(
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<TreeFingerprint> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let mut content_hasher = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    let mut fingerprint = TreeFingerprint {
        file_count: 0,
        directory_count: 0,
        total_bytes: 0,
        metadata_digest: 0xcbf2_9ce4_8422_2325,
        content_digest: None,
    };
    let mut walk = digest_walk::Walk::new(root);
    while let Some((path, relative)) = walk.next_path()? {
        if cancelled() {
            return Err(Error::Other("已停止生成安全撤销摘要".into()));
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        let relative_bytes = relative
            .to_str()
            .ok_or_else(|| Error::Other("文件名无法无损编码，未建立安全撤销快照".into()))?;
        hash_bytes(&mut fingerprint.metadata_digest, relative_bytes.as_bytes());
        content_hasher.update((relative_bytes.len() as u64).to_le_bytes());
        content_hasher.update(relative_bytes.as_bytes());
        if metadata.file_type().is_symlink() {
            fingerprint.file_count = fingerprint.file_count.saturating_add(1);
            hash_u64(&mut fingerprint.metadata_digest, 3);
            content_hasher.update([3]);
            let link_target = std::fs::read_link(&path)?;
            let target_bytes = link_target
                .to_str()
                .ok_or_else(|| Error::Other("链接目标无法无损编码，未建立安全撤销快照".into()))?;
            content_hasher.update((target_bytes.len() as u64).to_le_bytes());
            content_hasher.update(target_bytes.as_bytes());
            continue;
        }
        // Junctions can lead outside the tree or back to an ancestor.
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Error::Other(format!(
                "无法安全核验重解析点：{}",
                path.display()
            )));
        }
        if metadata.is_file() {
            fingerprint.file_count = fingerprint.file_count.saturating_add(1);
            fingerprint.total_bytes = fingerprint.total_bytes.saturating_add(metadata.len());
            hash_u64(&mut fingerprint.metadata_digest, 1);
            hash_u64(&mut fingerprint.metadata_digest, metadata.len());
            hash_u64(
                &mut fingerprint.metadata_digest,
                metadata
                    .modified()
                    .ok()
                    .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                    .map(|value| value.as_nanos() as u64)
                    .unwrap_or(0),
            );
            content_hasher.update([1]);
            content_hasher.update(metadata.len().to_le_bytes());
            let mut file = open_file_for_undo_digest(&path)?;
            loop {
                if cancelled() {
                    return Err(Error::Other("已停止读取安全撤销内容".into()));
                }
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                content_hasher.update(&buffer[..count]);
            }
            let after = file.metadata()?;
            if after.len() != metadata.len() || after.modified()? != metadata.modified()? {
                return Err(Error::Other(format!(
                    "file changed while capturing undo content: {}",
                    path.display()
                )));
            }
            continue;
        }
        if metadata.is_dir() {
            fingerprint.directory_count = fingerprint.directory_count.saturating_add(1);
            hash_u64(&mut fingerprint.metadata_digest, 2);
            content_hasher.update([2]);
            walk.descend(path, relative, cancelled)?;
        }
    }
    fingerprint.content_digest = Some(content_hasher.finalize().into());
    Ok(fingerprint)
}

fn open_file_for_undo_digest(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        // Bind to the leaf itself if a link was substituted after enumeration.
        let file = options.share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Error::Other("核验文件类型变化，已停止读取".into()));
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    Ok(options.open(path)?)
}

fn hash_u64(state: &mut u64, value: u64) {
    hash_bytes(state, &value.to_le_bytes());
}

fn hash_bytes(state: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *state ^= u64::from(*byte);
        *state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .eq_ignore_ascii_case(right.to_string_lossy().trim_end_matches(['\\', '/']))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_shows_planned_stage_without_authorizing_cleanup_or_replacement_undo() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-stage-journal-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&root).unwrap();
        let log = root.join("operations.jsonl");
        let stage = root.join(".fluentcopy-stage-30");
        let journal = OperationJournal::open(&log).unwrap();
        let paths = [(root.join("source"), root.join("target"))];
        let first = journal
            .try_prepare_shell_handoff(1, FastCopyCmd::Copy, &paths, &root)
            .unwrap();
        assert!(journal.start_transfer(first, Some(&stage)).is_err());
        journal.confirm_shell_handoff(first, &paths).unwrap();
        assert!(journal
            .start_transfer(first, Some(&root.join("someone-else")))
            .is_err());
        journal.start_transfer(first, Some(&stage)).unwrap();
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("target"), b"partial").unwrap();
        let second = journal
            .try_prepare_shell_handoff(2, FastCopyCmd::Copy, &paths, &root)
            .unwrap();
        journal
            .confirm_resolved_handoff(second, &paths, true)
            .unwrap();
        assert!(journal.start_transfer(second, Some(&stage)).is_err());
        journal.start_transfer(second, None).unwrap();
        drop(journal);
        let reopened = OperationJournal::open(&log).unwrap();
        let interrupted = reopened.get(first).unwrap();
        assert_eq!(interrupted.state, JournalState::NeedsAttention);
        assert_eq!(interrupted.planned_stage.as_ref(), Some(&stage));
        assert_eq!(std::fs::read(stage.join("target")).unwrap(), b"partial");
        assert_eq!(
            reopened.get(second).unwrap().recovery.unwrap().action,
            RecoveryAction::InspectReplacement
        );
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn actual_engine_survives_reopen_without_rewriting_legacy_history() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-engine-receipt-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&root).unwrap();
        let log = root.join("journal.jsonl");
        let journal = OperationJournal::open(&log).unwrap();
        let record = journal
            .begin_resolved(
                11,
                FastCopyCmd::Copy,
                &[(root.join("a"), root.join("b"))],
                &root,
            )
            .unwrap();
        let legacy = serde_json::to_value(&record).unwrap();
        assert!(legacy.get("execution").is_none());
        assert_eq!(
            serde_json::from_value::<OperationRecord>(legacy)
                .unwrap()
                .execution,
            None
        );
        let execution = ExecutionInfo::fallback(ExecutionEngine::WindowsSemantic, "启动失败");
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        let before = std::fs::metadata(&log).unwrap().len();
        journal.note_execution(record.id, &execution);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), before);
        journal
            .transition(record.id, JournalState::Failed, Some("终止".into()))
            .unwrap();
        journal.note_execution(
            record.id,
            &ExecutionInfo::selected(ExecutionEngine::FastCopy, "stale"),
        );
        assert_eq!(
            journal.get(record.id).unwrap().execution,
            Some(execution.clone())
        );
        drop(journal);
        let reopened = OperationJournal::open(&log).unwrap();
        assert_eq!(reopened.get(record.id).unwrap().execution, Some(execution));
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_confirmation_cannot_restore_a_copy_or_adopt_a_different_shell_result() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-history-claim-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("source.bin");
        let target = root.join("copy.bin");
        std::fs::write(&source, b"same bytes").unwrap();
        std::fs::copy(&source, &target).unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin_resolved(
                1,
                FastCopyCmd::Copy,
                &[(source.clone(), target.clone())],
                &root,
            )
            .unwrap();
        for state in [
            JournalState::Running,
            JournalState::Verifying,
            JournalState::Completed,
        ] {
            journal.transition(record.id, state, None).unwrap();
        }
        let preview = journal.plan_undo(record.id).unwrap();
        journal
            .begin_matching_undo(record.id, Some(&preview))
            .unwrap();
        std::fs::remove_file(&target).unwrap();
        journal.complete_shell_history(&preview, &[None]).unwrap();
        assert!(journal
            .begin_matching_undo(record.id, Some(&preview))
            .is_err());
        assert_eq!(journal.get(record.id).unwrap().state, JournalState::Undone);

        let restore = journal.begin_undo(record.id).unwrap();
        std::fs::copy(&source, &target).unwrap();
        let receipt = collect_file_identity(&target).unwrap();
        std::fs::rename(&target, root.join("displaced.bin")).unwrap();
        std::fs::copy(&source, &target).unwrap();
        assert!(journal
            .complete_shell_history(&restore, &[receipt])
            .is_err());
        assert_eq!(journal.get(record.id).unwrap().state, JournalState::Redoing);
        assert!(target.exists());
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_stop_restores_stage_pointer_before_any_recovery_file_operation() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-late-stop-{}-{}", std::process::id(), now_ms()
        ));
        std::fs::create_dir(&root).unwrap();
        let log = root.join("journal.jsonl");
        let journal = OperationJournal::open(&log).unwrap();
        let stage = root.join(".fluentcopy-stage-late");
        let target = root.join("result");
        let id = journal.begin_resolved(
            91, FastCopyCmd::Copy, &[(root.join("source"), target.clone())], &root,
        ).unwrap().id;
        journal.start_transfer(id, Some(&stage)).unwrap();
        journal.transition(id, JournalState::Verifying, None).unwrap();
        assert!(journal.start_staged_rollback(id, &root.join(".fluentcopy-stage-other")).is_err());
        std::fs::write(&target, b"pre-stop").unwrap();
        journal.transition_completed(id, false).unwrap();
        assert!(journal.get(id).unwrap().planned_stage.is_none());
        assert!(journal.start_staged_rollback(id, &target).is_err());
        journal.start_staged_rollback(id, &stage).unwrap();
        drop(journal);
        let reopened = OperationJournal::open(&log).unwrap();
        let attention = reopened.get(id).unwrap();
        assert_eq!(attention.state, JournalState::NeedsAttention);
        assert_eq!(attention.planned_stage, Some(stage));
        assert_eq!(std::fs::read(target).unwrap(), b"pre-stop");
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completion_does_not_record_a_replacement_at_the_published_path() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-completion-identity-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        let displaced = root.join("displaced.txt");
        std::fs::write(&target, b"transfer output").unwrap();
        let identity = collect_file_identity(&target).unwrap().unwrap();
        let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
        let record = journal
            .begin_resolved(1, FastCopyCmd::Copy, &[(source, target.clone())], &root)
            .unwrap();
        for state in [JournalState::Running, JournalState::Verifying] {
            journal.transition(record.id, state, None).unwrap();
        }
        let mut published = [VerifiedTransferTarget {
            path: target.clone(),
            identity,
            verified_fingerprint: None,
        }];

        std::fs::rename(&target, &displaced).unwrap();
        std::fs::write(&target, b"another application's file").unwrap();
        for capture_undo_material in [false, true] {
            assert!(journal
                .transition_verified_completion(record.id, capture_undo_material, &published, None)
                .is_err());
            let pending = journal.get(record.id).unwrap();
            assert_eq!(pending.state, JournalState::Verifying);
            assert!(pending.items[0].fingerprint.is_none());
        }
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"another application's file"
        );
        std::fs::remove_file(&target).unwrap();
        std::fs::rename(&displaced, &target).unwrap();
        assert!(journal.transition_verified_completion(record.id, true, &published, None).is_err());
        published[0].verified_fingerprint = Some(capture_recorded_object(&target).unwrap().0);
        let completed = journal
            .transition_verified_completion(record.id, true, &published, None)
            .unwrap();
        assert_eq!(completed.items[0].file_identity, Some(identity));
        assert!(completed.items[0].fingerprint.is_some());
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opening_a_live_journal_never_recovers_the_active_writer_as_interrupted() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-live-journal-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("operations.jsonl");
        let first = OperationJournal::open(&path).unwrap();
        let record = first
            .begin(
                1,
                FastCopyCmd::Copy,
                &[root.join("first.bin")],
                &root.join("destination"),
            )
            .unwrap();
        first
            .transition(record.id, JournalState::Running, None)
            .unwrap();

        let second = OperationJournal::open(root.join(".").join("OPERATIONS.jsonl")).unwrap();
        let independent_writer = OpenOptions::new().write(true).open(&path);
        let readable = std::fs::read_to_string(&path).unwrap();
        let state_while_live = second.get(record.id).unwrap().state;
        let later = first
            .begin(
                2,
                FastCopyCmd::Copy,
                &[root.join("second.bin")],
                &root.join("destination"),
            )
            .unwrap();
        let seen_by_second = second.get(later.id).is_some();
        drop(second);
        drop(first);
        let reopened = OperationJournal::open(&path).unwrap();
        let state_after_restart = reopened.get(record.id).unwrap().state;
        drop(reopened);
        std::fs::remove_dir_all(&root).unwrap();

        assert!(independent_writer.is_err());
        assert!(readable.contains("\"running\""));
        assert_eq!(state_while_live, JournalState::Running);
        assert!(seen_by_second);
        assert_eq!(state_after_restart, JournalState::NeedsAttention);
    }

    #[test]
    fn checking_a_terminated_journal_reads_only_its_end() {
        struct LimitedReader(std::io::Cursor<Vec<u8>>);

        impl Read for LimitedReader {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                if self.0.position() < self.0.get_ref().len() as u64 - 8192 {
                    return Err(std::io::Error::other("read outside the last journal block"));
                }
                self.0.read(output)
            }
        }

        impl Seek for LimitedReader {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(position)
            }
        }

        let mut journal = br#"{"schema":1}"#.repeat(32_768);
        journal.push(b'\n');
        let mut file = LimitedReader(std::io::Cursor::new(journal));
        assert!(read_unterminated_tail(&mut file).unwrap().is_none());
    }

    #[test]
    fn a_damaged_journal_suffix_can_span_multiple_blocks() {
        let prefix = b"{\"schema\":1}\r\n";
        let mut suffix = vec![b' '; 8192 * 2];
        suffix.extend_from_slice(b"{\"schema\":\xff");
        let mut file = std::io::Cursor::new([prefix.as_slice(), &suffix].concat());
        assert_eq!(
            read_unterminated_tail(&mut file).unwrap(),
            Some((prefix.len() as u64, suffix))
        );
    }

    #[test]
    fn a_short_journal_write_does_not_swallow_the_next_valid_record() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-short-journal-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("operations.jsonl");
        let journal = OperationJournal::open(&path).unwrap();
        let record = |number| {
            journal
                .begin(
                    number,
                    FastCopyCmd::Copy,
                    &[root.join(format!("{number}.txt"))],
                    &root.join("destination"),
                )
                .unwrap()
        };
        let first = record(1);
        let failed = journal.write_envelope_with(|file| {
            file.write_all(b"{\"schema\":1,\"records\":[")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "simulated torn write",
            ))
        });
        assert!(failed.is_err());
        let second = record(2);
        drop(journal);
        let reopened = OperationJournal::open(&path).unwrap();
        let first_found = reopened.get(first.id).is_some();
        let second_found = reopened.get(second.id).is_some();
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();

        assert!(first_found);
        assert!(
            second_found,
            "a successful append must survive reopening after an earlier short write"
        );
    }
}
