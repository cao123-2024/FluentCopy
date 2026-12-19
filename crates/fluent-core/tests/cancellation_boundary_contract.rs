#![cfg(windows)]

use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use fluent_core::fastcopy::FastCopyCmd;
use fluent_core::tasks::{CopyTaskEngine, CopyTaskStatus, TaskDetailMode, TaskRegistry};

// These tests exercise only the in-memory state machine: no engine, windows,
// source files, or destination files are created.
fn verifying_task() -> (TaskRegistry, u64) {
    let registry = TaskRegistry::default();
    let destination = std::env::temp_dir().join("fluentcopy-state-only-cancel-contract");
    let id = registry.prepare_shell_task(
        FastCopyCmd::Copy,
        &[],
        &destination,
        CopyTaskEngine::WindowsSemantic,
        TaskDetailMode::Immediate,
    );
    registry.mark_running(id).unwrap();
    registry.mark_verifying(id).unwrap();
    (registry, id)
}

#[test]
fn cancel_after_worker_observes_verifying_prevents_its_completion_commit() {
    let (registry, id) = verifying_task();
    let worker_registry = registry.clone();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        assert_eq!(
            worker_registry.latest().unwrap().status,
            CopyTaskStatus::Verifying
        );
        observed_tx.send(()).unwrap();
        resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker_registry.complete_if_not_cancelled(id, Some(7))
    });

    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    registry.cancel(id).unwrap();
    resume_tx.send(()).unwrap();
    assert!(!worker.join().unwrap());
    assert_eq!(
        registry.latest().unwrap().status,
        CopyTaskStatus::RollingBack
    );
    assert!(registry.cancel_requested(id));

    registry.mark_cancelled(id).unwrap();
    assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Cancelled);
    assert!(!registry.complete_if_not_cancelled(id, Some(7)));
}

#[test]
fn completed_worker_rejects_late_cancel_without_changing_the_terminal_result() {
    let (registry, id) = verifying_task();
    let worker_registry = registry.clone();
    assert!(
        thread::spawn(move || worker_registry.complete_if_not_cancelled(id, Some(7)))
            .join()
            .unwrap()
    );

    assert!(registry.cancel(id).is_err());
    let task = registry.latest().unwrap();
    assert_eq!(task.status, CopyTaskStatus::Completed);
    assert_eq!(task.transferred_bytes, 7);
    assert_eq!(task.progress_percent, Some(100.0));
    assert!(!registry.cancel_requested(id));
    assert!(registry.mark_cancelled(id).is_err());
    assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Completed);
}

#[test]
fn concurrent_cancel_and_completion_have_exactly_one_winner() {
    for iteration in 0..256 {
        let (registry, id) = verifying_task();
        let start = Arc::new(Barrier::new(3));
        let cancel_registry = registry.clone();
        let cancel_start = Arc::clone(&start);
        let canceller = thread::spawn(move || {
            cancel_start.wait();
            cancel_registry.cancel(id).is_ok()
        });
        let completion_registry = registry.clone();
        let completion_start = Arc::clone(&start);
        let completer = thread::spawn(move || {
            completion_start.wait();
            completion_registry.complete_if_not_cancelled(id, Some(7))
        });
        start.wait();
        let cancelled = canceller.join().unwrap();
        let completed = completer.join().unwrap();

        assert_ne!(
            cancelled, completed,
            "iteration {iteration}: exactly one winner"
        );
        if cancelled {
            assert_eq!(
                registry.latest().unwrap().status,
                CopyTaskStatus::RollingBack
            );
            assert!(registry.cancel_requested(id));
            registry.mark_cancelled(id).unwrap();
            assert_eq!(registry.latest().unwrap().status, CopyTaskStatus::Cancelled);
        } else {
            let task = registry.latest().unwrap();
            assert_eq!(task.status, CopyTaskStatus::Completed);
            assert_eq!(task.transferred_bytes, 7);
            assert!(!registry.cancel_requested(id));
        }
        assert!(registry.cancel(id).is_err());
        assert!(!registry.complete_if_not_cancelled(id, Some(99)));
    }
}
