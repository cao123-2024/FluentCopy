import { initUpdates } from "./updates";
import { mountPanelTransfer } from "./panel-transfer";
import { historyConflictText, historyPrompt, indexHistoryEndpoints, indexPartialMoveBatches, type HistoryItem, type UndoPlan } from "./history-model";
import { appendFileProfile, estimatedPayload, hasFileCount, type FileProfile } from "./file-profile";
import { invoke } from "@tauri-apps/api/core";
import { installVisualPreferences, type WindowAppearance } from "./visual-preferences";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { createDiskStatisticsRefresh, type DiskUsage } from "./disk-statistics";
import { createTaskCopyChoice, installCopyRouting, type CopyPreference } from "./copy-routing";
import { executionPresentation, skippedTransferResult, type ExecutionInfo } from "./progress-model";
import { installTransferRehearsal } from "./transfer-rehearsal";
import {
  bridgeConfirmationMatches,
  bridgeCoverageLabel,
  bridgeShouldRun,
  deriveEnginePresentation,
  engineChangeMessage,
  type EngineMode,
  type EnginePresentation,
  type ExplorerBridgeCoverage,
} from "./engine-state";
import { rankSettingSearchEntries, type SettingSearchEntry } from "./settings-search";
import {
  confirmTransferStop,
  dismissAppConfirm,
  installAppConflictDialog,
  showAppConfirm,
  type AppConflictDecision,
  type AppConflictRequest,
} from "./app-dialog";
import { installLiquidGlass } from "./liquid-glass";
import { installJellyInteractions } from "./jelly-interaction";
import { installStyledSelects, refreshStyledSelects } from "./styled-select";
import {
  glassMaterialLabels,
  resolveGlassMaterialSettings,
  type GlassMaterialMode,
} from "./glass-material";
import {
  accentForeground,
  administratorRestartOverlay,
  type AdministratorRestartState,
  bridgePreferencePlan,
  captureOpenTaskIds,
  conflictPolicyControlValue,
  feedbackDismissDelay,
  nextBusyReferenceCount,
  normalizeIntegerSetting,
  openDisclosureAncestors,
  performanceProfileHasOverrides,
  progressPercentViewModel,
  replacementStatus,
  runtimeControlReadback,
  runtimeIdentityPresentation,
  safetyFallbackLabel,
  SerializedSettingsQueue,
  taskCancelAvailability,
} from "./ui-state";

declare global {
  interface Window { __TAURI_INTERNALS__?: unknown; }
}

// 折射仍是短时、事件驱动的；实验开关开启时允许整个控制面板使用同一
// 液态玻璃边缘模型，关闭后控制面板立即退回稳定的原生透明材质。
installLiquidGlass();
installStyledSelects();
const jellyInteractions = installJellyInteractions({
  selectors: [
    "button",
    ".primary-button",
    ".secondary-button",
    ".danger-button",
    ".engine-option",
    ".material-mode-guide button",
    ".quick-card",
    ".profile-card",
    ".nav-item",
    ".titlebar-btn",
    ".switch:not(.safety-locked) .slider",
    ".custom-color",
  ],
});

type ThemeMode = "system" | "light" | "dark";
type TaskStatus = "preparing" | "running" | "verifying" | "rolling_back" | "completed" | "failed" | "cancelled";
type ProgressCompletionPolicy = "immediate" | "delayed" | "keep_visible";
type PerformanceProfile = "maximum_speed" | "speed_priority" | "balanced" | "responsiveness" | "integrity";
type ConflictPolicy = "auto" | "keep_both" | "ask_app" | "ask_windows" | "replace" | "skip";

interface AppConfig {
  app_enabled: boolean;
  // Both get_config and get_runtime_status use the public RPC vocabulary.
  engine_mode: EngineMode;
  performance_profile: PerformanceProfile;
  conflict_policy: ConflictPolicy;
  intercept_copy_enabled: boolean;
  intercept_move_enabled: boolean;
  explorer_paste_enabled: boolean;
  explorer_shell_hook_enabled: boolean;
  destination_preflight_enabled: boolean;
  shell_refresh_enabled: boolean;
  exact_progress_enabled: boolean;
  autostart: boolean;
  start_minimized: boolean;
  close_to_tray: boolean;
  show_progress_window: boolean;
  progress_completion_policy: ProgressCompletionPolicy;
  progress_window_min_bytes: number;
  progress_window_grace_ms: number;
  progress_completion_delay_seconds: number;
  show_speed_graph: boolean;
  show_eta: boolean;
  show_speed_delta: boolean;
  show_file_rate: boolean;
  show_current_item: boolean;
  remember_progress_details: boolean;
  cancel_confirmation: boolean;
  safe_undo_enabled: boolean;
  undo_retention_days: number;
  undo_history_limit: number;
  progress_graph_window_seconds: number;
  theme_mode: ThemeMode;
  accent_color: string;
  glass_material: GlassMaterialMode;
  glass_frost_percent: number;
  glass_opacity_percent: number;
  transfer_appearance: WindowAppearance;
  jelly_stretch_percent: number;
  liquid_glass_experimental: boolean;
  jelly_interactions_enabled: boolean;
  jelly_elasticity_percent: number;
  fastcopy_options: { bufsize: number; verify: boolean; disk_mode: "auto" | "same" | "different"; speed_mode: "full" | "autoslow"; low_io: boolean; acl: boolean; stream: boolean; reparse: boolean };
  path_rules: { blacklist: string[]; whitelist: string[]; small_file_threshold: number };
}

interface RuntimeStatus {
  service_ready: boolean;
  service_error?: string | null;
  app_enabled: boolean;
  engine_mode: EngineMode;
  fastcopy_available: boolean;
  fastcopy_path: string | null;
  fastcopy_error?: string | null;
  fastcopy_configured_path?: string | null;
  explorer_paste_ready: boolean;
  explorer_shell_hook_ready: boolean;
  explorer_bridge_coverage?: ExplorerBridgeCoverage | null;
  explorer_bridge_stop_confirmed?: boolean;
  explorer_pause_message?: string | null;
  explorer_shell_hook_error: string | null;
  startup_warning: string | null;
  config_restore_pending_restart?: boolean;
  autostart_blocked_by_windows?: boolean;
  active_tasks: number;
  detail: string;
  running_version?: string | null;
  running_build_id?: string | null;
  running_executable?: string | null;
  process_elevated?: boolean | null;
  process_elevation_error?: string | null;
  autostart_enabled?: boolean;
  start_minimized?: boolean;
  explorer_shell_hook_enabled?: boolean;
  copy_interception_enabled?: boolean;
  move_interception_enabled?: boolean;
  paste_interception_enabled?: boolean;
  fail_open_to_windows?: boolean;
}

interface TransferTiming {
  preparation_ms: number;
  queue_ms: number;
  execution_ms: number;
  verification_ms: number;
}

function appendTransferTiming(parent: HTMLElement, timing?: TransferTiming | null): void {
  if (!timing) return;
  const samples: Array<[string, number]> = [
    ["准备", timing.preparation_ms], ["排队", timing.queue_ms],
    ["执行", timing.execution_ms], ["核验与收尾", timing.verification_ms],
  ];
  if (!samples.every(([, ms]) => Number.isSafeInteger(ms) && ms >= 0)) return;
  const elapsed = (ms: number) => ms === 0 ? "<1 毫秒"
    : ms < 1000 ? ms + " 毫秒" : ms < 60_000 ? (ms / 1000).toFixed(2) + " 秒"
    : Math.floor(ms / 60_000) + " 分 " + Math.floor((ms % 60_000) / 1000) + " 秒";
  const note = document.createElement("p");
  note.className = "task-detail-note transfer-timing";
  note.textContent = samples.map(([name, ms]) => name + " " + elapsed(ms)).join(" · ");
  note.title = "从应用登记任务开始。准备包含同名确认和回退等待，排队单列。执行从调用最终引擎算起，不能据此判断鼠标放手或磁盘首写时刻。";
  parent.appendChild(note);
}

interface CopyTask {
  id: number;
  command: "copy" | "move" | "delete" | "sync" | "verify";
  title: string;
  destination: string;
  source_count: number;
  source_preview: string[];
  file_count: number;
  completed_target_stats?: boolean;
  file_profile?: FileProfile | null;
  verified_totals?: boolean;
  completion_bytes_explicit?: boolean;
  total_bytes: number;
  total_bytes_known?: boolean;
  transferred_bytes: number;
  speed_bytes_per_second: number;
  progress_percent: number | null;
  current_item: string | null;
  execution?: ExecutionInfo | null;
  timing?: TransferTiming | null;
  copy_choice?: CopyPreference | null;
  replacement_risk?: boolean;
  process_id: number | null;
  same_volume_move?: boolean;
  status: TaskStatus;
  skipped_count?: number;
  journal_record_id: number | null;
  history_action?: boolean;
  can_undo: boolean;
  history_direction: HistoryDirection | null;
  undo_reason: string | null;
  started_at_ms: number;
  finished_at_ms: number | null;
  status_detail: string | null;
  error: string | null;
}

interface AppInfo {
  product_name: string;
  version: string;
  developer: string;
  email: string;
  update_channel: string;
  changelog: Array<{ version: string; date: string; title: string; changes: string[] }>;
}

interface RecycleBinItem {
  token: string;
  name: string;
  original_path: string | null;
  deleted_at_unix_ms: number | null;
  size_bytes: number | null;
  is_directory: boolean | null;
  restore_available: boolean;
}

interface RecycleBinFailure {
  token: string;
  message: string;
  recoverable: boolean;
}

interface RecycleBinMutation {
  succeeded_tokens: string[];
  failures: RecycleBinFailure[];
}

type HistoryDirection = "undo" | "restore";
type JournalState = "prepared" | "running" | "verifying" | "completed" | "rolling_back" | "rolled_back" | "undoing" | "undone" | "redoing" | "failed" | "needs_attention";

interface OperationRecord {
  id: number;
  move_tip_ids?: Array<number | null>;
  execution?: ExecutionInfo | null;
  timing?: TransferTiming | null;
  task_id: number;
  command: "copy" | "move";
  destination: string;
  items: HistoryItem[];
  state: JournalState;
  created_at_ms: number;
  updated_at_ms: number;
  error: string | null;
  recovery: { interrupted_state: JournalState; detected_at_ms: number; action: string } | null;
  handoff_pending?: boolean;
  planned_stage?: string | null;
  replacement_risk?: boolean;
}

interface HistoryCard {
  record: OperationRecord;
  routes: string[];
  attention: boolean;
  blocked: boolean;
  create: () => HTMLElement;
  card?: HTMLElement;
  expanded?: boolean;
}
const operationHistoryCards: HistoryCard[] = [];
const historyBlockedIds = new Set<number>();
const stopFailures = new Map<number, string>();
const historyConflicts = new Map<number, { direction: HistoryDirection; message: string; updated?: number }>();
const historyPages = { offset: 0, filter: "", size: 50, itemOffsets: new Map<number, number>() };

const isDesktop = !!window.__TAURI_INTERNALS__;
const appWindow = isDesktop ? getCurrentWindow() : null;
const refreshCopyRouting = isDesktop ? installCopyRouting() : null;
let currentConfig: AppConfig | null = null;
let currentRuntimeStatus: RuntimeStatus | null = null;
type ConfigRecoveryState =
  | { phase: "idle"; error?: string }
  | { phase: "confirming" | "restoring" | "restart-required" };
let configRecovery: ConfigRecoveryState = { phase: "idle" };
const configRestartMessage = "Explorer 接管仍处于暂停状态。请从系统托盘退出 FluentCopy，再重新打开以载入恢复的配置。";
let toastTimer = 0;
const backgroundSaveQueue = new SerializedSettingsQueue();
const toggleSaveQueue = new SerializedSettingsQueue();
const fastCopySaveQueue = new SerializedSettingsQueue();
const progressDisplaySaveQueue = new SerializedSettingsQueue();
const historySettingsSaveQueue = new SerializedSettingsQueue();
const conflictSaveQueue = new SerializedSettingsQueue();
let appearanceSaveQueue: Promise<void> = Promise.resolve();
let appearanceSaveRevision = 0;
let liquidGlassExperimental = true;
let pendingAppearance: {
  mode: ThemeMode;
  accent: string;
  material: GlassMaterialMode;
  frostPercent: number;
  jellyEnabled: boolean;
  jellyStrength: number;
} | null = null;
const visualPreferences = installVisualPreferences(() => {
  if (!currentConfig) return;
  applyAppearance(
    pendingAppearance?.mode ?? currentConfig.theme_mode,
    pendingAppearance?.accent ?? currentConfig.accent_color,
    pendingAppearance?.material ?? currentConfig.glass_material,
    pendingAppearance?.frostPercent ?? currentConfig.glass_frost_percent,
    pendingAppearance?.jellyEnabled ?? currentConfig.jelly_interactions_enabled,
    pendingAppearance?.jellyStrength ?? currentConfig.jelly_elasticity_percent,
  );
}, (message, failed) => showToast(message, failed ? "error" : "normal"));
let requestedEngineMode: EngineMode | null = null;
let engineSwitchRunner: Promise<void> | null = null;
let bridgeMutationPending = false;
let profileMutationPending = false;
let profileSaveWarning: string | null = null;
let configRequestRevision = 0;
let configReadsInFlight = 0;
let runtimeRequestRevision = 0;
let taskListSignature = "";
let taskRequestRevision = 0;
let historyTaskListSignature = "";
const busyControls = new WeakMap<HTMLElement, number>();
const unreadSettingsControls = new Set<HTMLInputElement | HTMLSelectElement | HTMLButtonElement>();
const feedbackDismissTimers = new WeakMap<HTMLElement, number>();
const pendingCancelTaskIds = new Set<number>();
const pendingHistoryRecordIds = new Set<number>();
let historyPreviewRevision = 0;
let latestTaskStatuses = new Map<number, CopyTask>();
let confirmingCancelTaskId: number | null = null;
let recycleBinItems: RecycleBinItem[] = [];
let recycleBinFailures = new Map<string, RecycleBinFailure>();
let recycleSelectedTokens = new Set<string>();
let recycleBinLoaded = false;
let recycleBinBusy = false;
let recycleRefreshPending = false;
let recycleRequestRevision = 0;
const seenCompletedCopyUndoTaskIds = new Set<number>();
let historyRequestRevision = 0;
let operationHistoryLoaded = false;
let adminRestartState: AdministratorRestartState = "idle";

function element<T extends HTMLElement>(id: string): T {
  const target = document.getElementById(id);
  if (!target) throw new Error(`Missing element #${id}`);
  return target as T;
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const value = bytes / 1024 ** index;
  return `${value >= 100 || index === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[index]}`;
}

function taskTotalSize(task: CopyTask): string {
  return task.total_bytes_known || task.total_bytes > 0 ? formatBytes(task.total_bytes) : "未统计";
}

function taskSpeed(task: CopyTask): string {
  if (task.execution?.engine === "skipped") return "无需写入";
  if (task.execution?.engine === "same_volume_move" || (task.execution === undefined && task.same_volume_move)) return "同盘移动，无需复制";
  if (task.status === "failed" || task.status === "cancelled" || task.status === "rolling_back") return "已停止采样";
  if (task.speed_bytes_per_second > 0) {
    const estimate = estimatedPayload(task) || task.status !== "completed";
    return `${estimate ? "约 " : ""}${formatBytes(task.speed_bytes_per_second)}/s`;
  }
  return task.status === "preparing" ? "等待开始" : "未采样";
}

const engineLabels: Record<NonNullable<ExecutionInfo["engine"]>, string> = {
  fast_copy: "FastCopy 高速数据引擎",
  windows_semantic: "FluentCopy 内置 Windows 文件操作（由 FluentCopy 管理）",
  same_volume_move: "同一磁盘卷内直接移动",
  skipped: "无需写入文件",
};

const performanceProfileLabels: Record<PerformanceProfile, string> = {
  maximum_speed: "极速传输",
  speed_priority: "速度优先",
  balanced: "均衡",
  responsiveness: "前台流畅",
  integrity: "完整性优先",
};

function showToast(message: string, tone: "normal" | "error" = "normal"): void {
  const toast = element<HTMLDivElement>("toast");
  const isError = tone === "error";
  toast.setAttribute("role", isError ? "alert" : "status");
  toast.setAttribute("aria-live", isError ? "assertive" : "polite");
  toast.textContent = message;
  toast.classList.toggle("error", isError);
  toast.classList.add("visible");
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => toast.classList.remove("visible"), isError ? 9000 : 3800);
}

function setControlBusy(control: HTMLInputElement | HTMLSelectElement | HTMLButtonElement, busy: boolean): void {
  const currentCount = busyControls.get(control) ?? 0;
  const nextCount = nextBusyReferenceCount(currentCount, busy);
  if (busy && currentCount === 0) {
    control.dataset.busyOriginalDisabled = String(control.disabled);
  }
  if (nextCount > 0) {
    busyControls.set(control, nextCount);
    control.disabled = true;
    control.setAttribute("aria-busy", "true");
  } else {
    busyControls.delete(control);
    control.removeAttribute("aria-busy");
    control.disabled = control.dataset.busyOriginalDisabled === "true";
    delete control.dataset.busyOriginalDisabled;
  }

  const effectiveBusy = nextCount > 0;
  const switchLabel = control.closest<HTMLElement>(".switch");
  switchLabel?.classList.toggle("is-busy", effectiveBusy);
  if (effectiveBusy) switchLabel?.setAttribute("aria-busy", "true");
  else switchLabel?.removeAttribute("aria-busy");
  const settingRow = control.closest<HTMLElement>(".setting-row");
  const rowBusy = settingRow
    ? Array.from(settingRow.querySelectorAll<HTMLElement>("input, select, button")).some((item) => busyControls.has(item))
    : false;
  settingRow?.classList.toggle("is-busy", rowBusy);
  if (rowBusy) settingRow?.setAttribute("aria-busy", "true");
  else settingRow?.removeAttribute("aria-busy");

  if (!effectiveBusy && control.id === "progress-completion-delay") {
    updateProgressCompletionControls();
  }
}

type ControlFeedbackTone = "saving" | "saved" | "error";

function setControlFeedback(
  control: HTMLInputElement | HTMLSelectElement | HTMLButtonElement,
  tone: ControlFeedbackTone,
  message: string,
): void {
  const copy = control.closest<HTMLElement>(".setting-row")?.querySelector<HTMLElement>(".setting-copy");
  if (!copy) return;
  let feedback = copy.querySelector<HTMLElement>(".setting-save-state");
  if (!feedback) {
    feedback = document.createElement("span");
    feedback.className = "setting-save-state";
    feedback.setAttribute("aria-live", "polite");
    feedback.setAttribute("aria-atomic", "true");
    copy.appendChild(feedback);
  }
  const previousTimer = feedbackDismissTimers.get(feedback);
  if (previousTimer !== undefined) window.clearTimeout(previousTimer);
  feedback.classList.remove("is-dismissing");
  feedback.dataset.tone = tone;
  feedback.textContent = message;
  const dismissDelay = feedbackDismissDelay(tone);
  if (dismissDelay !== null) {
    const timer = window.setTimeout(() => {
      feedback!.classList.add("is-dismissing");
      window.setTimeout(() => {
        if (feedback?.dataset.tone === tone) feedback.remove();
      }, 180);
    }, dismissDelay);
    feedbackDismissTimers.set(feedback, timer);
  }
}

function readSavedToggleValue(input: HTMLInputElement): boolean {
  if (!currentConfig) return !input.checked;
  switch (input.id) {
    case "copy-enabled": return currentConfig.intercept_copy_enabled;
    case "move-enabled": return currentConfig.intercept_move_enabled;
    case "paste-enabled": return currentConfig.explorer_paste_enabled;
    case "destination-preflight-enabled": return currentConfig.destination_preflight_enabled;
    case "shell-refresh-enabled": return currentConfig.shell_refresh_enabled;
    case "exact-progress-enabled": return currentConfig.exact_progress_enabled;
    case "autostart-enabled": return currentConfig.autostart;
    default: return !input.checked;
  }
}

function sleep(milliseconds: number): Promise<void> {
  return new Promise((resolve) => window.setTimeout(resolve, milliseconds));
}

function navigate(page: string, inspectRecord = false): void {
  document.querySelectorAll<HTMLElement>(".page").forEach((section) => {
    section.classList.toggle("active", section.dataset.page === page);
  });
  document.querySelectorAll<HTMLButtonElement>(".nav-item").forEach((button) => {
    const active = button.dataset.pageTarget === page;
    button.classList.toggle("active", active);
    if (active) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  });
  if (!inspectRecord) element<HTMLElement>("content").scrollTo({ top: 0, behavior: "smooth" });
  if (page === "recycle" && !recycleBinLoaded && !recycleBinBusy) void loadRecycleBinItems();
  if (page === "tasks" && !inspectRecord && !operationHistoryLoaded) void loadOperationHistory();
  if (page === "engine") {
    void refreshCopyRouting?.();
    void loadRuntimeStatus();
  }
}

document.querySelectorAll<HTMLButtonElement>("[data-page-target]").forEach((button) => {
  button.addEventListener("click", () => navigate(button.dataset.pageTarget!));
});
document.querySelectorAll<HTMLButtonElement>("[data-jump]").forEach((button) => {
  button.addEventListener("click", () => navigate(button.dataset.jump!));
});

installTransferRehearsal(formatBytes);

