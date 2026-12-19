import { estimatedPayload, hasFileCount } from "../src/file-profile.ts";
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { transformSync } from "esbuild";
import { TransferHistory } from "../src/progress-model.ts";

const source = readFileSync(new URL("../src/progress.ts", import.meta.url), "utf8");
const declarationNames = [
  "usesFastCopyProcess", "showProgressError", "clearProgressError", "updateMetrics", "refresh",
];
const functions = [...source.matchAll(/^(?:async )?function (\w+)\b[\s\S]*?^}/gm)]
  .filter(([, name]) => declarationNames.includes(name)).map(([body]) => body);
const sampleInterval = source.match(/^const minSpeedSampleIntervalMs = .+;$/m)?.[0];
const listener = source.match(/^listenInWindow<CopyTask>\("task-update"[\s\S]*?^}\);/m)?.[0];
assert.equal(functions.length, declarationNames.length);
assert.ok(sampleInterval && listener);

const script = transformSync([
  sampleInterval,
  ...functions,
  listener,
  "globalThis.progress = { refresh, showProgressError };",
].join("\n"), { loader: "ts", target: "es2022" }).code;

function makeProgressHost() {
  const history = new TransferHistory(60);
  const elements: Record<string, {
    textContent: string;
    hidden: boolean;
    dataset: Record<string, string>;
    classList: { toggle: () => void };
  }> = {};
  const task = {
    status: "running", engine: "fast_copy", process_id: 42,
    total_bytes: 20_000, transferred_bytes: 0,
  };
  let emit: (event: { payload: typeof task }) => void;
  let now = 0;
  const context = {
    history,
    currentTask: task,
    activeStatuses: new Set(["running"]),
    progressDisposed: false, sampledProcessId: null, speedWasFresh: false,
    refreshSamples: false, refreshInFlight: null, refreshQueued: false,
    estimatedPayload, hasFileCount,
    lastSpeedSample: null,
    speedMetrics: null,
    progressNativeVisible: true,
    document: { hidden: false },
    performance: { now: () => now },
    byId: (id: string) => (elements[id] ??= {
      textContent: "", hidden: true, dataset: {}, classList: { toggle() {} },
    }),
    listenInWindow: (_event: string, handler: typeof emit) => {
      emit = handler;
      return Promise.resolve();
    },
    render(taskSnapshot: typeof task, collectSample: boolean) {
      runInNewContext(
        "updateMetrics(renderedTask, collectSample)",
        Object.assign(context, { renderedTask: taskSnapshot, collectSample }),
      );
    },
    renderChart() {},
    reconcileProgressPolling() {},
    formatBytes: (bytes: number) => String(bytes),
    formatDuration: (seconds: number | null) => String(seconds),
    invoke: () => Promise.resolve(task),
    progress: null as unknown as {
      refresh: (sample?: boolean) => Promise<void>;
      showProgressError: (message: string) => void;
    },
  };
  runInNewContext(script, context);
  return {
    context, elements, history, task,
    push: (ms: number, bytes: number) => {
      now = ms;
      task.transferred_bytes = bytes;
      emit({ payload: { ...task } });
    },
  };
}

test("frequent task events supersede pending polls and still yield spaced speed samples", async () => {
  const { context, elements, history, task, push } = makeProgressHost();
  let completePoll: (value: typeof task) => void;
  context.invoke = () => new Promise(resolve => { completePoll = resolve; });
  const pending = context.progress.refresh(true);
  // Events now request the registry's foreground selection. Deliver the
  // queued read before advancing the virtual clock to the next event.
  push(0, 0);
  context.invoke = () => Promise.resolve({ ...task });
  completePoll!({ ...task, transferred_bytes: 0 });
  await pending;
  await new Promise<void>((resolve) => setImmediate(resolve));
  for (let index = 1; index <= 10; index++) {
    push(index * 200, index * 200);
    await new Promise<void>((resolve) => setImmediate(resolve));
  }

  assert.deepEqual(history.samples().map(sample => sample.timestampMs), [0, 1000, 2000]);
  assert.equal(elements["transfer-speed"].textContent, "1000/s");
  assert.equal(elements.eta.textContent, "18");
});

test("a recovered task read clears its alert and preserves independent action errors", async () => {
  const { context, elements, task, push } = makeProgressHost();
  const rejectRead = () => Promise.reject(new Error("transient"));
  context.invoke = rejectRead;
  await context.progress.refresh(true);
  const error = elements["task-error"];
  assert.equal(error.hidden, false);

  context.invoke = () => Promise.resolve(task);
  await context.progress.refresh(true);
  assert.equal(error.hidden, true);

  context.invoke = rejectRead;
  await context.progress.refresh(true);
  context.invoke = () => Promise.resolve(task);
  push(1000, 100);
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.equal(error.hidden, true);

  context.progress.showProgressError("close failed");
  await context.progress.refresh(true);
  push(2000, 200);
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.equal(error.hidden, false);
  assert.equal(error.textContent, "close failed");
});
