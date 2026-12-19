import { bridgeConfirmationMatches, type ExplorerBridgeCoverage } from "./engine-state.ts";

export type FeedbackTone = "saving" | "saved" | "error";
export type TaskCancelStatus =
  | "preparing"
  | "running"
  | "verifying"
  | "rolling_back"
  | "completed"
  | "failed"
  | "cancelled";

export class SerializedSettingsQueue {
  private tail: Promise<void> = Promise.resolve();

  enqueue(task: () => Promise<void>): Promise<void> {
    const operation = this.tail.catch(() => undefined).then(task);
    this.tail = operation.catch(() => undefined);
    return operation;
  }

  wait(): Promise<void> {
    return this.tail;
  }
}

interface TaskDisclosureLike {
  open: boolean;
  dataset: { taskId?: string };
}

export function captureOpenTaskIds(elements: Iterable<TaskDisclosureLike>): Set<number> {
  const result = new Set<number>();
  for (const item of elements) {
    if (!item.open) continue;
    const id = Number(item.dataset.taskId);
    if (Number.isSafeInteger(id)) result.add(id);
  }
  return result;
}

export function nextBusyReferenceCount(current: number, acquire: boolean): number {
  const normalized = Number.isSafeInteger(current) && current > 0 ? current : 0;
  return acquire ? normalized + 1 : Math.max(0, normalized - 1);
}

export function normalizeIntegerSetting(
  raw: string,
  minimum: number,
  maximum: number,
  fallback: number,
): number {
  const trimmed = raw.trim();
  const parsed = trimmed === "" ? Number.NaN : Number(trimmed);
  const integer = Number.isFinite(parsed) ? Math.trunc(parsed) : fallback;
  return Math.min(maximum, Math.max(minimum, integer));
}

interface RuntimeControlReadbackInput {
  appEnabled: boolean;
  autostartEnabled?: boolean;
  startMinimized?: boolean;
  explorerShellHookEnabled?: boolean;
  copyInterceptionEnabled?: boolean;
  moveInterceptionEnabled?: boolean;
  pasteInterceptionEnabled?: boolean;
}

type RuntimeControlId =
  | "master-enabled"
  | "autostart-enabled"
  | "start-minimized"
  | "shell-hook-enabled"
  | "copy-enabled"
  | "move-enabled"
  | "paste-enabled";

export function runtimeControlReadback(
  input: RuntimeControlReadbackInput,
): Partial<Record<RuntimeControlId, boolean>> {
  const result: Partial<Record<RuntimeControlId, boolean>> = {
    "master-enabled": input.appEnabled,
  };
  const optionalControls: Array<[RuntimeControlId, boolean | undefined]> = [
    ["autostart-enabled", input.autostartEnabled],
    ["start-minimized", input.startMinimized],
    ["shell-hook-enabled", input.explorerShellHookEnabled],
    ["copy-enabled", input.copyInterceptionEnabled],
    ["move-enabled", input.moveInterceptionEnabled],
    ["paste-enabled", input.pasteInterceptionEnabled],
  ];
  for (const [id, value] of optionalControls) {
    if (typeof value === "boolean") result[id] = value;
  }
  return result;
}

export function bridgePreferencePlan(
  enabled: boolean,
  appEnabled: boolean,
  engineMode: "fastcopy" | "native",
): { expectedReady: boolean; preferenceOnly: boolean; message: string } {
  const expectedReady = enabled && appEnabled && engineMode === "fastcopy";
  if (!enabled) {
    return {
      expectedReady: false,
      preferenceOnly: false,
      message: "Explorer 桥接偏好已关闭；新的 Explorer 操作由 Windows 处理",
    };
  }
  if (!appEnabled) {
    return {
      expectedReady: false,
      preferenceOnly: true,
      message: "桥接偏好已保存；恢复总开关后会自动接入 Explorer",
    };
  }
  if (engineMode === "native") {
    return {
      expectedReady: false,
      preferenceOnly: true,
      message: "桥接偏好已保存；切回 FluentCopy 后会自动接入 Explorer",
    };
  }
  return {
    expectedReady,
    preferenceOnly: false,
    message: "Explorer 桥接已确认就绪；特殊 Shell 目标仍会安全交还 Windows",
  };
}

type ProfileName = "maximum_speed" | "speed_priority" | "balanced" | "responsiveness" | "integrity";