const settingSearchEntries: SettingSearchEntry[] = [
  { label: "传输彩排", category: "文件工具", page: "rehearsal", target: "rehearsal-source", keywords: "预检 同名 容量 目标 用量 空间 冲突" },
  { label: "控制面板遮罩不透明度", category: "主界面外观", page: "appearance", target: "panel-opacity-percent", keywords: "透明度 桌面 背景" },
  { label: "传输窗口材质", category: "传输窗口", page: "transfer", target: "transfer-material", keywords: "玻璃 磨砂 清透" },
  { label: "传输窗口磨砂强度", category: "传输窗口", page: "transfer", target: "transfer-frost-percent", keywords: "模糊 清透" },
  { label: "传输窗口遮罩不透明度", category: "传输窗口", page: "transfer", target: "transfer-opacity-percent", keywords: "透明度 桌面 背景" },
  { label: "果冻拉伸长度", category: "主界面外观", page: "appearance", target: "jelly-stretch-percent", keywords: "弹性 长度 按钮 形变" },
  { label: "后台接管总开关", category: "概览", page: "overview", target: "master-enabled", keywords: "主开关 暂停 恢复 常驻" },
  { label: "当前实际运行版本", category: "概览", page: "overview", target: "runtime-running-version", keywords: "exe 版本 旧版 路径 进程" },
  { label: "管理员权限与受保护位置", category: "概览", page: "overview", target: "restart-admin", keywords: "提权 UAC C盘 根目录 管理员" },
  { label: "复制接管", category: "文件操作", page: "integration", target: "copy-enabled", keywords: "copy 右键 工具栏 拖拽" },
  { label: "移动与剪切接管", category: "文件操作", page: "integration", target: "move-enabled", keywords: "move cut 剪切 拖拽" },
  { label: "Explorer 粘贴与拖放", category: "文件操作", page: "integration", target: "paste-enabled", keywords: "paste ctrl v 菜单 拖放" },
  { label: "应用主题", category: "外观", page: "appearance", target: "theme-mode", keywords: "深色 浅色 dark light Windows" },
  { label: "控制面板折射实验", category: "外观", page: "appearance", target: "liquid-glass-experimental", keywords: "控制面板 透明 折射 传输浮窗 独立 开关 测试" },
  { label: "窗口磨砂材质", category: "外观", page: "appearance", target: "glass-material", keywords: "磨砂 透明 通透 折射" },
  { label: "磨砂强度", category: "外观", page: "appearance", target: "glass-frost-percent", keywords: "模糊 blur 清晰 透明度" },
  { label: "果冻弹性反馈", category: "外观", page: "appearance", target: "jelly-interactions-enabled", keywords: "按钮 按压 回弹 动效 关闭" },
  { label: "果冻弹性强度", category: "外观", page: "appearance", target: "jelly-elasticity-percent", keywords: "弹性 果冻 拉伸 光感 阻尼" },
  { label: "复制浮窗强调色", category: "外观", page: "appearance", target: "custom-accent", keywords: "颜色 蓝色 自定义 accent" },
  { label: "开机自动启动", category: "启动与后台", page: "startup", target: "autostart-enabled", keywords: "登录 自启动 startup" },
  { label: "自动启动时隐藏", category: "启动与后台", page: "startup", target: "start-minimized", keywords: "最小化 静默 后台" },
  { label: "关闭到系统托盘", category: "启动与后台", page: "startup", target: "close-to-tray", keywords: "关闭 隐藏 tray 常驻" },
  { label: "复制时显示进度浮窗", category: "启动与后台", page: "startup", target: "show-progress-window", keywords: "弹窗 进度 窗口" },
  { label: "任务完成后关闭浮窗", category: "启动与后台", page: "startup", target: "progress-completion-policy", keywords: "立即 延时 保持显示 自动关闭" },
  { label: "浮窗延时关闭秒数", category: "启动与后台", page: "startup", target: "progress-completion-delay", keywords: "倒计时 秒 时间" },
  { label: "浮窗显示大小阈值", category: "启动与后台", page: "startup", target: "progress-window-min-mb", keywords: "小文件 阈值 不弹窗 大小 MB" },
  { label: "浮窗显示宽限时间", category: "启动与后台", page: "startup", target: "progress-window-grace-ms", keywords: "快速任务 延迟 毫秒 grace" },
  { label: "传输速度曲线", category: "启动与后台", page: "startup", target: "show-speed-graph", keywords: "图表 曲线 graph" },
  { label: "预计剩余时间", category: "启动与后台", page: "startup", target: "show-eta", keywords: "ETA 剩余 时间" },
  { label: "较上一秒速度变化", category: "启动与后台", page: "startup", target: "show-speed-delta", keywords: "实时 速度 百分比 增减" },
  { label: "文件计数", category: "启动与后台", page: "startup", target: "show-file-rate", keywords: "文件 项目 速率 统计" },
  { label: "当前传输项目", category: "启动与后台", page: "startup", target: "show-current-item", keywords: "文件名 当前项目 隐私" },
  { label: "记住详细信息展开状态", category: "启动与后台", page: "startup", target: "remember-progress-details", keywords: "展开 收起 记忆" },
  { label: "停止任务前确认", category: "启动与后台", page: "startup", target: "cancel-confirmation", keywords: "取消 回滚 二次确认" },
  { label: "速度图表时间范围", category: "启动与后台", page: "startup", target: "progress-graph-window", keywords: "曲线 秒 时间窗口" },
  { label: "FluentCopy 接管", category: "复制引擎", page: "engine", target: "engine-fastcopy", keywords: "内置 Windows 文件操作 管理任务 进度 模式" },
  { label: "检测 FastCopy 扩展", category: "复制引擎", page: "engine", target: "redetect-fastcopy", keywords: "fcp.exe 可选 重新检测 安装 失效 路径 恢复 自动查找" },
  { label: "本次会话复制方式", category: "复制引擎", page: "engine", target: "copy-session", keywords: "普通复制 手动 选路 自动 FastCopy Windows" },
  { label: "仅下一笔复制方式", category: "复制引擎", page: "engine", target: "copy-next", keywords: "单次 手动 选路 自动 FastCopy Windows" },
  { label: "Windows 原生复制", category: "复制引擎", page: "engine", target: "engine-native", keywords: "原生 安全 回退 模式" },
  { label: "缓冲区大小", category: "复制引擎", page: "engine", target: "bufsize", keywords: "buffer mb 性能" },
  { label: "磁盘读写策略", category: "复制引擎", page: "engine", target: "disk-mode", keywords: "同盘 跨盘 自动" },
  { label: "传输优先级", category: "复制引擎", page: "engine", target: "speed-mode", keywords: "全速 自动降速 性能" },
  { label: "低 I/O 优先级", category: "复制引擎", page: "engine", target: "low-io", keywords: "前台 卡顿 降速" },
  { label: "传输后校验", category: "复制引擎", page: "engine", target: "verify", keywords: "verify 完整性 可靠" },
  { label: "ACL 权限", category: "复制引擎", page: "engine", target: "copy-acl", keywords: "ntfs 权限" },
  { label: "备用数据流", category: "复制引擎", page: "engine", target: "copy-stream", keywords: "ads stream ntfs" },
  { label: "重解析点语义", category: "复制引擎", page: "engine", target: "copy-reparse", keywords: "符号链接 联接点 symlink" },
  { label: "Explorer IFileOperation 桥接", category: "复制引擎", page: "engine", target: "shell-hook-enabled", keywords: "hook 注入 拖拽 粘贴" },
  { label: "故障时自动交还 Windows", category: "复制引擎", page: "engine", target: "engine-state-strip", keywords: "故障 卡住 超时 安全 回退 fail open" },
  { label: "目标目录权限预检", category: "复制引擎", page: "engine", target: "destination-preflight-enabled", keywords: "权限 写入 preflight" },
  { label: "完成后刷新 Explorer", category: "复制引擎", page: "engine", target: "shell-refresh-enabled", keywords: "目录 刷新 文件出现" },
  { label: "精确进度预扫描", category: "复制引擎", page: "engine", target: "exact-progress-enabled", keywords: "扫描 小文件 统计 关闭扫描" },
  { label: "传输策略预设", category: "复制引擎", page: "engine", target: "performance-profiles", keywords: "极速 速度优先 均衡 流畅 完整性" },
  { label: "极速传输", category: "复制引擎", page: "engine", target: "extreme-speed-enabled", keywords: "最高速度 不计后果 maximum" },
  { label: "同名文件处理", category: "复制引擎", page: "engine", target: "conflict-policy", keywords: "冲突 覆盖 改名 询问 跳过" },
  { label: "安全撤销（内测）", category: "传输窗口", page: "transfer", target: "safe-undo-enabled", keywords: "撤销 回滚 记录 性能" },
  { label: "撤销记录保留时间", category: "复制引擎", page: "engine", target: "undo-retention-days", keywords: "1天 7天 30天 90天 永久" },
  { label: "撤销记录数量上限", category: "复制引擎", page: "engine", target: "undo-history-limit", keywords: "历史 数量 上限" },
  { label: "Windows 原生回退路径", category: "复制引擎", page: "engine", target: "new-blacklist", keywords: "黑名单 排除 文件夹" },
  { label: "任务记录与取消", category: "任务记录", page: "tasks", target: "open-progress", keywords: "历史 失败 原因 速度" },
  { label: "Windows 回收站", category: "文件管理", page: "recycle", target: "recycle-refresh", keywords: "删除 恢复 永久删除 清空 多选" },
  { label: "中断恢复状态", category: "任务记录", page: "tasks", target: "recovery-readonly", keywords: "崩溃 中断 恢复 只读" },
  { label: "切回 Windows 或恢复 FluentCopy 接管", category: "安全诊断", page: "safety", target: "disable-shell-bridge", keywords: "FastCopy 安全 卸载 dll 重启 卡住 故障" },
  { label: "版本、更新日志与开发者", category: "关于", page: "about", target: "contact-developer", keywords: "邮箱 联系 cao12 changelog" },
];

const settingsSearch = element<HTMLInputElement>("settings-search");
// Resolve the owning page from the actual DOM so moved settings never jump to
// a stale category. This also opens ancestors' details through normal search.
for (const entry of settingSearchEntries) {
  const owner = document.getElementById(entry.target)?.closest<HTMLElement>("section[data-page]");
  if (owner?.dataset.page) {
    entry.page = owner.dataset.page;
    if (entry.page === "transfer") entry.category = "传输窗口";
    if (entry.page === "appearance") entry.category = "主界面外观";
  }
}
const settingsSearchResults = element<HTMLDivElement>("settings-search-results");

function closeSettingSearchResults(): void {
  settingsSearchResults.hidden = true;
  settingsSearch.setAttribute("aria-expanded", "false");
}

function openSettingSearchEntry(entry: SettingSearchEntry): void {
  settingsSearch.value = "";
  closeSettingSearchResults();
  navigate(entry.page);
  window.setTimeout(() => {
    const target = element<HTMLElement>(entry.target);
    const disclosureAncestors: HTMLDetailsElement[] = [];
    let disclosure = target.closest<HTMLDetailsElement>("details");
    while (disclosure) {
      disclosureAncestors.push(disclosure);
      disclosure = disclosure.parentElement?.closest<HTMLDetailsElement>("details") ?? null;
    }
    openDisclosureAncestors(disclosureAncestors);
    const highlight = target.closest<HTMLElement>(".setting-row, .engine-option, .sidebar-master") ?? target;
    highlight.scrollIntoView({ behavior: "smooth", block: "center" });
    highlight.classList.remove("search-highlight");
    void highlight.offsetWidth;
    highlight.classList.add("search-highlight");
    window.setTimeout(() => highlight.classList.remove("search-highlight"), 2200);
    const trigger = target instanceof HTMLSelectElement && target.hidden
      ? target.parentElement?.querySelector<HTMLButtonElement>(".styled-select-trigger")
      : null;
    (trigger ?? target).focus({ preventScroll: true });
  }, 120);
}

function renderSettingSearchResults(): void {
  const query = settingsSearch.value.trim().toLocaleLowerCase("zh-CN");
  settingsSearchResults.replaceChildren();
  if (!query) {
    closeSettingSearchResults();
    return;
  }
  const matches = rankSettingSearchEntries(settingSearchEntries, query);

  if (!matches.length) {
    const empty = document.createElement("div");
    empty.className = "settings-search-empty";
    empty.textContent = "没有找到相关设置";
    settingsSearchResults.appendChild(empty);
  } else {
    matches.forEach((entry, index) => {
      const option = document.createElement("button");
      option.type = "button";
      option.id = `settings-search-option-${index}`;
      option.setAttribute("role", "option");
      const label = document.createElement("strong");
      label.textContent = entry.label;
      const category = document.createElement("span");
      category.textContent = entry.category;
      option.append(label, category);
      option.addEventListener("click", () => openSettingSearchEntry(entry));
      settingsSearchResults.appendChild(option);
    });
  }
  settingsSearchResults.hidden = false;
  settingsSearch.setAttribute("aria-expanded", "true");
}

settingsSearch.addEventListener("input", renderSettingSearchResults);
settingsSearch.addEventListener("keydown", (event) => {
  if (settingsSearchResults.hidden) return;
  const options = Array.from(settingsSearchResults.querySelectorAll<HTMLButtonElement>("button"));
  if (event.key === "Escape") {
    closeSettingSearchResults();
  } else if (event.key === "ArrowDown" && options.length) {
    event.preventDefault();
    options[0].focus();
  } else if (event.key === "Enter" && options.length) {
    event.preventDefault();
    options[0].click();
  }
});
settingsSearchResults.addEventListener("keydown", (event) => {
  const options = Array.from(settingsSearchResults.querySelectorAll<HTMLButtonElement>("button"));
  const index = options.indexOf(document.activeElement as HTMLButtonElement);
  if (event.key === "ArrowDown" && index >= 0) {
    event.preventDefault();
    options[(index + 1) % options.length].focus();
  } else if (event.key === "ArrowUp" && index >= 0) {
    event.preventDefault();
    if (index === 0) settingsSearch.focus();
    else options[index - 1].focus();
  } else if (event.key === "Escape") {
    closeSettingSearchResults();
    settingsSearch.focus();
  }
});
document.addEventListener("pointerdown", (event) => {
  if (!(event.target as Element).closest(".settings-search")) closeSettingSearchResults();
});

const settingHelp: Record<string, { effect: string; example: string }> = {
  "panel-opacity-percent": { effect: "只调整主界面遮罩。设为 0% 关闭背景模糊与遮罩，文字仍保留。", example: "主界面设 0%，传输窗口仍可以使用 100% 轻磨砂。" },
  "transfer-material": { effect: "只调整传输窗口，不更改主界面。清透不使用原生背景模糊；另外两档添加不同厚度的遮罩。", example: "后台主界面保持柔和，传文件时使用清透。" },
  "transfer-frost-percent": { effect: "调整传输浮窗的阅读遮罩。原生模糊半径由 Windows 控制；清透模式禁用此项。", example: "背景很杂时提高数值；0% 关闭背景模糊。" },
  "transfer-opacity-percent": { effect: "控制传输窗口背景遮罩，不影响进度文字。0% 移除背景模糊和遮罩。", example: "设为 0% 查看后方桌面，文字难读时再增大。" },
  "jelly-stretch-percent": { effect: "独立调整所有按钮和开关的形变长度，不移动实际布局；最大延展 10 像素。0% 关闭形变。", example: "默认 60%；想要更明显的点击反馈可设 90%，回弹力度仍由弹性强度决定。" },
  "copy-enabled": { effect: "开启后，Explorer 的复制、复制后粘贴和复制型拖放可以提交给 FluentCopy；关闭只影响新的复制任务。", example: "关闭复制但保留移动后，Ctrl+C、Ctrl+V 使用 Windows，剪切和跨盘移动仍可由 FluentCopy 处理。" },
  "move-enabled": { effect: "开启后接管剪切、移动和移动型拖放；为保证 Windows 文件语义，移动任务可使用内置 Windows 文件操作。", example: "把文件夹从 G: 拖到 C: 且选择移动时，会按本设置决定是否由 FluentCopy 管理。" },
  "paste-enabled": { effect: "复制、移动和拖放共用的 Explorer 文件操作总入口。关闭后两类操作都交还 Windows；复制与移动开关的偏好会保留，但暂时不生效。命令行始终不接管。", example: "只想关闭复制时，请保留此总入口开启，单独关闭上方的复制开关。" },
  "theme-mode": { effect: "只改变控制面板和传输浮窗的明暗外观，不影响传输速度、文件内容或 Windows 系统主题。", example: "选择“跟随系统”后，Windows 切换深色模式时 FluentCopy 会一起切换。" },
  "liquid-glass-experimental": { effect: "只控制主控制面板是否启用短时边缘折射；传输浮窗始终使用你选择的玻璃材质。关闭不会改变已保存的材质与磨砂强度。", example: "希望控制面板更安静、更省显卡时关闭；传输浮窗仍会保留局部折射。" },
  "glass-material": { effect: "在 OriginOS 7 公开展示的自然、真实、柔和三种视觉取向之间切换。三档均透出真实 Windows 背景，并保留不同强度的薄边缘折射。", example: "追求最大通透选‘自然’，兼顾通透与阅读选‘真实’，复杂壁纸上优先清晰选‘柔和’。" },
  "glass-frost-percent": { effect: "调整控制面板与传输浮窗的遮罩厚度。0% 会关闭 Windows 背景模糊；大于 0% 时启用系统模糊，数值越高遮罩越明显。系统模糊半径由 Windows 决定。‘自然’固定为 0%。", example: "要看清后面的窗口，选‘自然’或把滑块拉到 0%；文字被复杂壁纸干扰时选‘真实’并增加遮罩。" },
  "jelly-interactions-enabled": { effect: "让按钮和任务卡片按下时向两侧舒展、拖动时沿指针方向拉伸，松开后通过有界阻尼弹簧回到原位；静止时不会持续刷新。", example: "在传输浮窗按住‘确定’并上下轻拖，按钮会像柔软果冻一样跟随，松手后平滑回弹；系统开启‘减少动态效果’时会自动停用。" },
  "jelly-elasticity-percent": { effect: "控制按压形变、拖动跟随和局部光源的幅度，不改变传输速度；关闭果冻反馈后此项不可用。", example: "72% 是默认的清晰反馈；希望更克制可调到 35%，喜欢明显回弹可提高到 85%。" },
  "autostart-enabled": { effect: "登录当前 Windows 账户后先启动独立后台宿主，再静默驻留托盘；新安装默认开启。关闭后，重启或重新登录以后必须手动打开 FluentCopy，Explorer 才能重新接管。", example: "希望开机后直接使用 FluentCopy就保持开启；偶尔使用可以关闭，但看到 Windows 复制窗口时应先确认 FluentCopy 是否已运行。" },
  "start-minimized": { effect: "随 Windows 自动启动时不弹出控制面板，只在系统托盘驻留；不会关闭后台接管。", example: "开机后看不到主窗口是正常的，可双击托盘图标再次打开。" },
  "close-to-tray": { effect: "点击标题栏关闭按钮时隐藏主窗口，后台任务和 Explorer 接管继续运行；关闭此项后关闭按钮会退出。", example: "传输过程中关闭控制面板时，保持开启可避免误退出后台服务。" },
  "show-progress-window": { effect: "新传输被接受后立即显示独立进度浮窗；关闭只隐藏浮窗，不会停止任务。", example: "无人值守批量复制可关闭，日常拖放希望看到百分比时建议开启。" },
  "progress-window-min-mb": { effect: "只对能不扫描就确认大小的顶层文件生效；文件夹大小未知时仍立即显示，不会为判断浮窗而递归扫描。", example: "设为 1 MB 时，一个 20 KB 文本文件先等待短暂完成；一个 2 GB 文件或大文件夹会立即弹出。" },
  "progress-window-grace-ms": { effect: "只在选择立即/延时关闭且已知文件小于门槛时生效。等待期内任务已完成就不闪窗；“保持显示等待确认”仍会立即弹出。", example: "180 ms 可过滤瞬间小文件，但持续超过 180 ms 的任务仍会显示进度。" },
  "progress-completion-policy": { effect: "决定成功后浮窗何时收起；失败、取消和需要人工处理的任务始终保留。", example: "选择“保持显示”后，传输完成会停在 100%，直到你点击“确定”。" },
  "progress-completion-delay": { effect: "仅在完成策略选择“延时关闭”时生效，控制成功后保留浮窗的秒数；失败任务不会自动关闭。", example: "设置 8 秒可留出查看最终速度和目标路径的时间。" },
  "show-speed-graph": { effect: "在浮窗绘制内存中的速度采样曲线，不会为了绘图扫描源目录或再次读取文件。", example: "大量小文件时可以观察速度波动；追求最简界面时可关闭。" },
  "show-eta": { effect: "根据平滑后的实时速度估算剩余时间；只影响显示，不会改变引擎的读写策略。", example: "机械硬盘速度波动时 ETA 会随采样逐步修正，不代表固定完成时间。" },
  "show-speed-delta": { effect: "每秒比较当前速度与上一秒速度，只显示百分比变化，不改变传输策略。", example: "上一秒 100 MB/s、这一秒 120 MB/s，会显示“较上一秒 +20%”。" },
  "show-file-rate": { effect: "在详细信息中显示完成后的文件总数。传输时显示引擎是否提供逐项计数。", example: "复制多个文件后，可以在详细信息中核对数量。" },
  "show-current-item": { effect: "在引擎能够确认时显示当前处理路径；关闭可减少屏幕上暴露的文件名和目录信息。", example: "共享屏幕或录屏时可关闭，传输排错时建议开启。" },
  "remember-progress-details": { effect: "在当前浮窗内沿用展开或收起选择，窗口重建后默认收起。", example: "连续观察路径和磁盘信息时可以开启。" },
  "cancel-confirmation": { effect: "点击停止任务后先确认，减少误触。替换或合并无法自动还原，因此始终需要确认。", example: "大文件接近完成时，确认步骤可以避免误点导致回滚。" },
  "safe-undo-enabled": { effect: "内测功能，默认关闭；本次升级会关闭旧版默认开启的选项。开启后会全文读取目标内容保存撤销校验材料，大文件完成和撤销可能明显变慢；关闭时仍保留停止回滚、故障恢复所需的最小记录。", example: "优先传输速度时保持关闭。需要试用 A → B → C 的移动链撤销时再开启；Windows 或其他程序移走文件后，管理链会中断。" },
  "undo-retention-days": { effect: "控制已结束撤销记录的保留时间；运行中和需要人工检查的中断记录永不自动删除。", example: "日常使用推荐 30 天；重要长期整理可选 90 天或永久。" },
  "undo-history-limit": { effect: "记录过多时只清理最旧的已结束项目，不会移除正在运行或需要处理的记录。", example: "1000 项适合日常使用；经常批量整理文件可提高到 5000。" },
  "progress-graph-window": { effect: "控制速度曲线保留多少秒的内存采样；不会延长传输或读取历史文件。", example: "60 秒适合日常观察，10 秒更灵敏，300 秒适合长任务趋势。" },
  "extreme-speed-enabled": { effect: "一次性关闭撤销日志、完成刷新、校验和额外流信息，允许最多三组不共享磁盘的任务并行。", example: "临时搬运可重新生成的缓存文件时可以开启；重要资料不建议使用。" },
  "conflict-policy": { effect: "智能处理和自动改名都不弹窗。选择“每次询问”可在应用内决定如何处理同名项目。替换或合并会改动原有目标，停止后无法自动还原。", example: "重复粘贴 photo.jpg 时，默认会得到 photo - 副本.jpg、photo - 副本 (2).jpg。" },
  "bufsize": { effect: "改变 FastCopy 使用的内存缓冲；0 让引擎按磁盘和内存自动选择。", example: "普通用户保持 0；只有做固定设备基准时才需要手动填写。" },
  "disk-mode": { effect: "提示引擎按同盘顺序读写或跨盘并行读写；错误的强制选择可能变慢。", example: "从 G: 复制到 C: 通常由“自动判断”选择跨盘并行。" },
  "speed-mode": { effect: "全速会尽量占满磁盘吞吐；自动降速会在前台操作活跃时主动让出资源。", example: "边玩游戏边复制时选自动降速，批量离线搬运时选全速。" },
  "low-io": { effect: "降低进程 I/O 优先级，减少资源管理器和前台应用卡顿，但总耗时会增加。", example: "机械硬盘同时打开工程文件时开启；夜间无人值守传输可关闭。" },
  "verify": { effect: "写入完成后重新读取目标进行校验，可靠性更高，但通常会增加接近一次完整读盘。", example: "重要归档或不稳定移动硬盘建议开启，临时缓存复制可以关闭。" },
  "copy-acl": { effect: "复制 NTFS 访问控制列表；跨电脑或权限不同的账户可能得到与源相同的限制。", example: "迁移服务器目录时开启；个人照片通常关闭更省元数据操作。" },
  "copy-stream": { effect: "保留 NTFS 备用数据流；关闭可能丢失下载来源标记或应用附加元数据。", example: "普通文档建议保留；明确不需要 ADS 的极速临时搬运可关闭。" },
  "copy-reparse": { effect: "复制符号链接和目录联接本身，避免沿链接把另一整棵目录意外复制进来。", example: "开发目录里的 node_modules 联接点会保持为联接点，而不是递归展开。" },
  "destination-preflight-enabled": { effect: "在接管前补充目标目录的权限诊断。所有任务继续执行基本权限检查。", example: "复制到受保护目录时，诊断会说明是否可能需要管理员授权。" },
  "shell-refresh-enabled": { effect: "任务完成后只通知一次 Explorer 刷新目标目录；不会每复制一个文件就刷新。", example: "关闭可省掉一次 Shell 更新，但已打开的目标窗口可能稍后才显示新文件。" },
  "exact-progress-enabled": { effect: "传输前递归统计全部文件和字节，以获得精确百分比；海量小文件会明显增加启动等待。", example: "需要准确 ETA 时开启；追求几毫秒内开始传输时关闭。" },
  "shell-hook-enabled": { effect: "允许当前用户的 Explorer 把复制、移动和拖放提交给 FluentCopy。", example: "确认停用后，新操作由 Windows 处理，已接管任务由后台继续收尾。" },
  "fail-open-locked": { effect: "此保护永久开启且不能关闭。后台服务、IPC 或 Explorer 桥接异常时，连接、响应和提交共用 20ms 总期限，超时就交还 Windows，避免长期拖慢文件资源管理器。", example: "FluentCopy 后台意外停止时，下一次粘贴会直接由 Windows 接手，不会让 Explorer 一直等待。" },
  "reset-fastcopy-path": { effect: "清除指定的扩展路径并重新检查本机标准安装目录。", example: "换电脑后旧路径失效时可用。不会删除任何文件。" },
  "copy-runtime-diagnostics": { effect: "将本次运行的诊断摘要复制到剪贴板。", example: "反馈接管故障时，先核对摘要中的版本和桥接状态，再决定是否分享。" },
  "disable-shell-bridge": { effect: "把新的 Explorer 操作切回 Windows 并安全停用桥接，已经启动的 FluentCopy 后台任务不会被强制中断。", example: "需要排查资源管理器或暂时使用原生复制时点击，稍后可再恢复。" },
  "enable-shell-bridge": { effect: "恢复 FluentCopy 的 Explorer 接管。无需安装 FastCopy 即可使用内置 Windows 文件操作。", example: "从 Windows 原生模式返回后点击，状态卡显示‘桥接已就绪’才表示接管完成。" },
};

