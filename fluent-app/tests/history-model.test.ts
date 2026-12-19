import test from "node:test";
import assert from "node:assert/strict";
import { historyConflictText, historyPrompt, indexHistoryEndpoints, indexPartialMoveBatches } from "../src/history-model.ts";
import { skippedTransferResult } from "../src/progress-model.ts";

test("each move item follows its own recorded tip, not the latest record ID", () => {
  const item = (lineage_id: string, current_path: string) =>
    ({ lineage_id, current_path, original_path: "A", target_path: current_path });
  const record = {
    id: 12, command: "move" as const, state: "completed",
    items: [item("one", "B"), item("two", "B")], move_tip_ids: [4, 12],
  };
  const tip = { ...record, id: 4, items: [item("one", "C")], move_tip_ids: [4] };
  const endpoint = indexHistoryEndpoints([record, tip]);
  assert.equal(endpoint(record, 0)?.current_path, "C");
  assert.equal(endpoint(record, 1)?.current_path, "B");
  assert.equal(indexHistoryEndpoints([record, { ...tip, state: "undone" }])(record, 0), undefined);
  assert.equal(indexHistoryEndpoints([record, { ...tip, replacement_risk: true }])(record, 0), undefined);
});

test("return-to-origin moves do not inflate the physical move count", () => {
  const prompt = historyPrompt({
    record_id: 9, direction: "undo", conflicts: [],
    actions: [
      { kind: "restore_move", from: "G:\\A", to: "G:\\A" },
      { kind: "restore_move", from: "G:\\B", to: "G:\\C" },
    ],
  });
  assert.match(prompt, /将 1 项直接移至最初位置/);
  assert.match(prompt, /1 项.*仅核验/);
  assert.ok(prompt.includes("G:\\B → G:\\C"));
});

test("missing external locations are explained without declaring the file restored", () => {
  const text = historyConflictText({
    record_id: 9, direction: "undo", actions: [],
    conflicts: [{ kind: "chain_interrupted", message: "记录位置已不存在", path: "G:\\B" }],
  });
  assert.ok(text.includes("G:\\B"));
  assert.match(text, /整批未执行/);
  assert.match(text, /不会凭同名文件/);
});

test("completion counts describe source items, never skipped files as written", () => {
  assert.match(skippedTransferResult({ source_count: 5, skipped_count: 2 })!.detail, /已处理 3 项，跳过 2 个项目/);
  assert.equal(skippedTransferResult({ source_count: 2, skipped_count: 2 })!.title, "未写入目标");
  assert.equal(skippedTransferResult({ source_count: 2, skipped_count: 0 }), null);
});

test("partial moves point to the containing batch without broadening the selected action", () => {
  const move = (id: number, keys: string[], tips: number[], state = "completed") => ({
    id, state, command: "move" as const, move_tip_ids: tips,
    items: keys.map((lineage_id) => ({ lineage_id, original_path: "A", current_path: "C", target_path: "C" })),
  });
  const one = move(1, ["x", "y"], [2, 1]);
  const two = move(2, ["x"], [2]);
  const isolated = move(3, ["y", "z"], [3, 3], "undone");
  const rows = [two, isolated, one];
  const hints = indexPartialMoveBatches(rows, indexHistoryEndpoints(rows));
  assert.deepEqual(hints.get(2), { count: 2, wholeId: 1 });
  assert.equal(hints.size, 1);

  const overlapping = [move(1, ["x", "y"], [2, 1]), move(2, ["x", "z"], [2, 2])];
  const blocked = indexPartialMoveBatches(overlapping, indexHistoryEndpoints(overlapping));
  assert.equal(blocked.size, 2);
  for (const hint of blocked.values()) {
    assert.equal(hint.count, 3);
    assert.equal(hint.wholeId, undefined);
  }
});
