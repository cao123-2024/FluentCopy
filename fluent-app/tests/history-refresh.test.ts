import { estimatedPayload, hasFileCount, appendFileProfile } from "../src/file-profile.ts";
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { transformSync } from "esbuild";
import { captureOpenTaskIds, replacementStatus } from "../src/ui-state.ts";
import { historyConflictText, historyPrompt, indexHistoryEndpoints, indexPartialMoveBatches } from "../src/history-model.ts";
import { executionPresentation, skippedTransferResult } from "../src/progress-model.ts";

const source = readFileSync(new URL("../src/main.ts", import.meta.url), "utf8");

// Execute the real main.ts declarations and event/focus wiring in an isolated
// host. Only the DOM, clock and backend I/O are replaced, so these tests catch
// a missing production refresh instead of testing a copy of its decision logic.
function declaration(name: string): string {
  const start = source.search(new RegExp(`^const ${name}\\b`, "m"));
  assert.ok(start >= 0, `main.ts declaration ${name} must exist`);
  const firstLine = source.slice(start).split("\n", 1)[0];
  if (firstLine.trimEnd().endsWith(";")) return firstLine;
  const end = source.indexOf("\n};", start);
  assert.ok(end >= 0, `main.ts declaration ${name} must terminate`);
  return source.slice(start, end + 3);
}

const functions = [...source.matchAll(/^(?:async )?function [A-Za-z_]\w*\b[\s\S]*?^}/gm)]
  .map((match) => match[0]).join("\n\n");
for (const name of ["refreshTasks", "renderTasks", "loadOperationHistory", "renderOperationHistory"]) {
  assert.match(functions, new RegExp(`(?:async )?function ${name}\\b`));
}
const taskUpdateListener = source.match(/^listen(?:<[^>]+>)?\("task-update"[\s\S]*?^\}\)\.catch\(console\.error\);/m)?.[0];
assert.ok(taskUpdateListener, "main.ts task-update listener must exist");
const panelPolling = source.slice(source.indexOf("let panelPollTimer:"));
assert.match(panelPolling, /window\.addEventListener\("focus", reconcilePanelPolling\)/);

  const hostSource = `
  const isDesktop = true;
  let currentConfig = { safe_undo_enabled: true };
  function setSafeUndoEnabled(enabled: boolean) { currentConfig.safe_undo_enabled = enabled; }
  function getSafeUndoEnabled() { return currentConfig.safe_undo_enabled; }
  let currentRuntimeStatus = null;
  let toastTimer = 0;
  let taskRequestRevision = 0;
  let taskListSignature = "";
  let historyTaskListSignature = "";
  let latestTaskStatuses = new Map();
  const pendingCancelTaskIds = new Set();
  const pendingHistoryRecordIds = new Set();
  let historyPreviewRevision = 0;
  let historyRequestRevision = 0;
  let operationHistoryLoaded = false;
  const operationHistoryCards = [];
  const historyBlockedIds = new Set();
  const historyConflicts = new Map();
  const stopFailures = new Map();
  const startupAdvice = new Set();
  const attentionFilter = document.getElementById("attention-filter");
  ${declaration("historyPages")}
  let recycleBinLoaded = false;
  let recycleBinBusy = false;
  let recycleRefreshPending = false;
  const seenCompletedCopyUndoTaskIds = new Set();
  const conflictDialog = { coordinator: { requestRefresh() {} } };
  ${declaration("statusLabels")}
  ${declaration("activeTaskStatuses")}
  ${declaration("engineLabels")}
  ${declaration("journalStateLabels")}
  ${functions}
`;
const compile = (code: string) => transformSync(code, { loader: "ts", target: "es2022" }).code;

