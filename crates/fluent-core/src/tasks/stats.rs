//! Metadata only. One bounded worker for each phase so a stalled source
//! (for example an unplugged drive) cannot starve completed destinations.
use super::*;
use std::collections::VecDeque;
use std::fs::ReadDir;
use std::sync::OnceLock;
use std::time::Instant;

const ENTRY_LIMIT: usize = 32_768;
const ROOT_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 64;
const QUEUE_SIZE: usize = 8;
const TREE_BUDGET: Duration = Duration::from_millis(1500);
const SHALLOW_BUDGET: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    TopLevel,
    Limit,
    Time,
    ReadError,
    Reparse,
    Busy,
    Changed,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct FileProfile {
    pub target: bool,
    pub coverage: Coverage,
    pub elapsed_ms: u64,
    pub queue_ms: u64,
    pub entries: usize,
    pub files: u64,
    pub bytes: u64,
    // Index order is mirrored in the panel. Types are extension hints only.
    pub types: [u32; 9],
    pub sizes: [u32; 4],
}

impl FileProfile {
    fn new(target: bool, coverage: Coverage) -> Self {
        Self {
            target,
            coverage,
            elapsed_ms: 0,
            queue_ms: 0,
            entries: 0,
            files: 0,
            bytes: 0,
            types: [0; 9],
            sizes: [0; 4],
        }
    }

    fn discard(&mut self) {
        self.coverage = Coverage::Changed;
        self.files = 0;
        self.bytes = 0;
        self.types.fill(0);
        self.sizes.fill(0);
    }

    fn add_file(&mut self, path: &Path, bytes: u64) -> bool {
        let Some(total) = self.bytes.checked_add(bytes) else {
            return false;
        };
        self.bytes = total;
        self.files += 1;
        self.types[file_group(path)] += 1;
        let bucket = match bytes {
            0..=65_535 => 0,
            65_536..=1_048_575 => 1,
            1_048_576..=67_108_863 => 2,
            _ => 3,
        };
        self.sizes[bucket] += 1;
        true
    }
}

fn file_group(path: &Path) -> usize {
    let Some(ext) = path.extension() else {
        return 8;
    };
    let Some(ext) = ext.to_str() else { return 7 };
    match ext.to_ascii_lowercase().as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "heic" | "svg" | "tiff" | "avif" => 0,
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "m4v" => 1,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "opus" => 2,
        "txt" | "md" | "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "csv" => 3,
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" => 4,
        "exe" | "dll" | "msi" | "msix" | "sys" | "apk" => 5,
        "rs" | "c" | "h" | "cpp" | "js" | "ts" | "json" | "py" | "xml" | "html" | "css"
        | "toml" | "ini" => 6,
        "" => 8,
        _ => 7,
    }
}

struct Job {
    registry: TaskRegistry,
    id: u64,
    roots: Vec<PathBuf>,
    truncated: bool,
    target: bool,
    shallow: bool,
    submitted: Instant,
    deadline: Instant,
}

impl DeferredSourceStats {
    pub(super) fn capture(sources: &[PathBuf], detail_mode: TaskDetailMode) -> Self {
        Self::capture_iter(sources.iter(), detail_mode)
    }

    fn capture_iter<'a>(
        sources: impl ExactSizeIterator<Item = &'a PathBuf>,
        detail_mode: TaskDetailMode,
    ) -> Self {
        let mut bytes = 0;
        let count = sources.len();
        let paths = sources
            .take(ENTRY_LIMIT)
            .take_while(|path| {
                bytes += path.as_os_str().len();
                bytes <= ROOT_BYTES
            })
            .cloned()
            .collect::<Vec<_>>();
        Self {
            truncated: paths.len() < count,
            sources: paths,
            detail_mode,
        }
    }
}

// Never hold the queue lock while calling the filesystem or task registry.
// An overdue system call cannot be interrupted. Shed queued paths on the
// next submission instead of retaining eight obsolete batches behind it.
#[derive(Default)]
struct Lane {
    state: Mutex<LaneState>,
    wake: Condvar,
}

#[derive(Default)]
struct LaneState {
    queue: VecDeque<Job>,
    active_deadline: Option<Instant>,
}

