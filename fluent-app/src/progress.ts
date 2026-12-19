import { estimatedPayload, hasFileCount } from "./file-profile";
import { invoke } from "@tauri-apps/api/core";
import { emitTo, listen } from "@tauri-apps/api/event";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { createDiskStatisticsRefresh, type DiskUsage } from "./disk-statistics";

import {
  TransferHistory, completedItemCountLabel, executionPresentation, skippedTransferResult, transferHeading,
  type ExecutionInfo, type TransferMetrics, type TransferSample, type TransferSourceKind,
} from "./progress-model";
import { confirmTransferStop, dismissAppConfirm } from "./app-dialog";
import { installJellyInteractions } from "./jelly-interaction";
import { installLiquidGlass } from "./liquid-glass";
import { resolveGlassMaterialSettings, resolveTransferAppearance, type GlassMaterialMode } from "./glass-material";
import {
  accentForeground,
  heldCompletionNotice,
  progressCurrentItemLabel,
  progressRefreshEvents,
  replacementStatus,
  speedDeltaHost,
  taskCancelAvailability,
} from "./ui-state";

installLiquidGlass();
const jellyInteractions = installJellyInteractions({
  selectors: [
    "button",
    "#btn-cancel",
    "#btn-confirm",
    "#keep-progress-visible",
    "#btn-open-target",
    "#open-panel",
    ".progress-details > summary",
    ".titlebar-btn",
  ],
});

type TaskStatus = "preparing" | "running" | "verifying" | "rolling_back" | "completed" | "failed" | "cancelled";
type HistoryDirection = "undo" | "restore";

interface CopyTask {
  id: number; command: "copy" | "move"; title: string; destination: string;
  source_count: number; source_preview: string[]; file_count: number; total_bytes: number;
  source_kind?: TransferSourceKind | null;
  total_bytes_known?: boolean; completed_target_stats?: boolean; same_volume_move?: boolean;
  file_profile?: { target?: boolean; coverage: string } | null;
  verified_totals?: boolean; completion_bytes_explicit?: boolean;
  skipped_count?: number;
  transferred_bytes: number; speed_bytes_per_second: number; progress_percent: number | null;
  current_item: string | null;
  execution?: ExecutionInfo | null;
  timing?: { execution_ms: number } | null;
  replacement_risk?: boolean;
  engine: "fast_copy" | "windows_semantic"; process_id: number | null; status: TaskStatus;
  journal_record_id: number | null; history_action?: boolean; can_undo: boolean; history_direction: HistoryDirection | null; undo_reason: string | null;
  started_at_ms: number; finished_at_ms: number | null; status_detail: string | null; error: string | null;
}

type ProgressCompletionPolicy = "immediate" | "delayed" | "keep_visible";
interface AppConfig {
  theme_mode: "system" | "light" | "dark"; accent_color: string;
  glass_material: GlassMaterialMode; glass_frost_percent: number;
  glass_opacity_percent: number;
  transfer_appearance?: { material: GlassMaterialMode; frost_percent: number; opacity_percent: number };
  jelly_stretch_percent: number;
  liquid_glass_experimental: boolean;
  jelly_interactions_enabled: boolean; jelly_elasticity_percent: number;
  progress_completion_policy: ProgressCompletionPolicy; progress_completion_delay_seconds: number;
  show_speed_graph: boolean; show_eta: boolean; show_speed_delta: boolean; show_file_rate: boolean;
  show_current_item: boolean; remember_progress_details: boolean; cancel_confirmation: boolean;
  safe_undo_enabled: boolean; progress_graph_window_seconds: number;
}
const appWindow = getCurrentWindow();
const byId = <T extends HTMLElement>(id: string): T => document.getElementById(id) as T;
const progressDetails = byId<HTMLDetailsElement>("progress-details");
const statusLabels: Record<TaskStatus, string> = {
  preparing: "正在准备", running: "正在传输", verifying: "正在核验", rolling_back: "正在安全回滚",
  completed: "传输完成", failed: "传输失败", cancelled: "已取消并完成回滚",
};
const engineLabels: Record<NonNullable<ExecutionInfo["engine"]>, string> = {
  fast_copy: "FastCopy 高速数据引擎（普通复制）",
  windows_semantic: "FluentCopy 内置 Windows 文件操作（由 FluentCopy 管理）",
  same_volume_move: "同一磁盘卷内直接移动",
  skipped: "无需写入文件",
};
const taskEngine = byId("task-engine");
taskEngine.setAttribute("role", "status");
const engineReasonRow = document.createElement("div");
engineReasonRow.className = "detail-path";
const engineReasonLabel = document.createElement("span");
const engineReason = document.createElement("code");
engineReasonRow.append(engineReasonLabel, engineReason);
engineReasonRow.hidden = true;
byId("stage-detail").parentElement?.before(engineReasonRow);
const activeStatuses = new Set<TaskStatus>(["preparing", "running", "verifying", "rolling_back"]);
const minSpeedSampleIntervalMs = 900;

let currentTask: CopyTask | null = null;
let currentTaskId: number | null = null;
let configRequestRevision = 0;
let completionPolicy: ProgressCompletionPolicy = "keep_visible";
let completionConfigReady = false;
let completionDelaySeconds = 5;
let scheduledCloseTaskId: number | null = null;
let scheduledCloseDeadline = 0;
let completionCloseTimer: number | null = null;
let heldOpenTaskId: number | null = null;
let handledCompletionTaskId: number | null = null;
let showSpeedGraph = true;
let showEta = true;
let showSpeedDelta = false;
let showFileRate = true;
let showCurrentItem = false;
let rememberProgressDetails = false;
let cancelConfirmation = true;
let safeUndoEnabled = true;
let graphWindowSeconds = 60;
let history = new TransferHistory(graphWindowSeconds);
let lastSpeedSample: TransferSample | null = null;
let speedMetrics: TransferMetrics | null = null;
let sampledProcessId: number | null = null;
let speedWasFresh = false;
const pendingCancelRequestIds = new Set<number>();
let progressPollTimer: number | null = null;
let progressClockTimer: number | null = null;
let progressPollGeneration = 0;
let progressNativeVisible = false;
let lastDiskRefreshMs = 0;
let progressDisposed = false;
let visibilityProbeUntil = 0;
let refreshInFlight: Promise<void> | null = null;
let refreshQueued = false;
let refreshSamples = false;
const stopListening: Array<() => void> = [];