class HostElement {
  readonly tagName: string;
  readonly dataset: Record<string, string> = {};
  readonly style: Record<string, string> = {};
  readonly attributes = new Map<string, string>();
  readonly children: HostElement[] = [];
  className = "";
  textContent = "";
  innerHTML = "";
  title = "";
  value = "";
  disabled = false;
  open = false;
  hidden = false;
  parent: HostElement | null = null;
  get parentElement() { return this.parent; }
  classList = {
    add: (...names: string[]) => { this.className = [...new Set([...this.className.split(" ").filter(Boolean), ...names])].join(" "); },
    remove: (...names: string[]) => { this.className = this.className.split(" ").filter((name) => !names.includes(name)).join(" "); },
    toggle: (name: string, force?: boolean) => {
      const present = this.className.split(" ").includes(name);
      const next = force ?? !present;
      if (next) this.classList.add(name);
      else this.classList.remove(name);
      return next;
    },
    contains: (name: string) => this.className.split(" ").includes(name),
  };
  private readonly focusOwner?: { activeElement: HostElement | null };
  constructor(tagName = "div", focusOwner?: { activeElement: HostElement | null }) {
    this.tagName = tagName;
    this.focusOwner = focusOwner;
  }
  append(...nodes: HostElement[]) { nodes.forEach((node) => this.appendChild(node)); }
  appendChild(node: HostElement) { node.parent = this; this.children.push(node); return node; }
  replaceChildren(...nodes: HostElement[]) {
    const focused = this.focusOwner?.activeElement;
    if (focused && focused !== this && this.contains(focused)) this.focusOwner!.activeElement = null;
    for (const child of this.children.splice(0)) child.parent = null;
    this.append(...nodes);
  }
  setAttribute(name: string, value: string) { this.attributes.set(name, value); }
  removeAttribute(name: string) { this.attributes.delete(name); }
  matches(selector: string) { return selector === ":disabled" && this.disabled; }
  closest(selector: string): HostElement | null {
    if (selector === "[hidden]" && this.hidden) return this;
    return this.parent?.closest(selector) ?? null;
  }
  getAttribute(name: string) { return this.attributes.get(name) ?? null; }
  addEventListener() {}
  querySelector(selector: string) { return this.querySelectorAll(selector)[0] ?? null; }
  querySelectorAll(selector: string): HostElement[] {
    const descendants = this.children.flatMap((child) => [child, ...child.querySelectorAll("*")]);
    if (selector === "*") return descendants;
    if (selector === ".history-card[data-history-record-id] > details.history-details") {
      return descendants.filter((child) => child.tagName === "details"
        && child.classList.contains("history-details")
        && child.parent?.classList.contains("history-card")
        && child.parent.dataset.historyRecordId);
    }
    // The task and history lists locate controls using tag, class and data attributes.
    const tag = selector.match(/^\w+/)?.[0];
    const className = selector.match(/\.([\w-]+)/)?.[1];
    const attributes = [...selector.matchAll(/\[data-([\w-]+)(?:="([^"]+)")?\]/g)];
    if (!tag && !className && !attributes.length) return [];
    return descendants.filter((child) => (!tag || child.tagName === tag)
      && (!className || child.classList.contains(className))
      && attributes.every(([, name, value]) => {
        const key = name.replace(/-([a-z])/g, (_, next: string) => next.toUpperCase());
        return key in child.dataset && (value === undefined || child.dataset[key] === value);
      }));
  }
  contains(node: HostElement): boolean { return this === node || this.children.some((child) => child.contains(node)); }
  focus() { if (this.focusOwner && !this.disabled) this.focusOwner.activeElement = this; }
  scrollTo() {}
}

type RecordState = "completed" | "undoing" | "undone" | "needs_attention";
test("recovery shows every recorded path without implying an undo destination", async () => {
  const host = historyHost();
  const entry = record("needs_attention");
  entry.items[0].source_path = entry.items[0].original_path;
  entry.items[0].original_path = "C:\\chain-origin\\sample.txt";
  entry.items.push({
    ...entry.items[0],
    lineage_id: "copy-8",
    source_path: undefined,
    original_path: "C:\\source\\second.txt",
    current_path: "C:\\source\\second.txt",
    target_path: "D:\\target\\second.txt",
  });
  host.queueHistory(() => Promise.resolve([entry]));
  await host.loadHistory();
  assert.equal(host.historyAction, undefined);
  assert.ok(host.historyDetails);
  assert.equal(host.historyDetails.open, false);
  host.historyDetails.open = true;
  host.queueHistory(() => Promise.resolve([entry]));
  await host.loadHistory();
  const paths = host.historyDetails?.querySelectorAll("b").map((path) => path.textContent);
  assert.deepEqual(paths, [
    "C:\\source\\sample.txt", "D:\\target\\sample.txt",
    "C:\\source\\second.txt", "D:\\target\\second.txt",
  ]);
});

function record(state: RecordState, verified = true, contentVerified = true) {
  return {
    id: 7, task_id: 41, command: "copy", destination: "D:\\target",
    move_tip_ids: undefined as Array<number | null> | undefined,
    items: [{ lineage_id: "copy-7", source_path: undefined as string | undefined,
      original_path: "C:\\source\\sample.txt", current_path: "D:\\target\\sample.txt", target_path: "D:\\target\\sample.txt",
      fingerprint: verified ? { file_count: 1, content_digest: contentVerified ? Array(32).fill(0) : null } : null,
      file_identity: verified ? { volume_serial_number: 1 } : null }],
    state, created_at_ms: 1_700_000_000_000, updated_at_ms: 1_700_000_001_000,
    error: null, recovery: null,
  };
}

function taskSnapshot(status: "running" | "completed", progress = 50, undoReady = status === "completed") {
  return {
    id: 41, command: "copy", title: "撤销：复制 sample.txt", destination: "D:\\target",
    source_count: 1, source_preview: ["C:\\source\\sample.txt"], file_count: 1,
    total_bytes: 100, transferred_bytes: progress, speed_bytes_per_second: 10,
    progress_percent: progress, current_item: "sample.txt", engine: "windows_semantic",
    process_id: null, status, journal_record_id: 7, can_undo: undoReady,
    history_action: true,
    history_direction: undoReady ? "restore" : null,
    undo_reason: undoReady ? "已撤销，可恢复到原目标位置" : "撤销记录已建立，完成核验后即可使用",
    started_at_ms: 1_700_000_000_000, finished_at_ms: status === "completed" ? 1_700_000_001_000 : null,
    status_detail: null, error: null,
  };
}

function findClass(root: HostElement, name: string): HostElement | undefined {
  if (root.classList.contains(name)) return root;
  for (const child of root.children) {
    const found = findClass(child, name);
    if (found) return found;
  }
  return undefined;
}

function historyHost() {
  const elements = new Map<string, HostElement>();
  const eventListeners = new Map<string, (event?: unknown) => void>();
  const windowListeners = new Map<string, () => void>();
  let focused = false;
  let recycleActive = false;
  let recycleReads = 0;
  let currentRecord = record("undoing");
  let currentTask = taskSnapshot("running");
  const currentTasks = [currentTask];
  let confirmHistoryAction: () => Promise<boolean> = async () => true;
  let previewConflicts: Array<{ message: string }> = [];
  let historyReads = 0;
  const historyResponses: Array<() => Promise<ReturnType<typeof record>[]>> = [];
  const focusOwner = { activeElement: null as HostElement | null };
  const document = {
    hidden: false,
    get activeElement() { return focusOwner.activeElement; },
    hasFocus: () => focused,
    getElementById: (id: string) => {
      if (!elements.has(id)) elements.set(id, new HostElement("div", focusOwner));
      return elements.get(id);
    },
    createElement: (tag: string) => new HostElement(tag, focusOwner),
    querySelectorAll: () => [],
    querySelector: (selector: string) => selector === '.page.active[data-page="recycle"]' && recycleActive
      ? new HostElement() : null,
    addEventListener: () => {},
  };
  const window = {
    getSelection: () => null,
    addEventListener: (name: string, callback: () => void) => { windowListeners.set(name, callback); },
    setTimeout: () => 1,
    clearTimeout: () => {},
  };
  const context = {
    document, window, console, Date, Intl, Promise, Map, Set,
    HTMLElement: HostElement, HTMLButtonElement: HostElement, HTMLInputElement: HostElement,
    captureOpenTaskIds, replacementStatus, historyConflictText, historyPrompt, indexHistoryEndpoints, indexPartialMoveBatches,
    executionPresentation, skippedTransferResult, estimatedPayload, hasFileCount, appendFileProfile,
    taskCancelAvailability: () => ({ allowed: true, label: "停止并回滚" }),
    invoke: (command: string) => {
      if (command === "list_operation_history") {
        historyReads++;
        return historyResponses.shift()?.() ?? Promise.resolve([structuredClone(currentRecord)]);
      }
      if (command === "list_recovery_items") return Promise.resolve([]);
      if (command === "list_tasks") return Promise.resolve(structuredClone(currentTasks));
      if (command === "preview_undo") return Promise.resolve({
        record_id: 7, direction: currentRecord.state === "undone" ? "restore" : "undo",
        actions: [{ kind: "remove_copy", path: "D:\\target\\sample.txt" }],
        conflicts: previewConflicts,
      });
      if (command === "undo_operation") {
        currentRecord = record("undoing");
        currentTask = taskSnapshot("completed", 100, false);
        currentTasks[0] = currentTask;
        return Promise.resolve(42);
      }
      throw new Error(`Unexpected backend call: ${command}`);
    },
    showAppConfirm: () => confirmHistoryAction(),
    showToast: () => {},
    listen: (name: string, callback: (event: unknown) => void) => {
      eventListeners.set(name, callback);
      return Promise.resolve(() => {});
    },
  };
  runInNewContext(compile(hostSource), context);
  // Runtime and disk reads are unrelated to this contract; keep their real
  // event wiring but isolate the two external services.
  Object.assign(context, { loadRuntimeStatus: () => {}, refreshDiskUsage: () => {} });
  runInNewContext(compile(`${taskUpdateListener}\n${panelPolling}`), context);
  const vm = context as typeof context & {
    loadOperationHistory: () => Promise<void>;
    applyOperationHistoryFilter: () => void;
    refreshTasks: () => Promise<void>;
    startHistoryAction: (id: number, button: HTMLButtonElement, target: string) => Promise<void>;
    previewAndStartHistoryUndo: (record: ReturnType<typeof record>, button: HTMLButtonElement) => Promise<void>;
    setSafeUndoEnabled: (enabled: boolean) => void;
    getSafeUndoEnabled: () => boolean;
  };
  Object.assign(context, { loadRecycleBinItems: async () => { recycleReads++; return true; } });
  return {
    loadHistory: () => vm.loadOperationHistory(),
    filterHistory: (input: string) => {
      document.getElementById("history-query").value = input;
      vm.applyOperationHistoryFilter();
    },
    visibleHistoryIds: () => elements.get("operation-history-list")!.children
      .filter((child) => !child.hidden && child.dataset.historyRecordId)
      .map((child) => Number(child.dataset.historyRecordId)),
    refreshTasks: () => vm.refreshTasks(),
    setSafeUndoEnabled: (enabled: boolean) => vm.setSafeUndoEnabled(enabled),
    get safeUndoEnabled() { return vm.getSafeUndoEnabled(); },
    setRecord: (state: RecordState, verified = true) => { currentRecord = record(state, verified); },
    setTask: (status: "running" | "completed", progress = 50, undoReady = status === "completed") => {
      currentTask = taskSnapshot(status, progress, undoReady);
      currentTasks[0] = currentTask;
    },
    addUnrelatedTask: () => {
      currentTasks.push({
        ...taskSnapshot("running"), id: 42, title: "复制另一项", journal_record_id: null,
      });
    },
    setHistoryConfirmation: (confirm: () => Promise<boolean>) => { confirmHistoryAction = confirm; },
    setRecycleActive: (active: boolean) => { recycleActive = active; },
    setRecycleLoaded: (loaded: boolean) => {
      runInNewContext(`recycleBinLoaded = ${loaded}`, context);
    },
    setPreviewConflict: (message: string) => { previewConflicts = [{ message }]; },
    startTaskHistoryAction: () => {
      const button = findClass(elements.get("task-list")!, "task-history-action");
      assert.ok(button, "completed task card must expose a history action");
      return vm.startHistoryAction(7, button as unknown as HTMLButtonElement, "D:\\target");
    },
    startHistoryCardAction: () => {
      const button = findClass(elements.get("operation-history-list")!, "secondary-button");
      assert.ok(button, "history record must expose an action");
      return vm.previewAndStartHistoryUndo(currentRecord, button as unknown as HTMLButtonElement);
    },
    queueHistory: (read: () => Promise<ReturnType<typeof record>[]>) => historyResponses.push(read),
    emitTaskUpdate: () => {
      const callback = eventListeners.get("task-update");
      assert.ok(callback, "main.ts must subscribe to task-update");
      callback({ payload: structuredClone(currentTask) });
    },
    focus: () => {
      focused = true;
      const callback = windowListeners.get("focus");
      assert.ok(callback, "main.ts must reconcile after focus");
      callback();
    },
    get historyReads() { return historyReads; },
    get recycleReads() { return recycleReads; },
    get historyState() {
      // Read the actual rendered state, not the mutable backend fixture.
      const card = elements.get("operation-history-list")!.children[0];
      return card?.className.match(/\bis-(completed|undoing|undone)\b/)?.[1];
    },
    get historyAction() {
      const card = elements.get("operation-history-list")!.children[0];
      return card ? findClass(card, "secondary-button")?.textContent : undefined;
    },
    get historyActionDisabled() {
      const card = elements.get("operation-history-list")!.children[0];
      return card ? findClass(card, "secondary-button")?.disabled : undefined;
    },
    get activeElement() { return document.activeElement; },
    get historyActionButton() { return findClass(elements.get("operation-history-list")!, "secondary-button"); },
    get historyDetails() {
      const card = elements.get("operation-history-list")!.children[0];
      return card ? findClass(card, "history-details") : undefined;
    },
    get taskUndoDisabled() {
      const button = findClass(elements.get("task-list")!, "task-history-action");
      return button?.disabled;
    },
    get taskActionButton() { return findClass(elements.get("task-list")!, "task-history-action"); },
    get taskDetails() { return findClass(elements.get("task-list")!, "task-details"); },
    get taskUndoTitle() {
      const button = findClass(elements.get("task-list")!, "task-history-action");
      return button?.title;
    },
  };
}

async function settle() {
  await new Promise<void>((resolve) => setImmediate(resolve));
  await new Promise<void>((resolve) => setImmediate(resolve));
}

test("task-card undo refreshes the visible history card when the journal starts undoing", async () => {
  const host = historyHost();
  host.setRecord("completed");
  host.setTask("completed", 100);
  await host.loadHistory();
  await host.refreshTasks();
  assert.equal(host.historyAction, "撤销");

  await host.startTaskHistoryAction();

  assert.equal(host.historyState, "undoing");
  assert.equal(host.historyAction, undefined, "a pending undo must not retain a clickable stale history action");
});

test("cancelling task-card undo re-enables a button recreated while confirmation was open", async () => {
  const host = historyHost();
  // Cancellation reloads the journal. An already undoing record would
  // correctly switch the button to inspection instead of offering undo.
  host.setRecord("completed");
  host.setTask("completed", 100);
  await host.refreshTasks();
  let answer!: (accepted: boolean) => void;
  host.setHistoryConfirmation(() => new Promise<boolean>((resolve) => { answer = resolve; }));

  const action = host.startTaskHistoryAction();
  await settle();
  host.addUnrelatedTask();
  await host.refreshTasks();
  assert.equal(host.taskUndoDisabled, true, "the recreated button remains guarded during confirmation");

  answer(false);
  await action;

  assert.equal(host.taskUndoDisabled, false, "the visible button must be usable after cancellation");
});

for (const state of ["completed", "undone"] as const) {
  test(`cancelling the ${state} history action releases both re-rendered buttons`, async () => {
    const host = historyHost();
    host.setRecord(state);
    host.setTask("completed", 100);
    await host.refreshTasks();
    await host.loadHistory();
    let answer!: (accepted: boolean) => void;
    host.setHistoryConfirmation(() => new Promise<boolean>((resolve) => { answer = resolve; }));
    const originalButton = host.historyActionButton;

    const pending = host.startHistoryCardAction();
    await settle();
    host.addUnrelatedTask();
    await host.refreshTasks();
    await host.loadHistory();
    assert.notEqual(host.historyActionButton, originalButton);
    assert.equal(host.historyActionDisabled, true);
    assert.equal(host.taskUndoDisabled, true);

    answer(false);
    await pending;
    assert.equal(host.historyState, state, "cancellation must not start the requested transfer");
    assert.equal(host.taskUndoDisabled, false);
    assert.equal(host.historyActionDisabled, false, "the current history button must be usable after cancellation");
  });
}

test("task-card preview conflict refreshes history claimed by another window", async () => {
  const host = historyHost();
  host.setRecord("completed");
  host.setTask("completed", 100);
  await host.loadHistory();
  await host.refreshTasks();
  assert.equal(host.historyState, "completed");

  host.setRecord("undoing");
  host.setPreviewConflict("另一窗口正在撤销");
  await host.startTaskHistoryAction();

  assert.equal(host.historyState, "undoing");
  assert.equal(host.historyAction, undefined);
});

test("completed copy undo refreshes an open Recycle Bin once, not on progress updates", async () => {
  const host = historyHost();
  host.setRecycleActive(true);
  await host.refreshTasks();
  host.setRecycleLoaded(true);

  host.setTask("running", 75);
  await host.refreshTasks();
  assert.equal(host.recycleReads, 0);

  host.setTask("completed", 100);
  await host.refreshTasks();
  assert.equal(host.recycleReads, 1);

  await host.refreshTasks();
  assert.equal(host.recycleReads, 1, "later task events must not enumerate the Recycle Bin again");
});

test("terminal task-update replaces undoing history with restore-ready state without a manual refresh", async () => {
  const host = historyHost();
  await host.loadHistory();
  await host.refreshTasks();
  assert.equal(host.historyState, "undoing");
  assert.equal(host.historyReads, 1);

  host.setRecord("undone");
  host.setTask("completed", 100);
  host.emitTaskUpdate();
  await settle();

  assert.equal(host.historyReads, 2, "terminal task event should reread durable history");
  assert.equal(host.historyState, "undone");
  assert.equal(host.historyAction, "恢复传输");
});

test("terminal history refresh preserves the user's expanded record", async () => {
  const host = historyHost();
  await host.loadHistory();
  await host.refreshTasks();
  assert.ok(host.historyDetails);
  host.historyDetails.open = true;

  host.setRecord("undone");
  host.setTask("completed", 100);
  host.emitTaskUpdate();
  await settle();

  assert.equal(host.historyState, "undone");
  assert.equal(host.historyDetails?.open, true);
});

for (const list of ["task", "history"] as const) {
  for (const control of ["summary", "action"] as const) {
    test(`${list} refresh restores focus to the ${control} on the same expanded entry`, async () => {
      const host = historyHost();
      host.setRecord("completed");
      host.setTask("completed", 100);
      await host.refreshTasks();
      await host.loadHistory();
      const details = () => list === "task" ? host.taskDetails : host.historyDetails;
      const action = () => list === "task" ? host.taskActionButton : host.historyActionButton;
      const focusedControl = () => control === "summary" ? details()?.querySelector("summary") : action();
      details()!.open = true;
      const previous = focusedControl();
      assert.ok(previous);
      previous.focus();
      assert.equal(host.activeElement, previous);

      host.addUnrelatedTask();
      await host.refreshTasks();
      await host.loadHistory();
      const current = focusedControl();
      assert.ok(current);
      assert.notEqual(current, previous);
      assert.equal(details()?.open, true);
      assert.equal(host.activeElement === current, true, "focus must follow the same control on the refreshed entry");
    });
  }
}

test("first task snapshot reconciles history if undo finishes between initial reads", async () => {
  const host = historyHost();
  await host.loadHistory();
  assert.equal(host.historyState, "undoing");
  host.setRecord("undone");
  host.setTask("completed", 100);

  await host.refreshTasks();
  await settle();

  assert.equal(host.historyState, "undone");
  assert.equal(host.historyReads, 2);
});

test("progress-only task updates do not repeatedly read durable history", async () => {
  const host = historyHost();
  await host.loadHistory();
  await host.refreshTasks();
  for (const progress of [51, 52, 53]) {
    host.setTask("running", progress);
    host.emitTaskUpdate();
    await settle();
  }
  assert.equal(host.historyReads, 1);
  assert.equal(host.historyState, "undoing");
});

test("focus reconciles history after a missed terminal task event", async () => {
  const host = historyHost();
  await host.loadHistory();
  await host.refreshTasks();
  host.setRecord("undone");
  host.setTask("completed", 100);

  host.focus();
  await settle();

  assert.equal(host.historyReads, 2, "focus should recover the missed history transition");
  assert.equal(host.historyState, "undone");
  assert.equal(host.historyAction, "恢复传输");
});

test("a stale in-flight history read cannot replace a newer terminal state", async () => {
  const host = historyHost();
  await host.loadHistory();
  await host.refreshTasks();
  let releaseStale!: (records: ReturnType<typeof record>[]) => void;
  host.queueHistory(() => new Promise((resolve) => { releaseStale = resolve; }));
  const staleRead = host.loadHistory();
  assert.equal(host.historyReads, 2);

  host.setRecord("undone");
  host.setTask("completed", 100);
  host.emitTaskUpdate();
  await settle();
  releaseStale([record("undoing")]);
  await staleRead;
  await settle();

  assert.equal(host.historyState, "undone", "late undoing response must not replace restore-ready history");
  assert.equal(host.historyAction, "恢复传输");
});

test("a completed card reconciles undo readiness after a same-status task-update event", async () => {
  const host = historyHost();
  host.setTask("completed", 100, false);
  await host.refreshTasks();
  assert.equal(host.taskUndoDisabled, true);

  host.setTask("completed", 100, true);
  host.emitTaskUpdate();
  await settle();
  assert.equal(host.taskUndoDisabled, false, "same-status undo readiness must not leave the card disabled");
});

test("rendering many move records looks up each lineage without rescanning the full history", async () => {
  const host = historyHost();
  let commandReads = 0;
  const entries = Array.from({ length: 512 }, (_, index) => {
    const entry = record(index % 2 === 0 ? "completed" : "undone");
    entry.id = index + 20;
    entry.move_tip_ids = [entry.id];
    entry.items[0].lineage_id = `move-${index}`;
    Object.defineProperty(entry, "command", {
      get() { commandReads++; return "move"; },
    });
    return entry;
  });
  host.queueHistory(async () => entries);

  await host.loadHistory();

  assert.equal(host.historyState, "completed");
  assert.equal(host.historyAction, "撤销");
  assert.equal(host.visibleHistoryIds().length, 50);
  host.filterHistory("#500");
  assert.deepEqual(host.visibleHistoryIds(), [500]);
  assert.ok(commandReads <= 8 * entries.length, `read ${commandReads} commands for ${entries.length} records`);
});

test("history search follows the current recorded path, supports record IDs, and keeps details expanded", async () => {
  const host = historyHost();
  const first = record("completed");
  first.id = 21;
  first.move_tip_ids = [22];
  first.command = "move";
  first.items[0].lineage_id = "managed-game";
  first.items[0].original_path = "G:\\A\\游戏";
  first.items[0].current_path = first.items[0].target_path = "G:\\B\\游戏";
  const last = structuredClone(first);
  last.id = 22;
  last.items[0].current_path = last.items[0].target_path = "S:\\C\\游戏";
  const other = record("completed");
  host.queueHistory(async () => [first, last, other]);

  await host.loadHistory();
  const details = host.historyDetails!;
  details.open = true;
  host.filterHistory("s:/c/游戏");
  assert.deepEqual(host.visibleHistoryIds(), [21, 22]);
  host.filterHistory("#22");
  assert.deepEqual(host.visibleHistoryIds(), [22]);

  host.queueHistory(async () => [first, last, other]);
  await host.loadHistory();
  assert.deepEqual(host.visibleHistoryIds(), [22]);
  host.filterHistory("");
  assert.deepEqual(host.visibleHistoryIds(), [21, 22, 7]);
  assert.equal(host.historyDetails?.open, true);
});

test("safe undo setting gates a completed card without changing durable journal readiness", async () => {
  const host = historyHost();
  host.setTask("completed", 100, true);
  await host.refreshTasks();
  assert.equal(host.taskUndoDisabled, false);

  host.setSafeUndoEnabled(false);
  assert.equal(host.safeUndoEnabled, false);
  await host.refreshTasks();
  assert.equal(host.taskUndoDisabled, true, `turning the setting off must disable existing task cards; title=${host.taskUndoTitle}`);

  host.setSafeUndoEnabled(true);
  await host.refreshTasks();
  assert.equal(host.taskUndoDisabled, false, "reenabling must not depend on a second task completion");
});

test("history does not offer undo for a completed copy saved without a verification fingerprint", async () => {
  const host = historyHost();
  host.setRecord("completed", false);
  await host.loadHistory();
  assert.equal(host.historyActionDisabled, true);
});

test("history does not offer destructive undo for an older metadata-only fingerprint", async () => {
  const host = historyHost();
  host.queueHistory(() => Promise.resolve([record("completed", true, false)]));
  await host.loadHistory();
  assert.equal(host.historyActionDisabled, true);
});

test("an older move card can still inspect undo when the latest managed link has verification material", async () => {
  const host = historyHost();
  const older = record("completed", false);
  older.command = "move";
  older.move_tip_ids = [8];
  older.items[0].lineage_id = "move-chain";
  const latest = record("completed", true);
  latest.id = 8;
  latest.move_tip_ids = [8];
  latest.command = "move";
  latest.items[0].lineage_id = "move-chain";
  host.queueHistory(() => Promise.resolve([older, latest]));
  await host.loadHistory();
  assert.equal(host.historyActionDisabled, false);
});

test("a missing move tip disables the entire batch despite local fingerprints", async () => {
  const host = historyHost();
  const entry = record("completed");
  entry.command = "move";
  entry.move_tip_ids = [42];
  host.queueHistory(async () => [entry]);
  await host.loadHistory();
  assert.equal(host.historyAction, "记录不连续");
  assert.equal(host.historyActionDisabled, true);
});

test("a conflict leaves a recheck action until the journal changes", async () => {
  const host = historyHost();
  host.setRecord("completed");
  host.setTask("completed", 100);
  await host.refreshTasks();
  await host.loadHistory();
  host.setPreviewConflict("记录位置已不存在");
  await host.startHistoryCardAction();
  assert.equal(host.historyAction, "重新核验");
  assert.equal(host.taskActionButton, undefined);
  host.setRecord("undone");
  await host.loadHistory();
  assert.equal(host.historyAction, "恢复传输");
});

test("an intact batch limits its expanded paths and never adds an item count to a path", async () => {
  const host = historyHost();
  const entry = record("completed");
  const item = entry.items[0];
  entry.items = Array.from({ length: 1001 }, (_, index) => ({
    ...item, lineage_id: "copy-" + index, current_path: "D:\\target\\" + index,
  }));
  host.queueHistory(async () => [entry]);
  await host.loadHistory();
  host.historyDetails!.open = true;
  host.queueHistory(async () => [entry]);
  await host.loadHistory();
  const paths = host.historyDetails!.querySelectorAll("b");
  assert.equal(paths.length, 100);
  assert.equal(paths[0].textContent, "D:\\target\\0");
  assert.equal(paths[98].textContent, "D:\\target\\49");
});