impl Lane {
    fn start() -> Option<Arc<Self>> {
        let lane = Arc::new(Self::default());
        let worker = lane.clone();
        std::thread::Builder::new()
            .name("fluent-stats".into())
            .spawn(move || loop {
                let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                state.active_deadline = None;
                while state.queue.is_empty() {
                    state = worker.wake.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                let job = state.queue.pop_front().unwrap();
                state.active_deadline = Some(job.deadline);
                drop(state);
                job.run();
            })
            .map_err(|error| log::warn!("metadata worker unavailable: {error}"))
            .ok()?;
        Some(lane)
    }
}

impl Job {
    fn report_skipped(self, reason: Coverage) {
        let mut p = FileProfile::new(self.target, reason);
        p.queue_ms = self.submitted.elapsed().as_millis() as u64;
        self.registry.publish_profile(self.id, p, None);
    }

    fn submit(self) {
        static SOURCE: OnceLock<Option<Arc<Lane>>> = OnceLock::new();
        static TARGET: OnceLock<Option<Arc<Lane>>> = OnceLock::new();
        let lane = if self.target { &TARGET } else { &SOURCE };
        let Some(lane) = lane.get_or_init(Lane::start) else {
            return self.report_skipped(Coverage::Busy);
        };
        let mut state = lane.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let stalled = state.active_deadline.is_some_and(|end| now >= end);
        let mut removed = Vec::new();
        let mut i = 0;
        while i < state.queue.len() {
            if stalled || state.queue[i].deadline <= now {
                removed.push(state.queue.remove(i).unwrap());
            } else {
                i += 1;
            }
        }
        let rejected = if stalled || state.queue.len() >= QUEUE_SIZE {
            Some(self)
        } else {
            state.queue.push_back(self);
            lane.wake.notify_one();
            None
        };
        drop(state);
        for job in removed {
            let reason = if job.deadline <= now {
                Coverage::Time
            } else {
                Coverage::Busy
            };
            job.report_skipped(reason);
        }
        if let Some(job) = rejected {
            job.report_skipped(Coverage::Busy);
        }
    }

    fn run(self) {
        let budget = if self.shallow {
            SHALLOW_BUDGET
        } else {
            TREE_BUDGET
        };
        let mut profile = FileProfile::new(self.target, Coverage::Complete);
        let mut kind = None;
        let started = Instant::now();
        profile.queue_ms = started.duration_since(self.submitted).as_millis() as u64;
        let outcome = scan(
            &self.roots,
            self.shallow,
            self.deadline,
            budget,
            &mut profile,
            &mut kind,
            || {
                self.registry.tasks.read().ok().is_some_and(|tasks| {
                    tasks
                        .iter()
                        .any(|task| task.id == self.id && task.accepts_profile(self.target))
                })
            },
        );
        profile.elapsed_ms = started.elapsed().as_millis() as u64;
        if outcome == Err(Coverage::Changed) {
            return;
        }
        profile.coverage = match outcome {
            Ok(()) if self.truncated => Coverage::Limit,
            Ok(()) => Coverage::Complete,
            Err(reason) => reason,
        };
        if self.truncated && kind.is_some() {
            kind = Some(CopyTaskSourceKind::Items);
        }
        self.registry.publish_profile(self.id, profile, kind);
    }
}

// Depth-first, consuming one directory entry at a time. DirEntry metadata
// reuses the Windows enumeration result, including attributes and length.
// Individual OS calls cannot be interrupted: check the budget on both sides.
fn scan(
    roots: &[PathBuf],
    shallow: bool,
    deadline: Instant,
    budget: Duration,
    report: &mut FileProfile,
    kind: &mut Option<CopyTaskSourceKind>,
    current: impl Fn() -> bool,
) -> std::result::Result<(), Coverage> {
    let end = deadline.min(Instant::now() + budget);
    let mut dirs: Vec<ReadDir> = Vec::new();
    let mut remaining = roots.iter();
    let mut saw_directory = false;
    loop {
        if Instant::now() >= end {
            return Err(Coverage::Time);
        }
        if report.entries % 64 == 0 && !current() {
            return Err(Coverage::Changed);
        }
        let root = dirs.is_empty();
        let (path, metadata) = if let Some(dir) = dirs.last_mut() {
            let Some(entry) = dir.next() else {
                dirs.pop();
                continue;
            };
            if report.entries >= ENTRY_LIMIT {
                return Err(Coverage::Limit);
            }
            if Instant::now() >= end {
                return Err(Coverage::Time);
            }
            let entry = entry.map_err(|_| Coverage::ReadError)?;
            (
                entry.path(),
                entry.metadata().map_err(|_| Coverage::ReadError)?,
            )
        } else {
            let Some(path) = remaining.next() else { break };
            if report.entries >= ENTRY_LIMIT {
                return Err(Coverage::Limit);
            }
            (
                path.clone(),
                std::fs::symlink_metadata(path).map_err(|_| Coverage::ReadError)?,
            )
        };
        if Instant::now() >= end {
            return Err(Coverage::Time);
        }
        report.entries += 1;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Coverage::Reparse);
        }
        if metadata.is_file() {
            if !report.add_file(&path, metadata.len()) {
                return Err(Coverage::Limit);
            }
        } else if metadata.is_dir() {
            if root {
                *kind = Some(directory_source_kind(roots.len()));
                saw_directory = true;
            }
            if shallow {
                continue;
            }
            if dirs.len() >= MAX_DEPTH {
                return Err(Coverage::Limit);
            }
            dirs.push(std::fs::read_dir(path).map_err(|_| Coverage::ReadError)?);
        } else {
            return Err(Coverage::ReadError);
        }
    }
    if roots.is_empty() {
        return Err(Coverage::ReadError);
    }
    if !saw_directory {
        *kind = Some(CopyTaskSourceKind::Files);
    }
    if shallow && saw_directory {
        return Err(Coverage::TopLevel);
    }
    Ok(())
}

