//! A record ID is allocated at handoff, before conflict resolution or scheduling.
//! Only explicit per-item links establish the order of completed moves.
use super::*;
use std::collections::HashMap;

type Tip<'a> = (u64, &'a JournalItem);

/// Walk from the sole unreferenced node back to the root, consuming each leg
/// exactly once. Missing (including pruned) links, forks, cycles and duplicate
/// entries are never permission to operate on an older location.
fn tip<'a>(legs: &[Tip<'a>], state: JournalState) -> Option<Tip<'a>> {
    if legs.iter().any(|(_, item)| item.continuation_pruned) {
        return None;
    }
    let end = if let [single] = legs {
        if single.1.previous_record_id.is_some() {
            return None;
        }
        *single
    } else {
        let mut members = HashMap::with_capacity(legs.len());
        let mut parents = HashSet::with_capacity(legs.len());
        for &(id, item) in legs {
            if members.insert(id, item).is_some() {
                return None;
            }
            if let Some(previous) = item.previous_record_id {
                if !parents.insert(previous) {
                    return None;
                }
            }
        }
        let &(last_id, last) = legs.iter().find(|(id, _)| !parents.contains(id))?;
        let mut current = members.remove(&last_id)?;
        while let Some(previous) = current.previous_record_id {
            let parent = members.remove(&previous)?;
            if !paths_equal(&parent.original_path, &last.original_path)
                || current
                    .source_path
                    .as_ref()
                    .is_some_and(|source| !paths_equal(source, &parent.target_path))
            {
                return None;
            }
            current = parent;
        }
        if !members.is_empty() {
            return None;
        }
        (last_id, last)
    };
    let expected = match state {
        JournalState::Completed | JournalState::Undoing => &end.1.target_path,
        JournalState::Undone | JournalState::Redoing => &end.1.original_path,
        _ => return None,
    };
    paths_equal(&end.1.current_path, expected).then_some(end)
}

fn move_tips<'a>(
    records: impl Iterator<Item = &'a OperationRecord>,
    state: JournalState,
) -> HashMap<&'a str, Tip<'a>> {
    let mut groups: HashMap<&str, Vec<Tip<'a>>> = HashMap::new();
    for record in records {
        if record.command == FastCopyCmd::Move && record.state == state && !record.replacement_risk
        {
            for item in &record.items {
                groups
                    .entry(&item.lineage_id)
                    .or_default()
                    .push((record.id, item));
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|(id, legs)| tip(&legs, state).map(|end| (id, end)))
        .collect()
}

pub(super) fn history_endpoints<'a>(
    records: &'a BTreeMap<u64, OperationRecord>,
    selected: &'a OperationRecord,
) -> std::result::Result<HashMap<&'a str, &'a JournalItem>, UndoConflict> {
    let mut endpoints = HashMap::with_capacity(selected.items.len());
    let moves = move_tips(records.values(), selected.state);
    for item in &selected.items {
        let endpoint = match selected.command {
            FastCopyCmd::Copy => item,
            _ => {
                moves
                    .get(item.lineage_id.as_str())
                    .ok_or_else(|| UndoConflict {
                        lineage_id: Some(item.lineage_id.clone()),
                        kind: UndoConflictKind::ChainInterrupted,
                        path: None,
                        message: "连续移动记录缺失或顺序无法确认。为保护文件，已停止整批操作。"
                            .into(),
                    })?
                    .1
            }
        };
        endpoints.insert(item.lineage_id.as_str(), endpoint);
    }
    Ok(endpoints)
}

/// Serialized for the history window only. Never write derived links back to disk.
#[derive(Serialize)]
pub struct HistoryRow {
    #[serde(flatten)]
    pub record: OperationRecord,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub move_tip_ids: Vec<Option<u64>>,
}

impl OperationJournal {
    pub fn history_rows(&self) -> Vec<HistoryRow> {
        let records = self.records();
        let completed = move_tips(records.iter(), JournalState::Completed);
        let undone = move_tips(records.iter(), JournalState::Undone);
        let links = records
            .iter()
            .map(|record| {
                if record.command != FastCopyCmd::Move || record.replacement_risk {
                    return Vec::new();
                }
                let tips = match record.state {
                    JournalState::Completed => &completed,
                    JournalState::Undone => &undone,
                    _ => return Vec::new(),
                };
                record
                    .items
                    .iter()
                    .map(|item| tips.get(item.lineage_id.as_str()).map(|(id, _)| *id))
                    .collect()
            })
            .collect::<Vec<_>>();
        records
            .into_iter()
            .zip(links)
            .map(|(record, move_tip_ids)| HistoryRow {
                record,
                move_tip_ids,
            })
            .collect()
    }
}

fn path_key(path: &Path) -> Option<String> {
    Some(
        path.to_str()?
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase(),
    )
}

/// Only inspect paths that could extend a recorded move. Never hold the journal
/// mutex while Windows opens a handle on a removable or remote volume.
#[derive(Default)]
pub(super) struct MoveSources(HashMap<String, Option<FileIdentity>>);

impl OperationJournal {
    pub(super) fn move_sources(
        &self,
        command: FastCopyCmd,
        paths: &[(PathBuf, PathBuf)],
    ) -> MoveSources {
        if command != FastCopyCmd::Move {
            return MoveSources::default();
        }
        let requested = paths
            .iter()
            .filter_map(|(path, _)| Some((path_key(path)?, path)))
            .collect::<HashMap<_, _>>();
        let candidates = {
            let data = self
                .inner
                .data
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            data.records
                .values()
                .filter(|record| {
                    record.command == FastCopyCmd::Move
                        && record.state == JournalState::Completed
                        && !record.replacement_risk
                })
                .flat_map(|record| &record.items)
                .filter_map(|item| path_key(&item.current_path))
                .filter(|key| requested.contains_key(key))
                .collect::<HashSet<_>>()
        };
        MoveSources(
            candidates
                .into_iter()
                .filter_map(|key| {
                    let path = requested[&key];
                    match collect_file_identity(path) {
                        Ok(Some(identity)) => Some((key, Some(identity))),
                        _ if path_confirmed_missing(path) => Some((key, None)),
                        _ => None,
                    }
                })
                .collect(),
        )
    }
}

impl MoveSources {
    pub(super) fn predecessors<'a>(
        self,
        records: &'a BTreeMap<u64, OperationRecord>,
    ) -> HashMap<String, Option<Tip<'a>>> {
        let mut matches = HashMap::new();
        if self.0.is_empty() {
            return matches;
        }
        // Rebuild from the locked snapshot after the filesystem probes. Never
        // attach to a superseded intermediate path, even if the File ID matches.
        for end in move_tips(records.values(), JournalState::Completed).into_values() {
            let Some(key) = path_key(&end.1.current_path) else {
                continue;
            };
            if self.0.get(&key) == Some(&end.1.file_identity) {
                // Two live lineages claim the same path and identity. Start fresh.
                matches
                    .entry(key)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(end));
            }
        }
        matches
    }
}

