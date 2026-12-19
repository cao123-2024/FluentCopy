import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { taskCancelAvailability } from "../src/ui-state.ts";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("progress.html", root), "utf8");
const script = readFileSync(new URL("src/progress.ts", root), "utf8");
const mainScript = readFileSync(new URL("src/main.ts", root), "utf8");
const css = readFileSync(new URL("src/styles/fluent.css", root), "utf8");
const tauri = readFileSync(new URL("src-tauri/src/lib.rs", root), "utf8");
const taskRegistry = readFileSync(new URL("../crates/fluent-core/src/tasks.rs", root), "utf8");
const liquidGlass = readFileSync(new URL("src/liquid-glass.ts", root), "utf8");

test("history confirmation explains protected-path UAC before starting the operation", () => {
  assert.match(mainScript, /message: prompt \+ "\\n\\n涉及受保护位置时，Windows 可能请求管理员授权；取消授权不会被当作撤销成功。"/);
});

test("progress details are collapsed for every new transfer by default", () => {
  const details = html.match(/<details\b[^>]*id="progress-details"[^>]*>/)?.[0] ?? "";
  assert.ok(details, "missing progress details disclosure");
  assert.doesNotMatch(details, /\bopen\b/);
});

test("progress window contains a real speed graph and previous-second comparison", () => {
  for (const id of ["speed-chart", "speed-chart-line", "speed-current", "speed-delta"]) {
    assert.match(html, new RegExp(`id="${id}"`), `missing ${id}`);
  }
  assert.match(script, /TransferHistory/);
  assert.match(script, /speedDeltaPercent/);
});

test("completed transfer stays actionable until the user confirms", () => {
  assert.match(html, /id="btn-confirm"/);
  assert.match(html, /id="btn-open-target"/);
  assert.match(script, /btn-confirm/);
  assert.match(mainScript, /task-history-action/);
  assert.match(mainScript, /undo_operation/);
});

test("preparing verifying and rollback states have explicit user-facing labels", () => {
  for (const state of ["preparing", "verifying", "rolling_back"]) {
    assert.match(script, new RegExp(`${state}:`), `missing ${state} status label`);
  }
});

test("compact progress surface keeps secondary actions inside collapsed details", () => {
  assert.match(html, /<details\b[^>]*id="progress-details"[^>]*>/);
  const details = html.match(/<details\b[^>]*id="progress-details"[\s\S]*?<\/details>/)?.[0] ?? "";
  assert.match(details, /id="open-panel"/);
  assert.match(details, /id="btn-open-target"/);
  assert.match(details, /id="btn-cancel"/);
  const footer = html.match(/<footer\b[^>]*class="progress-actions"[\s\S]*?<\/footer>/)?.[0] ?? "";
  assert.doesNotMatch(footer, /id="open-panel"|id="btn-open-target"|id="btn-undo"|id="btn-cancel"/);
  assert.doesNotMatch(html, /id="btn-undo"/, "undo belongs beside each task card, not in the transfer popup");
  assert.match(footer, /id="btn-confirm"/);
  assert.ok(html.indexOf('id="speed-chart"') < html.indexOf('class="progress-facts"'), "compact facts belong below the graph");
  assert.doesNotMatch(html, />FluentCopy 传输</);
  assert.match(script, /new ResizeObserver\(scheduleFit\)/);
  assert.match(script, /appWindow\.setSize\(new LogicalSize\(window\.innerWidth, height\)\)/);
});

