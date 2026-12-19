import test from "node:test";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

test("FastCopy process IO estimates are not advertised as exact byte progress", () => {
  const source = readFileSync(new URL("../src/progress.ts", import.meta.url), "utf8");
  assert.doesNotMatch(source, /精确进度|按实际写入持续更新进度/);
  assert.match(source, /进度和速度按进程 I\/O 估算/);
});

test("hidden state cannot be overridden by button flex or card grid styling", () => {
  const css = readFileSync(new URL("../src/styles/fluent.css", import.meta.url), "utf8");
  assert.match(css, /\[hidden\]\s*\{\s*display:\s*none\s*!important;/);
});

import {
  accentForeground,
  administratorRestartOverlay,
  captureOpenTaskIds,
  bridgePreferencePlan,
  conflictPolicyControlValue,
  feedbackDismissDelay,
  heldCompletionNotice,
  nextBusyReferenceCount,
  normalizeIntegerSetting,
  performanceProfileHasOverrides,
  openDisclosureAncestors,
  progressCurrentItemLabel,
  progressPercentViewModel,
  progressRefreshEvents,
  runtimeIdentityPresentation,
  runtimeControlReadback,
  SerializedSettingsQueue,
  safetyFallbackLabel,
  speedDeltaHost,
  taskCancelAvailability,
} from "../src/ui-state.ts";

test("task disclosure state survives a list rebuild by stable task id", () => {
  const openIds = captureOpenTaskIds([
    { open: true, dataset: { taskId: "41" } },
    { open: false, dataset: { taskId: "42" } },
    { open: true, dataset: { taskId: "not-a-number" } },
  ]);
  assert.deepEqual([...openIds], [41]);
});

test("settings search opens every collapsed disclosure ancestor", () => {
  const ancestors = [{ open: false }, { open: true }, { open: false }];
  assert.equal(openDisclosureAncestors(ancestors), 2);
  assert.deepEqual(ancestors.map((item) => item.open), [true, true, true]);
});

test("current item never falls back to a source preview that is not live progress", () => {
  assert.equal(progressCurrentItemLabel(true, null), "引擎未提供当前项目");
  assert.equal(progressCurrentItemLabel(true, "G:\\folder\\live.txt"), "G:\\folder\\live.txt");
  assert.equal(progressCurrentItemLabel(false, "G:\\folder\\live.txt"), "已在设置中隐藏");
});

test("speed delta can remain visible when the graph is disabled", () => {
  assert.equal(speedDeltaHost(false, true), "summary");
  assert.equal(speedDeltaHost(true, true), "chart");
  assert.equal(speedDeltaHost(false, false), "hidden");
});

test("progress percent view model is shared by preview and the live window", () => {
  assert.deepEqual(progressPercentViewModel({ status: "running", totalBytes: 0, reportedPercent: null, computedPercent: null }), {
    value: 0,
    label: "直传",
    indeterminate: true,
  });
  assert.deepEqual(progressPercentViewModel({ status: "completed", totalBytes: 0, reportedPercent: null, computedPercent: null }), {
    value: 100,
    label: "100%",
    indeterminate: false,
  });
  assert.equal(progressPercentViewModel({ status: "running", totalBytes: 100, reportedPercent: 125, computedPercent: 50 }).value, 100);
});

test("cancel availability rejects duplicate requests and stale task states", () => {
  assert.deepEqual(taskCancelAvailability("running", false), { allowed: true, label: "停止并回滚" });
  assert.deepEqual(taskCancelAvailability("running", true), { allowed: false, label: "正在停止…" });
  assert.deepEqual(taskCancelAvailability("running", false, true), { allowed: false, label: "历史操作不可中途取消" });
  assert.deepEqual(taskCancelAvailability("rolling_back", false), { allowed: false, label: "正在回滚…" });
  assert.deepEqual(taskCancelAvailability("completed", false), { allowed: false, label: "任务已完成" });
});

test("safety fallback is derived from explicit state, never presentation wording", () => {
  assert.equal(safetyFallbackLabel({ appEnabled: false, engineMode: "fastcopy", serviceReady: true, fastCopyAvailable: true, bridgeReady: true, bridgeError: null }), "接管已暂停");
  assert.equal(safetyFallbackLabel({ appEnabled: true, engineMode: "native", serviceReady: true, fastCopyAvailable: true, bridgeReady: true, bridgeError: null }), "用户选择 Windows");
  assert.equal(safetyFallbackLabel({ appEnabled: true, engineMode: "fastcopy", bridgePreferenceEnabled: false, serviceReady: true, fastCopyAvailable: true, bridgeReady: false, bridgeError: null }), "桥接偏好已关闭");
  assert.equal(safetyFallbackLabel({ appEnabled: true, engineMode: "fastcopy", serviceReady: false, fastCopyAvailable: true, bridgeReady: true, bridgeError: null }), "已安全回退 Windows");
  assert.equal(safetyFallbackLabel({ appEnabled: true, engineMode: "fastcopy", serviceReady: true, fastCopyAvailable: true, bridgeReady: true, bridgeError: null }), "故障保护已开启");
});

test("the safety panel distinguishes partial fallback from a confirmed native switch", () => {
  const running = {
    appEnabled: true,
    engineMode: "fastcopy" as const,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeError: "one Explorer has no ready event",
  };
  assert.equal(safetyFallbackLabel({ ...running, bridgeCoverage: { ready: 1, total: 2 } }), "部分实例回退 Windows");
  assert.equal(safetyFallbackLabel({ ...running, engineMode: "native", bridgeCoverage: { ready: 0, total: 0 }, bridgeStopConfirmed: false }), "正在确认交还 Windows");
  assert.equal(safetyFallbackLabel({ ...running, engineMode: "native", bridgeCoverage: { ready: 0, total: 0 }, bridgeStopConfirmed: true }), "用户选择 Windows");
});

test("saved feedback fades while saving and errors remain visible", () => {
  assert.equal(feedbackDismissDelay("saving"), null);
  assert.equal(feedbackDismissDelay("error"), null);
  assert.equal(feedbackDismissDelay("saved"), 1800);
});

test("a held completion notice stays visible and removes the obsolete keep action", () => {
  assert.deepEqual(heldCompletionNotice("传输完成，窗口将保持显示"), {
    hidden: false,
    held: true,
    message: "传输完成，窗口将保持显示",
    keepActionHidden: true,
  });
});

test("accent foreground chooses the higher-contrast neutral", () => {
  assert.equal(accentForeground("#ffffff"), "#111111");
  assert.equal(accentForeground("#000000"), "#ffffff");
  assert.equal(accentForeground("#0078d4"), "#ffffff");
  assert.equal(accentForeground("invalid"), "#ffffff");
});

test("progress window refreshes config for every backend settings event", () => {
  assert.deepEqual(progressRefreshEvents, [
    "config-changed",
    "progress-behavior-changed",
    "appearance-changed",
    "performance-profile-changed",
  ]);
});

test("runtime identity makes old executables and elevation limits explicit", () => {
  assert.deepEqual(runtimeIdentityPresentation({
    runningVersion: "0.4.0-beta.5",
    runningExecutable: "G:\\old\\FluentCopy.exe",
    processElevated: false,
    processElevationError: null,
  }), {
    version: "0.4.0-beta.5",
    executable: "G:\\old\\FluentCopy.exe",
    elevation: "普通权限",
    guidance: "受保护位置可能需要 Windows 授权。仅在确有需要时以管理员身份重启。",
    canRestartElevated: true,
  });

  assert.equal(runtimeIdentityPresentation({
    runningVersion: "0.4.0-beta.5",
    runningExecutable: "G:\\FluentCopy.exe",
    processElevated: true,
    processElevationError: null,
  }).elevation, "管理员权限");

  assert.equal(runtimeIdentityPresentation({
    runningVersion: null,
    runningExecutable: null,
    processElevated: null,
    processElevationError: "状态查询失败",
  }).guidance, "权限检测失败：状态查询失败");
});

test("administrator handoff status survives background runtime refreshes", () => {
  assert.deepEqual(administratorRestartOverlay("普通权限说明", "requesting"), {
    guidance: "正在请求 Windows 管理员授权；取消授权不会关闭当前应用。",
    buttonLabel: "正在请求授权…",
    busy: true,
  });
  assert.deepEqual(administratorRestartOverlay("普通权限说明", "handoff"), {
    guidance: "管理员实例已启动，正在安全交接；当前窗口会在交接完成后退出。",
    buttonLabel: "正在交接…",
    busy: true,
  });
  assert.equal(administratorRestartOverlay("普通权限说明", "idle").guidance, "普通权限说明");
});

test("legacy Windows-ask settings migrate to the FluentCopy in-app question", () => {
  assert.equal(conflictPolicyControlValue("ask_windows"), "ask_app");
  assert.equal(conflictPolicyControlValue("ask_app"), "ask_app");
  assert.equal(conflictPolicyControlValue("replace"), "replace");
});

test("nested setting mutations cannot release a control owned by a newer request", () => {
  assert.equal(nextBusyReferenceCount(0, true), 1);
  assert.equal(nextBusyReferenceCount(1, true), 2);
  assert.equal(nextBusyReferenceCount(2, false), 1);
  assert.equal(nextBusyReferenceCount(1, false), 0);
  assert.equal(nextBusyReferenceCount(0, false), 0);
});

test("numeric settings clamp invalid, fractional, and out-of-range input deterministically", () => {
  assert.equal(normalizeIntegerSetting("", 1, 300, 5), 5);
  assert.equal(normalizeIntegerSetting("12.9", 1, 300, 5), 12);
  assert.equal(normalizeIntegerSetting("-20", 0, 2000, 180), 0);
  assert.equal(normalizeIntegerSetting("999999", 0, 4096, 0), 4096);
  assert.equal(normalizeIntegerSetting("1e3", 0, 4096, 0), 1000);
});

test("shell bridge preference remains writable while the master switch is paused", () => {
  assert.deepEqual(bridgePreferencePlan(true, false, "fastcopy"), {
    expectedReady: false,
    preferenceOnly: true,
    message: "桥接偏好已保存；恢复总开关后会自动接入 Explorer",
  });
  assert.deepEqual(bridgePreferencePlan(true, true, "native"), {
    expectedReady: false,
    preferenceOnly: true,
    message: "桥接偏好已保存；切回 FluentCopy 后会自动接入 Explorer",
  });
  assert.equal(bridgePreferencePlan(true, true, "fastcopy").expectedReady, true);
});

test("typed runtime control fields refresh every related switch without parsing status text", () => {
  assert.deepEqual(runtimeControlReadback({
    appEnabled: true,
    autostartEnabled: false,
    startMinimized: true,
    explorerShellHookEnabled: false,
    copyInterceptionEnabled: true,
    moveInterceptionEnabled: false,
    pasteInterceptionEnabled: true,
  }), {
    "master-enabled": true,
    "autostart-enabled": false,
    "start-minimized": true,
    "shell-hook-enabled": false,
    "copy-enabled": true,
    "move-enabled": false,
    "paste-enabled": true,
  });

  assert.deepEqual(runtimeControlReadback({ appEnabled: false }), {
    "master-enabled": false,
  }, "older executables may omit newly added optional fields");
});

test("backend fail-open state takes precedence over apparently healthy component samples", () => {
  assert.equal(safetyFallbackLabel({
    appEnabled: true,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: true,
    bridgeError: null,
    failOpenToWindows: true,
  }), "已安全回退 Windows");
});

function expectedProfile(profile: "maximum_speed" | "speed_priority" | "balanced" | "responsiveness" | "integrity") {
  const base = {
    performance_profile: profile,
    conflict_policy: "auto",
    destination_preflight_enabled: true,
    shell_refresh_enabled: true,
    exact_progress_enabled: false,
    show_progress_window: true,
    progress_completion_policy: "keep_visible",
    progress_window_min_bytes: 1_048_576,
    progress_window_grace_ms: 180,
    progress_completion_delay_seconds: 5,
    show_speed_graph: true,
    show_eta: true,
    show_speed_delta: false,
    show_file_rate: true,
    show_current_item: true,
    remember_progress_details: false,
    cancel_confirmation: true,
    safe_undo_enabled: false,
    progress_graph_window_seconds: 60,
    fastcopy_options: {
      bufsize: 0,
      verify: false,
      disk_mode: "auto",
      speed_mode: "full",
      low_io: false,
      acl: false,
      stream: true,
      reparse: true,
    },
  };
  if (profile === "maximum_speed") return {
    ...base,
    shell_refresh_enabled: false,
    progress_completion_policy: "immediate",
    progress_window_min_bytes: 64 * 1_048_576,
    progress_window_grace_ms: 250,
    progress_completion_delay_seconds: 1,
    show_speed_graph: false,
    show_eta: false,
    show_file_rate: false,
    show_current_item: false,
    cancel_confirmation: false,
    safe_undo_enabled: false,
    progress_graph_window_seconds: 30,
    fastcopy_options: { ...base.fastcopy_options, stream: false },
  };
  if (profile === "speed_priority") return {
    ...base,
    shell_refresh_enabled: false,
    progress_completion_policy: "delayed",
    progress_window_min_bytes: 8 * 1_048_576,
    progress_completion_delay_seconds: 2,
    show_file_rate: false,
    show_current_item: false,
    progress_graph_window_seconds: 45,
  };
  if (profile === "responsiveness") return {
    ...base,
    progress_completion_policy: "delayed",
    progress_window_grace_ms: 100,
    show_speed_delta: true,
    progress_graph_window_seconds: 90,
    fastcopy_options: { ...base.fastcopy_options, bufsize: 64, speed_mode: "autoslow", low_io: true },
  };
  if (profile === "integrity") return {
    ...base,
    safe_undo_enabled: true,
    exact_progress_enabled: true,
    progress_window_min_bytes: 0,
    progress_window_grace_ms: 0,
    progress_completion_delay_seconds: 10,
    show_speed_delta: true,
    remember_progress_details: true,
    progress_graph_window_seconds: 120,
    fastcopy_options: { ...base.fastcopy_options, bufsize: 64, verify: true, speed_mode: "autoslow", low_io: true, acl: true },
  };
  return base;
}

test("all five backend performance presets read back without false override badges", () => {
  for (const profile of ["maximum_speed", "speed_priority", "balanced", "responsiveness", "integrity"] as const) {
    const config = expectedProfile(profile);
    assert.equal(performanceProfileHasOverrides(config), false, `${profile} should match its complete preset`);
    assert.equal(performanceProfileHasOverrides({ ...config, progress_graph_window_seconds: config.progress_graph_window_seconds + 1 }), true);
  }
});

test("serialized setting saves commit snapshots in user action order", async () => {
  const queue = new SerializedSettingsQueue();
  const calls: string[] = [];
  let releaseFirst!: () => void;
  const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
  const first = queue.enqueue(async () => {
    calls.push("first:start");
    await firstGate;
    calls.push("first:end");
  });
  const second = queue.enqueue(async () => { calls.push("second"); });
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.deepEqual(calls, ["first:start"]);
  releaseFirst();
  await Promise.all([first, second, queue.wait()]);
  assert.deepEqual(calls, ["first:start", "first:end", "second"]);
});

test("a rejected setting save does not poison later queued changes", async () => {
  const queue = new SerializedSettingsQueue();
  const calls: string[] = [];
  const failed = queue.enqueue(async () => {
    calls.push("failed");
    throw new Error("expected");
  });
  const recovered = queue.enqueue(async () => { calls.push("recovered"); });
  await assert.rejects(failed, /expected/);
  await recovered;
  await queue.wait();
  assert.deepEqual(calls, ["failed", "recovered"]);
});

test("an optional FastCopy absence does not cause an Explorer fallback", () => {
  assert.equal(safetyFallbackLabel({ appEnabled: true, engineMode: "fastcopy", serviceReady: true, fastCopyAvailable: false, bridgeReady: true, bridgeError: null }), "故障保护已开启");
});