interface PerformanceProfileComparable {
  performance_profile: ProfileName;
  conflict_policy: string;
  destination_preflight_enabled: boolean;
  shell_refresh_enabled: boolean;
  exact_progress_enabled: boolean;
  show_progress_window: boolean;
  progress_completion_policy: string;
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
  progress_graph_window_seconds: number;
  fastcopy_options: {
    bufsize: number;
    verify: boolean;
    disk_mode: string;
    speed_mode: string;
    low_io: boolean;
    acl: boolean;
    stream: boolean;
    reparse: boolean;
  };
}

const profileExpectations: Record<ProfileName, Omit<PerformanceProfileComparable, "performance_profile">> = {
  maximum_speed: {
    conflict_policy: "auto", destination_preflight_enabled: true, shell_refresh_enabled: false,
    exact_progress_enabled: false, show_progress_window: true, progress_completion_policy: "immediate",
    progress_window_min_bytes: 64 * 1_048_576, progress_window_grace_ms: 250,
    progress_completion_delay_seconds: 1, show_speed_graph: false, show_eta: false,
    show_speed_delta: false, show_file_rate: false, show_current_item: false,
    remember_progress_details: false, cancel_confirmation: false, safe_undo_enabled: false,
    progress_graph_window_seconds: 30,
    fastcopy_options: { bufsize: 0, verify: false, disk_mode: "auto", speed_mode: "full", low_io: false, acl: false, stream: false, reparse: true },
  },
  speed_priority: {
    conflict_policy: "auto", destination_preflight_enabled: true, shell_refresh_enabled: false,
    exact_progress_enabled: false, show_progress_window: true, progress_completion_policy: "delayed",
    progress_window_min_bytes: 8 * 1_048_576, progress_window_grace_ms: 180,
    progress_completion_delay_seconds: 2, show_speed_graph: true, show_eta: true,
    show_speed_delta: false, show_file_rate: false, show_current_item: false,
    remember_progress_details: false, cancel_confirmation: true, safe_undo_enabled: false,
    progress_graph_window_seconds: 45,
    fastcopy_options: { bufsize: 0, verify: false, disk_mode: "auto", speed_mode: "full", low_io: false, acl: false, stream: true, reparse: true },
  },
  balanced: {
    conflict_policy: "auto", destination_preflight_enabled: true, shell_refresh_enabled: true,
    exact_progress_enabled: false, show_progress_window: true, progress_completion_policy: "keep_visible",
    progress_window_min_bytes: 1_048_576, progress_window_grace_ms: 180,
    progress_completion_delay_seconds: 5, show_speed_graph: true, show_eta: true,
    show_speed_delta: false, show_file_rate: true, show_current_item: true,
    remember_progress_details: false, cancel_confirmation: true, safe_undo_enabled: false,
    progress_graph_window_seconds: 60,
    fastcopy_options: { bufsize: 0, verify: false, disk_mode: "auto", speed_mode: "full", low_io: false, acl: false, stream: true, reparse: true },
  },
  responsiveness: {
    conflict_policy: "auto", destination_preflight_enabled: true, shell_refresh_enabled: true,
    exact_progress_enabled: false, show_progress_window: true, progress_completion_policy: "delayed",
    progress_window_min_bytes: 1_048_576, progress_window_grace_ms: 100,
    progress_completion_delay_seconds: 5, show_speed_graph: true, show_eta: true,
    show_speed_delta: true, show_file_rate: true, show_current_item: true,
    remember_progress_details: false, cancel_confirmation: true, safe_undo_enabled: false,
    progress_graph_window_seconds: 90,
    fastcopy_options: { bufsize: 64, verify: false, disk_mode: "auto", speed_mode: "autoslow", low_io: true, acl: false, stream: true, reparse: true },
  },
  integrity: {
    conflict_policy: "auto", destination_preflight_enabled: true, shell_refresh_enabled: true,
    exact_progress_enabled: true, show_progress_window: true, progress_completion_policy: "keep_visible",
    progress_window_min_bytes: 0, progress_window_grace_ms: 0,
    progress_completion_delay_seconds: 10, show_speed_graph: true, show_eta: true,
    show_speed_delta: true, show_file_rate: true, show_current_item: true,
    remember_progress_details: true, cancel_confirmation: true, safe_undo_enabled: true,
    progress_graph_window_seconds: 120,
    fastcopy_options: { bufsize: 64, verify: true, disk_mode: "auto", speed_mode: "autoslow", low_io: true, acl: true, stream: true, reparse: true },
  },
};

