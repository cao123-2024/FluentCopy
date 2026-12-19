import test from "node:test";
import assert from "node:assert/strict";

import { TransferHistory, completedItemCountLabel, transferHeading } from "../src/progress-model.ts";

const EPS = 1e-6;

test("transfer heading uses a reported item while keeping the batch file count", () => {
  const task = {
    command: "copy", status: "running", title: "旧标题", source_count: 4,
    source_kind: "files", source_preview: ["C:\\游戏\\音乐.ogg"],
    current_item: "C:\\游戏\\截图.PNG",
  } as const;
  assert.deepEqual(transferHeading(task, true), {
    title: "正在复制 4 个文件", kind: "image",
    item: { label: "当前项目", name: "截图.PNG", path: task.current_item },
  });
  const fallback = transferHeading({ ...task, current_item: null }, true);
  assert.equal(fallback.kind, "multi");
  assert.equal(fallback.item?.label, "本次文件之一");
  assert.equal(transferHeading(task, false).item, null);
  assert.equal(transferHeading({ ...task, status: "verifying" }, true).item, null);
  assert.equal(transferHeading({ ...task, source_kind: "items" }, true).title, "正在复制文件");
  assert.equal(transferHeading({ ...task, command: "move", source_kind: null }, true).title, "正在移动文件");
});

test("directory names, new extensions and extensionless files remain distinct", () => {
  const task = {
    command: "move", status: "running", title: "旧标题", source_count: 1,
    source_kind: "folder", source_preview: ["C:\\游戏\\保存.json"], current_item: null,
  } as const;
  assert.equal(transferHeading(task, true).title, "正在移动文件夹");
  assert.equal(transferHeading(task, true).kind, "folder");
  assert.equal(transferHeading({ ...task, current_item: "c:/游戏/保存.json/" }, true).kind, "folder");
  for (const name of ["README", "mod.unseen", ".gitignore"]) {
    const file = transferHeading({ ...task, source_kind: "files", source_preview: [name] }, true);
    assert.equal(file.kind, "file");
    assert.equal(file.item?.name, name);
  }
});

test("unscanned directory totals never claim zero completed items", () => {
  assert.equal(completedItemCountLabel(0, 2), "已完成 2 个源项目；内部数量未计算");
  assert.equal(completedItemCountLabel(0, 1, true), "共 0 个文件");
  assert.equal(completedItemCountLabel(0, 0), "数量未计算");
  assert.equal(completedItemCountLabel(3, 2), "共 3 个文件");
});

test("a tiny task first seen after completion has no sampled peak", () => {
  const history = new TransferHistory(60);
  history.finish(sample(1000, 76, 76, null));
  assert.equal(history.peakBytesPerSecond(), null);
  history.finish(sample(9000, 76, 76, null));
  assert.equal(history.samples().length, 1);
  assert.equal(history.peakBytesPerSecond(), null);
});

test("completed charts freeze instead of appending fake idle samples", () => {
  const history = new TransferHistory(10);
  history.push(sample(0, 0, 1000, null));
  const finished = history.finish(sample(1000, 1000, 1000, null));
  assert.equal(history.peakBytesPerSecond(), 1000);
  assert.deepEqual(history.finish(sample(60000, 1000, 1000, null)), finished);
  assert.equal(history.samples().length, 2);
  history.reset();
  assert.equal(history.peakBytesPerSecond(), null);
  history.push(sample(0, 0, 1000, null));
  history.push(sample(1000, 0, 1000, null));
  assert.equal(history.peakBytesPerSecond(), 0, "real sampled idle is distinct from no samples");
});

function sample(
  timestampMs: number,
  transferredBytes: number,
  totalBytes: number,
  completedFiles: number | null,
) {
  return { timestampMs, transferredBytes, totalBytes, completedFiles };
}

test("1. first sample never yields NaN", () => {
  const history = new TransferHistory(30);
  const metrics = history.push(sample(0, 0, 0, 0));
  assert.equal(Number.isNaN(metrics.instantaneousBytesPerSecond), false);
  assert.equal(Number.isNaN(metrics.smoothedBytesPerSecond), false);
  assert.equal(metrics.instantaneousBytesPerSecond, 0);
  assert.equal(metrics.smoothedBytesPerSecond, 0);
});

test("2. 1000 bytes over 1 second reports 1000 B/s", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  const metrics = history.push(sample(1000, 1000, 0, 0));
  assert.equal(metrics.instantaneousBytesPerSecond, 1000);
  assert.equal(metrics.smoothedBytesPerSecond, 1000);
});

test("3. smoothed speed weights the longer interval", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  history.push(sample(1000, 1000, 0, 0));
  const metrics = history.push(sample(1100, 2100, 0, 0));
  // instantaneous burst is huge, smoothed is dragged by the long quiet interval
  assert.ok(Math.abs(metrics.instantaneousBytesPerSecond - 11000) < EPS);
  assert.ok(Math.abs(metrics.smoothedBytesPerSecond - (2100 / 1100) * 1000) < 1);
  assert.ok(metrics.smoothedBytesPerSecond < metrics.instantaneousBytesPerSecond);
});