pub(super) fn resolved_journal_items(
    records: &BTreeMap<u64, OperationRecord>,
    id: u64,
    sources: MoveSources,
    resolved: &[(PathBuf, PathBuf)],
) -> Vec<JournalItem> {
    let mut predecessors = sources.predecessors(records);
    resolved
        .iter()
        .enumerate()
        .map(|(index, (source, target))| {
            let mut item = new_journal_item(id, index, source, target);
            if !predecessors.is_empty() {
                if let Some((previous_id, previous)) = path_key(source)
                    .and_then(|key| predecessors.remove(&key))
                    .flatten()
                {
                    item.lineage_id.clone_from(&previous.lineage_id);
                    item.original_path.clone_from(&previous.original_path);
                    item.source_path = Some(source.clone());
                    item.previous_record_id = Some(previous_id);
                }
            }
            item
        })
        .collect()
}

/// Pruning a parent leaves a detectable dangling previous_record_id. Pruning
/// a child instead would make its parent look like an independent live tip.
/// Mark only the retained side of each such cut in the deletion transaction.
pub(super) fn cut_parents(
    records: &BTreeMap<u64, OperationRecord>,
    removed: &[u64],
) -> Vec<OperationRecord> {
    let mut cuts: HashMap<u64, HashSet<&str>> = HashMap::new();
    for id in removed {
        let record = &records[id];
        if record.command != FastCopyCmd::Move
            || !matches!(record.state, JournalState::Completed | JournalState::Undone)
        {
            continue;
        }
        for item in &record.items {
            let Some(previous) = item.previous_record_id else {
                continue;
            };
            if removed.binary_search(&previous).is_ok() {
                continue;
            }
            if records.get(&previous).is_some_and(|parent| {
                parent.command == FastCopyCmd::Move && parent.state == record.state
            }) {
                cuts.entry(previous).or_default().insert(&item.lineage_id);
            }
        }
    }
    let mut updates = Vec::with_capacity(cuts.len());
    for (id, lineages) in cuts {
        let mut parent = records[&id].clone();
        let mut changed = false;
        for item in &mut parent.items {
            if lineages.contains(item.lineage_id.as_str()) && !item.continuation_pruned {
                item.continuation_pruned = true;
                changed = true;
            }
        }
        if changed {
            updates.push(parent);
        }
    }
    updates.sort_unstable_by_key(|record| record.id);
    updates
}
