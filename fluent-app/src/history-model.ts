export interface HistoryItem {
  lineage_id: string;
  source_path?: string;
  previous_record_id?: number | null;
  original_path: string;
  current_path: string;
  target_path: string;
  fingerprint?: { content_digest?: number[] | null } | null;
  file_identity?: object | null;
}

interface HistoryEntry {
  id: number;
  state: string;
  command: "copy" | "move";
  replacement_risk?: boolean;
  items: HistoryItem[];
  move_tip_ids?: Array<number | null>;
}

// The journal has already validated the chain. Never reconstruct it by
// timestamp, record order, basename or a path that happens to match.
export function indexHistoryEndpoints(records: HistoryEntry[]) {
  const tips = new Map<number, Map<string, HistoryItem>>();
  for (const record of records) {
    if (record.command !== "move" || record.replacement_risk || !record.move_tip_ids) continue;
    const index = new Map<string, HistoryItem>();
    record.items.forEach((item, i) => {
      if (record.move_tip_ids![i] === record.id) index.set(item.lineage_id, item);
    });
    if (index.size) tips.set(record.id, index);
  }
  const byId = new Map(records.map((record) => [record.id, record]));
  return (record: HistoryEntry, index: number) => {
    const item = record.items[index];
    if (record.command === "copy") return item;
    const id = record.move_tip_ids?.[index];
    if (id == null || byId.get(id)?.state !== record.state) return undefined;
    return tips.get(id)?.get(item.lineage_id);
  };
}

export interface UndoPlan {
  record_id: number;
  direction: "undo" | "restore";
  actions: Array<{ kind: string; path?: string; from?: string; to?: string }>;
  conflicts: Array<{ kind: string; message: string; path: string | null }>;
}

export function historyConflictText(plan: UndoPlan): string {
  const conflicts = plan.conflicts;
  const examples = conflicts.slice(0, 3).map(({ message, path }) => path ? message + "\n" + path : message);
  const more = conflicts.length > examples.length ? "\n另有 " + (conflicts.length - examples.length) + " 处冲突。" : "";
  const external = conflicts.some((item) => item.kind === "chain_interrupted" && item.path);
  return "上次预览发现 " + conflicts.length + " 处冲突，整批未执行。\n" + examples.join("\n") + more
    + (external ? "\n如已在外部移回，请对照起点和记录位置核实文件身份。程序不会凭同名文件认定已恢复。" : "");
}

export function historyPrompt(plan: UndoPlan): string {
  const stationary = (action: UndoPlan["actions"][number]) =>
    (action.kind === "restore_move" || action.kind === "reapply_move")
      && !!action.from && action.from === action.to;
  const count = plan.actions.length;
  let routeCount = 0;
  let unchanged = 0;
  const examples: string[] = [];
  for (const action of plan.actions) {
    const same = stationary(action);
    if (same) unchanged++;
    if (routeCount >= 3) continue;
    const source = action.path ?? action.from;
    const target = action.kind === "remove_copy" ? "Windows 回收站" : action.to;
    examples.push(same ? source + "（仅核验）" : source + " → " + target);
    routeCount++;
  }
  const moving = count - unchanged;
  const summary = plan.actions[0]?.kind === "remove_copy"
    ? "将 " + count + " 个目标副本移入 Windows 回收站，原文件保持不变。"
    : plan.actions[0]?.kind === "reapply_copy" ? "将从原文件重新复制 " + count + " 项到记录目标。"
    : (moving ? "将 " + moving + " 项直接移至" + (plan.direction === "undo" ? "最初位置。" : "移动链终点。") : "")
      + (unchanged ? unchanged + " 项的记录起点与终点相同，仅核验并更新历史状态。" : "");
  if (count > routeCount) examples.push("另有 " + (count - routeCount) + " 项，详见记录路径。");
  return "记录 #" + plan.record_id + " · " + summary + "\n\n" + examples.join("\n")
    + "\n\n执行前会再次核验文件身份、内容和路径。";
}

// One durable state covers every item of a record. A later move of a subset
// cannot safely change that earlier state. Find a containing record for review
// without executing it or synthesising a combined operation from several rows.
export function indexPartialMoveBatches(
  records: HistoryEntry[],
  endpoint: ReturnType<typeof indexHistoryEndpoints>,
) {
  const partial = new Map<number, { count: number; wholeId?: number }>();
  for (const state of ["completed", "undone"]) {
    const moves = records.filter((r) => r.state === state && r.command === "move");
    const byLineage = new Map<string, HistoryEntry[]>();
    for (const record of moves) {
      for (const item of record.items) {
        const group = byLineage.get(item.lineage_id);
        if (group) group.push(record);
        else byLineage.set(item.lineage_id, [record]);
      }
    }
    const visited = new Set<number>();
    for (const start of moves) {
      if (visited.has(start.id)) continue;
      const members = [start];
      visited.add(start.id);
      let count = 0;
      // Each lineage bucket is expanded once, even for a long move chain.
      for (let i = 0; i < members.length; ++i) {
        for (const item of members[i].items) {
          const related = byLineage.get(item.lineage_id);
          if (!related) continue;
          byLineage.delete(item.lineage_id);
          ++count;
          for (const record of related) {
            if (visited.has(record.id)) continue;
            visited.add(record.id);
            members.push(record);
          }
        }
      }
      if (members.every((r) => r.items.length === count)) continue;
      const whole = members.find((r) => r.items.length === count && !r.replacement_risk
        && new Set(r.items.map((item) => item.lineage_id)).size === count
        && r.items.every((_, j) => !!endpoint(r, j)));
      for (const r of members) {
        if (r.items.length < count) partial.set(r.id, { count, wholeId: whole?.id });
      }
    }
  }
  return partial;
}