test("4. samples outside the window are evicted", () => {
  const history = new TransferHistory(10);
  history.push(sample(0, 0, 0, 0));
  history.push(sample(5000, 1000, 0, 0));
  history.push(sample(15000, 3000, 0, 0));
  const kept = history.samples();
  assert.equal(kept.length, 2);
  assert.equal(kept[0].timestampMs, 5000);
  assert.equal(kept[1].timestampMs, 15000);
});

test("5. completed transfer reports 100% and zero ETA", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 1000, 0));
  const mid = history.push(sample(1000, 500, 1000, 0));
  assert.equal(mid.progressPercent, 50);
  assert.ok(mid.progressPercent !== null && mid.progressPercent < 100);
  assert.equal(mid.etaSeconds, 1);

  const done = history.push(sample(2000, 1000, 1000, 0));
  assert.equal(done.progressPercent, 100);
  assert.equal(done.etaSeconds, 0);
});

test("6. missing totalBytes keeps percent and ETA null", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  const metrics = history.push(sample(1000, 1000, 0, 0));
  assert.equal(metrics.progressPercent, null);
  assert.equal(metrics.etaSeconds, null);
  assert.equal(metrics.speedDeltaPercent, null);
});

test("7. backward counters reset the baseline safely", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 1000, 0, 0));
  history.push(sample(1000, 2000, 0, 0));

  const reset = history.push(sample(2000, 500, 0, 0));
  assert.equal(reset.instantaneousBytesPerSecond, 0);
  assert.equal(history.samples().length, 1);

  const rebuilt = history.push(sample(3000, 1500, 0, 0));
  assert.equal(rebuilt.instantaneousBytesPerSecond, 1000);
});

test("8. same timestamp replaces the last sample without division by zero", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  history.push(sample(1000, 1000, 0, 0));
  const metrics = history.push(sample(1000, 1500, 0, 0));
  assert.equal(history.samples().length, 2);
  assert.equal(Number.isNaN(metrics.instantaneousBytesPerSecond), false);
  assert.ok(Math.abs(metrics.instantaneousBytesPerSecond - 1500) < EPS);
});

test("9. speed delta reports the percentage change from the previous sample", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 10000, 0));
  const baseline = history.push(sample(1000, 1000, 10000, 0));
  assert.equal(baseline.speedDeltaPercent, null);

  const faster = history.push(sample(2000, 2500, 10000, 0));
  assert.equal(faster.speedDeltaPercent, 50);

  const slower = history.push(sample(3000, 3250, 10000, 0));
  assert.equal(slower.speedDeltaPercent, -50);

  const same = history.push(sample(4000, 4000, 10000, 0));
  assert.equal(same.speedDeltaPercent, 0);
});

test("9b. counter reset and reset() rebuild the speed comparison baseline", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  history.push(sample(1000, 1000, 0, 0));
  const resetCounter = history.push(sample(2000, 100, 0, 0));
  assert.equal(resetCounter.speedDeltaPercent, null);
  const rebuilt = history.push(sample(3000, 1100, 0, 0));
  assert.equal(rebuilt.speedDeltaPercent, null);
  history.reset();
  history.push(sample(4000, 0, 0, 0));
  const afterReset = history.push(sample(5000, 1000, 0, 0));
  assert.equal(afterReset.speedDeltaPercent, null);
});

test("10. samples() shields the internal state from mutation", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 0, 0));
  history.push(sample(1000, 1000, 0, 0));

  const external = history.samples();
  external.push(sample(9999, 9999, 0, 0));
  external[0].transferredBytes = 99999;

  const again = history.samples();
  assert.equal(again.length, 2);
  assert.equal(again[0].transferredBytes, 0);
});

test("11. windowSeconds is clamped to the 10..300 range", () => {
  const clampedLow = new TransferHistory(1);
  clampedLow.push(sample(0, 0, 0, 0));
  clampedLow.push(sample(8000, 1000, 0, 0));
  assert.equal(clampedLow.samples().length, 2);

  const clampedHigh = new TransferHistory(500);
  clampedHigh.push(sample(0, 0, 0, 0));
  clampedHigh.push(sample(400000, 1000, 0, 0));
  assert.equal(clampedHigh.samples().length, 1);
});

test("12. unavailable per-file counters never manufacture a file rate", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 10_000, null));
  const metrics = history.push(sample(1000, 1000, 10_000, null));
  assert.equal(metrics.filesPerSecond, null);
});

test("live speed needs a newly advanced byte counter, not an old average", () => {
  const history = new TransferHistory(30);
  history.push(sample(0, 0, 10_000, null));
  assert.equal(history.hasFreshTransferSample(), false);
  history.push(sample(1000, 1000, 10_000, null));
  assert.equal(history.hasFreshTransferSample(), true);
  history.push(sample(2000, 1000, 10_000, null));
  assert.equal(history.hasFreshTransferSample(), true, "a UI-only redraw may reuse a recent sample");
  history.push(sample(4000, 1000, 10_000, null));
  assert.equal(history.hasFreshTransferSample(), false, "an older counter must not stay live");
  history.push(sample(5000, 500, 10_000, null));
  assert.equal(history.hasFreshTransferSample(), false, "a reset is not progress");
});
