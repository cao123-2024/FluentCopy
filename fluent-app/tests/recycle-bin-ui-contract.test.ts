import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const script = readFileSync(new URL("src/main.ts", root), "utf8");
const styles = readFileSync(new URL("src/styles/fluent.css", root), "utf8");

test("Windows Recycle Bin has a navigation entry and complete operational states", () => {
  assert.match(html, /data-page-target="recycle"/);
  assert.match(html, /data-page="recycle"/);
  for (const id of [
    "recycle-refresh", "recycle-select-all", "recycle-selected-count",
    "recycle-restore", "recycle-delete", "recycle-empty",
    "recycle-status", "recycle-list",
  ]) assert.match(html, new RegExp(`id="${id}"`), `missing #${id}`);
  assert.match(script, /loading|正在读取 Windows 回收站/);
  assert.match(script, /回收站是空的/);
  assert.match(script, /读取回收站失败/);
});

test("Recycle Bin invokes only fresh opaque tokens and confirms destructive operations", () => {
  assert.match(script, /invoke<RecycleBinItem\[]>\("list_recycle_bin_items"\)/);
  assert.match(script, /invoke<RecycleBinMutation>\("restore_recycle_bin_items", \{ tokens \}\)/);
  assert.match(script, /invoke<RecycleBinMutation>\("permanently_delete_recycle_bin_items", \{ tokens, confirmed: true \}\)/);
  assert.match(script, /invoke\("empty_recycle_bin", \{ confirmed: true \}\)/);
  assert.match(script, /showAppConfirm/);
  assert.doesNotMatch(script, /window\.confirm/);
  assert.match(script, /recycleSelectedTokens\.clear\(\)/);
});

test("empty Recycle Bin treats the void backend result as success without fabricating a mutation", () => {
  assert.doesNotMatch(script, /invoke\("empty_recycle_bin", \{ confirmed: true \}\) as RecycleBinMutation/);
  assert.match(script, /await invoke\("empty_recycle_bin", \{ confirmed: true \}\);/);
  assert.match(script, /recycleBinItems = \[\][\s\S]*recycleBinFailures\.clear\(\)[\s\S]*recycleSelectedTokens\.clear\(\)/);
});

test("Recycle Bin supports checkbox multi-select, unavailable restore, and item-level failures", () => {
  assert.match(script, /new Set<string>\(\)/);
  assert.match(script, /input\.type = "checkbox"/);
  assert.match(script, /restore_available/);
  assert.match(script, /failure\.recoverable/);
  assert.match(script, /recycle-item-error/);
  assert.match(script, /indeterminate/);
  assert.match(script, /failure\.recoverable\)\.map/);
  assert.match(script, /refreshRecycleAfterUncertainMutation/);
  assert.match(script, /避免重复删除过期项目/);
});

test("Recycle Bin remains keyboard accessible and responsive", () => {
  assert.match(html, /aria-live="polite"[^>]*id="recycle-status"|id="recycle-status"[^>]*aria-live="polite"/);
  assert.match(html, /aria-controls="recycle-list"/);
  assert.match(styles, /\.recycle-item/);
  assert.match(styles, /@media \(max-width: 720px\)[\s\S]*?\.recycle/);
  assert.match(styles, /min-height: 36px/);
});

test("interrupted recovery and durable undo history use only verified backend commands", () => {
  assert.match(html, /id="recovery-readonly"/);
  assert.match(html, /id="recovery-state-title"/);
  assert.match(html, /id="recovery-state-detail"/);
  assert.match(html, /id="operation-history-list"/);
  assert.match(script, /invoke<OperationRecord\[]>\("list_operation_history"\)/);
  assert.match(script, /records\.filter\(\(record\) => record\.recovery\)\.length/);
  assert.doesNotMatch(script, /invoke[^\n]*"list_recovery_items"/, "use one snapshot for states and recovery counts");
  assert.match(script, /invoke<UndoPlan>\("preview_undo"/);
  assert.match(script, /invoke\("undo_operation"/);
  assert.match(script, /File ID、卷标识和内容指纹/);
  assert.doesNotMatch(script, /invoke\("(?:resume_interrupted|force_recover)/);
});

test("undo retention controls expose every supported period and persist a bounded limit", () => {
  assert.match(html, /id="undo-retention-days"/);
  for (const value of ["0", "1", "7", "30", "90"]) {
    assert.match(html, new RegExp(`<option value="${value}"`));
  }
  assert.match(html, /id="undo-history-limit"[^>]*min="10"[^>]*max="10000"/);
  assert.match(script, /invoke\("save_undo_history_settings", change\)/);
});

test("turning safe undo off visibly disables history actions instead of failing after a click", () => {
  assert.match(script, /currentConfig\?\.safe_undo_enabled === true/);
  assert.match(script, /action\.disabled = !undoEnabled/);
  assert.match(script, /撤销已关闭/);
  assert.match(script, /operationHistoryLoaded = false/);
});

test("every completed journaled task exposes a direct repeatable history action", () => {
  assert.match(script, /task\.journal_record_id != null/);
  assert.match(script, /historyActionLabel\(task\.history_direction\)/);
  assert.match(script, /恢复传输/);
  assert.match(script, /preview_undo/);
  assert.match(script, /let actionStarted = false/);
  assert.match(script, /if \(!actionStarted && !refreshRecord\) \{\s*button\.disabled = false/);
  assert.match(script, /expectedPlan: plan/);
});

test("task and persistent history details use progressive disclosure", () => {
  assert.match(script, /document\.createElement\("details"\)/);
  assert.match(html, /<details\b[^>]*id="recovery-readonly"/);
});
