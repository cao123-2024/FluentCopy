//! One owned transfer pipeline shared by Explorer and explicit desktop commands.
//! The IPC challenge stays in the Explorer adapter. Local requests are never
//! represented as authenticated pipe clients.
use super::*;

pub(super) struct TransferWork {
    pub(super) id: u32,
    pub(super) task_id: u64,
    pub(super) handoff_id: u64,
    pub(super) prepared: PreparedShellTransfer,
    pub(super) owned_job_permit: OwnedJobPermit,
    pub(super) offered_desktop: Option<u32>,
    pub(super) tasks: TaskRegistry,
    pub(super) journal: OperationJournal,
    pub(super) conflict_decisions: ConflictDecisionRegistry,
    pub(super) reservations: DestinationReservations,
    pub(super) running: Arc<AtomicBool>,
}

impl TransferWork {
    pub(super) fn run(self) {
        let Self {
            id,
            task_id,
            handoff_id,
            prepared,
            owned_job_permit,
            offered_desktop,
            tasks: launch_tasks,
            journal: launch_journal,
            conflict_decisions: launch_conflict_decisions,
            reservations: launch_reservations,
            running: launch_running,
        } = self;
        let _owned_job_permit = owned_job_permit;
        let mut prepared = prepared;
        prepared.bind_sources(&launch_tasks, task_id);
        let Some(desktop_pid) =
            wait_for_desktop_shell(&launch_running, &launch_tasks, task_id, offered_desktop)
        else {
            finish_unstarted_shell_cancellation(
                &launch_journal,
                &launch_tasks,
                task_id,
                handoff_id,
                "任务在等待资源管理器时已取消，未写入目标",
            );
            return;
        };
        let prepared = match resolve_owned_shell_transfer(
            prepared,
            &launch_reservations,
            &launch_conflict_decisions,
            &launch_tasks,
            task_id,
            APP_CONFLICT_DECISION_TIMEOUT,
        ) {
            OwnedTransferResolution::Ready(prepared) => *prepared,
            OwnedTransferResolution::Cancelled => {
                finish_unstarted_shell_cancellation(
                    &launch_journal,
                    &launch_tasks,
                    task_id,
                    handoff_id,
                    "任务仍在等待同名处理时已取消，没有写入任何目标内容",
                );
                return;
            }
        };
        let skipped_all = matches!(prepared.execution, PreparedShellExecution::Skipped);
        if skipped_all {
            // A no-op needs no file work or volume scheduler slot.
            if retire_unstarted_owned_handoff(&launch_journal, &launch_tasks, task_id, handoff_id) {
                finish_skipped_shell_transfer(&launch_tasks, task_id, prepared.skipped_count);
            }
            return;
        }
        if !live_safe_undo_enabled(&prepared.config) {
            let _ = launch_tasks.set_undo_availability(
                task_id,
                false,
                Some("安全撤销已在设置中关闭".to_string()),
            );
        }
        if prepared.skipped_count != 0 {
            let _ = launch_tasks.update_active_detail(
                task_id,
                format!(
                    "正在传输其余项目；已按冲突规则跳过 {} 个同名项目",
                    prepared.skipped_count
                ),
            );
        }
        if matches!(prepared.execution, PreparedShellExecution::FastCopy { .. }) {
            launch_tasks.queue_copy_choice(task_id);
        }
        let _ = launch_tasks.update_active_detail(task_id, "正在等待当前磁盘上的前一个传输完成");
        let scheduler = prepared.scheduler.clone();
        let queued_at = Instant::now();
        log::info!("event=transfer_queue task={task_id} phase=waiting");
        let permit = scheduler.acquire(
            &prepared.sources,
            &prepared.destination,
            prepared.max_parallel_transfers,
            &launch_tasks,
            task_id,
        );
        let queue_wait = queued_at.elapsed();
        launch_tasks.record_queue_wait(task_id, queue_wait);
        log::info!(
            "event=transfer_queue task={task_id} phase=resolved acquired={} elapsed_ms={}",
            permit.is_some(),
            queue_wait.as_millis()
        );
        let Some(permit) = permit else {
            finish_unstarted_shell_cancellation(
                &launch_journal,
                &launch_tasks,
                task_id,
                handoff_id,
                "任务仍在调度队列中时已取消，没有写入任何目标内容",
            );
            return;
        };
        if wait_for_desktop_shell(&launch_running, &launch_tasks, task_id, Some(desktop_pid))
            .is_none()
        {
            finish_unstarted_shell_cancellation(
                &launch_journal,
                &launch_tasks,
                task_id,
                handoff_id,
                "任务在等待资源管理器时已取消，未写入目标",
            );
            return;
        }
        // A previous move can still be verifying while its target is visible.
        // Resolve lineage only after its volume permit is released.
        let record_id = match attach_operation_record(
            &prepared,
            &launch_tasks,
            task_id,
            &launch_journal,
            handoff_id,
        ) {
            Ok(record_id) => record_id,
            Err(error) => {
                log::error!("Shell batch #{id} could not persist its resolved operation: {error}");
                let detail = "无法保存已接管任务的传输计划，源和目标均未更改。请核对日志后重试。";
                let _ = launch_journal.transition(
                    handoff_id,
                    JournalState::Failed,
                    Some(detail.to_string()),
                );
                launch_tasks.fail(task_id, detail);
                return;
            }
        };
        launch_prepared_shell_transfer(
            prepared,
            &launch_tasks,
            &launch_journal,
            id,
            task_id,
            record_id,
            permit,
        );
    }
}
