//! Explicit, local-only transfers. A panel request never travels through the
//! Explorer pipe, so it cannot be replayed or waiting on a bridge handshake.
use super::*;
use anyhow::{anyhow, ensure};
use std::{collections::HashSet, os::windows::fs::MetadataExt, path::Component};

const MAX_SELECTION: usize = 1024;

#[derive(Clone)]
pub struct PanelTransfers {
    config: SharedConfig,
    running: Arc<AtomicBool>,
    tasks: TaskRegistry,
    journal: OperationJournal,
    decisions: ConflictDecisionRegistry,
    jobs: OwnedJobLimiter,
    reservations: DestinationReservations,
}

impl LocalService {
    /// Clone the service context before doing any potentially slow file I/O.
    pub fn panel_transfers(&self) -> PanelTransfers {
        PanelTransfers {
            config: self.config.clone(),
            running: self.running.clone(),
            tasks: self.tasks.clone(),
            journal: self.journal.clone(),
            decisions: self.conflict_decisions.clone(),
            jobs: self.owned_jobs.clone(),
            reservations: self.reservations.clone(),
        }
    }
}

fn resolved(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|item| matches!(item, Component::ParentDir)),
        "请选择绝对路径。"
    );
    ensure!(
        matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::UNC(..))),
        "该路径无法通过面板安全处理，请使用资源管理器。"
    );
    ensure!(
        path.components().all(|part| match part {
            Component::Normal(text) => text
                .to_str()
                .is_some_and(|s| !s.contains(':') && !s.ends_with([' ', '.'])),
            _ => true,
        }),
        "路径含有不受支持的文件名。"
    );
    let meta = path
        .symlink_metadata()
        .context("无法读取所选项目，可能已移动或无权访问")?;
    ensure!(
        meta.file_attributes() & 0x400 == 0,
        "请选择原始文件或文件夹，不能直接传输链接或重解析点。"
    );
    Ok(path.canonicalize().context("无法确认实际路径")?)
}

fn validate_selection(sources: &[PathBuf], destination: &Path) -> Result<()> {
    ensure!(
        (1..=MAX_SELECTION).contains(&sources.len()),
        "请选择 1 至 1024 个项目。大量文件请直接选择上层文件夹。"
    );
    let dest = resolved(destination)?;
    ensure!(dest.is_dir(), "请选择一个现有的目标文件夹。");
    let dest = PathBuf::from(normalized_destination_key(&dest));
    let mut selected = HashSet::new();
    let mut names = HashSet::new();
    for source in sources {
        let name = source
            .file_name()
            .ok_or_else(|| anyhow!("不支持传输整个驱动器。"))?;
        let actual = PathBuf::from(normalized_destination_key(&resolved(source)?));
        ensure!(
            !dest.starts_with(&actual),
            "不能把文件夹放进它自己或其子目录。"
        );
        ensure!(
            actual.parent() != Some(dest.as_path()),
            "目标就是项目当前所在的目录，请另选位置。"
        );
        ensure!(selected.insert(actual), "所选项目重复。");
        ensure!(
            names.insert(name.to_string_lossy().to_lowercase()),
            "多个项目名称相同，请分批处理。"
        );
    }
    for item in &selected {
        ensure!(
            !item
                .ancestors()
                .skip(1)
                .any(|parent| selected.contains(parent)),
            "请勿同时选择文件夹和它包含的项目。"
        );
        ensure!(
            !item
                .strip_prefix(&dest)
                .ok()
                .and_then(|p| p.iter().next())
                .is_some_and(|name| names.contains(name.to_string_lossy().as_ref())),
            "目标与所选内容交叠，请另选位置。"
        );
    }
    Ok(())
}