const helpDialog = element<HTMLDialogElement>("setting-help-dialog");
document.querySelectorAll<HTMLElement>(".setting-row").forEach((row) => {
  const copy = row.querySelector<HTMLElement>(".setting-copy");
  const title = copy?.querySelector<HTMLElement>("strong");
  const description = copy?.querySelector<HTMLElement>("span");
  const control = row.querySelector<HTMLElement>("input[id], select[id], button[id]");
  if (!copy || !title || !description || !control || title.querySelector(".setting-help-button")) return;
  const button = document.createElement("button");
  button.type = "button";
  button.className = "setting-help-button";
  button.textContent = "!";
  button.setAttribute("aria-label", `查看“${title.textContent?.trim() ?? "设置"}”说明`);
  button.setAttribute("aria-haspopup", "dialog");
  button.setAttribute("aria-controls", "setting-help-dialog");
  description.id ||= `setting-description-${control.id}`;
  const describedBy = new Set((control.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean));
  describedBy.add(description.id);
  control.setAttribute("aria-describedby", [...describedBy].join(" "));
  button.addEventListener("click", () => {
    const help = settingHelp[control.id];
    element<HTMLElement>("setting-help-title").textContent = title.childNodes[0]?.textContent?.trim() || title.textContent?.trim() || "设置说明";
    element<HTMLElement>("setting-help-description").textContent = description.textContent?.trim() || "此设置会改变对应功能的运行方式。";
    element<HTMLElement>("setting-help-effect").textContent = help?.effect ?? "更改后会立即保存；如果后台拒绝该设置，界面会回读真实值并显示错误。";
    element<HTMLElement>("setting-help-example").textContent = help?.example ?? "可以先保留默认值；需要特定效果时再修改，之后随时可以切回推荐预设。";
    helpDialog.showModal();
  });
  title.appendChild(button);
});

const nativeTitlebar = document.querySelector<HTMLElement>(".titlebar");
nativeTitlebar?.addEventListener("pointerdown", (event) => {
  if (!appWindow || event.button !== 0 || event.detail > 1) return;
  const target = event.target as Element;
  if (target.closest("button, input, select, textarea, a, [role='button']")) return;
  // Use one explicit native drag path. Combining this call with the injected
  // `data-tauri-drag-region` listener can issue two drag requests for one pointer event.
  void appWindow.startDragging().catch((error) => {
    showToast(`拖动窗口失败：${String(error)}`, "error");
  });
});

element<HTMLButtonElement>("btn-min").addEventListener("click", async () => {
  try { await appWindow?.minimize(); }
  catch (error) { showToast(`最小化窗口失败：${String(error)}`, "error"); }
});
element<HTMLButtonElement>("btn-close").addEventListener("click", async () => {
  try { await appWindow?.close(); }
  catch (error) { showToast(`关闭窗口失败：${String(error)}`, "error"); }
});

function resolvedTheme(mode: ThemeMode): "light" | "dark" {
  if (mode === "system") {
    return matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
  }
  return mode;
}

function applyGlassMaterial(
  selectedMaterial: GlassMaterialMode,
  frostPercent: number,
  experimental: boolean,
): void {
  const normalizedFrost = Math.min(100, Math.max(0, Math.round(frostPercent || 0)));
  const settings = resolveGlassMaterialSettings(selectedMaterial, normalizedFrost, visualPreferences.panelOpacity);
  document.documentElement.dataset.glassMaterial = settings.material;
  document.documentElement.dataset.liquidGlassExperimental = experimental ? "enabled" : "disabled";
  document.documentElement.style.setProperty("--glass-frost-mix", `${settings.frostPercent}%`);
  document.documentElement.style.setProperty("--glass-user-blur", `${settings.blurPx.toFixed(1)}px`);
  document.documentElement.style.setProperty("--glass-material-opacity", `${settings.surfaceOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--panel-window-opacity", `${settings.panelWindowOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--panel-surface-opacity", `${settings.panelSurfaceOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--panel-reading-opacity", `${settings.panelReadingOpacityPercent.toFixed(1)}%`);
  document.documentElement.style.setProperty("--glass-saturation", settings.saturation.toFixed(2));
  const frostInput = element<HTMLInputElement>("glass-frost-percent");
  frostInput.value = String(normalizedFrost);
  frostInput.disabled = selectedMaterial === "liquid";
  element<HTMLElement>("glass-frost-row").classList.toggle("is-disabled", frostInput.disabled);
  element<HTMLOutputElement>("glass-frost-output").textContent = selectedMaterial === "liquid"
    ? "0%"
    : `${normalizedFrost}%`;
  element<HTMLElement>("glass-frost-caption").textContent = selectedMaterial === "liquid"
    ? "已关闭原生背景模糊，直接透出后方窗口；复杂背景可能影响文字阅读"
    : "0% 关闭原生模糊；提高数值增加阅读遮罩，只作用于控制面板";
  element<HTMLOutputElement>("glass-material-summary").textContent = experimental
    ? `${glassMaterialLabels[selectedMaterial]} · 控制面板折射已开启`
    : `${glassMaterialLabels[selectedMaterial]} · 传输浮窗折射`;
  element<HTMLInputElement>("liquid-glass-experimental").checked = experimental;
  element<HTMLSelectElement>("glass-material").disabled = false;
  const guideHost = element<HTMLElement>("material-mode-guide");
  guideHost.classList.remove("is-overridden");
  guideHost.setAttribute("aria-disabled", "false");
  document.querySelectorAll<HTMLButtonElement>("[data-material-guide]").forEach((guide) => {
    const selected = guide.dataset.materialGuide === selectedMaterial;
    guide.classList.toggle("active", selected);
    guide.setAttribute("aria-checked", String(selected));
    guide.disabled = false;
  });
}

function applyAppearance(
  mode: ThemeMode,
  accent: string,
  material: GlassMaterialMode,
  frostPercent: number,
  jellyEnabled: boolean,
  jellyStrength: number,
): void {
  document.documentElement.dataset.theme = resolvedTheme(mode);
  document.documentElement.style.setProperty("--accent", accent);
  document.documentElement.style.setProperty("--accent-foreground", accentForeground(accent));
  applyGlassMaterial(material, frostPercent, liquidGlassExperimental);
  const normalizedJellyStrength = Math.min(100, Math.max(0, Math.round(jellyStrength || 0)));
  jellyInteractions.configure(jellyEnabled, normalizedJellyStrength, visualPreferences.stretch);
  element<HTMLInputElement>("jelly-interactions-enabled").checked = jellyEnabled;
  element<HTMLInputElement>("jelly-elasticity-percent").value = String(normalizedJellyStrength);
  element<HTMLOutputElement>("jelly-elasticity-output").textContent = `${normalizedJellyStrength}%`;
  element<HTMLElement>("jelly-elasticity-row").classList.toggle("is-disabled", !jellyEnabled);
  element<HTMLInputElement>("jelly-elasticity-percent").disabled = !jellyEnabled;
  element<HTMLInputElement>("jelly-stretch-percent").disabled = !jellyEnabled;
  element<HTMLElement>("accent-value").textContent = accent.toUpperCase();
  element<HTMLInputElement>("custom-accent").value = accent;
  document.querySelectorAll<HTMLButtonElement>(".color-swatch").forEach((swatch) => {
    swatch.classList.toggle("active", swatch.dataset.color?.toUpperCase() === accent.toUpperCase());
  });
  element<HTMLElement>("quick-theme-label").textContent = accent.toUpperCase();
  window.dispatchEvent(new Event("liquidglass:refresh"));
}

function bindProgressPreview(): void {
  const name = element<HTMLInputElement>("preview-name-input");
  const kind = element<HTMLSelectElement>("preview-kind-input");
  const size = element<HTMLInputElement>("preview-size-input");
  const speed = element<HTMLInputElement>("preview-speed-input");
  const progress = element<HTMLInputElement>("preview-progress-input");
  const render = (): void => {
    const percent = Math.min(100, Math.max(0, Number(progress.value) || 0));
    const progressView = progressPercentViewModel({
      status: "running",
      totalBytes: 100,
      reportedPercent: percent,
      computedPercent: null,
    });
    element<HTMLElement>("preview-icon").dataset.kind = kind.value;
    element<HTMLElement>("preview-file-name").textContent = name.value.trim() || "未命名项目";
    element<HTMLElement>("preview-size-label").textContent = size.value.trim() || "大小未计算";
    element<HTMLElement>("preview-speed-label").textContent = speed.value.trim() || "速度未计算";
    element<HTMLElement>("preview-percent").textContent = progressView.label;
    element<HTMLElement>("preview-progress-output").textContent = progressView.label;
    element<HTMLElement>("preview-track-fill").style.width = `${progressView.value}%`;
  };
  [name, size, speed, progress].forEach((control) => control.addEventListener("input", render));
  kind.addEventListener("change", render);
  render();
}

bindProgressPreview();

matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
  if (currentConfig?.theme_mode === "system") {
    applyAppearance(
      "system",
      currentConfig.accent_color,
      currentConfig.glass_material,
      currentConfig.glass_frost_percent,
      currentConfig.jelly_interactions_enabled,
      currentConfig.jelly_elasticity_percent,
    );
  }
});

function setChecked(id: string, checked: boolean): void {
  const input = element<HTMLInputElement>(id);
  if (!busyControls.has(input)) input.checked = checked;
}

function setInputValue(id: string, value: string): void {
  const input = element<HTMLInputElement | HTMLSelectElement>(id);
  const editingNumber = input instanceof HTMLInputElement && input.type === "number" && document.activeElement === input;
  if (!busyControls.has(input) && !editingNumber) {
    input.value = value;
    if (input instanceof HTMLSelectElement) refreshStyledSelects();
  }
}

function updateProgressCompletionControls(): void {
  const policy = element<HTMLSelectElement>("progress-completion-policy").value as ProgressCompletionPolicy;
  const delay = element<HTMLInputElement>("progress-completion-delay");
  const delayRow = element<HTMLElement>("progress-delay-row");
  const enabled = policy === "delayed";
  delay.disabled = !enabled || busyControls.has(delay);
  delayRow.classList.toggle("is-disabled", !enabled);
  delayRow.setAttribute("aria-disabled", String(!enabled));
}

function enginePresentation(config: AppConfig, status: RuntimeStatus | null): EnginePresentation {
  const presentation = deriveEnginePresentation({
    appEnabled: config.app_enabled,
    engineMode: config.engine_mode,
    bridgePreferenceEnabled: config.explorer_shell_hook_enabled,
    serviceReady: status?.service_ready ?? false,
    fastCopyAvailable: status?.fastcopy_available ?? false,
    bridgeReady: status?.explorer_shell_hook_ready ?? false,
    bridgeCoverage: status?.explorer_bridge_coverage,
    bridgeStopConfirmed: status?.explorer_bridge_stop_confirmed,
    bridgeError: status?.explorer_shell_hook_error ?? null,
  });
  if (status?.service_error && !status.service_ready) {
    return {
      ...presentation, tone: "warning",
      masterCaption: "本地服务不可用 · Windows 处理新操作",
      actualEngineLabel: "Windows 文件操作",
      bridgeStatusLabel: "服务不可用",
      bridgePreferenceCaption: "桥接偏好已保留，服务恢复前由 Windows 处理。",
      summaryTitle: "本地服务不可用",
      summaryDetail: status.service_error,
    };
  }
  if (status?.explorer_pause_message || status?.config_restore_pending_restart) {
    return {
      ...presentation, tone: "paused",
      masterCaption: "Explorer 接管已暂停",
      actualEngineLabel: "接管已暂停",
      bridgeStatusLabel: "已暂停",
      summaryTitle: "Explorer 接管已暂停",
      summaryDetail: status.config_restore_pending_restart ? configRestartMessage : status.explorer_pause_message!,
    };
  }
  return presentation;
}

function renderEnginePresentation(presentation: EnginePresentation): void {
  const fastCopyButton = element<HTMLButtonElement>("engine-fastcopy");
  const nativeButton = element<HTMLButtonElement>("engine-native");
  fastCopyButton.classList.toggle("is-selected", presentation.fastCopySelected);
  fastCopyButton.setAttribute("aria-checked", String(presentation.fastCopySelected));
  nativeButton.classList.toggle("is-selected", !presentation.fastCopySelected);
  nativeButton.setAttribute("aria-checked", String(!presentation.fastCopySelected));
  element<HTMLElement>("engine-fastcopy-state").textContent = presentation.fastCopySelected ? "已选择" : "选择";
  element<HTMLElement>("engine-native-state").textContent = presentation.fastCopySelected ? "选择" : "已选择";
  element<HTMLElement>("engine-state-title").textContent = presentation.summaryTitle;
  element<HTMLElement>("engine-state-detail").textContent = presentation.summaryDetail;
  const strip = element<HTMLElement>("engine-state-strip");
  strip.dataset.tone = presentation.tone;
  element<HTMLElement>("engine-actual").textContent = presentation.actualEngineLabel;
  element<HTMLElement>("engine-bridge-actual").textContent = presentation.bridgeStatusLabel;
  element<HTMLElement>("shell-hook-caption").textContent = presentation.bridgePreferenceCaption;
  setChecked("shell-hook-enabled", presentation.bridgePreferenceChecked);
  element<HTMLElement>("master-caption").textContent = presentation.masterCaption;
  element<HTMLElement>("safety-fallback").textContent = currentConfig
    ? safetyFallbackLabel({
        appEnabled: currentConfig.app_enabled,
        engineMode: currentConfig.engine_mode,
        bridgePreferenceEnabled: currentConfig.explorer_shell_hook_enabled,
        serviceReady: currentRuntimeStatus?.service_ready ?? false,
        fastCopyAvailable: currentRuntimeStatus?.fastcopy_available ?? false,
        bridgeReady: currentRuntimeStatus?.explorer_shell_hook_ready ?? false,
        bridgeCoverage: currentRuntimeStatus?.explorer_bridge_coverage,
        bridgeStopConfirmed: currentRuntimeStatus?.explorer_bridge_stop_confirmed,
        bridgeError: currentRuntimeStatus?.explorer_shell_hook_error ?? null,
        failOpenToWindows: currentRuntimeStatus?.fail_open_to_windows,
      })
    : "检测中";
}

function renderConfig(config: AppConfig): void {
  const safeUndoSettingChanged = currentConfig?.safe_undo_enabled !== config.safe_undo_enabled;
  visualPreferences.renderConfig(config);
  currentConfig = config;
  unreadSettingsControls.forEach((control) => setControlBusy(control, false));
  unreadSettingsControls.clear();
  if (!pendingAppearance) liquidGlassExperimental = config.liquid_glass_experimental;
  setChecked("master-enabled", config.app_enabled);
  setChecked("copy-enabled", config.intercept_copy_enabled);
  setChecked("move-enabled", config.intercept_move_enabled);
  setChecked("paste-enabled", config.explorer_paste_enabled);
  setChecked("shell-hook-enabled", config.explorer_shell_hook_enabled);
  setChecked("destination-preflight-enabled", config.destination_preflight_enabled);
  setChecked("shell-refresh-enabled", config.shell_refresh_enabled);
  setChecked("exact-progress-enabled", config.exact_progress_enabled);
  setChecked("autostart-enabled", config.autostart);
  setChecked("start-minimized", config.start_minimized);
  setChecked("close-to-tray", config.close_to_tray);
  setChecked("show-progress-window", config.show_progress_window);
  const closeButton = element<HTMLButtonElement>("btn-close");
  closeButton.setAttribute("aria-label", config.close_to_tray ? "关闭到系统托盘" : "退出 FluentCopy");
  closeButton.title = config.close_to_tray ? "关闭到系统托盘" : "退出 FluentCopy";
  setInputValue("progress-completion-policy", config.progress_completion_policy);
  setInputValue("progress-window-min-mb", String(Math.round(config.progress_window_min_bytes / 1_048_576)));
  setInputValue("progress-window-grace-ms", String(config.progress_window_grace_ms));
  setInputValue("progress-completion-delay", String(config.progress_completion_delay_seconds));
  setChecked("show-speed-graph", config.show_speed_graph);
  setChecked("show-eta", config.show_eta);
  setChecked("show-speed-delta", config.show_speed_delta);
  setChecked("show-file-rate", config.show_file_rate);
  setChecked("show-current-item", config.show_current_item);
  setChecked("remember-progress-details", config.remember_progress_details);
  setChecked("cancel-confirmation", config.cancel_confirmation);
  setChecked("safe-undo-enabled", config.safe_undo_enabled);
  setInputValue("undo-retention-days", String(config.undo_retention_days));
  setInputValue("undo-history-limit", String(config.undo_history_limit));
  setInputValue("progress-graph-window", String(config.progress_graph_window_seconds));
  const profileHasOverrides = performanceProfileHasOverrides(config);
  setChecked("extreme-speed-enabled", config.performance_profile === "maximum_speed" && !profileHasOverrides);
  setInputValue("conflict-policy", conflictPolicyControlValue(config.conflict_policy));
  document.querySelectorAll<HTMLButtonElement>("[data-profile]").forEach((button) => {
    const active = button.dataset.profile === config.performance_profile;
    button.classList.toggle("active", active);
    button.classList.toggle("has-overrides", active && profileHasOverrides);
    button.setAttribute("aria-pressed", String(active));
  });
  const profileState = element<HTMLElement>("profile-save-state");
  profileState.dataset.tone = profileSaveWarning ? "error" : profileHasOverrides ? "override" : "saved";
  profileState.textContent = profileSaveWarning ?? (profileHasOverrides
    ? `基于：${performanceProfileLabels[config.performance_profile]} · 有单项调整`
    : `当前：${performanceProfileLabels[config.performance_profile]}`);
  updateProgressCompletionControls();
  setChecked("verify", config.fastcopy_options.verify);
  setChecked("low-io", config.fastcopy_options.low_io);
  setChecked("copy-acl", config.fastcopy_options.acl);
  setChecked("copy-stream", config.fastcopy_options.stream);
  setChecked("copy-reparse", config.fastcopy_options.reparse);
  setInputValue("disk-mode", config.fastcopy_options.disk_mode);
  setInputValue("speed-mode", config.fastcopy_options.speed_mode);
  setInputValue("bufsize", String(config.fastcopy_options.bufsize));
  setInputValue("theme-mode", pendingAppearance?.mode ?? config.theme_mode);
  setInputValue("glass-material", pendingAppearance?.material ?? config.glass_material);
  setChecked("liquid-glass-experimental", liquidGlassExperimental);
  setInputValue(
    "glass-frost-percent",
    String(pendingAppearance?.frostPercent ?? config.glass_frost_percent),
  );
  setChecked("jelly-interactions-enabled", pendingAppearance?.jellyEnabled ?? config.jelly_interactions_enabled);
  setInputValue(
    "jelly-elasticity-percent",
    String(pendingAppearance?.jellyStrength ?? config.jelly_elasticity_percent),
  );
  renderEnginePresentation(enginePresentation(config, currentRuntimeStatus));
  if (currentRuntimeStatus) setRuntimeCard(runtimeVisualState(currentRuntimeStatus), currentRuntimeStatus);
  applyAppearance(
    pendingAppearance?.mode ?? config.theme_mode,
    pendingAppearance?.accent ?? config.accent_color,
    pendingAppearance?.material ?? config.glass_material,
    pendingAppearance?.frostPercent ?? config.glass_frost_percent,
    pendingAppearance?.jellyEnabled ?? config.jelly_interactions_enabled,
    pendingAppearance?.jellyStrength ?? config.jelly_elasticity_percent,
  );
  renderBlacklist(config.path_rules.blacklist);
  if (safeUndoSettingChanged) {
    if (operationHistoryLoaded) renderOperationHistory(operationHistoryCards.map(({ record }) => record));
    if (latestTaskStatuses.size) void refreshTasks();
  }
}

async function loadConfig(): Promise<AppConfig | null> {
  if (!isDesktop) return null;
  const revision = ++configRequestRevision;
  configReadsInFlight += 1;
  try {
    const config = await invoke<AppConfig>("get_config");
    if (revision === configRequestRevision) renderConfig(config);
    return config;
  } catch (error) {
    if (revision !== configRequestRevision) return null;
    showToast(`读取设置失败：${String(error)}`, "error");
    return null;
  } finally {
    configReadsInFlight -= 1;
  }
}