const taskStatusAnnouncement = byId("task-status");
taskStatusAnnouncement.closest(".progress-heading")?.removeAttribute("aria-live");
taskStatusAnnouncement.setAttribute("role", "status");

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.max(0, Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1));
  const value = bytes / 1024 ** index;
  return `${value >= 100 || index === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[index]}`;
}

function formatDuration(seconds: number | null): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return "未估算";
  if (seconds < 1) return "不足 1 秒";
  const rounded = Math.ceil(seconds);
  const hours = Math.floor(rounded / 3600);
  const minutes = Math.floor((rounded % 3600) / 60);
  const remainder = rounded % 60;
  if (hours > 0) return `${hours} 小时 ${minutes} 分`;
  if (minutes > 0) return `${minutes} 分 ${remainder} 秒`;
  return `${remainder} 秒`;
}

function formatElapsed(started: number, finished: number | null): string {
  const seconds = Math.max(0, Math.floor(((finished ?? Date.now()) - started) / 1000));
  const hours = Math.floor(seconds / 3600); const minutes = Math.floor((seconds % 3600) / 60); const remainder = seconds % 60;
  return hours > 0
    ? `${String(hours).padStart(2, "0")}:${String(minutes).padStart(2, "0")}:${String(remainder).padStart(2, "0")}`
    : `${String(minutes).padStart(2, "0")}:${String(remainder).padStart(2, "0")}`;
}

