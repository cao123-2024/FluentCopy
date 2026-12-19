#![cfg(windows)]

use fluent_core::fastcopy::FastCopyCmd;
use fluent_core::journal::{
    JournalState, OperationJournal, RetentionPeriod, UndoAction, UndoConflictKind,
};
use std::path::{Path, PathBuf};

fn locations(label: &str) -> (PathBuf, [PathBuf; 4]) {
    let root = std::env::temp_dir().join(format!(
        "fluentcopy-links-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let files = ["A", "B", "C", "D"].map(|directory| {
        let path = root.join(directory);
        std::fs::create_dir_all(&path).unwrap();
        path.join("game.dat")
    });
    std::fs::write(&files[0], b"test content").unwrap();
    (root, files)
}

fn finish(journal: &OperationJournal, id: u64, from: &Path, to: &Path) {
    journal.transition(id, JournalState::Running, None).unwrap();
    std::fs::rename(from, to).unwrap();
    journal
        .transition(id, JournalState::Verifying, None)
        .unwrap();
    journal
        .transition(id, JournalState::Completed, None)
        .unwrap();
}

fn transfer(journal: &OperationJournal, from: &Path, to: &Path) -> u64 {
    let record = journal
        .begin(
            1,
            FastCopyCmd::Move,
            &[from.to_owned()],
            to.parent().unwrap(),
        )
        .unwrap();
    finish(journal, record.id, from, to);
    record.id
}

#[test]
fn earlier_handoff_can_finish_last_and_still_drive_undo_and_restore() {
    let (root, [a, b, c, _]) = locations("order");
    let path = root.join("ops.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let next = [(b.clone(), c.clone())];
    let last = journal
        .try_prepare_shell_handoff(2, FastCopyCmd::Move, &next, c.parent().unwrap())
        .unwrap();
    let first = transfer(&journal, &a, &b);
    assert!(first > last);
    journal.confirm_shell_handoff(last, &next).unwrap();
    finish(&journal, last, &b, &c);
    drop(journal);

    let journal = OperationJournal::open(&path).unwrap();
    assert!(journal
        .history_rows()
        .iter()
        .all(|row| row.move_tip_ids == [Some(last)]));
    let undo = journal.begin_undo(first).unwrap();
    assert!(
        matches!(&undo.actions[..], [UndoAction::RestoreMove { from, to, .. }] if from == &c && to == &a)
    );
    assert_eq!(journal.validate_undo_for_execution(&undo).unwrap(), undo);
    std::fs::rename(&c, &a).unwrap();
    journal.complete_undo(first).unwrap();
    let redo = journal.begin_undo(last).unwrap();
    assert!(
        matches!(&redo.actions[..], [UndoAction::ReapplyMove { from, to, .. }] if from == &a && to == &c)
    );
    std::fs::rename(&a, &c).unwrap();
    journal.complete_undo(last).unwrap();
    assert_eq!(journal.plan_undo(last).unwrap().actions, undo.actions);
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn external_return_to_a_superseded_path_does_not_rejoin_the_old_chain() {
    let (root, [a, b, c, d]) = locations("external");
    let journal = OperationJournal::open(root.join("ops.jsonl")).unwrap();
    let first = transfer(&journal, &a, &b);
    transfer(&journal, &b, &c);
    std::fs::rename(&c, &b).unwrap();
    let newest = transfer(&journal, &b, &d);
    assert_eq!(
        journal.get(newest).unwrap().items[0].previous_record_id,
        None
    );
    let undo = journal.plan_undo(newest).unwrap();
    assert!(
        matches!(&undo.actions[..], [UndoAction::RestoreMove { from, to, .. }] if from == &d && to == &b)
    );
    assert_eq!(
        journal.plan_undo(first).unwrap().conflicts[0].kind,
        UndoConflictKind::ChainInterrupted
    );
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pruned_parent_cannot_authorize_an_unrecorded_jump_or_a_new_link() {
    let (root, [a, b, c, d]) = locations("retention");
    let path = root.join("ops.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let first = transfer(&journal, &a, &b);
    let last = transfer(&journal, &b, &c);
    let removed = journal
        .prune_terminal_records_with_limit(RetentionPeriod::Forever, u64::MAX, 1)
        .unwrap();
    assert_eq!(removed.removed_ids, vec![first]);
    drop(journal);
    let journal = OperationJournal::open(&path).unwrap();
    assert_eq!(journal.history_rows()[0].move_tip_ids, vec![None]);
    let blocked = journal.begin_undo(last).unwrap();
    assert!(blocked.actions.is_empty());
    assert_eq!(
        blocked.conflicts[0].kind,
        UndoConflictKind::ChainInterrupted
    );
    assert_eq!(journal.get(last).unwrap().state, JournalState::Completed);
    let newest = transfer(&journal, &c, &d);
    assert_eq!(
        journal.get(newest).unwrap().items[0].previous_record_id,
        None
    );
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pruning_the_tip_of_an_undone_chain_does_not_resurrect_an_intermediate_destination() {
    let (root, [a, b, c, _]) = locations("pruned-tip");
    let path = root.join("ops.jsonl");
    let journal = OperationJournal::open(&path).unwrap();
    let next = [(b.clone(), c.clone())];
    let last = journal
        .try_prepare_shell_handoff(2, FastCopyCmd::Move, &next, c.parent().unwrap())
        .unwrap();
    let first = transfer(&journal, &a, &b);
    journal.confirm_shell_handoff(last, &next).unwrap();
    finish(&journal, last, &b, &c);
    let undo = journal.begin_undo(last).unwrap();
    assert!(undo.conflicts.is_empty());
    std::fs::rename(&c, &a).unwrap();
    journal.complete_undo(last).unwrap();
    // All legs get the same completion time. The earlier handoff is pruned first.
    let removed = journal
        .prune_terminal_records_with_limit(RetentionPeriod::Forever, u64::MAX, 1)
        .unwrap();
    assert_eq!(removed.removed_ids, vec![last]);
    drop(journal);
    let reopened = OperationJournal::open(&path).unwrap();
    assert!(reopened.get(first).unwrap().items[0].continuation_pruned);
    let blocked = reopened.begin_undo(first).unwrap();
    assert_eq!(
        blocked.direction,
        fluent_core::journal::HistoryDirection::Restore
    );
    assert!(blocked.actions.is_empty());
    assert_eq!(
        blocked.conflicts[0].kind,
        UndoConflictKind::ChainInterrupted
    );
    assert!(a.exists() && !b.exists() && !c.exists());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}