test("terminal stop button is both disabled and non-interactive", () => {
  for (const status of ["rolling_back", "completed", "failed", "cancelled"] as const) {
    assert.equal(taskCancelAvailability(status, false).allowed, false, `${status} must reject cancellation`);
  }
  assert.equal(taskCancelAvailability("running", true).allowed, false, "a duplicate request must stay disabled");
  assert.match(css, /button:disabled[^\{]*\{[^}]*pointer-events:\s*none/);
});

test("history action never offers a cancel control that the backend rejects", () => {
  assert.match(mainScript, /if \(\["preparing", "running", "verifying"\]\.includes\(task\.status\) && !task\.history_action\)/);
  assert.match(script, /cancel\.hidden = terminal \|\| task\.history_action === true/);
  assert.match(script, /taskCancelAvailability\(currentTask\.status, pendingCancelRequestIds\.has\(currentTask\.id\), currentTask\.history_action\)/);
});

test("compact layout keeps legible facts and removes stacked glass subcards", () => {
  const factsFont = css.match(/\.progress-facts strong\s*\{[^}]*font-size:\s*([\d.]+)px/)?.[1];
  assert.ok(Number(factsFont) >= 11, "a compact popup must not shrink important values to 8px");
  assert.match(css, /\.progress-body \.progress-facts div\s*\{[^}]*background:\s*transparent/);
  assert.match(css, /\.progress-body \.progress-details\s*\{[^}]*box-shadow:\s*none/);
});

test("completed unknown size and speed are labeled uncalculated", () => {
  assert.match(script, /const terminal = !activeStatuses\.has\(task\.status\)/);
  assert.match(script, /hasExactTotal \? formatBytes\(task\.total_bytes\) : "未统计"/);
  assert.match(script, /task\.status === "preparing" \? "等待开始" : "未采样"/);
});

test("terminal progress freezes sampling and distinguishes a missing peak from zero", () => {
  assert.match(script, /terminal \? history\.finish\(sample\) : history\.push\(sample\)/);
  assert.match(script, /sampledPeak === null \? "峰值未采样"/);
  assert.match(script, /task\.status === "completed" \? "平均传输速度"/);
  assert.match(html, /id="speed-label"/);
});

test("background startup does not prewarm a second progress WebView2 renderer", () => {
  assert.doesNotMatch(tauri, /prewarm_progress_window\(app\.handle\(\)\)/);
});

test("hidden windows use event-driven updates instead of high-frequency polling", () => {
  assert.match(mainScript, /reconcilePanelPolling\(/);
  assert.match(mainScript, /window\.addEventListener\("focus", reconcilePanelPolling\)/);
  assert.doesNotMatch(mainScript, /setInterval\([^\n]*refreshTasks[^\n]*1500\)/);
  assert.doesNotMatch(mainScript, /setInterval\([^\n]*refreshDiskUsage[^\n]*2000\)/);
  assert.match(script, /reconcileProgressPolling\(/);
  assert.doesNotMatch(script, /setInterval\([^\n]*updateCompletionCountdown[^\n]*250\)/);
});

test("visible transfer window keeps sampling when Explorer owns focus", () => {
  assert.match(script, /await appWindow\.isVisible\(\)/);
  assert.doesNotMatch(script, /document\.hasFocus\(\)/);
  assert.match(script, /activeStatuses\.has\(currentTask\.status\)/);
});

test("push and polling select the same transfer from the latest task snapshot", () => {
  assert.match(tauri, /let latest = TaskRegistry::latest_from_snapshot\(&snapshot\);/);
  assert.match(taskRegistry, /pub fn latest\(&self\) -> Option<CopyTask> \{\s*let mut task = self\.read_latest_visible\(Clone::clone\)\?/);
  assert.match(taskRegistry, /Self::select_latest\(snapshot\.iter\(\)\)/);
  assert.match(taskRegistry, /Self::select_latest\(tasks\.iter\(\)\.filter/);
});

test("a progress window that first loads after a tiny task honors its close policy", () => {
  assert.match(script, /if \(task\.status !== "completed"\) return;[\s\S]*?if \(!completionConfigReady\) return;/);
  assert.match(script, /if \(completionPolicy === "immediate" && heldOpenTaskId !== task\.id\)/);
  assert.match(script, /completionPolicy === "keep_visible"/);
  assert.match(script, /scheduledCloseDeadline = Date\.now\(\) \+ completionDelaySeconds \* 1000/);
  assert.match(script, /void hideAfterCompletion\(task\.id\);/);
});

test("the progress surface uses the same explicit engine wording as task history", () => {
  assert.match(script, /FluentCopy 内置 Windows 文件操作（由 FluentCopy 管理）/);
});

test("liquid refraction is active only while the user is interacting", () => {
  assert.match(liquidGlass, /liquid-glass-engaged/);
  assert.match(liquidGlass, /setTimeout\(deactivateOptics/);
  assert.match(liquidGlass, /destroySurfaces\(\);/);
  assert.match(css, /:root\.liquid-glass-engaged \[data-lg-active\]/);
  assert.match(css, /:root \.titlebar/);
  const idlePulseRule = css.match(/^\.transfer-pulse span\s*\{[^}]*\}/m)?.[0] ?? "";
  assert.doesNotMatch(idlePulseRule, /animation:\s*pulse-bars/);
  assert.match(css, /\.is-starting \.transfer-pulse span\s*\{[^}]*animation:\s*pulse-bars/);
  const rootMaterial = css.match(/\.app-window::before, \.progress-window::before\s*\{[^}]*\}/)?.[0] ?? "";
  assert.doesNotMatch(rootMaterial, /backdrop-filter/);
});