impl CopyTask {
    fn accepts_profile(&self, target: bool) -> bool {
        if target {
            return self.status == CopyTaskStatus::Completed && self.target_scan_requested;
        }
        !self.target_scan_requested
            && !self.completed_target_stats
            && self.skipped_count == 0
            && self.status != CopyTaskStatus::Completed && !self.replacement_risk
            && !self
                .file_profile
                .is_some_and(|profile| profile.coverage == Coverage::Complete)
            && !matches!(
                self.status,
                CopyTaskStatus::Failed | CopyTaskStatus::Cancelled | CopyTaskStatus::RollingBack
            )
            // Once a move starts, even a successful read of an emptied source
            // directory can be a partial view of the original selection.
            && !(self.command == FastCopyCmd::Move && self.status != CopyTaskStatus::Preparing)
    }

    fn set_totals(&mut self, files: u64, bytes: u64, target: bool) {
        self.completed_target_stats = target;
        self.file_count = files;
        self.total_bytes = bytes;
        self.total_bytes_known = true;
        if self.status == CopyTaskStatus::Completed && !self.completion_bytes_explicit {
            self.transferred_bytes = bytes;
            self.progress_percent = Some(100.0);
            self.update_average();
        }
    }

    pub(super) fn update_average(&mut self) {
        let elapsed = self.timing.map(|t| t.execution_ms).unwrap_or_else(|| {
            self.finished_at_ms
                .unwrap_or(self.started_at_ms)
                .saturating_sub(self.started_at_ms)
                .max(1)
        });
        self.speed_bytes_per_second = if self.same_volume_move || elapsed == 0 {
            0
        } else {
            ((self.transferred_bytes as u128 * 1000 / elapsed as u128).min(u64::MAX as u128)) as u64
        };
    }
}

impl TaskRegistry {
    pub(super) fn collect_deferred_source_stats(&self, id: u64, deferred: DeferredSourceStats) {
        let submitted = Instant::now();
        Job {
            registry: self.clone(),
            id,
            roots: deferred.sources,
            truncated: deferred.truncated,
            target: false,
            shallow: deferred.detail_mode == TaskDetailMode::Immediate,
            submitted,
            deadline: submitted
                + if deferred.detail_mode == TaskDetailMode::Immediate {
                    SHALLOW_BUDGET
                } else {
                    TREE_BUDGET
                },
        }
        .submit();
    }