function applyTheme(config: AppConfig): void {
  const dark = config.theme_mode === "dark" || (config.theme_mode === "system" && matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.dataset.theme = dark ? "dark" : "light";
  document.documentElement.style.setProperty("--accent", config.accent_color);
  document.documentElement.style.setProperty("--accent-foreground", accentForeground(config.accent_color));
  const appearance = resolveTransferAppearance(config.transfer_appearance, {
    material: config.glass_material,
    frost_percent: config.glass_frost_percent,
    opacity_percent: config.glass_opacity_percent ?? 100,
  });
  const settings = resolveGlassMaterialSettings(appearance.material, appearance.frost_percent, appearance.opacity_percent);
  document.documentElement.dataset.glassMaterial = settings.material;
  document.documentElement.dataset.liquidGlassExperimental = config.liquid_glass_experimental ? "enabled" : "disabled";
  document.documentElement.style.setProperty("--glass-frost-mix", `${settings.frostPercent}%`);
  document.documentElement.style.setProperty("--glass-user-blur", `${settings.blurPx.toFixed(1)}px`);
  document.documentElement.style.setProperty("--glass-material-opacity", `${settings.surfaceOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--glass-reading-opacity", `${settings.readingOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--glass-saturation", settings.saturation.toFixed(2));
  jellyInteractions.configure(config.jelly_interactions_enabled, config.jelly_elasticity_percent, config.jelly_stretch_percent);
  window.dispatchEvent(new Event("liquidglass:refresh"));
}

async function refreshConfig(): Promise<void> {
  if (progressDisposed) return;
  const revision = ++configRequestRevision;
  try {
    const config = await invoke<AppConfig>("get_config");
    if (progressDisposed || revision !== configRequestRevision) return;
    applyTheme(config);
    const delay = Math.min(300, Math.max(1, config.progress_completion_delay_seconds || 5));
    if (completionConfigReady && currentTask?.status === "completed"
      && (completionPolicy !== config.progress_completion_policy
        || (completionPolicy === "delayed" && completionDelaySeconds !== delay))) {
      cancelScheduledClose();
      handledCompletionTaskId = null;
    }
    completionPolicy = config.progress_completion_policy;
    completionConfigReady = true;
    completionDelaySeconds = delay;
    showSpeedGraph = config.show_speed_graph; showEta = config.show_eta; showSpeedDelta = config.show_speed_delta;
    showFileRate = config.show_file_rate; showCurrentItem = config.show_current_item;
    rememberProgressDetails = config.remember_progress_details; cancelConfirmation = config.cancel_confirmation;
    safeUndoEnabled = config.safe_undo_enabled;
    const nextWindow = Math.min(300, Math.max(10, config.progress_graph_window_seconds || 60));
    if (nextWindow !== graphWindowSeconds) {
      graphWindowSeconds = nextWindow;
      history = new TransferHistory(graphWindowSeconds);
      lastSpeedSample = null;
      speedMetrics = null;
    }
    const speedChart = byId<HTMLElement>("speed-chart");
    const speedDelta = byId<HTMLElement>("speed-delta");
    const deltaHost = speedDeltaHost(showSpeedGraph, showSpeedDelta);
    const destination = deltaHost === "chart"
      ? speedChart.querySelector<HTMLElement>(".speed-chart-head")
      : byId<HTMLElement>("transfer-speed").parentElement;
    if (deltaHost !== "hidden" && destination) destination.appendChild(speedDelta);
    speedChart.hidden = !showSpeedGraph;
    byId<HTMLElement>("eta").parentElement!.hidden = !showEta;
    speedDelta.hidden = deltaHost === "hidden";
    byId<HTMLElement>("file-rate").parentElement!.hidden = !showFileRate;
    byId<HTMLElement>("speed-window-label").textContent = `最近 ${graphWindowSeconds} 秒`;
    speedChart.querySelector("svg")?.setAttribute("aria-label", `最近 ${graphWindowSeconds} 秒传输速度`);
    render(currentTask);
  } catch (error) {
    if (progressDisposed || revision !== configRequestRevision) return;
    completionConfigReady = true;
    render(currentTask);
    showProgressError(`读取浮窗设置失败：${String(error)}`);
  }
}

function showProgressError(message: string, source: "action" | "refresh" | "task" | "stop" = "action"): void {
  if (progressDisposed) return;
  const target = byId<HTMLElement>("task-error");
  if (source === "refresh" && target.dataset.errorSource && target.dataset.errorSource !== "refresh") return;
  if (!target.hidden && target.dataset.errorSource === source && target.textContent === message) return;
  target.dataset.errorSource = source;
  target.hidden = false;
  target.textContent = message;
}

function clearProgressError(source?: "refresh" | "task" | "stop"): void {
  const target = byId<HTMLElement>("task-error");
  if (source && target.dataset.errorSource !== source) return;
  delete target.dataset.errorSource;
  target.hidden = true;
  target.textContent = "";
}
function hideCompletionNotice(): void {
  const notice = byId<HTMLElement>("completion-countdown"); notice.hidden = true; notice.classList.remove("is-held");
  const keep = byId<HTMLButtonElement>("keep-progress-visible"); keep.hidden = false; keep.disabled = false; keep.textContent = "保持显示";
}
function cancelScheduledClose(hideNotice = true): void {
  if (completionCloseTimer != null) window.clearTimeout(completionCloseTimer);
  completionCloseTimer = null;
  scheduledCloseTaskId = null;
  scheduledCloseDeadline = 0;
  if (hideNotice) hideCompletionNotice();
}
function showHeldNotice(message = "已取消本次自动关闭，浮窗将保持显示"): void {
  const presentation = heldCompletionNotice(message);
  const notice = byId<HTMLElement>("completion-countdown");
  notice.hidden = presentation.hidden;
  notice.classList.toggle("is-held", presentation.held);
  notice.setAttribute("aria-live", "polite");
  const text = byId<HTMLElement>("completion-countdown-text");
  if (text.textContent !== presentation.message) text.textContent = presentation.message;
  const keep = byId<HTMLButtonElement>("keep-progress-visible");
  keep.hidden = presentation.keepActionHidden;
  keep.disabled = presentation.keepActionHidden;
}
async function hideAfterCompletion(taskId: number): Promise<void> {
  if (progressDisposed || currentTask?.id !== taskId || currentTask.status !== "completed"
    || heldOpenTaskId === taskId || skippedTransferResult(currentTask)) return;
  handledCompletionTaskId = taskId; cancelScheduledClose();
  try {
    const hidden = await invoke<boolean>("hide_completed_progress", { taskId });
    if (progressDisposed || currentTask?.id !== taskId) return;
    heldOpenTaskId = taskId;
    if (hidden) {
      progressNativeVisible = false;
    } else {
      await refresh();
      if (currentTask?.id === taskId) render(currentTask);
    }
  } catch (error) {
    if (currentTask?.id !== taskId || currentTask.status !== "completed") return;
    heldOpenTaskId = taskId;
    render(currentTask);
    showProgressError(`自动隐藏浮窗失败：${String(error)}`);
  }
}
function updateCompletionCountdown(): void {
  if (scheduledCloseTaskId == null || scheduledCloseDeadline <= 0) return;
  if (currentTask?.id !== scheduledCloseTaskId || currentTask.status !== "completed") { cancelScheduledClose(); return; }
  const remaining = Math.max(0, scheduledCloseDeadline - Date.now());
  if (remaining <= 0) return;
  const notice = byId<HTMLElement>("completion-countdown"); notice.hidden = false; notice.classList.remove("is-held");
  notice.setAttribute("aria-live", "off");
  const text = byId<HTMLElement>("completion-countdown-text");
  const label = `传输完成，将在 ${Math.ceil(remaining / 1000)} 秒后关闭`;
  if (text.textContent !== label) text.textContent = label;
  const keep = byId<HTMLButtonElement>("keep-progress-visible"); keep.hidden = false; keep.disabled = false; keep.textContent = "保持显示";
}
function reconcileCompletionBehavior(task: CopyTask | null): void {
  if (!task) { cancelScheduledClose(); return; }
  if (activeStatuses.has(task.status)) {
    if (handledCompletionTaskId !== task.id) handledCompletionTaskId = null;
    if (scheduledCloseTaskId !== task.id) cancelScheduledClose(); if (heldOpenTaskId !== task.id) heldOpenTaskId = null; return;
  }
  if (task.status === "failed" || task.status === "cancelled") {
    handledCompletionTaskId = task.id; heldOpenTaskId = task.id; cancelScheduledClose(false);
    const risk = replacementStatus(task);
    if (risk) {
      showHeldNotice(task.error ? "请核对源和目标后再关闭" : risk.detail);
    } else {
      showHeldNotice(task.status === "failed"
        ? task.journal_record_id != null ? `请到任务记录核对 #${task.journal_record_id} 的路径和原因` : "任务未完成，请核对源和目标"
        : "此次传输已取消并完成安全回滚");
    }
    return;
  }
  if (task.status !== "completed") return;
  const result = skippedTransferResult(task);
  if (result) {
    heldOpenTaskId = task.id; handledCompletionTaskId = task.id; cancelScheduledClose(false);
    showHeldNotice(`${result.detail}。点击“完成”关闭`);
    return;
  }
  if (!completionConfigReady) return;
  if (heldOpenTaskId === task.id) { showHeldNotice("传输完成，点击“完成”关闭"); return; }
  if (!progressNativeVisible) return;
  if (completionPolicy === "immediate" && heldOpenTaskId !== task.id) {
    if (handledCompletionTaskId !== task.id) void hideAfterCompletion(task.id);
    return;
  }
  if (handledCompletionTaskId === task.id) return;
  if (completionPolicy === "keep_visible") {
    handledCompletionTaskId = task.id; cancelScheduledClose(false);
    showHeldNotice("传输完成，点击“完成”关闭");
  } else if (scheduledCloseTaskId !== task.id) {
    const taskId = task.id;
    scheduledCloseTaskId = taskId;
    scheduledCloseDeadline = Date.now() + completionDelaySeconds * 1000;
    completionCloseTimer = window.setTimeout(() => {
      if (scheduledCloseTaskId === taskId) void hideAfterCompletion(taskId);
    }, completionDelaySeconds * 1000);
    updateCompletionCountdown();
  }
}

function renderChart(): void {
  const samples = history.samples();
  const speeds = samples.map((sample, index) => {
    if (index === 0) return 0; const previous = samples[index - 1]; const elapsed = sample.timestampMs - previous.timestampMs;
    return elapsed > 0 ? Math.max(0, ((sample.transferredBytes - previous.transferredBytes) / elapsed) * 1000) : 0;
  });
  const sampledPeak = history.peakBytesPerSecond();
  const peak = sampledPeak ?? 0;
  byId<HTMLElement>("speed-peak").textContent = sampledPeak === null ? "峰值未采样" : `采样峰值 ${formatBytes(peak)}/s`;
  const line = byId<SVGPathElement>("speed-chart-line"); const area = byId<SVGPathElement>("speed-chart-area");
  if (samples.length < 2 || peak <= 0) { line.setAttribute("d", "M0 118H600"); area.setAttribute("d", "M0 118H600V118Z"); return; }
  const newest = samples[samples.length - 1].timestampMs; const windowMs = graphWindowSeconds * 1000;
  const points = samples.map((sample, index) => {
    const x = Math.max(0, 600 - ((newest - sample.timestampMs) / windowMs) * 600); const y = 112 - (speeds[index] / peak) * 100;
    return [x, Math.min(112, Math.max(12, y))] as const;
  });
  const path = points.map(([x, y], index) => `${index === 0 ? "M" : "L"}${x.toFixed(1)} ${y.toFixed(1)}`).join(" ");
  const firstX = points[0][0].toFixed(1); const lastX = points[points.length - 1][0].toFixed(1);
  line.setAttribute("d", path); area.setAttribute("d", `M${firstX} 118 ${path.replace(/^M/, "L")} L${lastX} 118Z`);
}

function usesFastCopyProcess(task: CopyTask): boolean {
  return task.process_id != null && (task.execution === undefined
    ? task.engine === "fast_copy" : task.execution?.engine === "fast_copy");
}

function updateMetrics(task: CopyTask, collectSample: boolean): void {
  const terminal = !activeStatuses.has(task.status);
  const sampling = task.status === "running" && usesFastCopyProcess(task);
  if (sampling && task.process_id !== sampledProcessId) {
    history.reset();
    lastSpeedSample = null;
    speedMetrics = null;
    sampledProcessId = task.process_id;
  }
  const now = performance.now();
  // Polls and task events share the sampling interval. Frequent file changes
  // can supersede in-flight polls and would otherwise leave gaps in the graph.
  const sampleDue = lastSpeedSample === null || now - lastSpeedSample.timestampMs >= minSpeedSampleIntervalMs;
  // Freeze at the last running I/O observation. Completion bytes are payload
  // statistics, and queue, verification and UI redraws aren't copy samples.
  const sample = terminal ? lastSpeedSample : collectSample && sampling && sampleDue ? {
    timestampMs: now,
    transferredBytes: task.transferred_bytes,
    totalBytes: task.total_bytes,
    // TaskRegistry knows the source total, but FastCopy's background process does
    // not expose a reliable per-item completion counter. Do not reinterpret the
    // total as a live counter and manufacture a plausible-looking file rate.
    completedFiles: null,
  } : null;
  if (sample !== null) {
    speedMetrics = terminal ? history.finish(sample) : history.push(sample);
    lastSpeedSample = sample;
  }
  // The backend process-I/O average includes metadata/log writes. A stale
  // counter must not be presented as the current payload throughput.
  const fresh = sampling && history.hasFreshTransferSample(2_000, now);
  speedWasFresh = fresh;
  const speed = task.status === "completed" ? task.speed_bytes_per_second : fresh ? speedMetrics?.smoothedBytesPerSecond ?? 0 : 0;
  const speedLabel = byId<HTMLElement>("speed-label");
  speedLabel.textContent = task.status === "completed" ? "平均传输速度" : sampling ? "实时速度（I/O 估算）" : "传输速度";
  speedLabel.title = task.status === "completed"
    ? task.timing ? "按执行阶段耗时计算" : "按任务总耗时计算，包含准备、排队和核验" : "";
  const sameVolume = task.execution?.engine === "same_volume_move" || (task.execution === undefined && task.same_volume_move);
  const skipped = task.execution?.engine === "skipped";
  const speedText = skipped ? "无需写入" : sameVolume ? "同盘移动，无需复制"
    : speed > 0 ? `${estimatedPayload(task) ? "约 " : ""}${formatBytes(speed)}/s`
    : task.status === "preparing" ? "等待开始" : "未采样";
  if (sameVolume || skipped) {
    speedLabel.textContent = skipped ? "处理方式" : "移动方式";
    speedLabel.title = "";
  }
  const summarySpeed = byId<HTMLElement>("transfer-speed");
  summarySpeed.textContent = speedText;
  summarySpeed.title = sampling ? "由 FastCopy 进程 I/O 估算" : speedLabel.title;
  byId<HTMLElement>("speed-current").textContent = speedText;
  byId<HTMLElement>("eta").textContent = task.status === "completed" ? "已完成"
    : task.status === "running" ? formatDuration(fresh ? speedMetrics?.etaSeconds ?? null : null) : "—";
  const rate = byId<HTMLElement>("file-rate");
  const rateLabel = rate.previousElementSibling;
  if (rateLabel) rateLabel.textContent = terminal ? "处理结果" : "文件处理率";
  rate.textContent = task.status === "completed"
    ? skippedTransferResult(task)?.detail ?? (task.history_action && skipped ? "仅核验，未移动"
      : completedItemCountLabel(hasFileCount(task) ? task.file_count : 0, task.source_count, hasFileCount(task)))
    : terminal ? "完成数量未确认" : "引擎未提供实时逐项计数";
  const delta = fresh ? speedMetrics?.speedDeltaPercent ?? null : null;
  const deltaElement = byId<HTMLElement>("speed-delta");
  deltaElement.textContent = delta == null ? "较上一秒 —" : `较上一秒 ${delta > 0 ? "+" : ""}${delta.toFixed(1)}%`;
  deltaElement.classList.toggle("is-up", delta != null && delta > 0); deltaElement.classList.toggle("is-down", delta != null && delta < 0);
  renderChart();
}

function stagePresentation(task: CopyTask, result: ReturnType<typeof skippedTransferResult>): { mode: string; detail: string; safety: string } {
  const risk = replacementStatus(task);
  if (risk) {
    return {
      mode: risk.label,
      detail: risk.detail,
      safety: task.status === "rolling_back" ? "请勿关闭" : "请核对文件",
    };
  }
  const exact = task.total_bytes_known || task.total_bytes > 0;
  switch (task.status) {
    case "preparing": return { mode: "已接管，正在准备", detail: task.status_detail ?? "正在启动传输引擎", safety: "已安全接管" };
    case "running": {
      const sampling = usesFastCopyProcess(task);
      return {
        mode: task.history_action ? "正在处理历史操作" : exact || !sampling ? "正在处理" : "无预扫描直传",
        detail: task.status_detail ?? (sampling ? "进度和速度按进程 I/O 估算，完成后以核验结果为准" : "等待进度更新"),
        safety: sampling ? "传输中估算" : "事务处理中",
      };
    }
    case "verifying": return { mode: "正在核验结果", detail: task.status_detail ?? "传输结束，正在确认目标内容", safety: "完成前核验" };
    case "rolling_back": return { mode: "正在安全回滚", detail: task.status_detail ?? "停止新写入并还原此次操作", safety: "请勿关闭" };
    case "completed": return {
      mode: result ? "任务已处理" : task.history_action ? "历史操作已完成" : task.verified_totals ? "传输与核验已完成" : "传输已完成",
      detail: result?.detail ?? task.status_detail ?? "请查看本次任务的目标和撤销状态",
      safety: result ? "有项目未写入" : "结果已确认",
    };
    case "failed": return { mode: task.history_action ? "历史操作未完成" : "传输未完成", detail: "请核对实际文件，确认前不要覆盖或删除", safety: "需要检查" };
    case "cancelled": return { mode: "传输已取消", detail: task.status_detail ?? "已停止任务并完成安全回滚", safety: "已回滚" };
  }
}

function render(task: CopyTask | null, collectSample = false): void {
  if (progressDisposed) return;
  const isNewTask = task !== null && task.id !== currentTaskId;
  if (isNewTask || !task || currentTask?.replacement_risk !== task.replacement_risk
    || !taskCancelAvailability(task.status, false, task.history_action).allowed) {
    dismissAppConfirm();
  }
  if (isNewTask) {
    cancelScheduledClose();
    currentTaskId = task.id;
    history.reset();
    lastSpeedSample = null;
    speedMetrics = null;
    sampledProcessId = null;
    speedWasFresh = false;
    clearProgressError();
    if (!rememberProgressDetails) progressDetails.open = false;
  }
  currentTask = task; document.body.dataset.status = task?.status ?? "idle";
  const status = byId<HTMLElement>("task-status");
  const result = task?.status === "completed" ? skippedTransferResult(task) : null;
  const statusText = result?.title ?? (task ? replacementStatus(task)?.label ?? statusLabels[task.status] : "等待任务");
  document.body.dataset.result = result ? "skipped" : "";
  if (status.textContent !== statusText) status.textContent = statusText;
  const heading = task ? transferHeading(task, showCurrentItem) : null;
  const title = byId<HTMLElement>("task-title");
  title.title = heading?.title ?? "";
  const titleText = heading?.title ?? "等待文件操作";
  if (title.textContent !== titleText) title.textContent = titleText;
  const operationIcon = byId<HTMLElement>("operation-icon");
  const icon = heading?.kind ?? "multi";
  if (operationIcon.dataset.kind !== icon) {
    operationIcon.dataset.kind = icon;
    operationIcon.querySelector("svg > use")?.setAttribute("href", `#operation-kind-${icon}`);
  }
  const item = heading?.item;
  const itemRow = byId<HTMLElement>("progress-item");
  itemRow.hidden = !item;
  const itemLabel = byId<HTMLElement>("progress-item-label");
  const itemName = byId<HTMLElement>("progress-item-name");
  if (itemLabel.textContent !== (item?.label ?? "")) itemLabel.textContent = item?.label ?? "";
  if (itemName.textContent !== (item?.name ?? "")) itemName.textContent = item?.name ?? "";
  itemName.title = item?.name ?? "";
  if (!task) {
    currentTaskId = null;
    clearProgressError("task");
    clearProgressError("stop");
    reconcileCompletionBehavior(null);
    byId<HTMLElement>("progress-percent").textContent = "—"; byId<HTMLElement>("total-size").textContent = "—";
    byId<HTMLElement>("transfer-speed").textContent = "等待任务"; byId<HTMLElement>("eta").textContent = "—";
    byId<HTMLElement>("elapsed").textContent = "00:00"; byId<HTMLElement>("transfer-mode").textContent = "等待接管";
    byId<HTMLElement>("stage-detail").textContent = "窗口已预热，任务到达后立即显示"; byId<HTMLElement>("transfer-safety").textContent = "安全待命";
    byId<HTMLElement>("speed-current").textContent = "0 B/s";
    const speedDelta = byId<HTMLElement>("speed-delta"); speedDelta.textContent = "较上一秒 —"; speedDelta.classList.remove("is-up", "is-down");
    byId<HTMLElement>("speed-peak").textContent = "峰值 0 B/s"; byId<HTMLElement>("file-rate").textContent = "等待任务";
    if (taskEngine.textContent !== "等待任务") taskEngine.textContent = "等待任务";
    taskEngine.title = "";
    taskEngine.classList.remove("execution-fallback");
    engineReasonRow.hidden = true;
    engineReason.textContent = "";
    byId<HTMLElement>("file-count").textContent = "0";
    byId<HTMLElement>("task-source").textContent = "—"; byId<HTMLElement>("task-target").textContent = "—";
    byId<HTMLElement>("undo-state").textContent = "等待任务完成";
    const meter = byId<HTMLElement>("progress-meter"); meter.classList.remove("is-indeterminate"); meter.removeAttribute("aria-valuenow"); meter.setAttribute("aria-valuetext", "等待任务");
    byId<HTMLElement>("progress-meter-fill").style.width = "0%";
    byId<SVGPathElement>("speed-chart-line").setAttribute("d", "M0 118H600");
    byId<SVGPathElement>("speed-chart-area").setAttribute("d", "M0 118H600V118Z");
    const cancel = byId<HTMLButtonElement>("btn-cancel"); cancel.hidden = true; cancel.disabled = true; cancel.setAttribute("aria-disabled", "true"); cancel.removeAttribute("aria-busy"); cancel.textContent = "停止并回滚";
    const openTarget = byId<HTMLButtonElement>("btn-open-target"); openTarget.disabled = true;
    openTarget.textContent = "打开目标位置";
    const targetLabel = byId("task-target").previousElementSibling;
    const rateLabel = byId("file-rate").previousElementSibling;
    if (targetLabel) targetLabel.textContent = "目标目录";
    if (rateLabel) rateLabel.textContent = "文件处理率";
    byId<HTMLButtonElement>("btn-confirm").hidden = true;
    byId("progress-actions").hidden = true;
    return;
  }
  updateMetrics(task, collectSample);
  const hasExactTotal = task.total_bytes_known || task.total_bytes > 0;
  // Windows semantic copy reports work units even when total bytes are unknown.
  const reportedPercent = task.progress_percent;
  const progress = task.status === "completed" ? 100
    : task.status !== "failed" && task.status !== "cancelled" && task.status !== "rolling_back"
      && reportedPercent !== null && Number.isFinite(reportedPercent) ? Math.min(99, Math.max(0, reportedPercent)) : null;
  const progressLabel = progress === null ? "—" : `${Math.round(progress)}%`;
  const indeterminate = progress === null && activeStatuses.has(task.status);
  const stage = stagePresentation(task, result);
  byId<HTMLElement>("transfer-mode").textContent = stage.mode; byId<HTMLElement>("stage-detail").textContent = stage.detail;
  byId<HTMLElement>("transfer-safety").textContent = stage.safety;
  byId<HTMLElement>("progress-percent").textContent = progressLabel;
  const totalSize = byId<HTMLElement>("total-size");
  const totalLabel = hasExactTotal ? formatBytes(task.total_bytes) : "未统计";
  totalSize.textContent = task.transferred_bytes > 0 && (progress !== null || task.status === "running")
    ? `${estimatedPayload(task) ? "约 " : ""}${formatBytes(task.transferred_bytes)} / ${totalLabel}` : totalLabel;
  totalSize.title = task.transferred_bytes > 0 && usesFastCopyProcess(task) && activeStatuses.has(task.status)
    ? "左侧为进程 I/O 估算，右侧为源文件大小" : "";
  byId<HTMLElement>("elapsed").textContent = formatElapsed(task.started_at_ms, task.finished_at_ms);
  const execution = executionPresentation(task.execution, task.status);
  if (taskEngine.textContent !== execution.label) taskEngine.textContent = execution.label;
  taskEngine.title = task.execution?.engine ? engineLabels[task.execution.engine] : "";
  taskEngine.classList.toggle("execution-fallback", execution.fallback);
  engineReasonRow.hidden = !execution.reason || execution.reason === stage.detail;
  engineReasonLabel.textContent = execution.fallback ? "回退原因" : "执行说明";
  if (engineReason.textContent !== execution.reason) engineReason.textContent = execution.reason;
  const counted = hasFileCount(task);
  byId<HTMLElement>("file-count").textContent = counted ? `${task.file_count} 个文件` : `${task.source_count} 个源项目`;
  byId<HTMLElement>("task-source").textContent = item
    ? `${item.label}：${item.path}`
    : showCurrentItem && task.source_preview[0]
      ? `${task.source_count > 1 ? "来源之一" : "任务来源"}：${task.source_preview[0]}`
      : progressCurrentItemLabel(showCurrentItem, null);
  const target = byId<HTMLElement>("task-target");
  if (target.previousElementSibling) target.previousElementSibling.textContent = task.history_action ? "首项关联目录" : "目标目录";
  target.textContent = task.destination || "未记录";
  byId<HTMLElement>("undo-state").textContent = task.replacement_risk ? "无法还原原有目标"
    : task.status === "failed" ? "请核对任务记录"
    : task.status === "cancelled" ? "已取消" : !safeUndoEnabled
    ? "安全撤销已在设置中关闭"
    : task.status !== "completed" ? "等待任务结束"
    : task.can_undo
      ? task.history_direction === "restore" ? "可预览恢复传输" : "可预览撤销"
      : (task.undo_reason ?? "当前不可用");
  const meter = byId<HTMLElement>("progress-meter");
  byId<HTMLElement>("progress-meter-fill").style.width = `${progress ?? 0}%`;
  meter.classList.toggle("is-indeterminate", indeterminate);
  if (progress === null) meter.removeAttribute("aria-valuenow");
  else meter.setAttribute("aria-valuenow", String(Math.round(progress)));
  meter.setAttribute("aria-valuetext", task.status === "completed" ? result?.detail ?? "传输完成"
    : progress === null ? `${statusText}，进度未采样` : progressLabel);
  if (task.error) showProgressError(task.error, "task"); else clearProgressError("task");
  const terminal = !activeStatuses.has(task.status);
  if (terminal || task.status === "rolling_back") clearProgressError("stop");
  const cancel = byId<HTMLButtonElement>("btn-cancel");
  const cancelledControlHadFocus = document.activeElement === cancel;
  if (terminal || task.status === "rolling_back") pendingCancelRequestIds.delete(task.id);
  const cancelPending = !terminal && task.status !== "rolling_back" && pendingCancelRequestIds.has(task.id);
  const cancelState = taskCancelAvailability(task.status, cancelPending, task.history_action, task.replacement_risk);
  cancel.hidden = terminal || task.history_action === true;
  cancel.disabled = !cancelState.allowed;
  cancel.textContent = cancelState.label;
  cancel.setAttribute("aria-disabled", String(cancel.disabled));
  if (cancelPending) cancel.setAttribute("aria-busy", "true");
  else cancel.removeAttribute("aria-busy");
  const open = byId<HTMLButtonElement>("btn-open-target");
  open.textContent = task.history_action ? "查看记录路径" : "打开目标位置";
  open.disabled = !canOpenTaskLocation(task);
  const confirm = byId<HTMLButtonElement>("btn-confirm");
  const showCompletion = result !== null || heldOpenTaskId === task.id
    || (completionConfigReady && completionPolicy !== "immediate");
  confirm.hidden = !terminal || (task.status === "completed" && !showCompletion);
  confirm.textContent = task.status === "completed" ? "完成" : "关闭";
  byId("progress-actions").hidden = confirm.hidden;
  reconcileCompletionBehavior(task);
  if (cancelledControlHadFocus && (cancel.hidden || cancel.disabled)) {
    const fallbackFocus = confirm.hidden ? progressDetails.querySelector("summary") : confirm;
    fallbackFocus?.focus({ preventScroll: true });
  }
}

function refresh(collectSample = false): Promise<void> {
  if (progressDisposed) return Promise.resolve();
  refreshSamples ||= collectSample;
  if (refreshInFlight) {
    refreshQueued = true;
    return refreshInFlight;
  }
  const sampling = refreshSamples;
  refreshSamples = false;
  refreshInFlight = (async () => {
    try {
      const task = await invoke<CopyTask | null>("get_latest_task");
      if (progressDisposed) return;
      clearProgressError("refresh");
      render(task, sampling && progressNativeVisible && !document.hidden);
    } catch (error) {
      if (!progressDisposed) showProgressError(`读取任务失败：${String(error)}`, "refresh");
    }
  })().finally(() => {
    refreshInFlight = null;
    if (!refreshQueued || progressDisposed) return;
    refreshQueued = false;
    void refresh();
  });
  return refreshInFlight;
}
function renderDiskUsage(disks: DiskUsage[]): void {
  const strip = byId<HTMLElement>("progress-disk-strip");
  strip.replaceChildren();
  if (!disks.length) {
    strip.textContent = "暂时无法读取磁盘容量";
    return;
  }
  for (const disk of disks.slice(0, 4)) {
    const item = document.createElement("div");
    const label = document.createElement("span");
    label.textContent = `${disk.root} ${disk.used_percent.toFixed(0)}%`;
    const track = document.createElement("i");
    const fill = document.createElement("b");
    fill.style.width = `${disk.used_percent}%`;
    track.appendChild(fill);
    const free = document.createElement("small");
    free.textContent = `可用 ${formatBytes(disk.free_bytes)}`;
    item.append(label, track, free);
    strip.appendChild(item);
  }
}

const refreshDiskUsage = createDiskStatisticsRefresh(byId("progress-disk-activity"), renderDiskUsage);

function scheduleDiskRefresh(): void {
  if (document.hidden || !progressNativeVisible || !progressDetails.open) return;
  const now = Date.now();
  if (now - lastDiskRefreshMs < 5_000) return;
  lastDiskRefreshMs = now;
  refreshDiskUsage();
}

progressDetails.addEventListener("toggle", scheduleDiskRefresh);
function noteWindowHidden(taskId: number | null): void {
  if ((currentTask?.id ?? null) !== taskId) return;
  progressNativeVisible = false;
  if (currentTask?.status === "completed") {
    heldOpenTaskId = currentTask.id;
    handledCompletionTaskId = currentTask.id;
    cancelScheduledClose();
  }
  dismissAppConfirm();
}

async function hideProgressForTask(taskId: number | null): Promise<void> {
  if (progressDisposed || (currentTask?.id ?? null) !== taskId) return;
  const hidden = await invoke<boolean>("hide_progress_for_task", { taskId });
  if (!hidden) {
    await refresh();
    return;
  }
  noteWindowHidden(taskId);
}

byId<HTMLButtonElement>("btn-min").addEventListener("click", async () => {
  const taskId = currentTask?.id ?? null;
  try { await appWindow.minimize(); noteWindowHidden(taskId); }
  catch (error) { if ((currentTask?.id ?? null) === taskId) showProgressError(`最小化窗口失败：${String(error)}`); }
});
byId<HTMLButtonElement>("btn-close").addEventListener("click", async () => {
  const taskId = currentTask?.id ?? null;
  try { await hideProgressForTask(taskId); }
  catch (error) { if ((currentTask?.id ?? null) === taskId) showProgressError(`隐藏窗口失败：${String(error)}`); }
});
function canOpenTaskLocation(task: CopyTask): boolean {
  if (task.history_action) return task.journal_record_id != null;
  return task.status === "completed" && !(task.skipped_count && task.skipped_count === task.source_count);
}

async function openTaskPanel(): Promise<void> {
  const taskId = currentTask?.id ?? null;
  try {
    const inspect = currentTask?.status === "failed" || currentTask?.replacement_risk
      || currentTask?.history_action || currentTask?.skipped_count;
    const recordId = currentTask?.journal_record_id;
    await invoke("show_main_window");
    if (inspect && currentTask?.id === taskId) {
      if (recordId != null) await emitTo("panel", "inspect-record", recordId);
      else await emitTo("panel", "navigate", "tasks");
    }
    await hideProgressForTask(taskId);
  }
  catch (error) { if ((currentTask?.id ?? null) === taskId) showProgressError(`切换到控制面板失败：${String(error)}`); }
}
byId<HTMLButtonElement>("open-panel").addEventListener("click", openTaskPanel);
byId<HTMLButtonElement>("btn-open-target").addEventListener("click", async () => {
  if (!currentTask || !canOpenTaskLocation(currentTask)) return;
  if (currentTask.history_action) return openTaskPanel();
  const id = currentTask.id;
  try { await invoke("open_task_destination", { id }); }
  catch (error) { if (currentTask?.id === id) showProgressError(`打开目标位置失败：${String(error)}`); }
});
byId<HTMLButtonElement>("btn-cancel").addEventListener("click", async (event) => {
  if (!currentTask || !taskCancelAvailability(currentTask.status, pendingCancelRequestIds.has(currentTask.id), currentTask.history_action).allowed) return;
  const taskId = currentTask.id;
  const replacementRisk = !!currentTask.replacement_risk;
  const button = event.currentTarget as HTMLButtonElement;
  const restoreFocus = document.activeElement === button;
  pendingCancelRequestIds.add(taskId);
  let accepted = false;
  try {
    const confirmation = cancelConfirmation || replacementRisk ? confirmTransferStop(replacementRisk) : null;
    render(currentTask);
    if (confirmation && !await confirmation) return;
    if (progressDisposed || !currentTask || currentTask.id !== taskId || !!currentTask.replacement_risk !== replacementRisk
      || !taskCancelAvailability(currentTask.status, false, currentTask.history_action).allowed) return;
    await invoke("cancel_task", { id: taskId });
    accepted = true;
    if (currentTask?.id === taskId) clearProgressError("stop");
    await refresh();
  } catch (error) {
    await refresh();
    if (currentTask?.id === taskId && taskCancelAvailability(currentTask.status, false, currentTask.history_action).allowed) {
      showProgressError(`停止请求未获确认，请核对任务状态。${String(error)}`, "stop");
    }
  } finally {
    if (!accepted) pendingCancelRequestIds.delete(taskId);
    if (currentTask?.id === taskId) {
      render(currentTask);
      if (!accepted && restoreFocus && !button.disabled && !button.hidden && progressNativeVisible) button.focus({ preventScroll: true });
    }
  }
});
byId<HTMLButtonElement>("btn-confirm").addEventListener("click", async () => {
  const task = currentTask;
  if (!task || activeStatuses.has(task.status)) return;
  heldOpenTaskId = task.id;
  cancelScheduledClose();
  try { await hideProgressForTask(task.id); }
  catch (error) {
    if (currentTask?.id !== task.id) return;
    render(currentTask);
    showProgressError(`关闭传输窗口失败：${String(error)}`);
  }
});
byId<HTMLButtonElement>("keep-progress-visible").addEventListener("click", () => {
  if (scheduledCloseTaskId == null) return; heldOpenTaskId = scheduledCloseTaskId; handledCompletionTaskId = scheduledCloseTaskId;
  cancelScheduledClose(false); showHeldNotice();
  const confirm = byId<HTMLButtonElement>("btn-confirm");
  if (!confirm.hidden) confirm.focus({ preventScroll: true });
});

function listenInWindow<T>(name: string, handler: (payload: T) => void): void {
  void listen<T>(name, ({ payload }) => {
    if (!progressDisposed) handler(payload);
  }).then((unlisten) => {
    if (progressDisposed) unlisten(); else stopListening.push(unlisten);
  }).catch(console.error);
}
listenInWindow<CopyTask>("task-update", () => {
  // Events invalidate the foreground selection. The registry owns which task
  // is foreground, including the return to an older still-running transfer.
  if (!progressNativeVisible && !document.hidden) {
    if (performance.now() >= visibilityProbeUntil) {
      visibilityProbeUntil = performance.now() + 1_200;
      reconcileProgressPolling();
    }
    return;
  }
  if (progressNativeVisible && !document.hidden) void refresh(true);
});
progressRefreshEvents.forEach((eventName) => {
  listenInWindow(eventName, refreshConfig);
});
const systemTheme = matchMedia("(prefers-color-scheme: dark)");
systemTheme.addEventListener("change", refreshConfig);

// Explorer normally keeps focus while the transfer window is visible. Check
// native visibility rather than focus; hidden WebViews can report !document.hidden.
function stopProgressPolling(): void {
  progressPollGeneration++;
  if (progressPollTimer != null) window.clearTimeout(progressPollTimer);
  if (progressClockTimer != null) window.clearInterval(progressClockTimer);
  progressPollTimer = null;
  progressClockTimer = null;
}
async function readProgressVisibility(): Promise<boolean> {
  return await appWindow.isVisible() && !await appWindow.isMinimized();
}
function recordProgressVisibility(visible: boolean): void {
  if (visible && !progressNativeVisible) void refreshConfig();
  if (!visible && progressNativeVisible) noteWindowHidden(currentTask?.id ?? null);
  progressNativeVisible = visible;
}
function scheduleProgressPolling(): void {
  if (progressDisposed || document.hidden) return;
  const generation = progressPollGeneration;
  const active = currentTask !== null && activeStatuses.has(currentTask.status);
  progressPollTimer = window.setTimeout(async () => {
    progressPollTimer = null;
    if (generation !== progressPollGeneration || document.hidden) return;
    try {
      const visible = await readProgressVisibility();
      if (generation !== progressPollGeneration) return;
      recordProgressVisibility(visible);
      if (progressNativeVisible) {
        const progress = refresh(true);
        scheduleDiskRefresh();
        await progress;
      }
    } catch (error) { console.error("progress visibility check failed", error); }
    finally { if (generation === progressPollGeneration) scheduleProgressPolling(); }
  }, progressNativeVisible && active ? 1_000 : performance.now() < visibilityProbeUntil ? 200 : 5_000);
}
function reconcileProgressPolling(): void {
  stopProgressPolling();
  if (progressDisposed) return;
  if (document.hidden) {
    recordProgressVisibility(false);
    return;
  }
  const generation = progressPollGeneration;
  void readProgressVisibility().then(async (visible) => {
    if (generation !== progressPollGeneration) return;
    recordProgressVisibility(visible);
    if (visible) {
      const progress = refresh(true);
      scheduleDiskRefresh();
      await progress;
    }
    if (generation === progressPollGeneration) scheduleProgressPolling();
  }).catch((error) => {
    console.error("progress visibility check failed", error);
    if (generation === progressPollGeneration) scheduleProgressPolling();
  });
  progressClockTimer = window.setInterval(() => {
    if (progressNativeVisible) {
      if (currentTask) {
        byId<HTMLElement>("elapsed").textContent = formatElapsed(currentTask.started_at_ms, currentTask.finished_at_ms);
        if (speedWasFresh && !history.hasFreshTransferSample(2_000, performance.now())) updateMetrics(currentTask, false);
      }
      updateCompletionCountdown();
    }
  }, 1_000);
}
function fitProgressWindowToContent(): () => void {
  const frame = byId("progress-window");
  const main = byId("progress-main");
  const content = byId("progress-content");
  let frameRequest: number | null = null;
  let resizing = false;
  let requestedHeight: number | null = null;

  function scheduleFit(): void {
    if (progressDisposed || frameRequest !== null || resizing) return;
    frameRequest = window.requestAnimationFrame(() => {
      frameRequest = null;
      if (progressDisposed || document.hidden) return;
      const padding = getComputedStyle(main);
      const chromeHeight = frame.offsetHeight - main.clientHeight;
      const contentHeight = content.getBoundingClientRect().height
        + parseFloat(padding.paddingTop) + parseFloat(padding.paddingBottom);
      const availableHeight = screen.availHeight - 24;
      const height = Math.max(160, Math.min(availableHeight, Math.ceil(chromeHeight + contentHeight)));
      if (Math.abs(height - window.innerHeight) <= 1) {
        requestedHeight = null;
        return;
      }
      if (height === requestedHeight) return;
      requestedHeight = height;
      resizing = true;
      void appWindow.setSize(new LogicalSize(window.innerWidth, height))
        .catch((error) => console.warn("Could not fit the progress window", error))
        .finally(() => {
          resizing = false;
          scheduleFit();
        });
    });
  }

  const observer = new ResizeObserver(scheduleFit);
  observer.observe(content);
  observer.observe(byId("progress-titlebar"));
  observer.observe(byId("progress-actions"));
  window.addEventListener("resize", scheduleFit);
  document.addEventListener("visibilitychange", scheduleFit);
  scheduleFit();
  return () => {
    observer.disconnect();
    if (frameRequest !== null) window.cancelAnimationFrame(frameRequest);
    window.removeEventListener("resize", scheduleFit);
    document.removeEventListener("visibilitychange", scheduleFit);
  };
}

const stopFitting = fitProgressWindowToContent();
document.addEventListener("visibilitychange", reconcileProgressPolling);
window.addEventListener("focus", reconcileProgressPolling);
window.addEventListener("blur", reconcileProgressPolling);
window.addEventListener("pagehide", () => {
  progressDisposed = true;
  stopProgressPolling();
  stopFitting();
  cancelScheduledClose();
  dismissAppConfirm();
  stopListening.forEach((unlisten) => unlisten());
  systemTheme.removeEventListener("change", refreshConfig);
  document.removeEventListener("visibilitychange", reconcileProgressPolling);
  window.removeEventListener("focus", reconcileProgressPolling);
  window.removeEventListener("blur", reconcileProgressPolling);
}, { once: true });
reconcileProgressPolling();