export function performanceProfileHasOverrides(config: PerformanceProfileComparable): boolean {
  const expected = profileExpectations[config.performance_profile];
  const optionKeys = Object.keys(expected.fastcopy_options) as Array<keyof typeof expected.fastcopy_options>;
  if (optionKeys.some((key) => config.fastcopy_options[key] !== expected.fastcopy_options[key])) return true;
  const keys = Object.keys(expected).filter((key) => key !== "fastcopy_options") as Array<Exclude<keyof typeof expected, "fastcopy_options">>;
  return keys.some((key) => config[key] !== expected[key]);
}

export function openDisclosureAncestors(elements: Iterable<{ open: boolean }>): number {
  let opened = 0;
  for (const item of elements) {
    if (item.open) continue;
    item.open = true;
    opened += 1;
  }
  return opened;
}

export function progressCurrentItemLabel(show: boolean, currentItem: string | null): string {
  if (!show) return "已在设置中隐藏";
  return currentItem?.trim() || "引擎未提供当前项目";
}

interface ProgressPercentInput {
  status: TaskCancelStatus;
  totalBytes: number;
  reportedPercent: number | null;
  computedPercent: number | null;
}

export function progressPercentViewModel(input: ProgressPercentInput): {
  value: number;
  label: string;
  indeterminate: boolean;
} {
  const active = ["preparing", "running", "verifying", "rolling_back"].includes(input.status);
  const hasExactTotal = input.totalBytes > 0;
  const raw = input.status === "completed"
    ? 100
    : (input.reportedPercent ?? input.computedPercent ?? 0);
  const value = Math.min(100, Math.max(0, Number.isFinite(raw) ? raw : 0));
  return {
    value,
    label: hasExactTotal || input.status === "completed" ? `${Math.round(value)}%` : "直传",
    indeterminate: active && !hasExactTotal,
  };
}

export function speedDeltaHost(
  showGraph: boolean,
  showDelta: boolean,
): "chart" | "summary" | "hidden" {
  if (!showDelta) return "hidden";
  return showGraph ? "chart" : "summary";
}

export function conflictPolicyControlValue<T extends string>(policy: T): T | "ask_app" {
  return policy === "ask_windows" ? "ask_app" : policy;
}

export function taskCancelAvailability(
  status: TaskCancelStatus,
  requestPending: boolean,
  historyAction = false,
  replacementRisk = false,
): { allowed: boolean; label: string } {
  if (historyAction) return { allowed: false, label: "历史操作不可中途取消" };
  if (requestPending) return { allowed: false, label: "正在停止…" };
  if (status === "rolling_back") return { allowed: false, label: replacementRisk ? "正在停止…" : "正在回滚…" };
  if (status === "completed") return { allowed: false, label: "任务已完成" };
  if (status === "failed") return { allowed: false, label: "任务已失败" };
  if (status === "cancelled") return { allowed: false, label: replacementRisk ? "已停止" : "已取消并回滚" };
  return { allowed: true, label: replacementRisk ? "停止传输" : "停止并回滚" };
}

export function replacementStatus(task: { status: TaskCancelStatus; replacement_risk?: boolean }) {
  if (!task.replacement_risk) return null;
  switch (task.status) {
    case "rolling_back": return { label: "正在停止", detail: "等待当前操作结束，替换或合并无法自动还原" };
    case "cancelled": return { label: "已停止", detail: "替换或合并无法自动还原，请核对两边的文件" };
    case "failed": return { label: "传输失败", detail: "替换或合并无法自动还原，请核对两边的文件" };
    default: return null;
  }
}

interface SafetyFallbackInput {
  appEnabled: boolean;
  engineMode: "fastcopy" | "native";
  bridgePreferenceEnabled?: boolean;
  serviceReady: boolean;
  fastCopyAvailable: boolean;
  bridgeReady: boolean;
  bridgeCoverage?: ExplorerBridgeCoverage | null;
  bridgeStopConfirmed?: boolean;
  bridgeError: string | null;
  failOpenToWindows?: boolean;
}