    pub(crate) fn refresh_completed_target_stats<'a>(
        &self,
        id: u64,
        targets: impl ExactSizeIterator<Item = &'a PathBuf>,
    ) {
        {
            let Ok(mut tasks) = self.tasks.write() else {
                return;
            };
            let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
                return;
            };
            // Merged directories can include unrelated data that predates this transfer.
            if task.status != CopyTaskStatus::Completed
                || task.target_scan_requested
                || task.replacement_risk
                || task.history_action
                || task.skipped_count == task.source_count
                || task
                    .file_profile
                    .is_some_and(|p| p.coverage == Coverage::Complete)
            {
                return;
            }
            task.target_scan_requested = true;
        }
        let roots = DeferredSourceStats::capture_iter(targets, TaskDetailMode::Exact);
        let submitted = Instant::now();
        Job {
            registry: self.clone(),
            id,
            roots: roots.sources,
            truncated: roots.truncated,
            target: true,
            shallow: false,
            submitted,
            deadline: submitted + TREE_BUDGET,
        }
        .submit();
    }

    // A verified journal or engine total outranks every metadata observation,
    // including a target walk that finished before the receipt arrived.
    pub(crate) fn apply_completed_target_totals(&self, id: u64, files: u64, bytes: u64) {
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status != CopyTaskStatus::Completed
            || task.verified_totals
            || task.replacement_risk
            || (task.skipped_count > 0 && task.skipped_count == task.source_count)
        {
            return;
        }
        task.verified_totals = true;
        task.set_totals(files, bytes, true);
        if let Some(profile) = task.file_profile.as_mut() {
            if profile.files > files
                || profile.bytes > bytes
                || (profile.coverage == Coverage::Complete
                    && (profile.files != files || profile.bytes != bytes))
            {
                profile.discard();
            }
        }
        drop(tasks);
        self.notify_change();
    }

    fn publish_profile(&self, id: u64, mut profile: FileProfile, kind: Option<CopyTaskSourceKind>) {
        let Ok(mut tasks) = self.tasks.write() else {
            return;
        };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if !task.accepts_profile(profile.target) {
            return;
        }
        let prior_kind = task.source_kind;
        if !profile.target && kind.is_some() {
            task.source_kind = kind;
        }
        let full = profile.coverage == Coverage::Complete;
        let disagrees = (task.verified_totals
            && (profile.files > task.file_count || (full && profile.files != task.file_count)))
            || ((task.verified_totals || task.completion_bytes_explicit)
                && (profile.bytes > task.total_bytes
                    || (full && profile.bytes != task.total_bytes)));
        if disagrees {
            profile.discard();
        } else if full && !profile.target && !task.verified_totals {
            // A destination snapshot can include unrelated later writes.
            // Only a receipt may revise the payload after completion.
            task.set_totals(profile.files, profile.bytes, false);
        }
        if profile.target
            && profile.coverage == Coverage::Complete
            && task.source_kind.is_none()
            && task.skipped_count == 0
        {
            task.source_kind = kind;
        }
        // An inaccessible/missing target adds no distribution. Keep the
        // original source observations, explicitly labelled as such.
        if !full
            && profile.coverage != Coverage::Changed
            && task
                .file_profile
                .is_some_and(|old| old.coverage == Coverage::Complete || old.files > profile.files)
        {
            return;
        }
        if task.file_profile == Some(profile) && prior_kind == task.source_kind {
            return;
        }
        task.file_profile = Some(profile);
        drop(tasks);
        self.notify_change();
    }
}

#[cfg(test)]
pub(super) fn scan_fixture(roots: &[PathBuf]) -> FileProfile {
    let mut profile = FileProfile::new(false, Coverage::Complete);
    if let Err(reason) = scan(
        roots,
        false,
        Instant::now() + TREE_BUDGET,
        TREE_BUDGET,
        &mut profile,
        &mut None,
        || true,
    ) {
        profile.coverage = reason;
    }
    profile
}

