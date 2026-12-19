export type EngineMode = "fastcopy" | "native";

export interface BridgeRunConfig {
  appEnabled: boolean;
  engineMode: EngineMode;
  bridgePreferenceEnabled: boolean;
}

export interface EngineStateInput extends BridgeRunConfig {
  serviceReady: boolean;
  fastCopyAvailable: boolean;
  bridgeReady: boolean;
  bridgeCoverage?: ExplorerBridgeCoverage | null;
  bridgeStopConfirmed?: boolean;
  bridgeError: string | null;
}

export interface ExplorerBridgeCoverage {
  ready: number;
  total: number;
}

export interface EnginePresentation {
  fastCopySelected: boolean;
  bridgePreferenceChecked: boolean;
  masterCaption: string;
  actualEngineLabel: string;
  bridgeStatusLabel: string;
  bridgePreferenceCaption: string;
  summaryTitle: string;
  summaryDetail: string;
  tone: "ready" | "warning" | "paused" | "starting";
}

export function bridgeShouldRun(config: BridgeRunConfig): boolean {
  return config.appEnabled
    && config.engineMode === "fastcopy"
    && config.bridgePreferenceEnabled;
}

export function bridgeConfirmationMatches(
  expectedReady: boolean,
  bridgeReady: boolean,
  coverage?: ExplorerBridgeCoverage | null,
  stopConfirmed?: boolean,
): boolean {
  if (!expectedReady && stopConfirmed === false) return false;
  if (coverage === undefined) return bridgeReady === expectedReady;
  if (coverage === null) return false;
  return expectedReady
    ? bridgeReady && coverage.total > 0 && coverage.ready === coverage.total
    : !bridgeReady && coverage.ready === 0;
}

export function bridgeCoverageLabel(bridgeReady: boolean, coverage?: ExplorerBridgeCoverage | null): string {
  if (coverage === undefined) return bridgeReady ? "桥接已就绪" : "桥接未就绪";
  if (coverage === null || coverage.total === 0) return "暂无实例状态";
  const counts = `${coverage.ready}/${coverage.total}`;
  if (coverage.ready === 0) return `桥接未就绪（${counts}）`;
  if (coverage.ready < coverage.total) return `部分就绪（${counts}）`;
  return bridgeReady ? `桥接已就绪（${counts}）` : `正在确认（${counts}）`;
}