export function safetyFallbackLabel(input: SafetyFallbackInput): string {
  const coverage = input.bridgeCoverage;
  const requestedStop = !input.appEnabled || input.engineMode === "native" || input.bridgePreferenceEnabled === false;
  if (requestedStop && (coverage !== undefined || input.bridgeStopConfirmed !== undefined)
    && !bridgeConfirmationMatches(false, input.bridgeReady, coverage, input.bridgeStopConfirmed)) {
    return "正在确认交还 Windows";
  }
  if (!input.appEnabled) return "接管已暂停";
  if (input.engineMode === "native") return "用户选择 Windows";
  if (input.bridgePreferenceEnabled === false) return "桥接偏好已关闭";
  if (coverage !== undefined && input.serviceReady) {
    if (coverage === null || coverage.total === 0) return "回退状态待确认";
    if (coverage.ready === 0) return "已安全回退 Windows";
    if (coverage.ready < coverage.total) return "部分实例回退 Windows";
    if (!input.bridgeReady || input.bridgeError) return "接管状态待确认";
    return "故障保护已开启";
  }
  if (input.failOpenToWindows === true) return "已安全回退 Windows";
  if (
    !input.serviceReady
    || !input.bridgeReady
    || input.bridgeError !== null
  ) return "已安全回退 Windows";
  return "故障保护已开启";
}

export function feedbackDismissDelay(tone: FeedbackTone): number | null {
  return tone === "saved" ? 1800 : null;
}

export function heldCompletionNotice(message: string): {
  hidden: false;
  held: true;
  message: string;
  keepActionHidden: true;
} {
  return { hidden: false, held: true, message, keepActionHidden: true };
}

function srgbChannel(value: number): number {
  const channel = value / 255;
  return channel <= 0.04045
    ? channel / 12.92
    : ((channel + 0.055) / 1.055) ** 2.4;
}

function relativeLuminance(red: number, green: number, blue: number): number {
  return 0.2126 * srgbChannel(red) + 0.7152 * srgbChannel(green) + 0.0722 * srgbChannel(blue);
}

export function accentForeground(accent: string): "#111111" | "#ffffff" {
  const match = /^#([0-9a-f]{6})$/i.exec(accent.trim());
  if (!match) return "#ffffff";
  const numeric = Number.parseInt(match[1], 16);
  const luminance = relativeLuminance(
    (numeric >> 16) & 0xff,
    (numeric >> 8) & 0xff,
    numeric & 0xff,
  );
  const whiteContrast = 1.05 / (luminance + 0.05);
  const darkLuminance = relativeLuminance(17, 17, 17);
  const darkContrast = (luminance + 0.05) / (darkLuminance + 0.05);
  return darkContrast >= whiteContrast ? "#111111" : "#ffffff";
}

export const progressRefreshEvents = [
  "config-changed",
  "progress-behavior-changed",
  "appearance-changed",
  "performance-profile-changed",
] as const;

interface RuntimeIdentityInput {
  runningVersion: string | null;
  runningExecutable: string | null;
  processElevated: boolean | null;
  processElevationError: string | null;
}

export interface RuntimeIdentityPresentation {
  version: string;
  executable: string;
  elevation: string;
  guidance: string;
  canRestartElevated: boolean;
}

export type AdministratorRestartState = "idle" | "requesting" | "handoff";

export function administratorRestartOverlay(
  baseGuidance: string,
  state: AdministratorRestartState,
): { guidance: string; buttonLabel: string; busy: boolean } {
  if (state === "requesting") {
    return {
      guidance: "正在请求 Windows 管理员授权；取消授权不会关闭当前应用。",
      buttonLabel: "正在请求授权…",
      busy: true,
    };
  }
  if (state === "handoff") {
    return {
      guidance: "管理员实例已启动，正在安全交接；当前窗口会在交接完成后退出。",
      buttonLabel: "正在交接…",
      busy: true,
    };
  }
  return { guidance: baseGuidance, buttonLabel: "以管理员身份重启", busy: false };
}

export function runtimeIdentityPresentation(input: RuntimeIdentityInput): RuntimeIdentityPresentation {
  const version = input.runningVersion?.trim() || "运行版本未上报";
  const executable = input.runningExecutable?.trim() || "运行路径未上报";
  if (input.processElevationError) {
    return {
      version,
      executable,
      elevation: "权限状态未知",
      guidance: `权限检测失败：${input.processElevationError}`,
      canRestartElevated: true,
    };
  }
  if (input.processElevated === true) {
    return {
      version,
      executable,
      elevation: "管理员权限",
      guidance: "当前实例可以访问已获授权的受保护位置。",
      canRestartElevated: false,
    };
  }
  if (input.processElevated === false) {
    return {
      version,
      executable,
      elevation: "普通权限",
      guidance: "受保护位置可能需要 Windows 授权。仅在确有需要时以管理员身份重启。",
      canRestartElevated: true,
    };
  }
  return {
    version,
    executable,
    elevation: "权限状态未上报",
    guidance: "当前版本未提供权限状态；受保护位置会优先采用安全 Windows 语义。",
    canRestartElevated: true,
  };
}