#[cfg(test)]
impl TaskRegistry {
    pub(super) fn inject_source_stats(&self, id: u64, files: u64, bytes: u64) {
        let mut profile = FileProfile::new(false, Coverage::Complete);
        profile.files = files;
        profile.bytes = bytes;
        self.publish_profile(id, profile, Some(CopyTaskSourceKind::Files));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_boundaries_and_case_insensitive_extensions_account_for_every_file() {
        let mut p = FileProfile::new(false, Coverage::Complete);
        for (name, bytes) in [
            ("a.PNG", 65535),
            ("b.zip", 65536),
            ("x", 1048576),
            ("c.unknown", 67108864),
        ] {
            assert!(p.add_file(Path::new(name), bytes));
        }
        assert_eq!(p.sizes, [1, 1, 1, 1]);
        assert_eq!(p.types, [1, 0, 0, 0, 1, 0, 0, 1, 1]);
        assert_eq!(p.files, 4);
    }

    #[test]
    fn expired_work_never_even_checks_a_root() {
        let mut p = FileProfile::new(true, Coverage::Complete);
        assert_eq!(
            scan(
                &[PathBuf::from("unused")],
                false,
                Instant::now(),
                TREE_BUDGET,
                &mut p,
                &mut None,
                || panic!("expired job")
            ),
            Err(Coverage::Time)
        );
        assert_eq!(p.entries, 0);
    }

    #[test]
    fn destination_snapshot_including_new_files_does_not_measure_payload() {
        for skipped in [0, 1] {
            let tasks = TaskRegistry::default();
            let id = tasks.prepare_shell_task(
                FastCopyCmd::Copy,
                &[PathBuf::from("a"), PathBuf::from("b")],
                Path::new("target"),
                CopyTaskEngine::FastCopy,
                TaskDetailMode::Immediate,
            );
            tasks.record_skipped_items(id, skipped);
            tasks.complete(id);
            tasks
                .tasks
                .write()
                .unwrap()
                .front_mut()
                .unwrap()
                .target_scan_requested = true;
            let before = tasks.latest().unwrap();
            let mut snapshot = FileProfile::new(true, Coverage::Complete);
            snapshot.add_file(Path::new("new.png"), 99_999);
            tasks.publish_profile(id, snapshot, None);
            let after = tasks.latest().unwrap();
            assert_eq!(after.file_profile, Some(snapshot));
            assert_eq!(after.file_count, before.file_count);
            assert_eq!(after.total_bytes_known, before.total_bytes_known);
            assert_eq!(after.transferred_bytes, before.transferred_bytes);
            assert_eq!(after.speed_bytes_per_second, before.speed_bytes_per_second);
            assert!(!after.verified_totals);
        }
    }

    #[test]
    fn merged_and_fully_skipped_outputs_cannot_supply_written_totals() {
        for merged in [true, false] {
            let tasks = TaskRegistry::default();
            let id = tasks.prepare_shell_task(
                FastCopyCmd::Copy,
                &[PathBuf::from("a")],
                Path::new("target"),
                CopyTaskEngine::WindowsSemantic,
                TaskDetailMode::Immediate,
            );
            tasks.inject_source_stats(id, 2, 100);
            if merged {
                tasks.flag_replacement_risk(id);
            } else {
                tasks.record_skipped_items(id, 1);
            }
            tasks.complete_with_bytes(id, Some(800));
            tasks.apply_completed_target_totals(id, 8, 800);
            let task = tasks.latest().unwrap();
            assert_eq!(task.total_bytes_known, !merged);
            assert_eq!(
                (
                    task.file_count,
                    task.total_bytes,
                    task.transferred_bytes,
                    task.speed_bytes_per_second
                ),
                (0, 0, 0, 0)
            );
            assert!(!task.verified_totals);
        }
    }

    #[test]
    fn partial_target_after_move_does_not_become_a_total_or_supersede_a_receipt() {
        let tasks = TaskRegistry::default();
        let id = tasks.prepare_shell_task(
            FastCopyCmd::Move,
            &[PathBuf::from(r"C:\gone")],
            Path::new(r"D:\target"),
            CopyTaskEngine::WindowsSemantic,
            TaskDetailMode::Immediate,
        );
        tasks.mark_same_volume_move(id);
        tasks.complete(id);
        {
            let mut records = tasks.tasks.write().unwrap();
            let task = records.front_mut().unwrap();
            task.target_scan_requested = true;
            task.file_profile = None;
        }
        let mut p = FileProfile::new(true, Coverage::Limit);
        p.add_file(Path::new("a.mp4"), 88);
        tasks.publish_profile(id, p, None);
        let partial = tasks.latest().unwrap();
        assert_eq!(partial.file_profile, Some(p));
        assert!(!partial.total_bytes_known);
        tasks.apply_completed_target_totals(id, 9, 123);
        tasks.inject_source_stats(id, 1, 33);
        p.coverage = Coverage::Complete;
        tasks.publish_profile(id, p, None);
        let final_task = tasks.latest().unwrap();
        assert!(final_task.verified_totals);
        assert_eq!((final_task.file_count, final_task.total_bytes), (9, 123));
        assert_eq!(final_task.speed_bytes_per_second, 0);
        assert_eq!(final_task.file_profile.unwrap().coverage, Coverage::Changed);
    }
}