export function deriveEnginePresentation(input: EngineStateInput): EnginePresentation {
  const fastCopySelected = input.engineMode === "fastcopy";
  const base = {
    fastCopySelected,
    bridgePreferenceChecked: input.bridgePreferenceEnabled,
  };
  const coverage = input.bridgeCoverage;
  const coverageLabel = bridgeCoverageLabel(input.bridgeReady, coverage);
  if (!bridgeShouldRun(input) && (coverage !== undefined || input.bridgeStopConfirmed !== undefined)
    && !bridgeConfirmationMatches(false, input.bridgeReady, coverage, input.bridgeStopConfirmed)) {
    return {
      ...base,
      masterCaption: "正在确认 Explorer 停用接管",
      actualEngineLabel: "正在交还 Windows",
      bridgeStatusLabel: coverage?.ready ? coverageLabel : "正在确认停用",
      bridgePreferenceCaption: "设置已提交；正在复核 Explorer 实例状态",
      summaryTitle: "正在交还 Windows",
      summaryDetail: "确认所有 Explorer 实例都已停止接管后，才会显示停用完成。",
      tone: "starting",
    };
  }

  if (!input.appEnabled) {
    return {
      ...base,
      masterCaption: "接管已暂停 · 新操作由 Windows 处理",
      actualEngineLabel: "Windows（接管已暂停）",
      bridgeStatusLabel: "已安全停用",
      bridgePreferenceCaption: input.bridgePreferenceEnabled
        ? "偏好已保留；恢复总开关后按所选引擎生效"
        : "桥接偏好已关闭",
      summaryTitle: "文件接管已暂停",
      summaryDetail: "后台控制面板仍可使用；新的复制、移动和粘贴操作立即由 Windows 处理。",
      tone: "paused",
    };
  }

  if (!fastCopySelected) {
    return {
      ...base,
      masterCaption: "控制面板运行中 · 新操作由 Windows 处理",
      actualEngineLabel: "Windows 原生复制",
      bridgeStatusLabel: "按引擎停用",
      bridgePreferenceCaption: input.bridgePreferenceEnabled
        ? "偏好已开启；切回 FluentCopy 后自动恢复桥接"
        : "偏好已关闭；重新选择 FluentCopy 时会自动恢复总接管与桥接",
      summaryTitle: "Windows 原生复制正在使用",
      summaryDetail: "FluentCopy 控制面板继续运行，但不接管新的 Explorer 文件操作。",
      tone: "ready",
    };
  }

  if (!input.serviceReady) {
    return {
      ...base,
      masterCaption: "故障保护已生效 · 新操作由 Windows 处理",
      actualEngineLabel: "Windows（故障回退）",
      bridgeStatusLabel: "故障回退中",
      bridgePreferenceCaption: "桥接偏好已开启；后台服务恢复后会重新确认",
      summaryTitle: "后台服务尚未就绪",
      summaryDetail: "后台握手的 20ms 总期限保护已生效，新的 Explorer 操作会立即交还 Windows，不会长期等待 FluentCopy。",
      tone: "starting",
    };
  }

  if (!input.bridgePreferenceEnabled) {
    return {
      ...base,
      masterCaption: "已选择 FluentCopy · Explorer 仍由 Windows 处理",
      actualEngineLabel: "Windows（桥接偏好关闭）",
      bridgeStatusLabel: "偏好已关闭",
      bridgePreferenceCaption: "开启后才会接管 Explorer；命令行始终不接管",
      summaryTitle: "已选择 FluentCopy，但桥接未开启",
      summaryDetail: "当前不会接管 Explorer；开启桥接或再次选择 FluentCopy 即可恢复。",
      tone: "warning",
    };
  }

  if (coverage && coverage.ready > 0 && coverage.ready < coverage.total) {
    return {
      ...base,
      masterCaption: "部分 Explorer 实例已接管",
      actualEngineLabel: input.fastCopyAvailable ? "部分使用 FluentCopy，其余由 Windows 处理" : "部分使用 FluentCopy 内置方式",
      bridgeStatusLabel: coverageLabel,
      bridgePreferenceCaption: "桥接偏好已开启；每个 Explorer 实例单独确认",
      summaryTitle: "Explorer 桥接部分就绪",
      summaryDetail: `${coverage.total} 个 Explorer 实例中有 ${coverage.ready} 个可以接管兼容的操作，其余实例使用 Windows 原生处理。`,
      tone: "warning",
    };
  }

  if (coverage === null || coverage?.total === 0
    || (coverage && coverage.ready > 0 && (!input.bridgeReady || input.bridgeError !== null))) {
    return {
      ...base,
      masterCaption: "正在确认 Explorer 桥接",
      actualEngineLabel: "等待确认",
      bridgeStatusLabel: coverageLabel,
      bridgePreferenceCaption: "桥接偏好已开启，等待 Explorer 实例报告状态",
      summaryTitle: input.bridgeError ? "Explorer 桥接需要处理" : "Explorer 桥接状态待确认",
      summaryDetail: input.bridgeError ?? "正在读取当前 Explorer 的桥接状态。",
      tone: input.bridgeError ? "warning" : "starting",
    };
  }

  if (!bridgeConfirmationMatches(true, input.bridgeReady, coverage) || input.bridgeError) {
    return {
      ...base,
      masterCaption: "故障保护已生效 · 新操作由 Windows 处理",
      actualEngineLabel: "Windows（故障回退）",
      bridgeStatusLabel: coverage ? coverageLabel : input.bridgeError ? "桥接异常" : "正在确认",
      bridgePreferenceCaption: "桥接偏好已开启；确认失败时自动使用 Windows",
      summaryTitle: input.bridgeError ? "Explorer 桥接需要处理" : "正在确认 Explorer 接管",
      summaryDetail: input.bridgeError
        ? "在概览点“新建传输”仍可复制或移动。资源管理器暂由 Windows 处理，详情见安全诊断。"
        : "确认完成前，新的 Explorer 操作保持使用 Windows 原生复制。",
      tone: "warning",
    };
  }

  return {
    ...base,
    masterCaption: "FluentCopy 已接管 Explorer",
    actualEngineLabel: input.fastCopyAvailable ? "FluentCopy" : "FluentCopy · 内置",
    bridgeStatusLabel: coverageLabel,
    bridgePreferenceCaption: "偏好与实际状态一致；后台握手异常时在 20ms 总期限内交还 Windows",
    summaryTitle: "FluentCopy 已接管文件操作",
    summaryDetail: input.fastCopyAvailable
      ? "可使用内置 Windows 文件操作或 FastCopy。每笔任务的实际方式见任务详情。"
      : "使用内置 Windows 文件操作，由 FluentCopy 管理任务和进度。无需另装复制工具。",
    tone: "ready",
  };
}

export function engineChangeMessage(target: EngineMode, presentation: EnginePresentation): string {
  if (target === "native") {
    return "已切换到 Windows 原生复制；Explorer 桥接已安全停用，桥接偏好已保留";
  }
  if (presentation.tone === "ready" && presentation.fastCopySelected) {
    return "FluentCopy 接管已启用，Explorer 桥接已恢复";
  }
  if (presentation.tone === "paused") {
    return "已请求恢复总接管，确认前新的文件操作暂由 Windows 处理";
  }
  return presentation.summaryTitle + "。" + presentation.summaryDetail;
}
