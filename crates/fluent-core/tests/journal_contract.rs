#![cfg(windows)]

use std::path::{Path, PathBuf};

use fluent_core::fastcopy::FastCopyCmd;
use fluent_core::journal::{
    HistoryDirection, JournalItem, JournalState, OperationJournal, RecoveryAction, RetentionPeriod,
    UndoAction, UndoConflictKind,
};

#[test]
fn shell_collision_name_is_persisted_before_completed_undo_capture() {
    let root = temp_root("resolved-shell-target");
    let source = root.join("source").join("same.txt");
    let destination = root.join("destination");
    let requested = destination.join("same.txt");
    let actual = destination.join("same (2).txt");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&source, b"new").unwrap();
    std::fs::write(&requested, b"existing").unwrap();
    std::fs::write(&actual, b"new").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin_resolved(
            91,
            FastCopyCmd::Copy,
            &[(source, requested.clone())],
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .replace_resolved_targets(record.id, std::slice::from_ref(&actual))
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    let completed = journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    assert_eq!(completed.items[0].target_path, actual);
    assert_eq!(completed.items[0].current_path, actual);
    assert!(completed.items[0].fingerprint.is_some());
    assert_eq!(std::fs::read(requested).unwrap(), b"existing");
    std::fs::remove_dir_all(root).unwrap();
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "fluentcopy-journal-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn ambiguous_handoff_survives_restart_without_offering_undo_or_replay() {
    let root = temp_root("interrupted-shell-handoff");
    let path = root.join("operations.jsonl");
    let destination = root.join("destination");
    let source = root.join("source.txt");
    let target = destination.join("source.txt");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(&source, b"original").unwrap();
    std::fs::write(&target, b"existing").unwrap();
    let journal = OperationJournal::open(&path).unwrap();
    let locations = [(source.clone(), target.clone())];
    let id = journal
        .try_prepare_shell_handoff(1, FastCopyCmd::Move, &locations, &destination)
        .unwrap();
    let declined = journal
        .try_prepare_shell_handoff(2, FastCopyCmd::Copy, &locations, &destination)
        .unwrap();
    journal.discard_shell_handoff(declined).unwrap();
    assert!(journal.transition(id, JournalState::Running, None).is_err());
    drop(journal);

    let reopened = OperationJournal::open(&path).unwrap();
    assert!(reopened.get(declined).is_none());
    let record = reopened.get(id).unwrap();
    assert_eq!(record.state, JournalState::NeedsAttention);
    assert!(record.handoff_pending);
    assert_eq!(record.items[0].target_path, target);
    assert!(reopened.plan_undo(id).unwrap().actions.is_empty());
    assert_eq!(std::fs::read(source).unwrap(), b"original");
    assert_eq!(std::fs::read(target).unwrap(), b"existing");
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cloned_journals_serialize_concurrent_buffered_appends_without_losing_records() {
    let root = temp_root("shared-writer");
    let journal_path = root.join("operations.jsonl");
    let destination = root.join("destination");
    let journal = OperationJournal::open(&journal_path).unwrap();

    let workers = (0_u64..8)
        .map(|worker| {
            let journal = journal.clone();
            let destination = destination.clone();
            std::thread::spawn(move || {
                for item in 0_u64..16 {
                    let source = PathBuf::from(format!("source-{worker}-{item}.bin"));
                    let target = destination.join(format!("target-{worker}-{item}.bin"));
                    journal
                        .begin_resolved_buffered(
                            worker * 100 + item,
                            FastCopyCmd::Copy,
                            &[(source, target)],
                            &destination,
                        )
                        .unwrap();
                }
            })
        })
        .collect::<Vec<_>>();

    for worker in workers {
        worker.join().unwrap();
    }
    journal.sync_storage().unwrap();
    assert_eq!(journal.records().len(), 128);
    drop(journal);

    let reopened = OperationJournal::open(&journal_path).unwrap();
    assert_eq!(reopened.records().len(), 128);
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completed_copy_can_be_undone_and_then_restored_without_losing_its_record() {
    let root = temp_root("repeat-copy-history");
    let source = root.join("source").join("note.txt");
    let destination = root.join("destination");
    let target = destination.join("note.txt");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&source, b"repeatable history").unwrap();
    std::fs::write(&target, b"repeatable history").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    let undo = journal.begin_undo(record.id).unwrap();
    assert_eq!(undo.direction, HistoryDirection::Undo);
    std::fs::remove_file(&target).unwrap();
    journal.complete_undo(record.id).unwrap();

    let restore = journal.plan_undo(record.id).unwrap();
    assert_eq!(restore.direction, HistoryDirection::Restore);
    assert_eq!(
        restore.actions,
        vec![UndoAction::ReapplyCopy {
            from: source.clone(),
            to: target.clone(),
            lineage_id: record.items[0].lineage_id.clone(),
        }]
    );

    let _restore = journal.begin_undo(record.id).unwrap();
    std::fs::copy(&source, &target).unwrap();
    journal.complete_undo(record.id).unwrap();
    let next = journal.plan_undo(record.id).unwrap();
    assert_eq!(next.direction, HistoryDirection::Undo);
    assert!(next.conflicts.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_history_action_stays_retryable_only_when_the_filesystem_is_unchanged() {
    let root = temp_root("history-failure-state");
    let source = root.join("source").join("note.txt");
    let destination = root.join("destination");
    let target = destination.join("note.txt");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&source, b"safe retry").unwrap();
    std::fs::write(&target, b"safe retry").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    journal.begin_undo(record.id).unwrap();

    journal
        .abort_history_action(
            record.id,
            HistoryDirection::Undo,
            true,
            "Shell 未执行".into(),
        )
        .unwrap();
    let retryable = journal.get(record.id).unwrap();
    assert_eq!(retryable.state, JournalState::Completed);
    assert!(retryable.error.unwrap().contains("Shell 未执行"));

    journal.begin_undo(record.id).unwrap();
    std::fs::remove_file(&target).unwrap();
    journal
        .abort_history_action(
            record.id,
            HistoryDirection::Undo,
            false,
            "结果不完整".into(),
        )
        .unwrap();
    assert_eq!(
        journal.get(record.id).unwrap().state,
        JournalState::NeedsAttention
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejected_chain_undo_never_adopts_external_file_changes_as_the_new_baseline() {
    let root = temp_root("rejected-chain-undo-baseline");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    for folder in [&a, &b, &c] {
        std::fs::create_dir(folder).unwrap();
    }
    let original = a.join("move.txt");
    let middle = b.join("move.txt");
    let current = c.join("move.txt");
    std::fs::write(&original, b"journalled data").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let mut records = Vec::new();
    for (index, (source, target)) in [(&original, &middle), (&middle, &current)]
        .into_iter()
        .enumerate()
    {
        let record = journal
            .begin(
                index as u64 + 1,
                FastCopyCmd::Move,
                std::slice::from_ref(source),
                target.parent().unwrap(),
            )
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        std::fs::rename(source, target).unwrap();
        journal
            .transition(record.id, JournalState::Verifying, None)
            .unwrap();
        let completed = journal
            .transition(record.id, JournalState::Completed, None)
            .unwrap();
        records.push(completed);
    }

    let plan = journal.begin_undo(records[0].id).unwrap();
    assert!(plan.conflicts.is_empty());
    // The file was edited before the executor took its first snapshot, so the
    // rejected attempt sees the same external edit both before and after.
    std::fs::write(&current, b"external change").unwrap();
    let checked = journal.validate_undo_for_execution(&plan).unwrap();
    assert_eq!(checked.conflicts[0].kind, UndoConflictKind::ContentChanged);
    journal
        .abort_history_action(
            records[0].id,
            HistoryDirection::Undo,
            true,
            "changed before writing".into(),
        )
        .unwrap();

    let retry = journal.plan_undo(records[1].id).unwrap();
    let after = journal.get(records[1].id).unwrap();
    assert_eq!(std::fs::read(&current).unwrap(), b"external change");
    assert!(!original.exists());
    std::fs::remove_dir_all(root).unwrap();

    assert_eq!(after.items[0].fingerprint, records[1].items[0].fingerprint);
    assert_eq!(
        after.items[0].file_identity,
        records[1].items[0].file_identity
    );
    assert_eq!(retry.conflicts[0].kind, UndoConflictKind::ContentChanged);
}

#[test]
fn a_move_chain_already_back_at_its_origin_can_be_verified_in_place() {
    let root = temp_root("chain-already-at-origin");
    let start = root.join("start");
    let middle = root.join("middle");
    std::fs::create_dir(&start).unwrap();
    std::fs::create_dir(&middle).unwrap();
    let source = start.join("item.txt");
    let temporary = middle.join("item.txt");
    std::fs::write(&source, b"already at origin").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let mut ids = Vec::new();
    for (from, to) in [(&source, &temporary), (&temporary, &source)] {
        let record = journal
            .begin(
                1,
                FastCopyCmd::Move,
                std::slice::from_ref(from),
                to.parent().unwrap(),
            )
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        std::fs::rename(from, to).unwrap();
        journal
            .transition(record.id, JournalState::Verifying, None)
            .unwrap();
        journal
            .transition(record.id, JournalState::Completed, None)
            .unwrap();
        ids.push(record.id);
    }
    let plan = journal.begin_undo(ids[0]).unwrap();
    assert!(plan.conflicts.is_empty());
    assert!(matches!(&plan.actions[..], [UndoAction::RestoreMove { from, to, .. }] if from == to));
    journal.verify_history_action_result(&plan).unwrap();
    journal.complete_undo(ids[0]).unwrap();

    let restore = journal.begin_undo(ids[1]).unwrap();
    assert!(restore.conflicts.is_empty());
    assert!(
        matches!(&restore.actions[..], [UndoAction::ReapplyMove { from, to, .. }] if from == to)
    );
    journal.verify_history_action_result(&restore).unwrap();
    journal.complete_undo(ids[1]).unwrap();
    let unchanged = std::fs::read(&source).unwrap();
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(unchanged, b"already at origin");
}

#[test]
fn uncertain_live_handoff_remains_inspectable_after_restart() {
    let root = temp_root("unknown-handoff");
    let path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let id = journal.try_prepare_shell_handoff(
        101, FastCopyCmd::Copy, &[(root.join("from"), root.join("to"))], &root,
    ).unwrap();
    let pending = journal.transition(id, JournalState::NeedsAttention, Some("unknown".into())).unwrap();
    let recovery = pending.recovery.unwrap();
    assert_eq!(recovery.interrupted_state, JournalState::Prepared);
    assert_eq!(recovery.action, fluent_core::journal::RecoveryAction::InspectHandoff);
    assert!(journal.discard_shell_handoff(id).is_err());
    drop(journal);
    let reopened = OperationJournal::open(&path).unwrap();
    let record = reopened.get(id).unwrap();
    assert_eq!(record.state, JournalState::NeedsAttention);
    assert_eq!(record.recovery, Some(recovery));
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completed_record_survives_restart_and_a_truncated_tail() {
    let root = temp_root("restart");
    let path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let record = journal
        .begin(
            17,
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source\one.bin")],
            Path::new(r"C:\target"),
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    drop(journal);

    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(br#"{"schema":1,"record":"#).unwrap();
    file.sync_data().unwrap();
    drop(file);

    let reopened = OperationJournal::open(&path).unwrap();
    let loaded = reopened.get(record.id).unwrap();
    assert_eq!(loaded.state, JournalState::Completed);
    assert_eq!(
        loaded.items[0].current_path,
        PathBuf::from(r"C:\target\one.bin")
    );

    let corrupt_tail_backups = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("operations.jsonl.corrupt-tail-")
        })
        .count();
    assert_eq!(
        corrupt_tail_backups, 1,
        "the damaged suffix must be preserved for recovery diagnostics"
    );

    let after_repair = reopened
        .begin(
            18,
            FastCopyCmd::Copy,
            &[PathBuf::from(r"G:\source\two.bin")],
            Path::new(r"C:\target"),
        )
        .unwrap();
    reopened
        .transition(after_repair.id, JournalState::Running, None)
        .unwrap();
    reopened
        .transition(after_repair.id, JournalState::Verifying, None)
        .unwrap();
    reopened
        .transition(after_repair.id, JournalState::Completed, None)
        .unwrap();
    drop(reopened);

    let reopened_again = OperationJournal::open(&path).unwrap();
    assert_eq!(
        reopened_again.get(record.id).unwrap().state,
        JournalState::Completed
    );
    assert_eq!(
        reopened_again.get(after_repair.id).unwrap().state,
        JournalState::Completed,
        "the first post-repair append must remain a separate readable envelope"
    );
    drop(reopened_again);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn fluentcopy_move_records_form_a_traceable_lineage() {
    let root = temp_root("lineage");
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(
            1,
            FastCopyCmd::Move,
            &[PathBuf::from(r"A:\folder\item.bin")],
            Path::new(r"B:\folder"),
        )
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();

    let second = journal
        .begin(
            2,
            FastCopyCmd::Move,
            &[PathBuf::from(r"B:\folder\item.bin")],
            Path::new(r"Z:\final"),
        )
        .unwrap();
    assert_eq!(
        second.items[0].original_path,
        PathBuf::from(r"A:\folder\item.bin")
    );
    assert_eq!(second.items[0].lineage_id, first.items[0].lineage_id);
    assert_eq!(second.items[0].previous_record_id, Some(first.id));
    assert_eq!(
        second.items[0].source_path.as_deref(),
        Some(first.items[0].target_path.as_path())
    );
    assert_eq!(second.items[0].original_path, first.items[0].original_path);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copy_records_never_claim_that_a_later_copy_is_the_same_current_item() {
    let root = temp_root("copy-lineage");
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            &[PathBuf::from(r"A:\item.bin")],
            Path::new(r"B:\"),
        )
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(
            2,
            FastCopyCmd::Copy,
            &[PathBuf::from(r"B:\item.bin")],
            Path::new(r"C:\"),
        )
        .unwrap();

    assert_ne!(second.items[0].lineage_id, first.items[0].lineage_id);
    assert_eq!(second.items[0].previous_record_id, None);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn terminal_record_cannot_silently_return_to_running() {
    let root = temp_root("transition");
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            &[PathBuf::from(r"A:\item.bin")],
            Path::new(r"B:\"),
        )
        .unwrap();
    journal
        .transition(
            record.id,
            JournalState::Failed,
            Some("simulated failure".into()),
        )
        .unwrap();
    assert!(journal
        .transition(record.id, JournalState::Running, None)
        .is_err());
    assert_eq!(journal.get(record.id).unwrap().state, JournalState::Failed);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_undo_jumps_from_the_latest_managed_location_to_the_original_path() {
    let root = temp_root("direct-chain-undo");
    let original_parent = root.join("A");
    let middle_parent = root.join("B");
    let current_parent = root.join("C");
    std::fs::create_dir_all(&original_parent).unwrap();
    std::fs::create_dir_all(&middle_parent).unwrap();
    std::fs::create_dir_all(&current_parent).unwrap();
    let original = original_parent.join("ABC");
    let middle = middle_parent.join("ABC");
    let current = current_parent.join("ABC");
    std::fs::create_dir_all(&current).unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(
            1,
            FastCopyCmd::Move,
            std::slice::from_ref(&original),
            &middle_parent,
        )
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(
            2,
            FastCopyCmd::Move,
            std::slice::from_ref(&middle),
            &current_parent,
        )
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();
    assert!(
        !middle.exists(),
        "the intermediate B location is deliberately absent"
    );

    let plan = journal.plan_undo(first.id).unwrap();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        plan.actions,
        vec![UndoAction::RestoreMove {
            from: current,
            to: original,
            lineage_id: first.items[0].lineage_id.clone(),
        }]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn latest_record_undo_returns_multiple_managed_folders_directly_to_their_origins() {
    let root = temp_root("direct-multi-folder-chain");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    let original = [a.join("photos"), a.join("project")];
    let middle = [b.join("photos"), b.join("project")];
    let current = [c.join("photos"), c.join("project")];
    for (index, folder) in original.iter().enumerate() {
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("nested").join("file.bin"), [index as u8]).unwrap();
    }
    std::fs::create_dir_all(&b).unwrap();
    std::fs::create_dir_all(&c).unwrap();

    let journal_path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&journal_path).unwrap();
    let mut record_ids = Vec::new();
    for (task_id, sources, targets, parent) in
        [(1, &original, &middle, &b), (2, &middle, &current, &c)]
    {
        let record = journal
            .begin(task_id, FastCopyCmd::Move, sources, parent)
            .unwrap();
        journal
            .transition(record.id, JournalState::Running, None)
            .unwrap();
        for (source, target) in sources.iter().zip(targets) {
            std::fs::rename(source, target).unwrap();
        }
        journal
            .transition(record.id, JournalState::Verifying, None)
            .unwrap();
        journal.transition_completed(record.id, true).unwrap();
        record_ids.push(record.id);
    }
    std::fs::remove_dir(&b).unwrap();
    drop(journal);
    let journal = OperationJournal::open(journal_path).unwrap();
    let latest = journal.get(record_ids[1]).unwrap();
    assert!(latest
        .items
        .iter()
        .all(|item| item.previous_record_id == Some(record_ids[0])));

    let plan = journal.begin_undo(latest.id).unwrap();
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.actions.len(), original.len());
    for (index, action) in plan.actions.iter().enumerate() {
        assert_eq!(
            action,
            &UndoAction::RestoreMove {
                from: current[index].clone(),
                to: original[index].clone(),
                lineage_id: latest.items[index].lineage_id.clone(),
            }
        );
    }
    let validated = journal.validate_undo_for_execution(&plan).unwrap();
    assert!(validated.conflicts.is_empty());
    for (source, target) in current.iter().zip(&original) {
        std::fs::rename(source, target).unwrap();
    }
    journal.verify_history_action_result(&plan).unwrap();
    journal.complete_undo(latest.id).unwrap();
    for record_id in record_ids {
        assert_eq!(journal.get(record_id).unwrap().state, JournalState::Undone);
    }
    for (index, folder) in original.iter().enumerate() {
        assert_eq!(
            std::fs::read(folder.join("nested").join("file.bin")).unwrap(),
            [index as u8]
        );
        assert!(!current[index].exists());
    }
    assert!(!b.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn external_move_breaks_the_chain_instead_of_searching_the_whole_disk() {
    let root = temp_root("broken-chain");
    let original = root.join("A").join("item.bin");
    let target_parent = root.join("B");
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Move,
            std::slice::from_ref(&original),
            &target_parent,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    let plan = journal.plan_undo(record.id).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ChainInterrupted);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copy_undo_refuses_to_remove_a_folder_that_changed_after_completion() {
    let root = temp_root("changed-copy");
    let source_parent = root.join("source");
    let destination = root.join("destination");
    let source = source_parent.join("folder");
    let target = destination.join("folder");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(source.join("original.bin"), b"original").unwrap();
    std::fs::write(target.join("original.bin"), b"original").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    std::fs::write(target.join("added-by-user.txt"), b"keep me").unwrap();

    let plan = journal.plan_undo(record.id).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ContentChanged);
    assert!(target.join("added-by-user.txt").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completing_a_chain_undo_invalidates_every_managed_hop() {
    let root = temp_root("chain-state");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::create_dir_all(c.join("item")).unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, &[a.join("item")], &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(2, FastCopyCmd::Move, &[b.join("item")], &c)
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();

    let plan = journal.begin_undo(first.id).unwrap();
    assert!(plan.conflicts.is_empty());
    assert_eq!(journal.get(first.id).unwrap().state, JournalState::Undoing);
    assert_eq!(journal.get(second.id).unwrap().state, JournalState::Undoing);
    assert!(
        journal.complete_undo(first.id).is_err(),
        "the move has not happened yet"
    );
    std::fs::rename(c.join("item"), a.join("item")).unwrap();
    journal.complete_undo(first.id).unwrap();
    assert_eq!(journal.get(first.id).unwrap().state, JournalState::Undone);
    assert_eq!(journal.get(second.id).unwrap().state, JournalState::Undone);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn restoring_from_any_undone_hop_skips_the_missing_middle_location() {
    let root = temp_root("chain-restore-from-any-hop");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    let original = a.join("item.bin");
    let middle = b.join("item.bin");
    let current = c.join("item.bin");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&c).unwrap();
    std::fs::write(&current, b"managed lineage").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();

    let first = journal
        .begin(1, FastCopyCmd::Move, std::slice::from_ref(&original), &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(2, FastCopyCmd::Move, std::slice::from_ref(&middle), &c)
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();

    let undo = journal.begin_undo(first.id).unwrap();
    assert!(undo.conflicts.is_empty());
    std::fs::rename(&current, &original).unwrap();
    journal.verify_history_action_result(&undo).unwrap();
    journal.complete_undo(first.id).unwrap();
    assert!(!b.exists(), "the missing B directory stays irrelevant");

    let restore = journal.plan_undo(second.id).unwrap();
    assert!(restore.conflicts.is_empty());
    assert_eq!(
        restore.actions,
        vec![UndoAction::ReapplyMove {
            from: original,
            to: current,
            lineage_id: first.items[0].lineage_id.clone(),
        }]
    );
    let started_restore = journal.begin_undo(second.id).unwrap();
    assert!(journal
        .validate_undo_for_execution(&started_restore)
        .unwrap()
        .conflicts
        .is_empty());
    std::fs::create_dir(&b).unwrap();
    std::fs::write(&middle, b"unrelated replacement").unwrap();
    std::fs::rename(a.join("item.bin"), c.join("item.bin")).unwrap();
    journal.complete_undo(second.id).unwrap();
    for id in [first.id, second.id] {
        let record = journal.get(id).unwrap();
        assert_eq!(record.items[0].current_path, c.join("item.bin"));
        assert_eq!(
            record.items[0].file_identity,
            journal.get(second.id).unwrap().items[0].file_identity
        );
    }
    let unrelated = journal.begin(3, FastCopyCmd::Move, &[middle], &a).unwrap();
    assert_eq!(unrelated.items[0].previous_record_id, None);
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn keep_both_records_the_actual_resolved_name_and_never_the_existing_file() {
    let root = temp_root("resolved-copy-name");
    let source = root.join("source").join("photo.jpg");
    let destination = root.join("destination");
    let existing = destination.join("photo.jpg");
    let resolved = destination.join("photo (2).jpg");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&source, b"new").unwrap();
    std::fs::write(&existing, b"existing").unwrap();
    std::fs::write(&resolved, b"new").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();

    let record = journal
        .begin_resolved(
            1,
            FastCopyCmd::Copy,
            &[(source, resolved.clone())],
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    let plan = journal.plan_undo(record.id).unwrap();
    assert_eq!(
        plan.actions,
        vec![UndoAction::RemoveCopy {
            path: resolved,
            lineage_id: record.items[0].lineage_id.clone(),
        }]
    );
    assert_eq!(std::fs::read(existing).unwrap(), b"existing");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn restart_converges_every_interrupted_state_to_a_stable_recovery_item() {
    let root = temp_root("recovery-model");
    let path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&path).unwrap();

    let prepared = journal
        .begin(1, FastCopyCmd::Copy, &[root.join("prepared.bin")], &root)
        .unwrap();
    let running = journal
        .begin(2, FastCopyCmd::Copy, &[root.join("running.bin")], &root)
        .unwrap();
    journal
        .transition(running.id, JournalState::Running, None)
        .unwrap();
    let verifying = journal
        .begin(3, FastCopyCmd::Copy, &[root.join("verifying.bin")], &root)
        .unwrap();
    journal
        .transition(verifying.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(verifying.id, JournalState::Verifying, None)
        .unwrap();
    let rolling_back = journal
        .begin(4, FastCopyCmd::Move, &[root.join("rolling.bin")], &root)
        .unwrap();
    journal
        .transition(rolling_back.id, JournalState::RollingBack, None)
        .unwrap();

    let undo_source = root.join("undo-source.bin");
    let undo_destination = root.join("undo-destination");
    let undo_target = undo_destination.join("undo-source.bin");
    std::fs::create_dir_all(&undo_destination).unwrap();
    std::fs::write(&undo_target, b"owned by FluentCopy").unwrap();
    let undoing = journal
        .begin(
            5,
            FastCopyCmd::Copy,
            std::slice::from_ref(&undo_source),
            &undo_destination,
        )
        .unwrap();
    journal
        .transition(undoing.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(undoing.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(undoing.id, JournalState::Completed, None)
        .unwrap();
    journal.begin_undo(undoing.id).unwrap();
    drop(journal);

    let reopened = OperationJournal::open(&path).unwrap();
    for id in [
        prepared.id,
        running.id,
        verifying.id,
        rolling_back.id,
        undoing.id,
    ] {
        assert_eq!(
            reopened.get(id).unwrap().state,
            JournalState::NeedsAttention
        );
    }
    let recovery = reopened.recovery_items();
    assert_eq!(recovery.len(), 5);
    assert_eq!(
        recovery
            .iter()
            .find(|item| item.record_id == undoing.id)
            .unwrap()
            .action,
        RecoveryAction::InspectInterruptedUndo
    );
    assert!(recovery
        .iter()
        .filter(|item| item.record_id != undoing.id)
        .all(|item| item.action == RecoveryAction::InspectAndRollback));

    drop(reopened);
    let reopened_again = OperationJournal::open(&path).unwrap();
    assert_eq!(reopened_again.recovery_items(), recovery);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_undo_supports_a_file_chain_and_skips_a_missing_middle_folder() {
    let root = temp_root("direct-file-chain");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&c).unwrap();
    let original = a.join("ABC.bin");
    let middle = b.join("ABC.bin");
    let current = c.join("ABC.bin");
    std::fs::write(&current, b"same managed file").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, std::slice::from_ref(&original), &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(2, FastCopyCmd::Move, std::slice::from_ref(&middle), &c)
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();

    assert!(!b.exists());
    let plan = journal.plan_undo(first.id).unwrap();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        plan.actions,
        vec![UndoAction::RestoreMove {
            from: current,
            to: original,
            lineage_id: first.items[0].lineage_id.clone(),
        }]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_undo_rejects_an_external_replacement_at_the_recorded_path() {
    let root = temp_root("move-external-replacement");
    let source = root.join("A").join("item.bin");
    let destination = root.join("B");
    let target = destination.join("item.bin");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"managed").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Move,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    std::fs::write(&target, b"replaced externally with different bytes").unwrap();
    let plan = journal.plan_undo(record.id).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ContentChanged);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_new_object_at_an_old_managed_path_starts_a_new_move_lineage() {
    let root = temp_root("move-lineage-external-replacement");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    let outside = root.join("outside");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::create_dir_all(&c).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let original = a.join("item.bin");
    let managed_target = b.join("item.bin");
    std::fs::write(&managed_target, b"managed object").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, std::slice::from_ref(&original), &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    let first = journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();

    std::fs::rename(&managed_target, outside.join("item.bin")).unwrap();
    std::fs::write(&managed_target, b"unrelated replacement").unwrap();
    let second = journal
        .begin(
            2,
            FastCopyCmd::Move,
            std::slice::from_ref(&managed_target),
            &c,
        )
        .unwrap();

    assert_ne!(second.items[0].lineage_id, first.items[0].lineage_id);
    assert_eq!(second.items[0].previous_record_id, None);
    assert_eq!(second.items[0].original_path, managed_target);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn undo_refuses_to_split_a_previous_multi_item_move_record() {
    let root = temp_root("mixed-lineage-batch-undo");
    let source_parent = root.join("A");
    let middle_parent = root.join("B");
    let final_parent = root.join("C");
    std::fs::create_dir_all(&source_parent).unwrap();
    std::fs::create_dir_all(&middle_parent).unwrap();
    std::fs::create_dir_all(&final_parent).unwrap();
    let source_x = source_parent.join("x.bin");
    let source_y = source_parent.join("y.bin");
    let middle_x = middle_parent.join("x.bin");
    let middle_y = middle_parent.join("y.bin");
    let final_x = final_parent.join("x.bin");
    std::fs::write(&middle_x, b"x").unwrap();
    std::fs::write(&middle_y, b"y").unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, &[source_x, source_y], &middle_parent)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();

    let second = journal
        .begin(
            2,
            FastCopyCmd::Move,
            std::slice::from_ref(&middle_x),
            &final_parent,
        )
        .unwrap();
    std::fs::rename(&middle_x, &final_x).unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();

    let plan = journal.plan_undo(second.id).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ChainInterrupted);
    assert!(plan.conflicts[0].message.contains("同批次"));
    assert_eq!(
        journal.get(first.id).unwrap().state,
        JournalState::Completed
    );
    assert_eq!(
        journal.get(second.id).unwrap().state,
        JournalState::Completed
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failing_one_move_undo_converges_the_entire_undoing_chain() {
    let root = temp_root("undo-failure-chain");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(c.join("item")).unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, &[a.join("item")], &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(2, FastCopyCmd::Move, &[b.join("item")], &c)
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();
    journal.begin_undo(first.id).unwrap();

    journal
        .transition(first.id, JournalState::Failed, Some("undo failed".into()))
        .unwrap();
    for id in [first.id, second.id] {
        let record = journal.get(id).unwrap();
        assert_eq!(record.state, JournalState::Failed);
        assert_eq!(record.error.as_deref(), Some("undo failed"));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_chain_state_changes_are_persisted_as_one_durable_batch() {
    let root = temp_root("undo-batch");
    let path = root.join("operations.jsonl");
    let a = root.join("A");
    let b = root.join("B");
    let c = root.join("C");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(c.join("item")).unwrap();
    let journal = OperationJournal::open(&path).unwrap();
    let first = journal
        .begin(1, FastCopyCmd::Move, &[a.join("item")], &b)
        .unwrap();
    journal
        .transition(first.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(first.id, JournalState::Completed, None)
        .unwrap();
    let second = journal
        .begin(2, FastCopyCmd::Move, &[b.join("item")], &c)
        .unwrap();
    journal
        .transition(second.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(second.id, JournalState::Completed, None)
        .unwrap();
    let before = std::fs::read_to_string(&path).unwrap().lines().count();

    journal.begin_undo(first.id).unwrap();
    let after = std::fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(
        after,
        before + 1,
        "the whole chain must be one JSONL transaction"
    );
    drop(journal);

    let reopened = OperationJournal::open(&path).unwrap();
    assert_eq!(
        reopened.get(first.id).unwrap().state,
        JournalState::NeedsAttention
    );
    assert_eq!(
        reopened.get(second.id).unwrap().state,
        JournalState::NeedsAttention
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn retention_prunes_only_old_terminal_records_and_persists_tombstones() {
    let root = temp_root("retention");
    let path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let completed = journal
        .begin(1, FastCopyCmd::Copy, &[root.join("completed.bin")], &root)
        .unwrap();
    journal
        .transition(completed.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(completed.id, JournalState::Verifying, None)
        .unwrap();
    let completed = journal
        .transition(completed.id, JournalState::Completed, None)
        .unwrap();
    let failed = journal
        .begin(2, FastCopyCmd::Copy, &[root.join("failed.bin")], &root)
        .unwrap();
    let failed = journal
        .transition(failed.id, JournalState::Failed, Some("expected".into()))
        .unwrap();
    let active = journal
        .begin(3, FastCopyCmd::Copy, &[root.join("active.bin")], &root)
        .unwrap();
    journal
        .transition(active.id, JournalState::Running, None)
        .unwrap();
    let now = completed.updated_at_ms.max(failed.updated_at_ms) + 2 * 24 * 60 * 60 * 1_000;

    let report = journal
        .prune_terminal_records(RetentionPeriod::OneDay, now)
        .unwrap();
    assert_eq!(report.removed_ids, vec![completed.id, failed.id]);
    assert!(journal.get(completed.id).is_none());
    assert!(journal.get(failed.id).is_none());
    assert_eq!(journal.get(active.id).unwrap().state, JournalState::Running);
    drop(journal);

    let reopened = OperationJournal::open(&path).unwrap();
    assert!(reopened.get(completed.id).is_none());
    assert!(reopened.get(failed.id).is_none());
    assert_eq!(
        reopened.get(active.id).unwrap().state,
        JournalState::NeedsAttention
    );
    let forever = reopened
        .prune_terminal_records(RetentionPeriod::Forever, u64::MAX)
        .unwrap();
    assert!(forever.removed_ids.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pruning_the_highest_record_never_reuses_its_durable_id_after_restart() {
    let root = temp_root("retention-id");
    let path = root.join("operations.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let record = journal
        .begin(1, FastCopyCmd::Copy, &[root.join("old.bin")], &root)
        .unwrap();
    let record = journal
        .transition(record.id, JournalState::Failed, Some("old".into()))
        .unwrap();
    journal
        .prune_terminal_records(
            RetentionPeriod::OneDay,
            record.updated_at_ms + 2 * 24 * 60 * 60 * 1_000,
        )
        .unwrap();
    drop(journal);

    let reopened = OperationJournal::open(&path).unwrap();
    let next = reopened
        .begin(2, FastCopyCmd::Copy, &[root.join("new.bin")], &root)
        .unwrap();
    assert!(
        next.id > record.id,
        "durable record ids must never be reused"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn history_limit_prunes_only_the_oldest_terminal_records() {
    let root = temp_root("history-limit");
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let mut terminal_ids = Vec::new();
    for task_id in 1..=3 {
        let record = journal
            .begin(
                task_id,
                FastCopyCmd::Copy,
                &[root.join(format!("terminal-{task_id}.bin"))],
                &root,
            )
            .unwrap();
        terminal_ids.push(
            journal
                .transition(record.id, JournalState::Failed, Some("expected".into()))
                .unwrap()
                .id,
        );
    }
    let active = journal
        .begin(9, FastCopyCmd::Move, &[root.join("active")], &root)
        .unwrap();
    journal
        .transition(active.id, JournalState::Running, None)
        .unwrap();

    let report = journal
        .prune_terminal_records_with_limit(RetentionPeriod::Forever, u64::MAX, 2)
        .unwrap();

    assert_eq!(report.removed_ids, vec![terminal_ids[0]]);
    assert!(journal.get(terminal_ids[0]).is_none());
    assert!(journal.get(terminal_ids[1]).is_some());
    assert!(journal.get(terminal_ids[2]).is_some());
    assert_eq!(journal.get(active.id).unwrap().state, JournalState::Running);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn undo_plan_is_revalidated_immediately_before_execution() {
    let root = temp_root("undo-toctou");
    let source = root.join("source").join("item.bin");
    let destination = root.join("destination");
    let target = destination.join("item.bin");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"managed bytes").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    let plan = journal.begin_undo(record.id).unwrap();
    assert!(plan.conflicts.is_empty());

    std::fs::write(&target, b"changed after begin_undo").unwrap();
    let revalidated = journal.validate_undo_for_execution(&plan).unwrap();
    assert!(revalidated.actions.is_empty());
    assert_eq!(
        revalidated.conflicts[0].kind,
        UndoConflictKind::ContentChanged
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn undo_plan_rejects_a_replacement_file_with_the_same_length_and_modified_time() {
    let root = temp_root("undo-file-identity-plan");
    let source = root.join("source").join("item.bin");
    let destination = root.join("destination");
    let target = destination.join("item.bin");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"same bytes").unwrap();
    let original_modified = std::fs::metadata(&target).unwrap().modified().unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    std::fs::remove_file(&target).unwrap();
    std::fs::write(&target, b"same bytes").unwrap();
    let replacement = std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .unwrap();
    replacement
        .set_times(std::fs::FileTimes::new().set_modified(original_modified))
        .unwrap();
    drop(replacement);

    let plan = journal.plan_undo(record.id).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ContentChanged);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn undo_plan_rejects_in_place_edits_even_when_size_and_modified_time_match() {
    let root = temp_root("undo-in-place-content-plan");
    let source = root.join("source").join("item.bin");
    let destination = root.join("destination");
    let target = destination.join("item.bin");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"original bytes").unwrap();
    let original_modified = std::fs::metadata(&target).unwrap().modified().unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();

    std::fs::write(&target, b"changed! bytes").unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(original_modified))
        .unwrap();
    drop(file);
    let plan = journal.plan_undo(record.id).unwrap();
    assert!(plan.actions.is_empty(), "changed bytes must not be removed");
    assert_eq!(plan.conflicts[0].kind, UndoConflictKind::ContentChanged);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn final_undo_validation_rejects_in_place_child_edits_with_restored_time() {
    let root = temp_root("undo-in-place-child-final");
    let source = root.join("source").join("folder");
    let destination = root.join("destination");
    let target = destination.join("folder");
    let child = target.join("child.bin");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(&child, b"original bytes").unwrap();
    let original_modified = std::fs::metadata(&child).unwrap().modified().unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    let plan = journal.begin_undo(record.id).unwrap();
    assert!(plan.conflicts.is_empty());

    std::fs::write(&child, b"changed! bytes").unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&child)
        .unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(original_modified))
        .unwrap();
    drop(file);
    let revalidated = journal.validate_undo_for_execution(&plan).unwrap();
    assert!(
        revalidated.actions.is_empty(),
        "changed child must not be removed"
    );
    assert_eq!(
        revalidated.conflicts[0].kind,
        UndoConflictKind::ContentChanged
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn final_undo_validation_rejects_a_replacement_directory_with_the_same_tree_shape() {
    let root = temp_root("undo-directory-identity-final");
    let source = root.join("source").join("managed-folder");
    let destination = root.join("destination");
    let target = destination.join("managed-folder");
    std::fs::create_dir_all(&target).unwrap();

    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    let plan = journal.begin_undo(record.id).unwrap();
    assert!(plan.conflicts.is_empty());

    std::fs::remove_dir(&target).unwrap();
    std::fs::create_dir(&target).unwrap();

    let revalidated = journal.validate_undo_for_execution(&plan).unwrap();
    assert!(revalidated.actions.is_empty());
    assert_eq!(revalidated.conflicts.len(), 1);
    assert_eq!(
        revalidated.conflicts[0].kind,
        UndoConflictKind::ContentChanged
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completed_target_identity_is_durable_and_old_items_default_to_none() {
    let root = temp_root("durable-file-identity");
    let source = root.join("source").join("item.bin");
    let destination = root.join("destination");
    let target = destination.join("item.bin");
    let journal_path = root.join("operations.jsonl");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"managed bytes").unwrap();

    let journal = OperationJournal::open(&journal_path).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();
    let completed = journal
        .transition(record.id, JournalState::Completed, None)
        .unwrap();
    let identity = completed.items[0]
        .file_identity
        .expect("a completed Windows target must record its open-handle identity");
    drop(journal);

    let reopened = OperationJournal::open(&journal_path).unwrap();
    assert_eq!(
        reopened.get(record.id).unwrap().items[0].file_identity,
        Some(identity)
    );
    let persisted = std::fs::read_to_string(&journal_path).unwrap();
    assert!(persisted.contains("\"volume_serial_number\""));
    assert!(persisted.contains("\"file_id\""));

    let legacy_item: JournalItem = serde_json::from_value(serde_json::json!({
        "lineage_id": "legacy",
        "original_path": "A:\\item.bin",
        "current_path": "B:\\item.bin",
        "target_path": "B:\\item.bin",
        "previous_record_id": null,
        "fingerprint": null
    }))
    .unwrap();
    assert_eq!(legacy_item.file_identity, None);

    let legacy_path = root.join("legacy-operations.jsonl");
    let mut legacy_lines = String::new();
    for line in persisted.lines() {
        let mut envelope: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(items) = envelope
            .get_mut("record")
            .and_then(|record| record.get_mut("items"))
            .and_then(serde_json::Value::as_array_mut)
        {
            for item in items {
                item.as_object_mut().unwrap().remove("file_identity");
            }
        }
        legacy_lines.push_str(&serde_json::to_string(&envelope).unwrap());
        legacy_lines.push('\n');
    }
    std::fs::write(&legacy_path, legacy_lines).unwrap();
    let legacy_journal = OperationJournal::open(&legacy_path).unwrap();
    let legacy_plan = legacy_journal.plan_undo(record.id).unwrap();
    assert!(legacy_plan.actions.is_empty());
    assert_eq!(legacy_plan.conflicts.len(), 1);
    assert_eq!(
        legacy_plan.conflicts[0].kind,
        UndoConflictKind::ContentChanged
    );

    let metadata_only_path = root.join("metadata-only-operations.jsonl");
    let mut metadata_only_lines = String::new();
    for line in persisted.lines() {
        let mut envelope: serde_json::Value = serde_json::from_str(line).unwrap();
        if let Some(items) = envelope
            .get_mut("record")
            .and_then(|record| record.get_mut("items"))
            .and_then(serde_json::Value::as_array_mut)
        {
            for item in items {
                if let Some(fingerprint) = item.get_mut("fingerprint") {
                    if let Some(fields) = fingerprint.as_object_mut() {
                        fields.remove("content_digest");
                    }
                }
            }
        }
        metadata_only_lines.push_str(&serde_json::to_string(&envelope).unwrap());
        metadata_only_lines.push('\n');
    }
    std::fs::write(&metadata_only_path, metadata_only_lines).unwrap();
    let metadata_only_journal = OperationJournal::open(&metadata_only_path).unwrap();
    let metadata_only_plan = metadata_only_journal.plan_undo(record.id).unwrap();
    assert!(metadata_only_plan.actions.is_empty());
    assert_eq!(
        metadata_only_plan.conflicts[0].kind,
        UndoConflictKind::ContentChanged
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completion_can_skip_recursive_undo_fingerprinting_but_keep_file_identity() {
    let root = temp_root("completion-without-safe-undo-scan");
    let source = root.join("source").join("item.bin");
    let destination = root.join("destination");
    let target = destination.join("item.bin");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(&target, b"payload").unwrap();
    let journal = OperationJournal::open(root.join("operations.jsonl")).unwrap();
    let record = journal
        .begin(
            1,
            FastCopyCmd::Copy,
            std::slice::from_ref(&source),
            &destination,
        )
        .unwrap();
    journal
        .transition(record.id, JournalState::Running, None)
        .unwrap();
    journal
        .transition(record.id, JournalState::Verifying, None)
        .unwrap();

    let completed = journal
        .transition_completed(record.id, false)
        .expect("completion without safe undo must still be durable");

    assert_eq!(completed.state, JournalState::Completed);
    assert_eq!(completed.items[0].current_path, target);
    assert_eq!(completed.items[0].fingerprint, None);
    assert!(completed.items[0].file_identity.is_some());
    assert!(!journal.plan_undo(record.id).unwrap().conflicts.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}
