import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { transformSync } from "esbuild";
import { historyPrompt, historyConflictText } from "../src/history-model.ts";

const source = readFileSync(new URL("../src/main.ts", import.meta.url), "utf8");
const actionSource = source.match(/^async function startHistoryAction\([\s\S]*?^}/m)?.[0];
assert.ok(actionSource, "production history action function must exist");

function actionHost(
  confirm: (options: { confirmLabel: string }) => Promise<boolean>,
  waitForPreview?: (recordId: number) => Promise<void>,
) {
  let previews = 0;
  const startedRecords: number[] = [];
  const errors: string[] = [];
  const context = {
    pendingHistoryRecordIds: new Set<number>(),
    historyPreviewRevision: 0,
    historyRequestRevision: 0,
    taskListSignature: "",
    historyConflicts: new Map(),
    operationHistoryCards: [],
    historyPrompt,
    historyConflictText,
    operationHistoryLoaded: true,
    invoke: async (name: string, { recordId }: { recordId: number }) => {
      if (name === "preview_undo") {
        previews++;
        await waitForPreview?.(recordId);
        return {
          record_id: recordId,
          direction: recordId === 9 ? "restore" : "undo",
          actions: recordId === 9
            ? [{ kind: "reapply_copy", from: "C:\\probe.txt", to: "D:\\probe.txt" }]
            : [{ kind: "remove_copy", path: "D:\\probe.txt" }],
          conflicts: [],
        };
      }
      if (name === "undo_operation") {
        startedRecords.push(recordId);
        return 42;
      }
      throw new Error(`unexpected command ${name}`);
    },
    showAppConfirm: confirm,
    showToast: (message: string, tone?: string) => { if (tone === "error") errors.push(message); },
    element: () => ({ querySelector: () => null }),
    refreshTasks: async () => {},
    loadOperationHistory: async () => {},
  };
  const compiled = transformSync(`${actionSource}\nglobalThis.runAction = startHistoryAction;`, {
    loader: "ts", target: "es2022",
  }).code;
  runInNewContext(compiled, context);
  const run = (context as typeof context & { runAction: (id: number, button: { disabled: boolean }, target: string) => Promise<void> }).runAction;
  return {
    run,
    errors,
    startedRecords,
    get previews() { return previews; },
    get starts() { return startedRecords.length; },
  };
}

test("task card and history card cannot start the same record twice while confirmation is open", async () => {
  let release!: (value: boolean) => void;
  const host = actionHost(() => new Promise<boolean>((resolve) => { release = resolve; }));
  const taskButton = { disabled: false };
  const historyButton = { disabled: false };
  const first = host.run(7, taskButton, "D:\\target");
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.equal(typeof release, "function", "first request should be waiting for confirmation");
  const duplicate = host.run(7, historyButton, "D:\\target");
  release(true);
  await Promise.all([first, duplicate]);

  assert.equal(host.previews, 1);
  assert.equal(host.starts, 1);
  assert.equal(historyButton.disabled, false);
});

for (const outcome of ["resolve", "reject"] as const) {
  test(`an older history preview that ${outcome}s cannot interrupt a newer confirmation`, async () => {
    let resolveOld!: () => void;
    let rejectOld!: (error: Error) => void;
    const oldPreview = new Promise<void>((resolve, reject) => { resolveOld = resolve; rejectOld = reject; });
    let confirmation: { label: string; answer: (accepted: boolean) => void } | undefined;
    const host = actionHost(({ confirmLabel }) => new Promise<boolean>((answer) => {
      confirmation?.answer(false);
      confirmation = { label: confirmLabel, answer };
    }), (recordId) => recordId === 7 ? oldPreview : Promise.resolve());

    const oldButton = { disabled: false };
    const older = host.run(7, oldButton, "D:\\old");
    const newer = host.run(9, { disabled: false }, "D:\\new");
    await new Promise<void>((resolve) => setImmediate(resolve));
    assert.equal(confirmation?.label, "恢复传输");

    if (outcome === "resolve") resolveOld();
    else rejectOld(new Error("preview timeout"));
    await new Promise<void>((resolve) => setImmediate(resolve));
    const visibleLabel = confirmation?.label;
    confirmation?.answer(true);
    await Promise.all([older, newer]);

    assert.equal(visibleLabel, "恢复传输");
    assert.deepEqual(host.startedRecords, [9]);
    assert.deepEqual(host.errors, []);
    assert.equal(oldButton.disabled, false);
  });
}

test("cancelled confirmation releases the per-record guard for a later deliberate retry", async () => {
  let allow = false;
  const host = actionHost(async () => allow);
  const button = { disabled: false };
  await host.run(9, button, "D:\\target");
  assert.equal(button.disabled, false);
  assert.equal(host.starts, 0);

  allow = true;
  await host.run(9, button, "D:\\target");
  assert.equal(host.starts, 1);
});