impl PanelTransfers {
    /// Returns only after the journal and the shared task registry have
    /// accepted this batch. The result is a task number, not completion.
    pub fn submit(&self, sources: Vec<PathBuf>, destination: PathBuf, moving: bool) -> Result<u64> {
        ensure!(
            self.running.load(Ordering::SeqCst),
            "服务正在退出，请稍后重试。"
        );
        let _admission = self.tasks.try_admit_work()?;
        let mut permit = self
            .jobs
            .try_reserve()
            .ok_or_else(|| anyhow!("任务队列已满或正在退出。"))?;
        validate_selection(&sources, &destination)?;
        let cmd = if moving {
            FastCopyCmd::Move
        } else {
            FastCopyCmd::Copy
        };
        let operation = ShellFileOperation {
            cmd,
            sources,
            dest: destination,
            target_name: None,
        };
        let prepared = prepare_transfer(
            vec![operation],
            &self.config,
            &self.reservations,
            TransferOrigin::Panel,
        )
        .map_err(|reason| {
            anyhow!(
                "{}",
                reason.unwrap_or_else(|| "目标正在使用中，请等当前任务结束。".into())
            )
        })?;
        let task_id = register_committed_shell_task(&prepared, &self.tasks)?;
        permit.attach_task(task_id);
        let handoff_id = match prepare_shell_handoff(&prepared, task_id, &self.journal) {
            Ok(id) => id,
            Err(error) => {
                let _ = self.tasks.discard_unconfirmed(task_id);
                return Err(error.context("无法记录这次传输，文件未更改"));
            }
        };
        if let Err(error) = self.tasks.confirm_ownership(task_id) {
            discard_unstarted_handoff(&self.journal, handoff_id);
            let _ = self.tasks.discard_unconfirmed(task_id);
            return Err(error.into());
        }
        let work = transfer::TransferWork {
            id: 0,
            task_id,
            handoff_id,
            prepared,
            owned_job_permit: permit,
            offered_desktop: desktop_shell_process_id(),
            tasks: self.tasks.clone(),
            journal: self.journal.clone(),
            conflict_decisions: self.decisions.clone(),
            reservations: self.reservations.clone(),
            running: self.running.clone(),
        };
        if let Err(error) = std::thread::Builder::new()
            .name("fluentcopy-panel-transfer".into())
            .spawn(move || work.run())
        {
            discard_unstarted_handoff(&self.journal, handoff_id);
            self.tasks.fail(task_id, "无法启动传输线程，文件未更改。");
            return Err(error.into());
        }
        log::info!("event=panel_transfer_accepted task={task_id} moving={moving}");
        Ok(task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::CopyTaskStatus;
    use std::fs;

    fn folder() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "FluentCopy-local-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn overlapping_inputs_and_self_copy_do_not_create_targets() {
        let root = folder();
        let source = root.join("src");
        let dest = root.join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        let file = source.join("a.txt");
        fs::write(&file, "same").unwrap();
        assert!(validate_selection(&[file.clone()], &source).is_err());
        assert!(validate_selection(&[source.clone()], &source).is_err());
        assert!(validate_selection(&[source.clone(), file.clone()], &dest).is_err());
        assert!(validate_selection(&[source.clone(), source], &dest).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"same");
        assert_eq!(fs::read_dir(dest).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn panel_transfer_works_without_bridge_and_honors_update_lock() {
        assert!(
            desktop_shell_process_id().is_some(),
            "requires an interactive Windows desktop"
        );
        let root = folder();
        let a = root.join("原始");
        let b = root.join("副本");
        let c = root.join("移动后");
        for dir in [&a, &b, &c] {
            fs::create_dir(dir).unwrap();
        }
        let tasks = TaskRegistry::default();
        let panel = PanelTransfers {
            config: Arc::new(RwLock::new(Config {
                app_enabled: false,
                explorer_shell_hook_enabled: false,
                engine_mode: EngineMode::WindowsNative,
                ..Config::default()
            })),
            journal: OperationJournal::open(root.join("test.jsonl")).unwrap(),
            running: Arc::new(AtomicBool::new(true)),
            jobs: OwnedJobLimiter::new(3),
            decisions: ConflictDecisionRegistry::default(),
            reservations: DestinationReservations {
                scheduler: tasks.scheduler.clone(),
                ..Default::default()
            },
            tasks: tasks.clone(),
        };
        let payload = "流畅传输🐎\n".repeat(13000);
        fs::write(a.join("文件.txt"), &payload).unwrap();
        fs::create_dir(a.join("游戏")).unwrap();
        for i in 0..48 {
            fs::write(a.join(format!("游戏/{i}.txt")), format!("entry {i}")).unwrap();
        }
        tasks.try_reserve_update().unwrap();
        assert!(panel
            .submit(vec![a.join("游戏")], b.clone(), false)
            .is_err());
        tasks.release_update();
        assert_eq!(fs::read_dir(&b).unwrap().count(), 0);
        for (src, dst, moving) in [(&a, &b, false), (&b, &c, true)] {
            let id = panel
                .submit(
                    vec![src.join("文件.txt"), src.join("游戏")],
                    dst.clone(),
                    moving,
                )
                .unwrap();
            let started = Instant::now();
            loop {
                let task = tasks.snapshot().into_iter().find(|t| t.id == id).unwrap();
                if task.status == CopyTaskStatus::Completed {
                    break;
                }
                assert!(
                    !matches!(
                        task.status,
                        CopyTaskStatus::Failed | CopyTaskStatus::Cancelled
                    ) && started.elapsed() < Duration::from_secs(30),
                    "{task:?}"
                );
                std::thread::sleep(Duration::from_millis(40));
            }
            assert_eq!(fs::read_to_string(dst.join("文件.txt")).unwrap(), payload);
            for i in 0..48 {
                assert_eq!(
                    fs::read_to_string(dst.join(format!("游戏/{i}.txt"))).unwrap(),
                    format!("entry {i}")
                );
            }
            assert_eq!(src.join("游戏").exists(), !moving);
            assert_eq!(src.join("文件.txt").exists(), !moving);
        }
        drop(panel);
        fs::remove_dir_all(root).unwrap();
    }
}