async function setToggle(
  input: HTMLInputElement,
  command: string,
  payload: Record<string, unknown>,
  success: string,
): Promise<void> {
  if (busyControls.has(input)) return;
  const previousValue = readSavedToggleValue(input);
  setControlFeedback(input, "saving", "正在保存");
  setControlBusy(input, true);
  const operation = toggleSaveQueue.enqueue(async () => {
      try {
        await invoke(command, payload);
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          input.checked = previousValue;
          setControlFeedback(input, "error", "保存结果待确认");
          showToast("设置请求已提交，但未能回读实际值；界面已恢复到上次确认状态", "error");
          return;
        }
        await loadRuntimeStatus();
        setControlFeedback(input, "saved", "已保存");
        showToast(success);
      } catch (error) {
        const backendConfig = await loadConfig();
        if (!backendConfig) input.checked = previousValue;
        await loadRuntimeStatus();
        setControlFeedback(input, "error", "设置未生效，已恢复");
        showToast(`设置未生效，已恢复到原状态：${String(error)}`, "error");
      } finally {
        setControlBusy(input, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
  await operation;
}

element<HTMLInputElement>("master-enabled").addEventListener("change", (event) => {
  const input = event.currentTarget as HTMLInputElement;
  void setMasterEnabled(input);
});

(["copy", "move", "paste"] as const).forEach((operation) => {
  element<HTMLInputElement>(`${operation}-enabled`).addEventListener("change", (event) => {
    const input = event.currentTarget as HTMLInputElement;
    setToggle(input, "set_operation_enabled", { operation, enabled: input.checked }, "文件操作设置已保存");
  });
});

([
  ["shell-hook-enabled", "shell_hook"],
  ["destination-preflight-enabled", "destination_preflight"],
  ["shell-refresh-enabled", "shell_refresh"],
  ["exact-progress-enabled", "exact_progress"],
] as const).forEach(([id, mechanism]) => {
  if (mechanism === "shell_hook") return;
  element<HTMLInputElement>(id).addEventListener("change", (event) => {
    const input = event.currentTarget as HTMLInputElement;
    setToggle(
      input,
      "set_mechanism_enabled",
      { mechanism, enabled: input.checked },
      "Windows 兼容机制设置已保存",
    );
  });
});

function saveStartupSettings(control: HTMLInputElement): void {
  if (!currentConfig || busyControls.has(control)) return;
  const change = control.id === "autostart-enabled"
    ? { autostart: control.checked }
    : { startMinimized: control.checked };
  setControlFeedback(control, "saving", "正在保存");
  setControlBusy(control, true);
  void backgroundSaveQueue.enqueue(async () => {
      try {
        await invoke("save_startup_settings", change);
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          setControlFeedback(control, "error", "保存结果待确认");
          showToast("启动设置已提交，暂时无法回读实际值", "error");
          return;
        }
        setControlFeedback(control, "saved", "已保存");
        showToast(savedConfig.autostart
          ? "已保存登录时启动的设置"
          : "已关闭开机启动，登录时的窗口偏好已保存");
        void loadRuntimeStatus();
      } catch (error) {
        await loadConfig();
        setControlFeedback(control, "error", "未能确认保存");
        showToast(`开机启动设置未能确认保存：${String(error)}`, "error");
      } finally {
        setControlBusy(control, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}

["autostart-enabled", "start-minimized"].forEach((id) => {
  element<HTMLInputElement>(id).addEventListener("change", (event) => {
    saveStartupSettings(event.currentTarget as HTMLInputElement);
  });
});

function normalizedCompletionDelay(): number {
  const input = element<HTMLInputElement>("progress-completion-delay");
  const value = normalizeIntegerSetting(input.value, 1, 300, 5);
  input.value = String(value);
  return value;
}

function normalizedProgressWindowMinBytes(): number {
  const input = element<HTMLInputElement>("progress-window-min-mb");
  const megabytes = normalizeIntegerSetting(input.value, 0, 1_048_576, 1);
  input.value = String(megabytes);
  return megabytes * 1_048_576;
}

function normalizedProgressWindowGraceMs(): number {
  const input = element<HTMLInputElement>("progress-window-grace-ms");
  const milliseconds = normalizeIntegerSetting(input.value, 0, 2_000, 180);
  input.value = String(milliseconds);
  return milliseconds;
}

const behaviorFields = {
  "close-to-tray": "closeToTray",
  "show-progress-window": "showProgressWindow",
  "progress-completion-policy": "progressCompletionPolicy",
  "progress-window-min-mb": "progressWindowMinBytes",
  "progress-window-grace-ms": "progressWindowGraceMs",
  "progress-completion-delay": "progressCompletionDelaySeconds",
} as const;

function saveBehavior(control: HTMLInputElement | HTMLSelectElement): void {
  if (!currentConfig || busyControls.has(control)) return;
  const id = control.id as keyof typeof behaviorFields;
  let value: string | number | boolean = control instanceof HTMLSelectElement ? control.value : control.checked;
  if (id === "progress-window-min-mb") value = normalizedProgressWindowMinBytes();
  else if (id === "progress-window-grace-ms") value = normalizedProgressWindowGraceMs();
  else if (id === "progress-completion-delay") value = normalizedCompletionDelay();
  const change = { [behaviorFields[id]]: value };
  setControlFeedback(control, "saving", "正在保存");
  setControlBusy(control, true);
  const closeButton = id === "close-to-tray" ? element<HTMLButtonElement>("btn-close") : null;
  if (closeButton) setControlBusy(closeButton, true);

  void backgroundSaveQueue.enqueue(async () => {
      try {
        await invoke("save_behavior_settings", change);
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          if (currentConfig) renderConfig(currentConfig);
          setControlFeedback(control, "error", "保存结果待确认");
          showToast("后台运行设置已提交，但未能回读实际值；界面保持上次确认状态", "error");
          return;
        }
        setControlFeedback(control, "saved", "已保存");
        showToast("后台运行设置已保存");
      } catch (error) {
        const backendConfig = await loadConfig();
        if (!backendConfig && currentConfig) renderConfig(currentConfig);
        setControlFeedback(control, "error", "设置未生效，已恢复");
        showToast(`后台运行设置未生效，已恢复：${String(error)}`, "error");
      } finally {
        setControlBusy(control, false);
        if (closeButton) setControlBusy(closeButton, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}

Object.keys(behaviorFields).forEach((id) => {
  const control = element<HTMLInputElement | HTMLSelectElement>(id);
  control.addEventListener("change", () => {
    if (id === "progress-completion-policy") updateProgressCompletionControls();
    saveBehavior(control);
  });
});

function normalizedGraphWindow(): number {
  const input = element<HTMLInputElement>("progress-graph-window");
  const value = normalizeIntegerSetting(input.value, 10, 300, 60);
  input.value = String(value);
  return value;
}

const progressDisplayFields = {
  "show-speed-graph": "showSpeedGraph",
  "show-eta": "showEta",
  "show-speed-delta": "showSpeedDelta",
  "show-file-rate": "showFileRate",
  "show-current-item": "showCurrentItem",
  "remember-progress-details": "rememberProgressDetails",
  "cancel-confirmation": "cancelConfirmation",
  "safe-undo-enabled": "safeUndoEnabled",
  "progress-graph-window": "progressGraphWindowSeconds",
} as const;

function saveProgressDisplay(control: HTMLInputElement): void {
  if (!currentConfig || busyControls.has(control)) return;
  const id = control.id as keyof typeof progressDisplayFields;
  const change = { [progressDisplayFields[id]]: id === "progress-graph-window" ? normalizedGraphWindow() : control.checked };
  setControlFeedback(control, "saving", "正在保存");
  setControlBusy(control, true);
  void progressDisplaySaveQueue.enqueue(async () => {
      try {
        await invoke("save_progress_display_settings", change);
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          if (currentConfig) renderConfig(currentConfig);
          setControlFeedback(control, "error", "保存结果待确认");
          showToast("传输浮窗设置已提交，但未能回读实际值；界面保持上次确认状态", "error");
          return;
        }
        operationHistoryLoaded = false;
        setControlFeedback(control, "saved", "已保存");
        showToast("传输浮窗与撤销设置已保存");
      } catch (error) {
        const backendConfig = await loadConfig();
        if (!backendConfig && currentConfig) renderConfig(currentConfig);
        setControlFeedback(control, "error", "设置未生效，已恢复");
        showToast(`传输浮窗设置未生效，已恢复：${String(error)}`, "error");
      } finally {
        setControlBusy(control, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}

Object.keys(progressDisplayFields).forEach((id) => {
  element<HTMLInputElement>(id).addEventListener("change", (event) => {
    saveProgressDisplay(event.currentTarget as HTMLInputElement);
  });
});

function saveUndoHistorySettings(control: HTMLInputElement | HTMLSelectElement): void {
  if (!currentConfig || busyControls.has(control)) return;
  const change = control instanceof HTMLSelectElement
    ? { retentionDays: Number.parseInt(control.value, 10) }
    : { historyLimit: normalizeIntegerSetting(control.value, 10, 10_000, 1000) };
  if (change.historyLimit !== undefined) control.value = String(change.historyLimit);
  setControlBusy(control, true);
  setControlFeedback(control, "saving", "正在保存");
  void historySettingsSaveQueue.enqueue(async () => {
      try {
        const cleanupWarning: string | null = await invoke("save_undo_history_settings", change);
        operationHistoryLoaded = false;
        const saved = await loadConfig();
        if (!saved) {
          setControlFeedback(control, "error", "规则已保存，回读待确认");
          showToast(`撤销记录保留规则已保存，暂时无法回读${cleanupWarning ? `；${cleanupWarning}` : ""}`, "error");
          return;
        }
        if (cleanupWarning) {
          setControlFeedback(control, "error", "规则已保存，清理未完成");
          showToast(`撤销记录保留规则已保存；${cleanupWarning}`, "error");
          return;
        }
        setControlFeedback(control, "saved", "已保存");
        showToast("保留规则已保存，已清理的记录将无法再用于撤销");
        if (operationHistoryLoaded) void loadOperationHistory();
      } catch (error) {
        await loadConfig();
        setControlFeedback(control, "error", "未能确认保存");
        showToast(`撤销记录保留规则未能确认保存：${String(error)}`, "error");
      } finally {
        setControlBusy(control, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}

element<HTMLSelectElement>("undo-retention-days").addEventListener("change", (event) => {
  saveUndoHistorySettings(event.currentTarget as HTMLSelectElement);
});
element<HTMLInputElement>("undo-history-limit").addEventListener("change", (event) => {
  saveUndoHistorySettings(event.currentTarget as HTMLInputElement);
});

function saveAppearance(
  mode: ThemeMode,
  accent: string,
  material: GlassMaterialMode,
  frostPercent: number,
  jellyEnabled: boolean,
  jellyStrength: number,
): void {
  const normalizedFrost = Math.min(100, Math.max(0, Math.round(frostPercent || 0)));
  const normalizedJellyStrength = Math.min(100, Math.max(0, Math.round(jellyStrength || 0)));
  const experimental = liquidGlassExperimental;
  const revision = ++appearanceSaveRevision;
  pendingAppearance = {
    mode,
    accent,
    material,
    frostPercent: normalizedFrost,
    jellyEnabled,
    jellyStrength: normalizedJellyStrength,
  };
  applyAppearance(mode, accent, material, normalizedFrost, jellyEnabled, normalizedJellyStrength);
  appearanceSaveQueue = appearanceSaveQueue
    .catch(() => undefined)
    .then(async () => {
      try {
        await invoke("save_appearance", {
          themeMode: mode,
          accentColor: accent,
          glassMaterial: material,
          glassFrostPercent: normalizedFrost,
          liquidGlassExperimental: experimental,
          jellyInteractionsEnabled: jellyEnabled,
          jellyElasticityPercent: normalizedJellyStrength,
        });
        if (revision === appearanceSaveRevision) {
          if (currentConfig) {
            currentConfig.theme_mode = mode;
            currentConfig.accent_color = accent;
            currentConfig.glass_material = material;
            currentConfig.glass_frost_percent = normalizedFrost;
            currentConfig.liquid_glass_experimental = experimental;
            currentConfig.jelly_interactions_enabled = jellyEnabled;
            currentConfig.jelly_elasticity_percent = normalizedJellyStrength;
          }
          pendingAppearance = null;
          showToast("外观设置已应用");
        }
      } catch (error) {
        if (revision === appearanceSaveRevision) {
          pendingAppearance = null;
          showToast(`外观设置未生效：${String(error)}`, "error");
          await loadConfig();
        }
      }
    });
}

element<HTMLSelectElement>("theme-mode").addEventListener("change", (event) => {
  const mode = (event.currentTarget as HTMLSelectElement).value as ThemeMode;
  saveAppearance(
    mode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
document.querySelectorAll<HTMLButtonElement>(".color-swatch").forEach((button) => {
  button.addEventListener("click", () => saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    button.dataset.color!,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  ));
});
element<HTMLInputElement>("custom-accent").addEventListener("input", (event) => {
  applyAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    (event.currentTarget as HTMLInputElement).value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLInputElement>("custom-accent").addEventListener("change", (event) => {
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    (event.currentTarget as HTMLInputElement).value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLSelectElement>("glass-material").addEventListener("change", (event) => {
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    (event.currentTarget as HTMLSelectElement).value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLInputElement>("liquid-glass-experimental").addEventListener("change", (event) => {
  liquidGlassExperimental = (event.currentTarget as HTMLInputElement).checked;
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
document.querySelectorAll<HTMLButtonElement>("[data-material-guide]").forEach((guide) => {
  guide.addEventListener("click", () => {
    const material = guide.dataset.materialGuide;
    if (material !== "liquid" && material !== "liquid_frosted" && material !== "frosted") return;
    const materialSelect = element<HTMLSelectElement>("glass-material");
    materialSelect.value = material;
    refreshStyledSelects();
    saveAppearance(
      element<HTMLSelectElement>("theme-mode").value as ThemeMode,
      element<HTMLInputElement>("custom-accent").value,
      material,
      Number(element<HTMLInputElement>("glass-frost-percent").value),
      element<HTMLInputElement>("jelly-interactions-enabled").checked,
      Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
    );
  });
});
element<HTMLInputElement>("glass-frost-percent").addEventListener("input", (event) => {
  applyAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number((event.currentTarget as HTMLInputElement).value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLInputElement>("glass-frost-percent").addEventListener("change", (event) => {
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number((event.currentTarget as HTMLInputElement).value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLInputElement>("jelly-interactions-enabled").addEventListener("change", (event) => {
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    (event.currentTarget as HTMLInputElement).checked,
    Number(element<HTMLInputElement>("jelly-elasticity-percent").value),
  );
});
element<HTMLInputElement>("jelly-elasticity-percent").addEventListener("input", (event) => {
  applyAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number((event.currentTarget as HTMLInputElement).value),
  );
});
element<HTMLInputElement>("jelly-elasticity-percent").addEventListener("change", (event) => {
  saveAppearance(
    element<HTMLSelectElement>("theme-mode").value as ThemeMode,
    element<HTMLInputElement>("custom-accent").value,
    element<HTMLSelectElement>("glass-material").value as GlassMaterialMode,
    Number(element<HTMLInputElement>("glass-frost-percent").value),
    element<HTMLInputElement>("jelly-interactions-enabled").checked,
    Number((event.currentTarget as HTMLInputElement).value),
  );
});

function setEngineSwitchVisual(target: EngineMode | null): void {
  const fastCopyButton = element<HTMLButtonElement>("engine-fastcopy");
  const nativeButton = element<HTMLButtonElement>("engine-native");
  const choice = element<HTMLElement>("engine-choice");
  choice.classList.toggle("is-switching", target !== null);
  choice.setAttribute("aria-busy", String(target !== null));
  for (const [button, mode] of [[fastCopyButton, "fastcopy"], [nativeButton, "native"]] as const) {
    const busy = target === mode;
    button.classList.toggle("is-switching", busy);
    if (busy) button.setAttribute("aria-busy", "true");
    else button.removeAttribute("aria-busy");
    if (target) {
      const selected = target === mode;
      button.classList.toggle("is-selected", selected);
      button.setAttribute("aria-checked", String(selected));
    }
  }
  if (target) {
    element<HTMLElement>(target === "fastcopy" ? "engine-fastcopy-state" : "engine-native-state").textContent = "正在切换";
    element<HTMLElement>("engine-state-title").textContent = target === "fastcopy"
      ? "正在恢复 FluentCopy 接管与 Explorer 桥接"
      : "正在安全交还 Windows";
    element<HTMLElement>("engine-state-detail").textContent = "设置已提交，正在读取后台实际状态；你仍可选择另一个引擎，最后一次选择会生效。";
  }
}

async function applyEngineMode(mode: EngineMode): Promise<void> {
  try {
    while (bridgeMutationPending) await sleep(50);
    const previousStatus = await invoke<RuntimeStatus>("get_runtime_status");
    await invoke("set_engine_mode", { mode });
    const savedConfig = await invoke<AppConfig>("get_config");
    const shouldRun = bridgeShouldRun({
      appEnabled: savedConfig.app_enabled,
      engineMode: savedConfig.engine_mode,
      bridgePreferenceEnabled: savedConfig.explorer_shell_hook_enabled,
    });
    const status = await waitForShellBridge(
      shouldRun,
      shouldRun && !previousStatus.explorer_shell_hook_ready ? 3500 : 250,
    );
    configRequestRevision += 1;
    runtimeRequestRevision += 1;
    currentRuntimeStatus = status;
    currentConfig = savedConfig;
    renderConfig(savedConfig);
    setRuntimeCard(runtimeVisualState(status), status);
    const presentation = enginePresentation(savedConfig, status);
    showToast(engineChangeMessage(mode, presentation));
  } catch (error) {
    const savedConfig = await loadConfig();
    await loadRuntimeStatus();
    const actual = savedConfig
      ? enginePresentation(savedConfig, currentRuntimeStatus).actualEngineLabel
      : "暂未确认";
    showToast(`引擎切换未完成，已回读实际状态：${actual}。${String(error)}`, "error");
  }
}

function requestEngine(mode: EngineMode): void {
  requestedEngineMode = mode;
  setEngineSwitchVisual(mode);
  if (engineSwitchRunner) return;

  engineSwitchRunner = (async () => {
    while (requestedEngineMode) {
      const nextMode = requestedEngineMode;
      requestedEngineMode = null;
      setEngineSwitchVisual(nextMode);
      await applyEngineMode(nextMode);
    }
  })().finally(() => {
    engineSwitchRunner = null;
    setEngineSwitchVisual(null);
    if (currentConfig) renderEnginePresentation(enginePresentation(currentConfig, currentRuntimeStatus));
    if (requestedEngineMode) requestEngine(requestedEngineMode);
  });
}

element<HTMLButtonElement>("engine-fastcopy").addEventListener("click", () => requestEngine("fastcopy"));
element<HTMLButtonElement>("engine-native").addEventListener("click", () => requestEngine("native"));

function setProfileControlsBusy(
  busy: boolean,
  trigger: HTMLButtonElement | HTMLInputElement,
): void {
  const profileControlledIds = [
    "extreme-speed-enabled", "conflict-policy", "close-to-tray", "show-progress-window",
    "progress-completion-policy", "progress-window-min-mb", "progress-window-grace-ms",
    "progress-completion-delay", "show-speed-graph", "show-eta", "show-speed-delta",
    "show-file-rate", "show-current-item", "remember-progress-details", "cancel-confirmation",
    "safe-undo-enabled", "progress-graph-window", "bufsize", "disk-mode", "speed-mode",
    "low-io", "verify", "copy-acl", "copy-stream", "copy-reparse",
    "destination-preflight-enabled", "shell-refresh-enabled", "exact-progress-enabled",
  ];
  const controls = new Set<HTMLInputElement | HTMLSelectElement | HTMLButtonElement>([
    ...document.querySelectorAll<HTMLButtonElement>("[data-profile]"),
    ...profileControlledIds.map((id) => element<HTMLInputElement | HTMLSelectElement>(id)),
    trigger,
  ]);
  controls.forEach((control) => setControlBusy(control, busy));
  const profileState = element<HTMLElement>("profile-save-state");
  if (busy) {
    setControlFeedback(trigger, "saving", "正在保存");
    profileState.dataset.tone = "saving";
    profileState.textContent = "正在应用并确认…";
  }
}

async function applyProfile(profile: PerformanceProfile, trigger: HTMLButtonElement | HTMLInputElement): Promise<void> {
  if (profileMutationPending || busyControls.has(trigger)) return;
  profileMutationPending = true;
  profileSaveWarning = null;
  setProfileControlsBusy(true, trigger);
  try {
    await Promise.all([
      backgroundSaveQueue.wait(),
      toggleSaveQueue.wait(),
      fastCopySaveQueue.wait(),
      progressDisplaySaveQueue.wait(),
      conflictSaveQueue.wait(),
    ]);
    await invoke("apply_performance_profile", { profile });
    const savedConfig = await loadConfig();
    if (!savedConfig) {
      if (currentConfig) renderConfig(currentConfig);
      profileSaveWarning = "结果待确认 · 保持上次状态";
      setControlFeedback(trigger, "error", "保存结果待确认");
      showToast("传输策略已提交，但未能回读实际值；界面保持上次确认状态", "error");
      return;
    }
    setControlFeedback(trigger, "saved", "已保存");
    showToast(profile === "maximum_speed"
      ? "极速传输已开启：撤销记录、校验和完成刷新已按预设关闭"
      : "传输策略预设已完整应用");
  } catch (error) {
    const backendConfig = await loadConfig();
    if (!backendConfig && currentConfig) renderConfig(currentConfig);
    profileSaveWarning = "未保存 · 已恢复";
    setControlFeedback(trigger, "error", "设置未生效，已恢复");
    showToast(`传输策略未生效，已恢复：${String(error)}`, "error");
  } finally {
    setProfileControlsBusy(false, trigger);
    profileMutationPending = false;
    if (currentConfig) renderConfig(currentConfig);
  }
}

document.querySelectorAll<HTMLButtonElement>("[data-profile]").forEach((button) => {
  button.addEventListener("click", () => {
    void applyProfile(button.dataset.profile as PerformanceProfile, button);
  });
});

element<HTMLInputElement>("extreme-speed-enabled").addEventListener("change", (event) => {
  const input = event.currentTarget as HTMLInputElement;
  void applyProfile(input.checked ? "maximum_speed" : "balanced", input);
});

function saveConflictPolicy(select: HTMLSelectElement): void {
  if (busyControls.has(select)) return;
  const previousPolicy = conflictPolicyControlValue(currentConfig?.conflict_policy ?? "auto");
  const selectedPolicy = select.value as ConflictPolicy;
  setControlFeedback(select, "saving", "正在保存");
  setControlBusy(select, true);
  void conflictSaveQueue.enqueue(async () => {
      try {
        await invoke("set_conflict_policy", { policy: selectedPolicy });
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          select.value = previousPolicy;
          refreshStyledSelects();
          setControlFeedback(select, "error", "保存结果待确认");
          showToast("冲突策略已提交，但未能回读实际值；界面保持上次确认状态", "error");
          return;
        }
        setControlFeedback(select, "saved", "已保存");
        showToast(selectedPolicy === "ask_app"
          ? "已选择每次询问：同名时使用 FluentCopy 应用内窗口"
          : selectedPolicy === "replace"
            ? "已选择替换。替换或合并后，原有目标无法自动还原"
            : selectedPolicy === "skip"
              ? "冲突项目会被跳过，其余项目继续由 FluentCopy 传输"
              : "同名冲突策略已保存");
      } catch (error) {
        const backendConfig = await loadConfig();
        if (!backendConfig) {
          select.value = previousPolicy;
          refreshStyledSelects();
        }
        setControlFeedback(select, "error", "设置未生效，已恢复");
        showToast(`冲突策略未生效，已恢复：${String(error)}`, "error");
      } finally {
        setControlBusy(select, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}

element<HTMLSelectElement>("conflict-policy").addEventListener("change", (event) => {
  saveConflictPolicy(event.currentTarget as HTMLSelectElement);
});

const fastCopyFields = {
  bufsize: "bufsize",
  verify: "verify",
  "disk-mode": "diskMode",
  "speed-mode": "speedMode",
  "low-io": "lowIo",
  "copy-acl": "acl",
  "copy-stream": "stream",
  "copy-reparse": "reparse",
} as const;

function saveFastCopyOptions(control: HTMLInputElement | HTMLSelectElement): void {
  if (!currentConfig || busyControls.has(control)) return;
  const id = control.id as keyof typeof fastCopyFields;
  let value: string | number | boolean = control instanceof HTMLSelectElement ? control.value : control.checked;
  if (id === "bufsize") {
    value = normalizeIntegerSetting(control.value, 0, 4096, 0);
    control.value = String(value);
  }
  const change = { [fastCopyFields[id]]: value };
  setControlFeedback(control, "saving", "正在保存");
  setControlBusy(control, true);

  void fastCopySaveQueue.enqueue(async () => {
      try {
        await invoke("save_fastcopy_options", change);
        const savedConfig = await loadConfig();
        if (!savedConfig) {
          if (currentConfig) renderConfig(currentConfig);
          setControlFeedback(control, "error", "保存结果待确认");
          showToast("FastCopy 参数已提交，但未能回读实际值；界面保持上次确认状态", "error");
          return;
        }
        setControlFeedback(control, "saved", "已保存");
        showToast("FastCopy 参数已保存");
      } catch (error) {
        const backendConfig = await loadConfig();
        if (!backendConfig && currentConfig) renderConfig(currentConfig);
        setControlFeedback(control, "error", "设置未生效，已恢复");
        showToast(`FastCopy 参数未生效，已恢复：${String(error)}`, "error");
      } finally {
        setControlBusy(control, false);
        if (currentConfig) renderConfig(currentConfig);
      }
    });
}
Object.keys(fastCopyFields).forEach((id) => {
  element<HTMLInputElement | HTMLSelectElement>(id).addEventListener("change", (event) => {
    saveFastCopyOptions(event.currentTarget as HTMLInputElement | HTMLSelectElement);
  });
});

const detectFastCopy = element<HTMLButtonElement>("redetect-fastcopy");
const resetFastCopy = element<HTMLButtonElement>("reset-fastcopy-path");
const openFastCopy = element<HTMLButtonElement>("open-fastcopy-settings");
const detectionResult = element<HTMLElement>("fastcopy-result");
let detecting = false;

function renderFastCopy(status: RuntimeStatus | null): void {
  const available = !!status?.fastcopy_available;
  const configured = status?.fastcopy_configured_path;
  const path = status?.fastcopy_path;
  const detail = element("fastcopy-detail");
  const location = element("fastcopy-location");
  const description = !status ? "尚未取得扩展状态，可重新检测。"
    : available ? "已检测到 FastCopy，可用于普通复制。"
    : configured ? "指定位置未提供可用的 FastCopy。可恢复自动查找，或继续使用内置方式。"
    : "无需安装即可使用内置方式。已有 FastCopy 时，可重新检测。";
  const reason = status?.fastcopy_error;
  const text = reason ? description + " " + reason : description;
  if (detail.textContent !== text) detail.textContent = text;
  const paths = [
    configured ? "指定路径 · " + configured : "",
    path && path !== configured ? (available ? "后台程序 · " : "检测位置 · ") + path : "",
  ].filter(Boolean).join("\n");
  if (location.textContent !== paths) location.textContent = paths;
  location.hidden = !paths;
  resetFastCopy.hidden = !configured;
  resetFastCopy.disabled = detecting || !!status?.startup_warning || !!status?.config_restore_pending_restart;
  detectFastCopy.disabled = !isDesktop || detecting;
  openFastCopy.hidden = !available;
  const hint = element("copy-routing-hint");
  const routingText = available
    ? "仅影响可选两种方式的普通复制。下一笔优先，入队后生效。移动、提权和同名改名会保留选择。退出后恢复自动。"
    : "接管后使用内置 Windows 文件操作。两种方式都可用时才应用以下偏好，保留的下一笔选择可随时取消。";
  if (hint.textContent !== routingText) hint.textContent = routingText;
  let changed = false;
  document.querySelectorAll<HTMLOptionElement>('.copy-routing option[value="fast_copy"]').forEach((option) => {
    const label = available ? "FastCopy" : "FastCopy（未启用）";
    if (option.disabled !== !available || option.textContent !== label) {
      option.disabled = !available;
      option.textContent = label;
      changed = true;
    }
  });
  if (changed) refreshStyledSelects();
}

async function checkFastCopy(reset: boolean): Promise<void> {
  if (!isDesktop || detecting || (reset && (resetFastCopy.disabled || resetFastCopy.hidden))) return;
  const original = currentRuntimeStatus?.fastcopy_configured_path;
  detecting = true;
  let cleared = false;
  try {
    detectionResult.dataset.error = "false";
    detectionResult.textContent = "";
    if (reset && !await showAppConfirm({
      title: "恢复自动查找 FastCopy？",
      message: "将清除保存的指定路径，重新查找本机安装。不会删除文件或更改接管模式。\n" + original,
      confirmLabel: "恢复自动查找",
      tone: "normal",
    })) return;
    if (reset && (original !== currentRuntimeStatus?.fastcopy_configured_path || currentRuntimeStatus?.startup_warning)) {
      throw new Error("配置已变化，请重新检测后再确认。");
    }
    renderFastCopy(currentRuntimeStatus);
    detectionResult.textContent = "正在检测本机安装…";
    ++runtimeRequestRevision;
    if (reset) {
      await invoke("reset_fastcopy_path", { expected: original });
      cleared = true;
    }
    const status = await invoke<RuntimeStatus>("get_runtime_status");
    ++runtimeRequestRevision;
    currentRuntimeStatus = status;
    setRuntimeCard(runtimeVisualState(status), status);
    if (cleared && status.fastcopy_configured_path) throw new Error("仍有指定路径，请检查设置。");
    detectionResult.textContent = "";
    showToast((cleared ? "已恢复自动查找。" : "") + (status.fastcopy_available
      ? "已检测到 FastCopy" : "检测完成，接管时使用内置 Windows 文件操作"));
    void refreshCopyRouting?.();
  } catch (error) {
    detectionResult.dataset.error = "true";
    const action = cleared ? "已提交路径重置，状态未确认" : reset ? "恢复自动查找失败" : "检测失败";
    detectionResult.textContent = action + "，请重试。" + String(error);
  } finally {
    detecting = false;
    renderFastCopy(currentRuntimeStatus);
    if (document.activeElement === document.body && detectFastCopy.closest(".page.active")) detectFastCopy.focus({ preventScroll: true });
  }
}

detectFastCopy.addEventListener("click", () => { void checkFastCopy(false); });
resetFastCopy.addEventListener("click", () => { void checkFastCopy(true); });
openFastCopy.addEventListener("click", async () => {
  try { await invoke("open_fastcopy_settings"); }
  catch (error) {
    showToast("无法打开 FastCopy 设置，请确认图形程序已安装。" + String(error), "error");
    void loadRuntimeStatus();
  }
});

function renderBlacklist(paths: string[]): void {
  const container = element<HTMLDivElement>("blacklist");
  container.replaceChildren();
  if (!paths.length) {
    const empty = document.createElement("div");
    empty.className = "rule-empty";
    empty.textContent = "没有回退路径，普通磁盘文件默认使用 FluentCopy";
    container.appendChild(empty);
    return;
  }
  paths.forEach((path) => {
    const row = document.createElement("div");
    row.className = "rule-row";
    const code = document.createElement("code");
    code.textContent = path;
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "icon-button";
    remove.setAttribute("aria-label", `删除 ${path}`);
    remove.innerHTML = '<svg viewBox="0 0 16 16" width="16" height="16" role="img" aria-label="删除"><path d="m4 4 8 8m0-8-8 8" fill="none" stroke="currentColor" stroke-width="1.3" /></svg>';
    remove.addEventListener("click", async () => {
      setControlBusy(remove, true);
      try {
        await invoke("remove_blacklist", { path });
        await loadConfig();
        showToast("回退路径已删除");
      }
      catch (error) { showToast(`删除路径未生效：${String(error)}`, "error"); }
      finally { setControlBusy(remove, false); }
    });
    row.append(code, remove);
    container.appendChild(row);
  });
}

async function addBlacklistRule(): Promise<void> {
  const input = element<HTMLInputElement>("new-blacklist");
  const button = element<HTMLButtonElement>("add-blacklist");
  const path = input.value.trim();
  if (!path) return;
  setControlBusy(input, true);
  setControlBusy(button, true);
  try {
    await invoke("add_blacklist", { path });
    input.value = "";
    await loadConfig();
    showToast("回退路径已添加");
  } catch (error) { showToast(`添加路径未生效：${String(error)}`, "error"); }
  finally {
    setControlBusy(input, false);
    setControlBusy(button, false);
  }
}

element<HTMLButtonElement>("add-blacklist").addEventListener("click", () => {
  void addBlacklistRule();
});
element<HTMLInputElement>("new-blacklist").addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    void addBlacklistRule();
  }
});

type RuntimeVisualState = "ready" | "warning" | "paused" | "starting";

function renderRuntimeIdentity(status: RuntimeStatus): void {
  const presentation = runtimeIdentityPresentation({
    runningVersion: status.running_version ?? null,
    runningExecutable: status.running_executable ?? null,
    processElevated: status.process_elevated ?? null,
    processElevationError: status.process_elevation_error ?? null,
  });
  const restart = administratorRestartOverlay(presentation.guidance, adminRestartState);
  element<HTMLElement>("runtime-running-version").textContent = presentation.version;
  element<HTMLElement>("runtime-running-executable").textContent = presentation.executable;
  element<HTMLElement>("runtime-elevation").textContent = presentation.elevation;
  element<HTMLElement>("runtime-elevation-guidance").textContent = restart.guidance;
  element<HTMLElement>("safety-running-version").textContent = presentation.version;
  element<HTMLElement>("safety-running-executable").textContent = presentation.executable;
  element<HTMLElement>("safety-elevation").textContent = presentation.elevation;
  element<HTMLElement>("safety-elevation-guidance").textContent = restart.guidance;
  ["restart-admin", "safety-restart-admin"].forEach((id) => {
    const button = element<HTMLButtonElement>(id);
    button.hidden = !presentation.canRestartElevated && adminRestartState === "idle";
    button.disabled = restart.busy;
    button.textContent = restart.buttonLabel;
    if (restart.busy) button.setAttribute("aria-busy", "true");
    else button.removeAttribute("aria-busy");
  });
}

async function restartAsAdministrator(): Promise<void> {
  if (adminRestartState !== "idle") return;
  adminRestartState = "requesting";
  if (currentRuntimeStatus) renderRuntimeIdentity(currentRuntimeStatus);
  try {
    const accepted = await invoke<boolean | null>("restart_as_administrator");
    if (accepted === false) throw new Error("用户取消了管理员授权");
    adminRestartState = "handoff";
    if (currentRuntimeStatus) renderRuntimeIdentity(currentRuntimeStatus);
  } catch (error) {
    adminRestartState = "idle";
    if (currentRuntimeStatus) renderRuntimeIdentity(currentRuntimeStatus);
    showToast(`管理员重启未完成，当前应用继续运行：${String(error)}`, "error");
  }
}

function runtimeVisualState(status: RuntimeStatus): RuntimeVisualState {
  if (!status.service_ready && status.service_error) return "warning";
  if (!status.app_enabled) return "paused";
  if (!status.service_ready) return "starting";
  if (status.engine_mode === "native") return "ready";
  return status.explorer_shell_hook_ready && !status.explorer_shell_hook_error ? "ready" : "warning";
}

function renderConfigRecovery(status: RuntimeStatus): void {
  if (status.config_restore_pending_restart) configRecovery = { phase: "restart-required" };
  const { phase } = configRecovery;
  const error = configRecovery.phase === "idle" ? configRecovery.error : undefined;
  const warning = status.startup_warning;
  const banner = element("config-recovery");
  banner.hidden = !warning && phase === "idle";
  if (banner.hidden) return;

  const title = element("config-recovery-title");
  const titleText = phase === "restart-required" ? "已恢复上次配置，等待重启" : "配置读取失败";
  if (title.textContent !== titleText) title.textContent = titleText;
  const originalWarning = element("config-recovery-warning");
  originalWarning.hidden = !warning;
  if (originalWarning.textContent !== (warning ?? "")) originalWarning.textContent = warning ?? "";

  const statusLine = element("config-recovery-status");
  const message = phase === "restart-required" ? configRestartMessage
    : phase === "restoring" ? "正在恢复上次配置…"
    : phase === "confirming" ? "恢复后会保留原配置文件。请确认使用上次保存的配置。"
    : error ?? "Explorer 接管已暂停。可以尝试恢复上次保存的配置。";
  statusLine.toggleAttribute("data-error", !!error);
  if (statusLine.textContent !== message) statusLine.textContent = message;

  const open = element<HTMLButtonElement>("config-recovery-open");
  const cancel = element<HTMLButtonElement>("config-recovery-cancel");
  const confirm = element<HTMLButtonElement>("config-recovery-confirm");
  const active = document.activeElement;
  open.hidden = phase !== "idle";
  cancel.hidden = phase !== "confirming";
  confirm.hidden = phase !== "confirming";
  if ((open.hidden && active === open) || (cancel.hidden && active === cancel) || (confirm.hidden && active === confirm)) {
    const nextFocus = phase === "confirming" ? cancel : phase === "idle" ? open : statusLine;
    nextFocus.focus({ preventScroll: true });
  }
}

async function restorePreviousConfig(): Promise<void> {
  if (configRecovery.phase !== "confirming" || !currentRuntimeStatus?.startup_warning) return;
  configRecovery = { phase: "restoring" };
  renderConfigRecovery(currentRuntimeStatus);
  try {
    await invoke<void>("restore_previous_config");
  } catch (error) {
    if (currentRuntimeStatus?.config_restore_pending_restart) return;
    const reason = typeof error === "string" ? error.trim() : error instanceof Error ? error.message.trim() : "";
    configRecovery = { phase: "idle", error: reason ? `未能恢复上次配置：${reason}` : "未能恢复上次配置，请重试。" };
    renderConfigRecovery(currentRuntimeStatus);
    if (document.activeElement === element("config-recovery-status")) {
      element("config-recovery-open").focus({ preventScroll: true });
    }
    return;
  }
  configRecovery = { phase: "restart-required" };
  setRuntimeCard(runtimeVisualState(currentRuntimeStatus), currentRuntimeStatus);
  void loadRuntimeStatus();
}

function setRuntimeCard(state: RuntimeVisualState, status: RuntimeStatus): void {
  renderConfigRecovery(status);
  const restartRequired = configRecovery.phase === "restart-required";
  const startupHint = element<HTMLElement>("autostart-system-status");
  const startupMessage = status.autostart_blocked_by_windows
    ? "Windows 已在启动应用中关闭 FluentCopy。可在 Windows 设置 → 应用 → 启动中重新开启。"
    : "登录 Windows 后启动 FluentCopy，由 Windows 的启动应用设置管理。";
  if (startupHint.textContent !== startupMessage) startupHint.textContent = startupMessage;
  const presentation = currentConfig ? enginePresentation(currentConfig, status) : null;
  const visualState = restartRequired || status.explorer_pause_message ? "paused" : presentation?.tone ?? state;
  const card = element<HTMLElement>("runtime-card");
  card.className = `pulse-card is-${visualState}`;
  element<HTMLElement>("runtime-title").textContent = restartRequired || status.explorer_pause_message ? "Explorer 接管已暂停" : presentation?.summaryTitle
    ?? (state === "ready" ? "后台接管运行正常" : state === "paused" ? "后台接管已暂停" : state === "warning" ? "部分组件需要处理" : "正在启动后台服务");
  element<HTMLElement>("runtime-detail").textContent = restartRequired ? "已恢复上次配置，等待重启。" : status.explorer_pause_message ?? presentation?.summaryDetail ?? status.detail;
  renderFastCopy(status);
  const path = element<HTMLElement>("runtime-path");
  const pathHint = status.fastcopy_error ? "可选扩展的检测详情见「复制引擎」。" : "";
  if (path.textContent !== pathHint) path.textContent = pathHint;
  const nativeMode = status.engine_mode === "native";
  const coverageLabel = bridgeCoverageLabel(status.explorer_shell_hook_ready, status.explorer_bridge_coverage);
  element<HTMLElement>("metric-explorer").textContent = restartRequired || status.explorer_pause_message ? "已暂停" : presentation?.bridgeStatusLabel
    ?? (nativeMode && status.explorer_bridge_stop_confirmed !== false ? "原生模式" : coverageLabel);
  element<HTMLElement>("metric-engine").textContent = restartRequired || status.explorer_pause_message
    ? "接管暂停" : presentation?.tone === "ready" && presentation.fastCopySelected
      ? status.fastcopy_available ? "内置 + FastCopy" : "内置 Windows"
      : presentation?.actualEngineLabel ?? "待确认";
  element<HTMLElement>("metric-tasks").textContent = String(status.active_tasks);
  element<HTMLElement>("safety-hook").textContent = restartRequired ? "已暂停，等待重启" : status.explorer_pause_message ? "等待 Explorer 恢复" : presentation?.bridgeStatusLabel
    ?? (nativeMode && status.explorer_bridge_stop_confirmed !== false ? "按设置停用" : coverageLabel);
  element<HTMLElement>("safety-service").textContent = status.service_ready ? "运行正常" : "未就绪";
  element<HTMLElement>("safety-tasks").textContent = String(status.active_tasks);
  element<HTMLElement>("safety-error").textContent = restartRequired ? configRestartMessage : status.service_error ?? status.explorer_pause_message ?? (status.startup_warning
    ? `配置文件损坏或不可读，已安全暂停接管：${status.startup_warning}`
    : status.explorer_shell_hook_error ?? "当前没有 Explorer 桥接错误。");
  renderRuntimeIdentity(status);
  const count = element<HTMLElement>("active-task-count");
  count.textContent = String(status.active_tasks);
  count.hidden = status.active_tasks === 0;
  if (currentConfig && presentation) renderEnginePresentation(presentation);
  const runtimeControls = runtimeControlReadback({
    appEnabled: status.app_enabled,
    autostartEnabled: status.autostart_enabled,
    startMinimized: status.start_minimized,
    explorerShellHookEnabled: status.explorer_shell_hook_enabled,
    copyInterceptionEnabled: status.copy_interception_enabled,
    moveInterceptionEnabled: status.move_interception_enabled,
    pasteInterceptionEnabled: status.paste_interception_enabled,
  });
  for (const [id, checked] of Object.entries(runtimeControls)) setChecked(id, checked);
}

element("config-recovery-open").addEventListener("click", () => {
  if (configRecovery.phase !== "idle" || !currentRuntimeStatus?.startup_warning) return;
  configRecovery = { phase: "confirming" };
  renderConfigRecovery(currentRuntimeStatus);
});
element("config-recovery-cancel").addEventListener("click", () => {
  if (configRecovery.phase !== "confirming" || !currentRuntimeStatus) return;
  configRecovery = { phase: "idle" };
  renderConfigRecovery(currentRuntimeStatus);
});
element("config-recovery-confirm").addEventListener("click", () => { void restorePreviousConfig(); });
element<HTMLButtonElement>("restart-admin").addEventListener("click", () => { void restartAsAdministrator(); });
element<HTMLButtonElement>("safety-restart-admin").addEventListener("click", () => { void restartAsAdministrator(); });

function runtimeDiagnosticsText(status: RuntimeStatus): string {
  const state = (value: boolean | null | undefined, on: string, off: string) =>
    value == null ? "未知" : value ? on : off;
  const startup = status.autostart_blocked_by_windows ? "Windows 已禁用"
    : state(status.autostart_enabled, "已启用", "已关闭");
  const coverage = status.explorer_bridge_coverage;
  const stopRequested = !bridgeShouldRun({
    appEnabled: status.app_enabled,
    engineMode: status.engine_mode,
    bridgePreferenceEnabled: status.explorer_shell_hook_enabled ?? true,
  });
  const bridge = status.explorer_pause_message ? "已暂停，等待 Explorer"
    : stopRequested && status.explorer_bridge_stop_confirmed === true ? "已确认停用"
    : bridgeCoverageLabel(status.explorer_shell_hook_ready, coverage);
  const fallback = safetyFallbackLabel({
    appEnabled: status.app_enabled,
    engineMode: status.engine_mode,
    bridgePreferenceEnabled: status.explorer_shell_hook_enabled,
    serviceReady: status.service_ready,
    fastCopyAvailable: status.fastcopy_available,
    bridgeReady: status.explorer_shell_hook_ready,
    bridgeCoverage: coverage,
    bridgeStopConfirmed: status.explorer_bridge_stop_confirmed,
    bridgeError: status.explorer_shell_hook_error,
    failOpenToWindows: status.fail_open_to_windows,
  });
  // A fixed-field summary keeps paths and raw errors in the local panel.
  return [
    "FluentCopy 运行诊断",
    "采集时间 " + new Date().toISOString(),
    "正在运行的版本 " + (status.running_version ?? "未知"),
    "构建标识 " + (status.running_build_id ?? "未知"),
    "运行权限 " + state(status.process_elevated, "管理员", "标准用户"),
    "接管模式 " + (status.engine_mode === "native" ? "Windows 原生" : "FluentCopy"),
    "接管总开关 " + state(status.app_enabled, "开启", "关闭"),
    "后台服务 " + state(status.service_ready, "已就绪", "未就绪"),
    "本地服务错误 " + (status.service_error ? "有" : "无"),
    "FluentCopy 内置 Windows 文件操作 " + state(status.service_ready, "服务就绪", "等待服务"),
    "可选 FastCopy " + (status.fastcopy_available ? "已检测到" : status.fastcopy_error ? "检测异常" : "未启用"),
    "Explorer 桥接 " + bridge,
    "Explorer 桥接错误 " + (status.explorer_shell_hook_error ? "有" : "无"),
    "配置读取错误 " + (status.startup_warning ? "有" : "无"),
    "新操作回退状态 " + fallback,
    "登录启动 " + startup,
    "活动任务 " + status.active_tasks,
  ].join("\n");
}

const diagnosticsButton = element<HTMLButtonElement>("copy-runtime-diagnostics");
const diagnosticsText = element<HTMLTextAreaElement>("runtime-diagnostics-text");
element("runtime-diagnostics").hidden = !isDesktop;
diagnosticsButton.addEventListener("click", async () => {
  setControlBusy(diagnosticsButton, true);
  diagnosticsText.hidden = true;
  diagnosticsText.value = "";
  try {
    const status = await invoke<RuntimeStatus>("get_runtime_status");
    const summary = runtimeDiagnosticsText(status);
    try {
      await navigator.clipboard.writeText(summary);
      showToast("诊断摘要已复制");
    } catch {
      diagnosticsText.value = summary;
      diagnosticsText.hidden = false;
      diagnosticsText.focus();
      diagnosticsText.select();
      showToast("可以手动复制已选中的诊断摘要");
    }
  } catch {
    showToast("无法读取当前诊断状态，请稍后再试", "error");
  } finally {
    setControlBusy(diagnosticsButton, false);
  }
});

async function loadRuntimeStatus(): Promise<void> {
  if (detecting && detectFastCopy.disabled) return;
  if (!isDesktop) {
    const status: RuntimeStatus = {
      detail: "请双击 FluentCopy.exe 打开桌面控制面板。",
      service_ready: false,
      app_enabled: false,
      engine_mode: "native",
      fastcopy_path: null,
      explorer_paste_ready: false,
      explorer_shell_hook_ready: false,
      explorer_shell_hook_error: null,
      fastcopy_available: false,
      startup_warning: null,
      active_tasks: 0,
    };
    setRuntimeCard("warning", status);
    return;
  }
  const revision = ++runtimeRequestRevision;
  try {
    const status = await invoke<RuntimeStatus>("get_runtime_status");
    if (revision !== runtimeRequestRevision) return;
    currentRuntimeStatus = status;
    setRuntimeCard(runtimeVisualState(status), status);
  } catch (error) {
    if (revision !== runtimeRequestRevision) return;
    if (!currentRuntimeStatus) renderFastCopy(null);
    showToast(`后台状态读取失败：${String(error)}`, "error");
  }
}

const statusLabels: Record<TaskStatus, string> = {
  preparing: "准备中", running: "进行中", verifying: "核验中", rolling_back: "回滚中",
  completed: "已完成", failed: "失败", cancelled: "已取消并回滚",
};
const activeTaskStatuses = new Set<TaskStatus>(["preparing", "running", "verifying", "rolling_back"]);

function taskSignature(tasks: CopyTask[]): string {
  return JSON.stringify([currentConfig?.safe_undo_enabled, tasks.map((task) => [
    task.id,
    task.status,
    stopFailures.get(task.id),
    task.journal_record_id != null && historyBlockedIds.has(task.journal_record_id),
    task.title,
    task.destination,
    task.source_count,
    task.source_preview,
    task.file_count,
    task.completed_target_stats,
    task.file_profile,
    task.verified_totals,
    task.completion_bytes_explicit,
    task.skipped_count,
    task.total_bytes,
    task.total_bytes_known,
    task.transferred_bytes,
    task.speed_bytes_per_second,
    task.progress_percent,
    task.execution,
    task.copy_choice,
    task.replacement_risk,
    task.history_action,
    task.process_id,
    task.same_volume_move,
    task.journal_record_id,
    task.can_undo,
    task.history_direction,
    task.undo_reason,
    task.status_detail,
    task.finished_at_ms,
    task.error,
  ])]);
}

function historyActionLabel(direction: HistoryDirection | null): string {
  return direction === "restore" ? "恢复传输" : "撤销";
}

async function startHistoryAction(recordId: number, button: HTMLButtonElement): Promise<void> {
  if (button.disabled || pendingHistoryRecordIds.has(recordId)) return;
  const revision = ++historyPreviewRevision;
  pendingHistoryRecordIds.add(recordId);
  button.disabled = true;
  let actionStarted = false;
  let refreshRecord = false;
  try {
    const plan = await invoke<UndoPlan>("preview_undo", { recordId });
    // A late preflight must not replace the confirmation for a newer selection.
    if (revision !== historyPreviewRevision) return;
    if (plan.conflicts.length) {
      const previous = operationHistoryCards.find(({ record }) => record.id === recordId)?.record;
      historyConflicts.set(recordId, {
        direction: plan.direction, message: historyConflictText(plan), updated: previous?.updated_at_ms,
      });
      showToast(`记录 #${recordId} 有 ${plan.conflicts.length} 处冲突，整批未执行。请在记录中核对路径。`, "error");
      refreshRecord = true;
      return;
    }
    if (historyConflicts.delete(recordId)) refreshRecord = true;
    if (!plan.actions.length) {
      showToast("这条记录当前没有可执行的文件操作", "error");
      refreshRecord = true;
      return;
    }
    const removesCopy = plan.actions.every((action) => action.kind === "remove_copy");
    const prompt = historyPrompt(plan);
    if (!await showAppConfirm({
      title: plan.direction === "restore" ? "再次执行此任务？" : "确认撤销任务？",
      message: prompt + "\n\n涉及受保护位置时，Windows 可能请求管理员授权；取消授权不会被当作撤销成功。",
      confirmLabel: plan.direction === "restore" ? "恢复传输" : "撤销",
      tone: removesCopy ? "danger" : "normal",
    }) || revision !== historyPreviewRevision) return;
    refreshRecord = true;
    await invoke("undo_operation", { recordId, expectedPlan: plan });
    // The durable journal now owns the next state transition. Do not re-enable
    // this old DOM button in `finally`: it can otherwise accept a second click
    // while the first undo is still resolving, which is exactly the stale
    // one-shot state users saw in the task list.
    actionStarted = true;
    // The journal has claimed the record, so refreshed controls can now follow
    // its durable state even when the action finishes before these reads return.
    showToast(plan.direction === "restore" ? "恢复传输已经开始" : "撤销已经开始");
  } catch (error) {
    if (!actionStarted && (refreshRecord || revision === historyPreviewRevision)) {
      refreshRecord = true;
      showToast(`记录 #${recordId} 的操作未获确认，请核对最新状态。${String(error)}`, "error");
    }
  } finally {
    pendingHistoryRecordIds.delete(recordId);
    if (!actionStarted && !refreshRecord) {
      button.disabled = false;
      const pendingHistoryButton = element<HTMLDivElement>("operation-history-list")
        .querySelector<HTMLButtonElement>(`button[data-history-pending="${recordId}"]`);
      if (pendingHistoryButton) {
        delete pendingHistoryButton.dataset.historyPending;
        pendingHistoryButton.disabled = currentConfig?.safe_undo_enabled !== true;
      }
    }
    if (refreshRecord) {
      ++historyRequestRevision;
      operationHistoryLoaded = false;
    }
    // A task card may have been replaced while confirmation was open.
    if (!actionStarted || refreshRecord) {
      taskListSignature = "";
      await Promise.allSettled([
        refreshTasks(),
        ...(!operationHistoryLoaded ? [loadOperationHistory()] : []),
      ]);
    }
    if (revision === historyPreviewRevision && button.dataset && document.activeElement === document.body) {
      const container = button.dataset.historyFocus ? element("operation-history-list") : element("task-list");
      const key = button.dataset.historyFocus
        ? `[data-history-focus="action-${recordId}"]:not(:disabled), [data-history-focus="summary-${recordId}"]`
        : `[data-task-id="${button.dataset.taskId}"][data-task-action="undo"]:not(:disabled), [data-task-id="${button.dataset.taskId}"][data-task-action="details"]`;
      container.querySelector<HTMLElement>(key)?.focus({ preventScroll: true });
    }
  }
}

function createTaskRouteNode(label: string, value: string): HTMLElement {
  const node = document.createElement("code");
  const marker = document.createElement("i"); marker.setAttribute("aria-hidden", "true");
  const caption = document.createElement("span"); caption.textContent = label;
  const path = document.createElement("b"); path.textContent = value;
  node.append(marker, caption, path);
  return node;
}

async function inspectTaskRecord(recordId: number): Promise<void> {
  const panel = element<HTMLDetailsElement>("recovery-readonly");
  panel.open = true;
  const query = element<HTMLInputElement>("history-query");
  query.value = `#${recordId}`;
  attentionFilter.setAttribute("aria-pressed", "false");
  applyOperationHistoryFilter();
  const heading = panel.querySelector("summary")!;
  heading.focus();
  if (!operationHistoryLoaded || !operationHistoryCards.some(({ record }) => record.id === recordId)) {
    await loadOperationHistory();
  }
  if (document.activeElement !== heading || !panel.open || query.value !== `#${recordId}`) return;
  const card = operationHistoryCards.find(({ record }) => record.id === recordId)?.card;
  if (!card || card.hidden) {
    if (operationHistoryLoaded) showToast(`未找到记录 #${recordId}，请核对任务详情中的路径`, "error");
    return;
  }
  card.querySelector("details")!.open = true;
  card.querySelector("summary")!.focus({ preventScroll: true });
  card.scrollIntoView({ block: "start" });
}

function appendExecutionReason(container: HTMLElement, reason: string, fallback: boolean): void {
  if (!reason) return;
  const row = document.createElement("p");
  row.className = "execution-reason";
  const label = document.createElement("span");
  label.textContent = fallback ? "回退原因" : "执行说明";
  const description = document.createElement("span");
  description.textContent = reason;
  row.append(label, description);
  container.appendChild(row);
}

function updateTaskStopButton(button: HTMLButtonElement, task: CopyTask): void {
  const pending = pendingCancelTaskIds.has(task.id);
  const state = taskCancelAvailability(task.status, pending, task.history_action, task.replacement_risk);
  button.textContent = state.label;
  button.disabled = !state.allowed;
  button.setAttribute("aria-disabled", String(button.disabled));
  if (pending) button.setAttribute("aria-busy", "true");
  else button.removeAttribute("aria-busy");
}

async function requestTaskStop(taskId: number, button: HTMLButtonElement): Promise<void> {
  const task = latestTaskStatuses.get(taskId);
  if (!task || !taskCancelAvailability(task.status, pendingCancelTaskIds.has(taskId), task.history_action).allowed) return;
  const restoreFocus = document.activeElement === button;
  pendingCancelTaskIds.add(taskId);
  updateTaskStopButton(button, task);
  let accepted = false;
  try {
    if (currentConfig?.cancel_confirmation || task.replacement_risk) {
      confirmingCancelTaskId = taskId;
      const confirmed = await confirmTransferStop(!!task.replacement_risk);
      confirmingCancelTaskId = null;
      if (!confirmed) return;
    }
    const latest = latestTaskStatuses.get(taskId);
    if (!latest || latest.replacement_risk !== task.replacement_risk
      || !taskCancelAvailability(latest.status, false, latest.history_action).allowed) return;
    await invoke("cancel_task", { id: taskId });
    accepted = true;
    await refreshTasks();
  } catch (error) {
    const message = `停止请求未获确认，请核对任务状态。\n${String(error)}`;
    stopFailures.set(taskId, message);
    showToast(message, "error");
    await refreshTasks();
  } finally {
    if (confirmingCancelTaskId === taskId) confirmingCancelTaskId = null;
    if (!accepted) {
      pendingCancelTaskIds.delete(taskId);
      const live = latestTaskStatuses.get(taskId);
      const currentButton = document.querySelector<HTMLButtonElement>(`[data-task-action="cancel"][data-task-id="${taskId}"]`);
      if (live && currentButton) {
        updateTaskStopButton(currentButton, live);
        if (restoreFocus && document.activeElement === document.body) currentButton.focus({ preventScroll: true });
      }
    }
  }
}

function renderTasks(tasks: CopyTask[]): void {
  const previous = latestTaskStatuses;
  latestTaskStatuses = new Map(tasks.map((task) => [task.id, task]));
  for (const id of stopFailures.keys()) {
    const live = latestTaskStatuses.get(id);
    if (!live || !activeTaskStatuses.has(live.status) || live.status === "rolling_back") stopFailures.delete(id);
  }
  for (const id of pendingCancelTaskIds) {
    const live = latestTaskStatuses.get(id);
    const allowed = live && taskCancelAvailability(live.status, false, live.history_action).allowed;
    if (id === confirmingCancelTaskId && (!allowed || live?.replacement_risk !== previous.get(id)?.replacement_risk)) {
      dismissAppConfirm();
    }
    if (!allowed) pendingCancelTaskIds.delete(id);
  }
  const nextSignature = taskSignature(tasks);
  if (nextSignature === taskListSignature) return;
  const container = element<HTMLDivElement>("task-list");
  const selection = window.getSelection();
  if (selection && !selection.isCollapsed && selection.anchorNode && container.contains(selection.anchorNode)) {
    return;
  }
  const focusedControl = document.activeElement instanceof HTMLElement && container.contains(document.activeElement)
    ? {
        action: document.activeElement.dataset.taskAction,
        taskId: document.activeElement.dataset.taskId,
      }
    : null;
  const openTaskIds = captureOpenTaskIds(
    container.querySelectorAll<HTMLDetailsElement>("details.task-details[data-task-id]"),
  );
  taskListSignature = nextSignature;
  const latest = tasks.find((task) => activeTaskStatuses.has(task.status) && task.status !== "preparing")
    ?? tasks.find((task) => task.status === "preparing") ?? tasks[0];
  const latestResult = latest?.status === "completed" ? skippedTransferResult(latest) : null;
  element<HTMLElement>("quick-task-label").textContent = latest
    ? `${latest.title} · ${latestResult?.title ?? replacementStatus(latest)?.label ?? statusLabels[latest.status]}` : "暂无传输";
  container.replaceChildren();
  if (!tasks.length) {
    const empty = document.createElement("div");
    empty.className = "empty-state";
    const title = document.createElement("strong"); title.textContent = "还没有复制任务";
    const copy = document.createElement("span"); copy.textContent = "在文件资源管理器中复制、移动或粘贴文件后会显示在这里。";
    empty.append(title, copy); container.appendChild(empty); return;
  }
  tasks.forEach((task) => {
    const completed = task.status === "completed";
    const risk = replacementStatus(task);
    const statusText = risk?.label ?? statusLabels[task.status];
    const result = completed ? skippedTransferResult(task) : null;
    const article = document.createElement("article");
    article.className = `task-card is-${task.status}`;
    if (result) article.dataset.result = "skipped";
    const top = document.createElement("div"); top.className = "task-card-top";
    const titleWrap = document.createElement("div");
    const title = document.createElement("strong"); title.textContent = task.title;
    const meta = document.createElement("span");
    const count = task.skipped_count && !task.completed_target_stats
      ? `${task.source_count} 个源项目 · 跳过 ${task.skipped_count} 项`
      : hasFileCount(task)
        ? `${task.file_count} 个文件` : `${task.source_count} 个源项目`;
    const execution = executionPresentation(task.execution, task.status);
    meta.textContent = `${count} · ${execution.label}`;
    if (task.execution?.engine) meta.title = engineLabels[task.execution.engine];
    if (execution.fallback) meta.className = "execution-fallback";
    titleWrap.append(title, meta);
    const badge = document.createElement("span"); badge.className = "task-badge";
    badge.textContent = result?.title ?? (completed && task.replacement_risk ? "已完成 · 无原件备份" : statusText);
    const headingActions = document.createElement("div"); headingActions.className = "task-heading-actions";
    headingActions.appendChild(badge);
    if (task.journal_record_id != null && !activeTaskStatuses.has(task.status)
      && (task.replacement_risk || task.status === "failed" || task.error
        || historyBlockedIds.has(task.journal_record_id))) {
      const inspect = document.createElement("button");
      inspect.className = "secondary-button small";
      inspect.dataset.taskAction = "inspect";
      inspect.dataset.taskId = String(task.id);
      inspect.textContent = `核对记录 #${task.journal_record_id}`;
      inspect.addEventListener("click", () => void inspectTaskRecord(task.journal_record_id!));
      headingActions.appendChild(inspect);
    } else if (task.status === "completed" && task.journal_record_id != null && !task.replacement_risk) {
      const undo = document.createElement("button");
      undo.className = "secondary-button small task-history-action";
      undo.textContent = historyActionLabel(task.history_direction);
      const safeUndoEnabled = currentConfig?.safe_undo_enabled === true;
      undo.disabled = !safeUndoEnabled || !task.can_undo || pendingHistoryRecordIds.has(task.journal_record_id);
      undo.title = !safeUndoEnabled
        ? "请先在传输窗口设置中开启内测撤销"
        : task.can_undo ? "" : (task.undo_reason ?? "该任务当前无法安全撤销");
      undo.dataset.taskAction = "undo";
      undo.dataset.taskId = String(task.id);
      undo.addEventListener("click", () => {
        void startHistoryAction(task.journal_record_id!, undo);
      });
      headingActions.appendChild(undo);
    }
    top.append(titleWrap, headingActions);

    const details = document.createElement("details"); details.className = "task-details";
    details.dataset.taskId = String(task.id);
    details.open = openTaskIds.has(task.id);
    const summary = document.createElement("summary");
    summary.dataset.taskAction = "details";
    summary.dataset.taskId = String(task.id);
    const summaryLabel = document.createElement("span"); summaryLabel.textContent = "查看详情";
    const summaryHint = document.createElement("small");
    summaryHint.textContent = result?.detail ?? (completed
      ? `大小 ${taskTotalSize(task)} · ${taskSpeed(task)}`
      : activeTaskStatuses.has(task.status) || risk ? "" : task.status_detail ?? "");
    summary.append(summaryLabel, summaryHint);

    const detailBody = document.createElement("div"); detailBody.className = "task-details-body";
    if (execution.reason !== task.status_detail || completed) {
      appendExecutionReason(detailBody, execution.reason, execution.fallback);
    }
    const pathGrid = document.createElement("div"); pathGrid.className = "task-path-grid task-route";
    // The task snapshot only contains a directory. Never infer a renamed file
    // or the end of a move chain by joining it with the source basename.
    const sourcePath = task.source_preview[0] || (activeTaskStatuses.has(task.status) ? "正在读取" : "未记录");
    const source = createTaskRouteNode(task.source_count > 1 ? `来源之一（共 ${task.source_count} 项）` : "任务来源", sourcePath);
    const routeArrow = document.createElement("span"); routeArrow.className = "task-route-arrow"; routeArrow.textContent = "→";
    routeArrow.setAttribute("aria-hidden", "true");
    const destination = createTaskRouteNode(task.history_action ? "首项关联目录" : "目标目录", task.destination || "未记录");
    if (task.journal_record_id != null && (task.history_action || task.skipped_count || task.command === "move")) {
      const link = document.createElement("button");
      link.type = "button";
      link.className = "secondary-button small task-record-link";
      link.dataset.taskAction = "paths";
      link.dataset.taskId = String(task.id);
      link.textContent = `查看记录 #${task.journal_record_id} 的逐项路径`;
      link.addEventListener("click", () => void inspectTaskRecord(task.journal_record_id!));
      detailBody.appendChild(link);
    }
    pathGrid.append(source, routeArrow, destination);
    const metrics = document.createElement("div"); metrics.className = "task-metrics";
    const sizeMetric = document.createElement("span"); sizeMetric.innerHTML = `<small>总大小</small><strong>${taskTotalSize(task)}</strong>`;
    const processed = task.transferred_bytes > 0 || (completed && task.total_bytes_known)
      ? formatBytes(task.transferred_bytes) : "未采样";
    const sampleOnly = task.execution?.engine === "fast_copy" && !completed;
    const transferredMetric = document.createElement("span");
    transferredMetric.innerHTML = `<small>${sampleOnly ? "I/O 估算" : estimatedPayload(task) && task.total_bytes_known ? "按源估算" : completed ? "已处理" : "处理采样"}</small><strong>${processed}</strong>`;
    const noCopy = task.execution?.engine === "same_volume_move" || task.execution?.engine === "skipped"
      || (task.execution === undefined && task.same_volume_move);
    const speedMetric = document.createElement("span"); speedMetric.innerHTML = `<small>${noCopy ? "处理方式" : task.timing ? "执行阶段均速" : "平均速度"}</small><strong>${taskSpeed(task)}</strong>`;
    metrics.append(sizeMetric, transferredMetric, speedMetric);
    detailBody.append(pathGrid, metrics);
    if (task.file_profile !== undefined && !task.history_action) appendFileProfile(detailBody, task);
    appendTransferTiming(detailBody, task.timing);
    const undoNote = task.replacement_risk ? "替换或合并后，原有目标无法自动还原。"
      : task.status === "failed" ? "请核对来源和目标的实际内容，确认前保留两边的文件。"
      : task.journal_record_id != null && historyBlockedIds.has(task.journal_record_id)
        ? "请在历史记录中核对路径和当前状态。" : task.undo_reason;
    if (undoNote && (!risk || task.error)) {
      const reason = document.createElement("p");
      reason.className = "task-detail-note";
      reason.textContent = undoNote;
      detailBody.appendChild(reason);
    }
    details.append(summary, detailBody);

    const progress = document.createElement("div"); progress.className = "task-progress";
    progress.setAttribute("role", "progressbar");
    progress.setAttribute("aria-label", `${task.title}进度`);
    progress.setAttribute("aria-valuemin", "0");
    progress.setAttribute("aria-valuemax", "100");
    const progressFill = document.createElement("i");
    const indeterminate = (task.status === "rolling_back" || task.progress_percent == null
      || !Number.isFinite(task.progress_percent)) && activeTaskStatuses.has(task.status);
    const displayedProgress = indeterminate ? 0 : completed ? 100 : Math.min(99, Math.max(0, task.progress_percent ?? 0));
    progressFill.style.width = `${displayedProgress}%`;
    progress.classList.toggle("is-indeterminate", indeterminate);
    if (indeterminate) {
      progress.setAttribute("aria-valuetext", `${statusText}，进度未采样`);
    } else {
      progress.setAttribute("aria-valuenow", String(Math.round(displayedProgress)));
      progress.setAttribute("aria-valuetext", task.status === "completed" ? "传输完成" : `${Math.round(displayedProgress)}%`);
    }
    progress.appendChild(progressFill);
    article.appendChild(top);
    if (task.status === "preparing" && task.command === "copy" && !task.history_action && !task.replacement_risk && task.copy_choice != null) {
      article.appendChild(createTaskCopyChoice(task.id, task.title, task.copy_choice, refreshTasks));
    }
    if (activeTaskStatuses.has(task.status)) article.appendChild(progress);
    article.appendChild(details);
    if (activeTaskStatuses.has(task.status)) {
      const footer = document.createElement("div"); footer.className = "task-card-footer";
      const detail = document.createElement("span");
      detail.textContent = risk?.detail ?? task.status_detail ?? (task.process_id == null ? statusText : `引擎进程 ${task.process_id}`);
      footer.appendChild(detail);
      if (["preparing", "running", "verifying"].includes(task.status) && !task.history_action) {
        const cancel = document.createElement("button"); cancel.className = "danger-button small";
        cancel.dataset.taskAction = "cancel";
        cancel.dataset.taskId = String(task.id);
        updateTaskStopButton(cancel, task);
        cancel.addEventListener("click", () => { void requestTaskStop(task.id, cancel); });
        footer.appendChild(cancel);
      }
      article.appendChild(footer);
    }
    if (risk && !activeTaskStatuses.has(task.status) && !task.error?.includes(risk.detail)) {
      const warning = document.createElement("p");
      warning.className = "task-error";
      warning.textContent = risk.detail;
      article.appendChild(warning);
    }
    const taskError = task.error || stopFailures.get(task.id);
    if (taskError) {
      const error = document.createElement("p"); error.className = "task-error"; error.textContent = taskError; article.appendChild(error);
    }
    container.appendChild(article);
  });
  if (focusedControl?.action && focusedControl.taskId) {
    const control = container.querySelector<HTMLElement>(`[data-task-action="${focusedControl.action}"][data-task-id="${focusedControl.taskId}"]`);
    const fallback = container.querySelector<HTMLElement>(`[data-task-action="details"][data-task-id="${focusedControl.taskId}"]`);
    (control && !control.matches(":disabled") ? control : fallback)?.focus({ preventScroll: true });
  }
}

async function refreshTasks(): Promise<void> {
  if (!isDesktop) return;
  const revision = ++taskRequestRevision;
  try {
    const tasks = await invoke<CopyTask[]>("list_tasks");
    if (revision !== taskRequestRevision) return;
    const completedCopyUndoIds = tasks
      .filter((task) => task.history_action === true && task.command === "copy"
        && task.status === "completed" && task.history_direction === "restore")
      .map((task) => task.id);
    const newCopyUndo = completedCopyUndoIds.some((id) => !seenCompletedCopyUndoTaskIds.has(id));
    completedCopyUndoIds.forEach((id) => seenCompletedCopyUndoTaskIds.add(id));
    if (newCopyUndo) {
      recycleBinLoaded = false;
      if (recycleBinBusy) recycleRefreshPending = true;
      else if (document.querySelector<HTMLElement>('.page.active[data-page="recycle"]')) void loadRecycleBinItems();
    }
    const historySignature = JSON.stringify(tasks
      .filter((task) => task.journal_record_id != null)
      .map((task) => [task.id, task.journal_record_id, task.status, task.execution,
        task.history_direction, task.can_undo, task.undo_reason, task.replacement_risk, task.error]));
    const previousHistorySignature = historyTaskListSignature;
    historyTaskListSignature = historySignature;
    const historyWasLoaded = operationHistoryLoaded;
    const historyWasLoading = element<HTMLElement>("operation-history-list").getAttribute("aria-busy") === "true";
    const firstTerminalSnapshot = !previousHistorySignature && (historyWasLoaded || historyWasLoading)
      && tasks.some((task) => task.journal_record_id != null && !activeTaskStatuses.has(task.status));
    if ((previousHistorySignature && historySignature !== previousHistorySignature) || firstTerminalSnapshot) {
      ++historyRequestRevision; // An older journal read must never repaint a newer task state.
      operationHistoryLoaded = false;
      if (historyWasLoaded || historyWasLoading) void loadOperationHistory();
    }
    renderTasks(tasks);
    element<HTMLElement>("task-load-error").hidden = true;
  } catch (error) {
    if (revision !== taskRequestRevision) return;
    const warning = element<HTMLElement>("task-load-error");
    const message = `无法更新任务，当前状态可能已过期。 ${String(error)}`;
    if (warning.textContent !== message) warning.textContent = message;
    warning.hidden = false;
  }
}

function formatRecycleDate(timestamp: number | null): string {
  if (timestamp == null || !Number.isFinite(timestamp)) return "时间未知";
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) return "时间未知";
  return new Intl.DateTimeFormat("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
}

function setRecycleStatus(message: string, tone: "neutral" | "loading" | "success" | "error" = "neutral"): void {
  const status = element<HTMLElement>("recycle-status");
  status.textContent = message;
  status.dataset.tone = tone;
}

function renderRecyclePlaceholder(state: "loading" | "empty" | "error" | "desktop", title: string, detail: string): void {
  const container = element<HTMLDivElement>("recycle-list");
  container.replaceChildren();
  const placeholder = document.createElement("div");
  placeholder.className = `recycle-placeholder is-${state}`;
  placeholder.setAttribute("role", state === "error" ? "alert" : "status");
  const titleElement = document.createElement("strong");
  titleElement.textContent = title;
  const detailElement = document.createElement("span");
  detailElement.textContent = detail;
  placeholder.append(titleElement, detailElement);
  container.appendChild(placeholder);
}

function selectedRecycleItems(): RecycleBinItem[] {
  return recycleBinItems.filter((item) => recycleSelectedTokens.has(item.token));
}

function updateRecycleControls(): void {
  const selectAll = element<HTMLInputElement>("recycle-select-all");
  const selectedItems = selectedRecycleItems();
  const selectedCount = selectedItems.length;
  const totalCount = recycleBinItems.length;
  const unavailableRestoreCount = selectedItems.filter((item) => !item.restore_available).length;

  selectAll.checked = totalCount > 0 && selectedCount === totalCount;
  selectAll.indeterminate = selectedCount > 0 && selectedCount < totalCount;
  selectAll.disabled = recycleBinBusy || totalCount === 0;
  element<HTMLElement>("recycle-selected-count").textContent = selectedCount
    ? `已选择 ${selectedCount} 项${unavailableRestoreCount ? ` · ${unavailableRestoreCount} 项无法恢复` : ""}`
    : `共 ${totalCount} 项 · 未选择`;

  const restore = element<HTMLButtonElement>("recycle-restore");
  restore.disabled = recycleBinBusy || selectedCount === 0 || unavailableRestoreCount > 0;
  restore.title = unavailableRestoreCount
    ? "选择中包含原位置未知的项目，请取消选择后再恢复"
    : selectedCount ? `将 ${selectedCount} 项恢复到原位置` : "请先选择要恢复的项目";
  element<HTMLButtonElement>("recycle-delete").disabled = recycleBinBusy || selectedCount === 0;
  element<HTMLButtonElement>("recycle-empty").disabled = recycleBinBusy || totalCount === 0;
  element<HTMLButtonElement>("recycle-refresh").disabled = recycleBinBusy;

  element<HTMLDivElement>("recycle-list").querySelectorAll<HTMLInputElement>('input[type="checkbox"]')
    .forEach((input) => { input.disabled = recycleBinBusy; });

  const navCount = element<HTMLElement>("recycle-nav-count");
  navCount.textContent = String(totalCount);
  navCount.hidden = totalCount === 0;
}

function createRecycleIcon(isDirectory: boolean | null): SVGElement {
  const namespace = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(namespace, "svg");
  svg.setAttribute("viewBox", "0 0 20 20");
  svg.setAttribute("width", "20");
  svg.setAttribute("height", "20");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(namespace, "path");
  path.setAttribute("fill", "none");
  path.setAttribute("stroke", "currentColor");
  path.setAttribute("stroke-width", "1.35");
  path.setAttribute("stroke-linecap", "round");
  path.setAttribute("stroke-linejoin", "round");
  path.setAttribute("d", isDirectory
    ? "M2.5 5.4h5l1.4 1.7h8.6v8.3a1.6 1.6 0 0 1-1.6 1.6H4.1a1.6 1.6 0 0 1-1.6-1.6v-10Zm0 3.1h15"
    : "M5 2.5h6l4 4v11H5v-15Zm6 0v4h4");
  svg.appendChild(path);
  return svg;
}

function renderRecycleList(): void {
  const container = element<HTMLDivElement>("recycle-list");
  const focusedToken = document.activeElement instanceof HTMLInputElement
    ? document.activeElement.dataset.recycleToken
    : undefined;
  container.replaceChildren();

  const items = [...recycleBinItems].sort((left, right) =>
    (right.deleted_at_unix_ms ?? 0) - (left.deleted_at_unix_ms ?? 0));
  if (!items.length) {
    renderRecyclePlaceholder("empty", "回收站是空的", "删除的文件会由 Windows 显示在这里。");
    updateRecycleControls();
    return;
  }

  items.forEach((item) => {
    const row = document.createElement("article");
    row.className = "recycle-item";
    row.classList.toggle("is-selected", recycleSelectedTokens.has(item.token));
    row.setAttribute("role", "listitem");

    const selector = document.createElement("label");
    selector.className = "recycle-item-selector";
    const input = document.createElement("input");
    input.type = "checkbox";
    input.checked = recycleSelectedTokens.has(item.token);
    input.dataset.recycleToken = item.token;
    input.setAttribute("aria-label", `选择 ${item.name}`);
    selector.appendChild(input);

    const identity = document.createElement("div");
    identity.className = "recycle-item-identity";
    const icon = document.createElement("span");
    icon.className = "recycle-item-icon";
    icon.appendChild(createRecycleIcon(item.is_directory));
    const identityCopy = document.createElement("div");
    const name = document.createElement("strong");
    name.textContent = item.name || "未命名项目";
    name.title = item.name || "未命名项目";
    const availability = document.createElement("span");
    availability.className = item.restore_available ? "recycle-availability is-ready" : "recycle-availability is-unavailable";
    availability.textContent = item.restore_available ? "可恢复" : "原位置未知，无法恢复";
    identityCopy.append(name, availability);
    identity.append(icon, identityCopy);

    const originalPath = document.createElement("code");
    originalPath.className = "recycle-item-path";
    originalPath.textContent = item.original_path ?? "原位置不可用";
    originalPath.title = item.original_path ?? "原位置不可用";
    const deletedAt = document.createElement("time");
    deletedAt.className = "recycle-item-date";
    deletedAt.textContent = formatRecycleDate(item.deleted_at_unix_ms);
    if (item.deleted_at_unix_ms != null) {
      const deletedDate = new Date(item.deleted_at_unix_ms);
      if (!Number.isNaN(deletedDate.getTime())) deletedAt.dateTime = deletedDate.toISOString();
    }
    const size = document.createElement("span");
    size.className = "recycle-item-size";
    size.textContent = item.is_directory ? "文件夹" : item.size_bytes == null ? "未知" : formatBytes(item.size_bytes);
    row.append(selector, identity, originalPath, deletedAt, size);

    const failure = recycleBinFailures.get(item.token);
    if (failure) {
      const errorId = `recycle-error-${Math.abs(item.token.split("").reduce((hash, character) => ((hash * 31) + character.charCodeAt(0)) | 0, 0))}`;
      const error = document.createElement("p");
      error.className = "recycle-item-error";
      error.id = errorId;
      error.textContent = `${failure.recoverable ? "可重试" : "请刷新列表"} · ${failure.message}`;
      input.setAttribute("aria-describedby", errorId);
      row.appendChild(error);
    }

    input.addEventListener("change", () => {
      if (input.checked) recycleSelectedTokens.add(item.token);
      else recycleSelectedTokens.delete(item.token);
      row.classList.toggle("is-selected", input.checked);
      updateRecycleControls();
    });
    container.appendChild(row);
  });

  updateRecycleControls();
  if (focusedToken) {
    container.querySelector<HTMLInputElement>(`input[data-recycle-token="${CSS.escape(focusedToken)}"]`)?.focus();
  }
}

function setRecycleBusy(busy: boolean): void {
  recycleBinBusy = busy;
  element<HTMLDivElement>("recycle-list").setAttribute("aria-busy", String(busy));
  updateRecycleControls();
}

async function loadRecycleBinItems(): Promise<boolean> {
  if (recycleBinBusy) return false;
  recycleSelectedTokens.clear();
  recycleBinFailures.clear();
  recycleBinItems = [];
  recycleBinLoaded = false;
  const revision = ++recycleRequestRevision;

  if (!isDesktop) {
    renderRecyclePlaceholder("desktop", "仅桌面版可读取回收站", "请在 FluentCopy Windows 应用中打开此页面。");
    setRecycleStatus("浏览器预览不会访问 Windows 回收站。", "neutral");
    updateRecycleControls();
    return false;
  }

  setRecycleBusy(true);
  renderRecyclePlaceholder("loading", "正在读取 Windows 回收站", "正在请求当前账户的最新项目和安全选择标识…");
  setRecycleStatus("正在读取 Windows 回收站，请稍候。", "loading");
  try {
    const items = await invoke<RecycleBinItem[]>("list_recycle_bin_items");
    if (revision !== recycleRequestRevision) return false;
    recycleBinItems = items;
    recycleBinLoaded = true;
    renderRecycleList();
    setRecycleStatus(items.length ? `已读取 ${items.length} 项，可以直接勾选多项。` : "回收站是空的。", "success");
    return true;
  } catch (error) {
    if (revision !== recycleRequestRevision) return false;
    recycleBinLoaded = false;
    renderRecyclePlaceholder("error", "读取回收站失败", "没有执行任何删除或恢复操作。请检查权限后重试。");
    setRecycleStatus(`读取回收站失败：${String(error)}`, "error");
    return false;
  } finally {
    if (revision === recycleRequestRevision) {
      setRecycleBusy(false);
      if (recycleRefreshPending) {
        recycleRefreshPending = false;
        recycleBinLoaded = false;
        if (document.querySelector<HTMLElement>('.page.active[data-page="recycle"]')) void loadRecycleBinItems();
      }
    }
  }
}

function applyRecycleMutation(result: RecycleBinMutation, operationLabel: string): string | null {
  const succeeded = new Set(result.succeeded_tokens);
  recycleBinItems = recycleBinItems.filter((item) => !succeeded.has(item.token));
  recycleBinFailures = new Map(result.failures.map((failure) => [failure.token, failure]));
  // The backend revokes non-recoverable tokens because their final Shell state
  // is uncertain. Never leave those visually selected with an enabled retry
  // button: the next click could only fail as an expired token. Recoverable
  // failures keep their exact token; finalized failures trigger a fresh list.
  recycleSelectedTokens = new Set(
    result.failures.filter((failure) => failure.recoverable).map((failure) => failure.token),
  );
  renderRecycleList();

  if (!result.failures.length) {
    setRecycleStatus(`${operationLabel}完成，共处理 ${result.succeeded_tokens.length} 项。`, "success");
    return null;
  }
  const retryableCount = result.failures.filter((failure) => failure.recoverable).length;
  const finalizedCount = result.failures.length - retryableCount;
  const firstFailure = result.failures[0]?.message;
  setRecycleStatus(
    `${operationLabel}完成 ${result.succeeded_tokens.length} 项，${result.failures.length} 项未处理` +
      (retryableCount ? `，其中 ${retryableCount} 项可以重试。` : "。") +
      (firstFailure ? ` 原因：${firstFailure}` : "") +
      (finalizedCount ? " 正在重新读取 Windows 的真实状态。" : ""),
    "error",
  );
  return finalizedCount
    ? `${operationLabel}有 ${finalizedCount} 项的旧选择标识已撤销；已重新读取 Windows 回收站，避免重复操作过期项目。` +
        (firstFailure ? ` 原因：${firstFailure}` : "")
    : null;
}

async function refreshRecycleAfterUncertainMutation(message: string): Promise<void> {
  const refreshed = await loadRecycleBinItems();
  if (refreshed) setRecycleStatus(message, "error");
}

async function restoreSelectedRecycleItems(): Promise<void> {
  const items = selectedRecycleItems();
  if (!items.length) return;
  if (items.some((item) => !item.restore_available)) {
    setRecycleStatus("选择中包含原位置未知的项目，无法恢复；仍可永久删除这些项目。", "error");
    return;
  }
  const tokens = items.map((item) => item.token);
  setRecycleBusy(true);
  setRecycleStatus(`正在恢复 ${tokens.length} 项到原位置…`, "loading");
  let refreshMessage: string | null = null;
  try {
    const result = await invoke<RecycleBinMutation>("restore_recycle_bin_items", { tokens });
    refreshMessage = applyRecycleMutation(result, "恢复");
  } catch (error) {
    refreshMessage = `恢复结果未能确认：${String(error)}。已重新读取 Windows 回收站，避免使用过期选择。`;
  } finally {
    setRecycleBusy(false);
  }
  if (refreshMessage) await refreshRecycleAfterUncertainMutation(refreshMessage);
}

async function permanentlyDeleteSelectedRecycleItems(): Promise<void> {
  const items = selectedRecycleItems();
  if (!items.length) return;
  const sample = items.slice(0, 3).map((item) => `“${item.name}”`).join("、");
  const suffix = items.length > 3 ? `等 ${items.length} 项` : `${items.length} 项`;
  if (!await showAppConfirm({
    title: `永久删除 ${items.length} 项？`,
    message: `将永久删除 ${sample} ${suffix}。这些项目不会进入回收站，此操作无法撤销。`,
    confirmLabel: "永久删除",
    tone: "danger",
  })) return;
  const tokens = items.map((item) => item.token);
  setRecycleBusy(true);
  setRecycleStatus(`正在永久删除 ${tokens.length} 项…`, "loading");
  let refreshMessage: string | null = null;
  try {
    const result = await invoke<RecycleBinMutation>("permanently_delete_recycle_bin_items", { tokens, confirmed: true });
    refreshMessage = applyRecycleMutation(result, "永久删除");
  } catch (error) {
    refreshMessage = `永久删除结果未能确认：${String(error)}。已重新读取 Windows 回收站，避免重复删除过期项目。`;
  } finally {
    setRecycleBusy(false);
  }
  if (refreshMessage) await refreshRecycleAfterUncertainMutation(refreshMessage);
}

async function emptyRecycleBin(): Promise<void> {
  if (!recycleBinItems.length) return;
  if (!await showAppConfirm({
    title: "清空 Windows 回收站？",
    message: `将永久删除当前列表中的全部 ${recycleBinItems.length} 项。此操作无法撤销。`,
    confirmLabel: "清空回收站",
    tone: "danger",
  })) return;
  setRecycleBusy(true);
  setRecycleStatus("正在清空 Windows 回收站…", "loading");
  let refreshMessage: string | null = null;
  try {
    await invoke("empty_recycle_bin", { confirmed: true });
    const removedCount = recycleBinItems.length;
    recycleBinItems = [];
    recycleBinFailures.clear();
    recycleSelectedTokens.clear();
    recycleBinLoaded = true;
    renderRecycleList();
    setRecycleStatus(`清空回收站完成，共永久删除 ${removedCount} 项。`, "success");
  } catch (error) {
    refreshMessage = `清空结果未能确认：${String(error)}。已重新读取 Windows 回收站，没有假定任何项目已删除。`;
  } finally {
    setRecycleBusy(false);
  }
  if (refreshMessage) await refreshRecycleAfterUncertainMutation(refreshMessage);
}

const journalStateLabels: Record<JournalState, string> = {
  prepared: "等待接管确认", running: "传输中", verifying: "核验中",
  completed: "已完成", rolling_back: "回滚中", rolled_back: "已回滚",
  undoing: "正在撤销", undone: "已撤销", redoing: "正在恢复传输",
  failed: "失败", needs_attention: "需要检查",
};

function formatHistoryDate(timestamp: number): string {
  if (!Number.isFinite(timestamp)) return "时间未知";
  const date = new Date(timestamp);
  return Number.isNaN(date.getTime()) ? "时间未知" : new Intl.DateTimeFormat("zh-CN", {
    month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit",
  }).format(date);
}

function setRecoverySummary(title: string, detail: string, state: "idle" | "checking" | "attention"): void {
  const panel = element<HTMLElement>("recovery-readonly");
  panel.dataset.state = state;
  const hint = element<HTMLElement>("recovery-hint");
  const message = state === "attention" ? `${title}，展开查看` : "展开查看历史操作和记录路径";
  if (state !== "checking" && hint.textContent !== message) hint.textContent = message;
  element<HTMLElement>("recovery-summary").dataset.state = state;
  element<HTMLElement>("recovery-state-title").textContent = title;
  element<HTMLElement>("recovery-state-detail").textContent = detail;
}

const attentionFilter = document.querySelector<HTMLButtonElement>(".history-attention-filter")!;
attentionFilter.addEventListener("click", () => {
  attentionFilter.setAttribute("aria-pressed", String(attentionFilter.getAttribute("aria-pressed") !== "true"));
  applyOperationHistoryFilter();
});

function needsInspection(record: OperationRecord): boolean {
  return record.state === "needs_attention" || record.state === "failed" || !!record.recovery;
}

// Earlier journal versions stored generic next-step advice as the error on
// startup. Replace only these exact messages, preserving diagnostic text.
const startupAdvice = new Set([
  "上次退出发生在传输接管或准备期间。请核对源文件和预定目标，再决定是否重试。",
  "FluentCopy 上次退出时任务尚未结束；请检查目标后继续回滚",
  "上次传输未完成，请核对源文件及目标，确认前保留现有文件。",
  "替换或合并期间退出，原件没有备份。请先核对两边的内容，不能自动还原。",
  "FluentCopy 上次退出时撤销尚未结束；请检查首尾位置后继续处理",
  "FluentCopy 上次退出时恢复传输尚未结束；请检查首尾位置后继续处理",
]);

function inspectionReason(record: OperationRecord): string {
  const phase = record.recovery?.interrupted_state;
  const reason = record.error?.trim() || "";
  if (phase) {
    const stage = record.handoff_pending ? "等待接管确认" : journalStateLabels[phase] ?? "操作中";
    const detail = reason && !startupAdvice.has(reason) ? `\n${reason}` : "";
    return `上次退出时的状态为“${stage}”，结果尚未确认。${detail}`;
  }
  if (reason || !needsInspection(record)) return reason;
  const live = latestTaskStatuses.get(record.task_id);
  return (live?.journal_record_id === record.id && live.error) || "记录未提供详细原因，请核对文件。";
}

function inspectionAdvice(record: OperationRecord): string {
  if (record.replacement_risk) return "本次替换或合并未保存原件备份，无法自动还原。请核对两边的文件，确认前不要覆盖或删除。";
  if (record.handoff_pending) return "应用和资源管理器之间的接管结果未确认。请先看目标是否已经写入，避免重复传输。";
  if (record.planned_stage && !["completed", "undone"].includes(record.state)) return "暂存目录可能尚未创建或已清理。请先确认引擎已退出，再核对源、目标与暂存内容。不要凭目录名删除文件。";
  if (record.recovery?.interrupted_state === "undoing" && record.command === "copy") {
    return "请对照原文件，检查目标副本和 Windows 回收站。确认前不要清空回收站。";
  }
  return "以下为记录路径，文件可能已变动。请逐项核对两边的大小和内容，确认前保留现有文件。";
}

async function previewAndStartHistoryUndo(record: OperationRecord, button: HTMLButtonElement): Promise<void> {
  await startHistoryAction(record.id, button);
  if (!operationHistoryLoaded) await loadOperationHistory();
}

function historyPager(offset: number, count: number, unit: string, change: (offset: number) => void): HTMLElement {
  const nav = document.createElement("div");
  nav.className = "history-pager";
  const size = historyPages.size;
  const label = document.createElement("span");
  label.setAttribute("role", "status");
  label.textContent = `${offset + 1}–${Math.min(offset + size, count)} / ${count} ${unit}`;
  const button = (text: string, next: number) => {
    const control = document.createElement("button");
    control.className = "secondary-button small";
    control.type = "button";
    control.textContent = text;
    control.disabled = next < 0 || next >= count;
    control.addEventListener("click", () => change(next));
    return control;
  };
  nav.append(button("上一页", offset - size), label, button("下一页", offset + size));
  return nav;
}

function applyOperationHistoryFilter(): void {
  const input = element<HTMLInputElement>("history-query");
  const normalize = (value: string) => value.normalize("NFKC").replaceAll("/", "\\").toLowerCase();
  const query = normalize(input.value.trim());
  const attentionOnly = attentionFilter.getAttribute("aria-pressed") === "true";
  const filter = JSON.stringify([attentionOnly, query]);
  if (filter !== historyPages.filter) historyPages.offset = 0;
  historyPages.filter = filter;
  const recordIdOnly = /^#\d+$/.test(query);
  const matches = (value: string) => normalize(value).includes(query);
  const matched = operationHistoryCards.filter(({ record, routes, attention }) => {
    if (attentionOnly && !attention) return false;
    if (!query) return true;
    if (recordIdOnly) return query === `#${record.id}`;
    return routes.some(matches) || record.items.some((item) =>
      matches(item.source_path ?? "") || matches(item.original_path) || matches(item.current_path) || matches(item.target_path));
  });
  const size = historyPages.size;
  const offset = historyPages.offset = Math.min(historyPages.offset, Math.max(0, Math.floor((matched.length - 1) / size) * size));
  const visible = new Set(matched.slice(offset, offset + size));
  const container = element<HTMLDivElement>("operation-history-list");
  if (operationHistoryCards.length) {
    for (const entry of operationHistoryCards) {
      if (!entry.card || visible.has(entry)) continue;
      entry.expanded = entry.card.querySelector("details")?.open;
      entry.card = undefined;
    }
    const cards = Array.from(visible, (entry) => {
      if (!entry.card) entry.card = entry.create();
      return entry.card;
    });
    if (matched.length > size) cards.push(historyPager(offset, matched.length, "条记录", (next) => {
      historyPages.offset = next;
      applyOperationHistoryFilter();
      container.querySelector<HTMLElement>("summary")?.focus();
    }));
    container.replaceChildren(...cards);
  }
  input.disabled = operationHistoryCards.length === 0;
  const status = element<HTMLElement>("history-filter-status");
  status.hidden = (!query && !attentionOnly) || input.disabled;
  const message = status.hidden ? "" : matched.length ? `匹配 ${matched.length} 条` : "没有匹配的记录";
  if (status.textContent !== message) status.textContent = message;
}

function appendHistoryPaths(
  details: HTMLDetailsElement,
  record: OperationRecord,
  endpoint: ReturnType<typeof indexHistoryEndpoints>,
  actionable: boolean,
): void {
  const routes = document.createElement("div");
  routes.className = "history-inspection";
  const size = historyPages.size;
  const render = (offset: number) => {
    routes.replaceChildren();
    if (record.planned_stage && needsInspection(record)) {
      routes.appendChild(createTaskRouteNode("预定暂存位置", record.planned_stage));
    }
    if (!record.items.length) routes.appendChild(createTaskRouteNode("预期目标目录", record.destination || "未记录"));
    for (let index = offset; index < Math.min(record.items.length, offset + size); index++) {
      const item = record.items[index];
      const tip = endpoint(record, index);
      const source = item.source_path || item.original_path;
      const restore = record.state === "undone";
      const copy = record.command === "copy";
      const origin = !item.source_path && item.previous_record_id != null ? "最初位置" : "源路径";
      const chained = !copy && tip && (tip !== item || item.previous_record_id != null);
      if (!actionable || chained) {
        routes.appendChild(createHistoryRoute(origin, source || "未记录", "本段预期目标", item.target_path || "未记录"));
      }
      if (actionable && tip) {
        const target = restore ? tip.target_path : copy ? "Windows 回收站（原文件保留）" : tip.original_path;
        const same = !copy && tip.current_path === target;
        routes.appendChild(createHistoryRoute(copy && !restore ? "记录副本" : "记录位置", tip.current_path,
          same ? "仅核验，不移动" : restore ? "恢复到" : copy ? "撤销后" : "撤销到", target));
      } else {
        if (!copy && source !== item.original_path && item.original_path) {
          routes.appendChild(createTaskRouteNode("移动链最初位置", item.original_path));
        }
        const current = tip?.current_path || item.current_path;
        if (current && ![source, item.target_path, item.original_path].includes(current)) {
          routes.appendChild(createTaskRouteNode("上次记录位置", current));
        }
      }
    }
    if (record.items.length > size) routes.appendChild(historyPager(offset, record.items.length, "项", (next) => {
      historyPages.itemOffsets.set(record.id, next);
      render(next);
      routes.tabIndex = -1;
      routes.focus({ preventScroll: true });
      routes.scrollIntoView({ block: "start" });
    }));
  };
  const offset = historyPages.itemOffsets.get(record.id) ?? 0;
  render(offset < record.items.length ? offset : 0);
  details.appendChild(routes);
}

function renderOperationHistory(records: OperationRecord[]): void {
  const endpoint = indexHistoryEndpoints(records);
  const partialMoves = indexPartialMoveBatches(records, endpoint);
  const openRecordIds = new Set(operationHistoryCards
    .filter((entry) => entry.card ? entry.card.querySelector("details")?.open : entry.expanded)
    .map((entry) => entry.record.id));
  const liveIds = new Set(records.map((record) => record.id));
  for (const id of historyConflicts.keys()) if (!liveIds.has(id)) historyConflicts.delete(id);
  for (const id of historyPages.itemOffsets.keys()) if (!liveIds.has(id)) historyPages.itemOffsets.delete(id);
  operationHistoryCards.length = 0;
  for (const record of records) {
    const needsCheck = needsInspection(record);
    const stable = record.state === "completed" || record.state === "undone";
    const canPlan = stable && !record.replacement_risk && !needsCheck && !record.handoff_pending;
    const undoEnabled = currentConfig?.safe_undo_enabled === true;
    const move = record.command === "move";
    const brokenChain = canPlan && move
      && (record.move_tip_ids?.length !== record.items.length || record.items.some((_, i) => !endpoint(record, i)));
    const partial = canPlan && !brokenChain ? partialMoves.get(record.id) : undefined;
    const verified = canPlan && !brokenChain && !partial && record.items.length > 0 && record.items.every((_, i) => {
      const item = endpoint(record, i);
      return item?.fingerprint?.content_digest != null && item.file_identity != null;
    });
    let conflict = historyConflicts.get(record.id);
    if (conflict && (!verified || conflict.direction !== (record.state === "undone" ? "restore" : "undo")
      || (conflict.updated != null && conflict.updated !== record.updated_at_ms))) {
      historyConflicts.delete(record.id);
      conflict = undefined;
    }
    const reason = [inspectionReason(record), conflict?.message].filter(Boolean).join("\n");
    const attention = needsCheck || brokenChain || !!partial || !!conflict || !!record.error
      || (record.replacement_risk && record.state === "rolled_back");
    const routes = [String(record.id), move ? "移动" : "复制", journalStateLabels[record.state] ?? "",
      brokenChain ? "记录不连续 缺链" : "", partial ? "关联移动 整批核对" : "", record.replacement_risk ? "替换 合并 无备份" : "",
      record.destination, record.planned_stage ?? "", reason, record.execution?.reason ?? ""];
    if (move) record.items.forEach((item, i) => {
      const tip = endpoint(record, i);
      if (tip && tip !== item) routes.push(tip.current_path, tip.target_path);
    });
    const entry: HistoryCard = {
      record, routes, attention, blocked: !verified, expanded: openRecordIds.has(record.id),
      create: () => {
        const card = document.createElement("article");
        card.className = `history-card is-${record.state}`;
        card.dataset.historyRecordId = String(record.id);
        if (attention) card.dataset.inspection = "true";
        const heading = document.createElement("div");
        heading.className = "history-card-heading";
        const identity = document.createElement("div");
        const title = document.createElement("strong");
        title.textContent = `${record.command === "move" ? "移动" : "复制"} · ${record.items.length} 个项目`;
        const date = document.createElement("span");
        date.textContent = `${formatHistoryDate(record.updated_at_ms)} · 记录 #${record.id}`;
        identity.append(title, date);
        const badge = document.createElement("span");
        badge.className = "history-state-badge";
        badge.textContent = record.replacement_risk && record.state === "rolling_back" ? "正在停止"
          : record.replacement_risk && record.state === "rolled_back" ? "已停止，需核对"
          : record.replacement_risk && record.state === "completed" ? "已完成 · 替换或合并"
          : journalStateLabels[record.state];
        const headingActions = document.createElement("div");
        headingActions.className = "history-heading-actions";
        if (conflict || brokenChain) badge.textContent = "需核对 · " + badge.textContent;
        headingActions.appendChild(badge);
        if (partial) {
          badge.textContent = "关联移动 · " + badge.textContent;
          const wholeId = partial.wholeId;
          if (wholeId != null) {
            const locate = document.createElement("button");
            locate.className = "secondary-button small";
            locate.dataset.historyFocus = "batch-" + record.id;
            locate.textContent = "查看整批 #" + wholeId;
            locate.title = "展开整批记录，核对所有项目的起点和终点。不会执行文件操作。";
            locate.addEventListener("click", () => void inspectTaskRecord(wholeId));
            headingActions.appendChild(locate);
          }
        } else if (canPlan) {
          const action = document.createElement("button");
          action.className = "secondary-button small";
          action.dataset.historyFocus = `action-${record.id}`;
          action.textContent = undoEnabled
            ? brokenChain ? "记录不连续" : !verified ? "缺少校验信息" : conflict ? "重新核验" : record.state === "undone" ? "恢复传输" : "撤销"
            : "撤销已关闭";
          action.disabled = !undoEnabled || !verified;
          if (!action.disabled && pendingHistoryRecordIds.has(record.id)) {
            action.disabled = true;
            action.dataset.historyPending = String(record.id);
          }
          if (!undoEnabled) action.title = "请先在传输窗口设置中开启内测撤销";
          else if (brokenChain) action.title = "无法确认连续移动的起点或终点，已停用整批操作";
          else if (!verified) action.title = "旧版记录或读取失败的记录缺少内容摘要/文件身份；为保护文件，不能自动撤销";
          action.addEventListener("click", () => { void previewAndStartHistoryUndo(record, action); });
          headingActions.appendChild(action);
        }
        heading.append(identity, headingActions);

        const details = document.createElement("details");
        details.className = "history-details";
        details.open = entry.expanded === true;
        const detailsSummary = document.createElement("summary");
        detailsSummary.dataset.historyFocus = `summary-${record.id}`;
        details.appendChild(detailsSummary);
        detailsSummary.textContent = verified && undoEnabled ? "查看记录与操作路径" : "核对记录路径";
        const populate = () => {
          if (!details.open || details.querySelector(".history-inspection")) return;
          if (record.execution) {
            const execution = executionPresentation(record.execution, record.state);
            const original = document.createElement("strong");
            original.className = "history-execution";
            if (execution.fallback) original.classList.add("execution-fallback");
            original.textContent = `原传输引擎 · ${execution.label}`;
            if (record.execution.engine) original.title = engineLabels[record.execution.engine];
            details.appendChild(original);
            appendExecutionReason(details, execution.reason, execution.fallback);
          }
          appendTransferTiming(details, record.timing);
          appendHistoryPaths(details, record, endpoint, verified && undoEnabled && !conflict);
        };
        details.addEventListener("toggle", populate);
        populate();
        card.appendChild(heading);
        if (reason) {
          const error = document.createElement("p");
          error.className = "history-error";
          error.textContent = reason;
          card.appendChild(error);
        }
        const advice = needsCheck || record.replacement_risk || conflict ? inspectionAdvice(record)
          : brokenChain ? "移动记录缺失或顺序不明确，无法安全地跨过这一步。展开下方路径，核对文件的实际位置。"
          : partial ? "本次移动只涉及关联批次中的 " + record.items.length + " 项，共关联 " + partial.count + " 项。"
            + (partial.wholeId != null ? "请从整批记录核对每一项，再决定是否操作。"
              : "没有一条记录覆盖全部项目，已暂停自动撤销和恢复。请分别核对文件位置。")
          : canPlan && !verified ? "缺少内容摘要或文件身份，只能查看记录路径。" : "";
        if (advice) {
          const hint = document.createElement("p");
          hint.className = "history-advice";
          hint.textContent = advice;
          card.appendChild(hint);
        }

        card.appendChild(details);
        return card;
      },
    };
    operationHistoryCards.push(entry);
  }
  historyBlockedIds.clear();
  for (const entry of operationHistoryCards) {
    if (entry.blocked || historyConflicts.has(entry.record.id)) historyBlockedIds.add(entry.record.id);
  }
  for (const task of latestTaskStatuses.values()) {
    if (task.journal_record_id != null && !liveIds.has(task.journal_record_id) && task.can_undo) {
      historyBlockedIds.add(task.journal_record_id);
    }
  }
  if (latestTaskStatuses.size) renderTasks(Array.from(latestTaskStatuses.values()));
  const attention = operationHistoryCards.filter((entry) => entry.attention).length;
  const recoveryCount = records.filter((record) => record.recovery).length;
  if (!attention) {
    if (document.activeElement === attentionFilter) element<HTMLButtonElement>("history-refresh").focus();
    attentionFilter.setAttribute("aria-pressed", "false");
  }
  attentionFilter.hidden = !attention;
  const container = element<HTMLDivElement>("operation-history-list");
  const focused = document.activeElement;
  const focusedKey = focused instanceof HTMLElement && container.contains(focused)
    ? focused.dataset.historyFocus
    : undefined;
  container.replaceChildren();
  if (!records.length) {
    const empty = document.createElement("div");
    empty.className = "history-empty";
    empty.textContent = "还没有持久化的 FluentCopy 记录。Windows 原生传输不会出现在这里。";
    container.appendChild(empty);
    setRecoverySummary("没有待处理的持久化记录", "新的 FluentCopy 任务完成后会在这里保留可核验的管理链。", "idle");
    applyOperationHistoryFilter();
    return;
  }

  setRecoverySummary(
    attention ? `${attention} 条记录需要人工检查` : `已读取 ${records.length} 条持久化记录`,
    recoveryCount
      ? `检测到 ${recoveryCount} 个上次退出时未完成的状态；不会自动猜测或修改文件。`
      : attention
        ? "展开需要检查的记录，逐项对照源路径和记录中的目标位置。"
        : currentConfig?.safe_undo_enabled
          ? "撤销前会先预览冲突，并在执行边界再次核验 File ID、卷标识和内容指纹。"
          : "安全撤销当前已关闭；这些记录只用于异常恢复诊断，不会提供主动撤销。",
    attention ? "attention" : "idle",
  );

  applyOperationHistoryFilter();
  if (focusedKey) {
    const control = container.querySelector<HTMLElement>(`[data-history-focus="${focusedKey}"]`);
    const summary = container.querySelector<HTMLElement>(`[data-history-focus="${focusedKey.replace(/^action-/, "summary-")}"]`);
    const next = control && !control.matches(":disabled") ? control : summary;
    (next && !next.closest("[hidden]") ? next : element<HTMLButtonElement>("history-refresh")).focus({ preventScroll: true });
  }
}

function createHistoryRoute(fromLabel: string, fromPath: string, toLabel: string, toPath: string): HTMLElement {
  const paths = document.createElement("div");
  paths.className = "history-paths task-route";
  const arrow = document.createElement("span");
  arrow.className = "task-route-arrow";
  arrow.textContent = "→";
  arrow.setAttribute("aria-hidden", "true");
  paths.append(createTaskRouteNode(fromLabel, fromPath), arrow, createTaskRouteNode(toLabel, toPath));
  return paths;
}

async function loadOperationHistory(): Promise<void> {
  if (!isDesktop) return;
  const revision = ++historyRequestRevision;
  const container = element<HTMLDivElement>("operation-history-list");
  container.setAttribute("aria-busy", "true");
  setRecoverySummary("正在读取持久化记录", "正在读取完成记录与上次异常退出状态，不会修改文件。", "checking");
  try {
    // The journal already includes recovery metadata. Keep both counts and
    // actions bound to the same snapshot, including during live transitions.
    const records = await invoke<OperationRecord[]>("list_operation_history");
    if (revision !== historyRequestRevision) return;
    operationHistoryLoaded = true;
    renderOperationHistory(records);
  } catch (error) {
    if (revision !== historyRequestRevision) return;
    operationHistoryLoaded = false;
    container.replaceChildren();
    operationHistoryCards.length = 0;
    applyOperationHistoryFilter();
    attentionFilter.hidden = true;
    setRecoverySummary("持久化记录读取失败", `暂时无法更新操作记录：${String(error)}`, "attention");
  } finally {
    if (revision === historyRequestRevision) container.setAttribute("aria-busy", "false");
  }
}

element<HTMLButtonElement>("recycle-refresh").addEventListener("click", () => { void loadRecycleBinItems(); });
element<HTMLInputElement>("recycle-select-all").addEventListener("change", (event) => {
  const checked = (event.currentTarget as HTMLInputElement).checked;
  recycleSelectedTokens = checked
    ? new Set(recycleBinItems.map((item) => item.token))
    : new Set<string>();
  renderRecycleList();
});
element<HTMLButtonElement>("recycle-restore").addEventListener("click", () => { void restoreSelectedRecycleItems(); });
element<HTMLButtonElement>("recycle-delete").addEventListener("click", () => { void permanentlyDeleteSelectedRecycleItems(); });
element<HTMLButtonElement>("recycle-empty").addEventListener("click", () => { void emptyRecycleBin(); });
element<HTMLButtonElement>("history-refresh").addEventListener("click", () => {
  operationHistoryLoaded = false;
  void loadOperationHistory();
});
const historyQuery = element<HTMLInputElement>("history-query");
historyQuery.addEventListener("input", (event: Event) => {
  if (!(event instanceof InputEvent && event.isComposing)) applyOperationHistoryFilter();
});
historyQuery.addEventListener("compositionend", applyOperationHistoryFilter);

function renderDiskUsage(disks: DiskUsage[]): void {
  const container = element<HTMLDivElement>("disk-grid");
  container.replaceChildren();
  if (!disks.length) {
    const empty = document.createElement("div");
    empty.className = "disk-empty";
    empty.textContent = "暂时无法读取本机磁盘信息";
    container.appendChild(empty);
    return;
  }
  disks.forEach((disk) => {
    const card = document.createElement("article"); card.className = "disk-card";
    const head = document.createElement("div"); head.className = "disk-card-head";
    const title = document.createElement("strong"); title.textContent = `${disk.root} ${disk.label || "本地磁盘"}`;
    const percent = document.createElement("span"); percent.textContent = `${disk.used_percent.toFixed(1)}%`;
    head.append(title, percent);
    const track = document.createElement("div"); track.className = "disk-track";
    const fill = document.createElement("i"); fill.style.width = `${disk.used_percent}%`; track.appendChild(fill);
    const detail = document.createElement("div"); detail.className = "disk-card-detail";
    const used = document.createElement("span"); used.textContent = `已用 ${formatBytes(disk.used_bytes)}`;
    const free = document.createElement("span"); free.textContent = `可用 ${formatBytes(disk.free_bytes)}`;
    const system = document.createElement("span"); system.textContent = disk.file_system || "本地卷";
    detail.append(used, free, system);
    card.append(head, track, detail); container.appendChild(card);
  });
}

const refreshDiskUsage = isDesktop
  ? createDiskStatisticsRefresh(element("disk-activity"), renderDiskUsage)
  : () => {};

element<HTMLButtonElement>("open-progress").addEventListener("click", async () => {
  try { await invoke("open_progress_window"); }
  catch (error) { showToast(String(error), "error"); }
});

async function waitForShellBridge(expectedReady: boolean, minimumWaitMs: number, timeoutMs = 15000): Promise<RuntimeStatus> {
  const startedAt = Date.now();
  const deadline = Date.now() + timeoutMs;
  let latest: RuntimeStatus | null = null;
  let matchingSamples = 0;

  while (Date.now() < deadline) {
    latest = await invoke<RuntimeStatus>("get_runtime_status");
    if (!latest.service_ready && latest.service_error) throw new Error(latest.service_error);
    const readyMatches = bridgeConfirmationMatches(
      expectedReady,
      latest.explorer_shell_hook_ready,
      latest.explorer_bridge_coverage,
      latest.explorer_bridge_stop_confirmed,
    );
    const minimumWaitElapsed = Date.now() - startedAt >= minimumWaitMs;
    const confirmationBlocked = latest.explorer_shell_hook_error !== null;
    matchingSamples = minimumWaitElapsed && readyMatches && !confirmationBlocked ? matchingSamples + 1 : 0;
    if (matchingSamples >= 2) return latest;
    if (expectedReady && minimumWaitElapsed && latest.explorer_shell_hook_error && !latest.explorer_bridge_coverage?.ready) {
      throw new Error(latest.explorer_shell_hook_error);
    }
    await sleep(250);
  }

  if (!expectedReady && latest?.explorer_shell_hook_error) {
    throw new Error(`关闭桥接未完成：${latest.explorer_shell_hook_error}`);
  }
  const coverage = latest?.explorer_bridge_coverage;
  if (expectedReady && coverage && coverage.ready > 0 && coverage.ready < coverage.total) {
    throw new Error(`Explorer 桥接仅部分就绪（${coverage.ready}/${coverage.total}）；请查看安全诊断。`);
  }
  throw new Error(expectedReady
    ? "等待 Explorer 全部桥接就绪超时，请查看安全诊断。"
    : "等待所有 Explorer 实例确认停止接管超时，请查看安全诊断。");
}

function applyConfirmedRuntimeStatus(status: RuntimeStatus): void {
  // Earlier background polls can return after the switch has been confirmed.
  runtimeRequestRevision += 1;
  currentRuntimeStatus = status;
  setRuntimeCard(runtimeVisualState(status), status);
}

async function setMasterEnabled(input: HTMLInputElement): Promise<void> {
  if (busyControls.has(input)) return;
  const enabled = input.checked;
  const shellInput = element<HTMLInputElement>("shell-hook-enabled");
  const disableButton = element<HTMLButtonElement>("disable-shell-bridge");
  const enableButton = element<HTMLButtonElement>("enable-shell-bridge");
  const controls = [
    input,
    shellInput,
    disableButton,
    enableButton,
    element<HTMLButtonElement>("engine-fastcopy"),
    element<HTMLButtonElement>("engine-native"),
  ];
  setControlFeedback(input, "saving", "正在保存");
  controls.forEach((control) => setControlBusy(control, true));
  let ownsBridgeMutation = false;

  try {
    const activeEngineSwitch = engineSwitchRunner;
    if (activeEngineSwitch) await activeEngineSwitch;
    while (bridgeMutationPending) await sleep(50);
    bridgeMutationPending = true;
    ownsBridgeMutation = true;
    const previousStatus = await invoke<RuntimeStatus>("get_runtime_status");
    await invoke("set_master_enabled", { enabled });
    const persistedConfig = await invoke<AppConfig>("get_config");
    const bridgeShouldRun = enabled
      && persistedConfig.explorer_shell_hook_enabled
      && persistedConfig.engine_mode === "fastcopy";
    let status: RuntimeStatus;
    if (!enabled || bridgeShouldRun || !bridgeConfirmationMatches(
      false, previousStatus.explorer_shell_hook_ready, previousStatus.explorer_bridge_coverage,
      previousStatus.explorer_bridge_stop_confirmed,
    )) {
      status = await waitForShellBridge(
        bridgeShouldRun,
        bridgeShouldRun && !previousStatus.explorer_shell_hook_ready ? 3500 : 250,
      );
    } else {
      status = await invoke<RuntimeStatus>("get_runtime_status");
    }
    applyConfirmedRuntimeStatus(status);
    const confirmedConfig = await loadConfig();
    if (!confirmedConfig) {
      setControlFeedback(input, "error", "保存结果待确认");
      showToast("总开关已提交，但未能回读实际值；请以运行状态卡片为准", "error");
      return;
    }
    setControlFeedback(input, "saved", "已保存并确认");
    showToast(enabled
      ? bridgeShouldRun
        ? "后台接管与 Explorer 桥接已确认恢复"
        : confirmedConfig.engine_mode === "native"
          ? "后台服务已恢复，Explorer 文件操作由 Windows 处理"
          : "后台接管已恢复；Explorer 桥接仍按单独设置保持关闭"
      : "后台接管已暂停，新的文件操作由 Windows 处理");
  } catch (error) {
    await loadConfig();
    await loadRuntimeStatus();
    setControlFeedback(input, "error", "已回读实际状态");
    showToast(`总开关已回读，运行状态未确认完成：${String(error)}`, "error");
  } finally {
    if (ownsBridgeMutation) bridgeMutationPending = false;
    controls.forEach((control) => setControlBusy(control, false));
    if (currentConfig) renderConfig(currentConfig);
  }
}

async function setShellBridgeEnabled(enabled: boolean, trigger: HTMLInputElement | HTMLButtonElement): Promise<void> {
  if (busyControls.has(trigger)) return;
  const input = element<HTMLInputElement>("shell-hook-enabled");
  const disableButton = element<HTMLButtonElement>("disable-shell-bridge");
  const enableButton = element<HTMLButtonElement>("enable-shell-bridge");
  const controls = [
    input,
    disableButton,
    enableButton,
    element<HTMLInputElement>("master-enabled"),
    element<HTMLButtonElement>("engine-fastcopy"),
    element<HTMLButtonElement>("engine-native"),
  ];
  input.checked = enabled;
  setControlFeedback(input, "saving", "正在保存");
  controls.forEach((control) => setControlBusy(control, true));
  let ownsBridgeMutation = false;

  try {
    const activeEngineSwitch = engineSwitchRunner;
    if (activeEngineSwitch) await activeEngineSwitch;
    while (bridgeMutationPending) await sleep(50);
    bridgeMutationPending = true;
    ownsBridgeMutation = true;
    const previousStatus = await invoke<RuntimeStatus>("get_runtime_status");
    const plan = bridgePreferencePlan(enabled, previousStatus.app_enabled, previousStatus.engine_mode);
    await invoke("set_mechanism_enabled", { mechanism: "shell_hook", enabled });
    if (plan.preferenceOnly) {
      const status = await waitForShellBridge(false, 250);
      applyConfirmedRuntimeStatus(status);
      const savedConfig = await loadConfig();
      if (!savedConfig) {
        setControlFeedback(input, "error", "保存结果待确认");
        showToast("桥接偏好已提交，但未能回读实际值", "error");
        return;
      }
      setControlFeedback(input, "saved", "偏好已保存");
      showToast(plan.message);
      return;
    }
    const minimumWaitMs = plan.expectedReady
      ? previousStatus.explorer_shell_hook_ready ? 250 : 3500
      : 250;
    const status = await waitForShellBridge(plan.expectedReady, minimumWaitMs);
    applyConfirmedRuntimeStatus(status);
    const savedConfig = await loadConfig();
    if (!savedConfig) {
      setControlFeedback(input, "error", "保存结果待确认");
      showToast("Explorer 桥接设置已提交，但未能回读实际值", "error");
      return;
    }
    setControlFeedback(input, "saved", "已保存并确认");
    showToast(plan.message);
  } catch (error) {
    await loadConfig();
    await loadRuntimeStatus();
    setControlFeedback(input, "error", "已回读实际状态");
    showToast(`Explorer 桥接设置未确认生效：${String(error)}`, "error");
  } finally {
    if (ownsBridgeMutation) bridgeMutationPending = false;
    controls.forEach((control) => setControlBusy(control, false));
    if (currentConfig) renderConfig(currentConfig);
  }
}

element<HTMLInputElement>("shell-hook-enabled").addEventListener("change", (event) => {
  const input = event.currentTarget as HTMLInputElement;
  void setShellBridgeEnabled(input.checked, input);
});

element<HTMLButtonElement>("disable-shell-bridge").addEventListener("click", (event) => {
  event.preventDefault();
  requestEngine("native");
});

const restoreBridge = element<HTMLButtonElement>("enable-shell-bridge");
const restoreHeading = restoreBridge.closest(".setting-row")?.querySelector(".setting-copy strong");
if (restoreHeading) restoreHeading.textContent = "恢复 FluentCopy 接管";
if (restoreBridge.lastChild?.nodeType === Node.TEXT_NODE) restoreBridge.lastChild.textContent = "恢复接管";
restoreBridge.addEventListener("click", (event) => {
  event.preventDefault();
  requestEngine("fastcopy");
});

async function loadAppInfo(): Promise<void> {
  if (!isDesktop) return;
  try {
    const info = await invoke<AppInfo>("get_app_info");
    element<HTMLElement>("title-version").textContent = info.version;
    element<HTMLElement>("about-version").textContent = info.version;
    element<HTMLElement>("developer-name").textContent = info.developer;
    element<HTMLElement>("developer-email").textContent = info.email;
    const changelog = element<HTMLDivElement>("changelog");
    changelog.replaceChildren();
    info.changelog.forEach((release) => {
      const article = document.createElement("article");
      const heading = document.createElement("div");
      const title = document.createElement("h3"); title.textContent = `v${release.version} · ${release.title}`;
      const date = document.createElement("time"); date.textContent = release.date;
      heading.append(title, date);
      const list = document.createElement("ul");
      release.changes.forEach((change) => { const item = document.createElement("li"); item.textContent = change; list.appendChild(item); });
      article.append(heading, list); changelog.appendChild(article);
    });
  } catch (error) { showToast(String(error), "error"); }
}

element<HTMLButtonElement>("contact-developer").addEventListener("click", async () => {
  const email = element<HTMLElement>("developer-email");
  email.hidden = false;
  try { await navigator.clipboard.writeText(email.textContent ?? ""); showToast("开发者邮箱已复制"); }
  catch { showToast(`开发者邮箱：${email.textContent}`); }
});

const conflictDialog = isDesktop ? installAppConflictDialog({
  listRequests: () => invoke<AppConflictRequest[]>("list_conflict_requests"),
  resolveRequest: (id: number, decision: AppConflictDecision) => (
    invoke("resolve_conflict_request", { id, decision })
  ),
  beforeShow: async () => {
    try {
      await appWindow?.show();
      await appWindow?.setFocus();
    } catch (error) {
      console.warn("show in-app conflict dialog", error);
    }
  },
}) : null;

listen<string>("navigate", (event) => navigate(event.payload)).catch(console.error);
listen("service-status-changed", () => { void loadRuntimeStatus(); }).catch(console.error);
listen<number>("inspect-record", ({ payload }) => {
  if (!Number.isSafeInteger(payload) || payload <= 0) return;
  navigate("tasks", true);
  operationHistoryLoaded = false;
  void inspectTaskRecord(payload);
}).catch(console.error);
listen("task-update", () => {
  refreshTasks();
  loadRuntimeStatus();
  conflictDialog?.coordinator.requestRefresh();
}).catch(console.error);
listen("config-changed", () => { loadConfig(); loadRuntimeStatus(); }).catch(console.error);
listen<string | null>("explorer-pause-changed", ({ payload }) => {
  if (payload) showToast(payload, "error");
  void loadRuntimeStatus();
}).catch(console.error);
listen("startup-settings-changed", loadConfig).catch(console.error);
listen("appearance-changed", loadConfig).catch(console.error);
listen("progress-behavior-changed", loadConfig).catch(console.error);
listen("performance-profile-changed", loadConfig).catch(console.error);

if (isDesktop && !currentConfig) {
  const settingsPages = ':is([data-page="integration"], [data-page="appearance"], [data-page="startup"], [data-page="transfer"], [data-page="engine"])';
  const controls = document.querySelectorAll<HTMLInputElement | HTMLSelectElement | HTMLButtonElement>(
    `#master-enabled, ${settingsPages} :is(input, select, button)`,
  );
  controls.forEach((control) => {
    if (control.closest(".copy-routing, .optional-engine")) return;
    unreadSettingsControls.add(control);
    setControlBusy(control, true);
  });
  void loadConfig();
}
const programFeedback = element<HTMLDialogElement>("program-feedback");
const feedbackForm = element<HTMLFormElement>("program-feedback-form");
const feedbackStatus = element("program-feedback-status");
const feedbackSubmit = element<HTMLButtonElement>("submit-program-feedback");
let feedbackSubmission: { key: string; id: string } | null = null;

element("open-program-feedback").addEventListener("click", () => programFeedback.showModal());
element("close-program-feedback").addEventListener("click", () => programFeedback.close());
feedbackForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (feedbackSubmit.disabled) return;
  const data = new FormData(feedbackForm);
  const message = String(data.get("message") ?? "").trim();
  if (message.length < 5) {
    feedbackStatus.textContent = "请至少写 5 个字，说明遇到的问题或希望增加的功能。";
    return;
  }
  const payload = { kind: data.get("kind"), message, version: element("about-version").textContent };
  const key = JSON.stringify(payload);
  if (feedbackSubmission?.key !== key) feedbackSubmission = { key, id: crypto.randomUUID() };
  feedbackSubmit.disabled = true;
  feedbackStatus.textContent = "正在提交到 LUMINA…";
  try {
    const response = await fetch("https://luminayun.cn/api/programs/fluentcopy/feedback", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...payload, submissionId: feedbackSubmission.id }),
      signal: AbortSignal.timeout(15000),
    });
    const result = await response.json().catch(() => null);
    if (!response.ok || result?.received !== true) {
      throw new Error(result?.error ?? "提交失败，请稍后重试。");
    }
    feedbackForm.reset();
    feedbackSubmission = null;
    feedbackStatus.textContent = "提交内容仅对 LUMINA 管理员可见。";
    programFeedback.close();
    showToast("建议已提交到 LUMINA");
  } catch (error) {
    feedbackStatus.textContent = error instanceof Error ? error.message : "暂时无法连接 LUMINA，请重试。";
  } finally {
    feedbackSubmit.disabled = false;
  }
});

loadAppInfo();
initUpdates();
mountPanelTransfer(isDesktop, () => { navigate("tasks"); void refreshTasks(); });

// Task and configuration events update the panel immediately.  A hidden Tauri
// WebView is not guaranteed to report document.hidden, so a conventional
// setInterval here kept a background renderer and disk sampler alive forever.
// Keep one conservative foreground fallback only for external changes that do
// not produce an application event.
let panelPollTimer: number | null = null;
function panelIsInteractive(): boolean {
  return !document.hidden && document.hasFocus();
}
function stopPanelPolling(): void {
  if (panelPollTimer != null) window.clearTimeout(panelPollTimer);
  panelPollTimer = null;
}
function schedulePanelPolling(): void {
  stopPanelPolling();
  if (!panelIsInteractive()) return;
  panelPollTimer = window.setTimeout(() => {
    panelPollTimer = null;
    if (!panelIsInteractive()) return;
    refreshDiskUsage();
    void Promise.allSettled([loadRuntimeStatus(), refreshTasks()])
      .finally(schedulePanelPolling);
  }, 10_000);
}
function reconcilePanelPolling(): void {
  stopPanelPolling();
  if (!panelIsInteractive()) return;
  if (!currentConfig && configReadsInFlight === 0) void loadConfig();
  loadRuntimeStatus();
  refreshTasks();
  refreshDiskUsage();
  schedulePanelPolling();
}
document.addEventListener("visibilitychange", reconcilePanelPolling);
window.addEventListener("focus", reconcilePanelPolling);
window.addEventListener("blur", reconcilePanelPolling);
reconcilePanelPolling();
