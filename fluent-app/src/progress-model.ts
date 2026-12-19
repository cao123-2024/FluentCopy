/**
 * Pure TypeScript transfer progress data model for the progress overlay.
 *
 * Deliberately free of DOM, Tauri, timers and global mutable state so the
 * overlay logic can be unit-tested in isolation.
 */

export interface TransferSample {
  timestampMs: number;
  transferredBytes: number;
  totalBytes: number;
  completedFiles: number | null;
}

export interface TransferMetrics {
  instantaneousBytesPerSecond: number;
  smoothedBytesPerSecond: number;
  progressPercent: number | null;
  etaSeconds: number | null;
  speedDeltaPercent: number | null;
  filesPerSecond: number | null;
}

const MIN_WINDOW_SECONDS = 10;
const MAX_WINDOW_SECONDS = 300;
const SMOOTHED_INTERVALS = 5;

const fileExtensions = {
  image: "jpg jpeg png gif bmp webp avif apng heic heif ico svg tif tiff psd raw dng cr2 cr3 nef arw",
  video: "mp4 mov mkv avi webm wmv flv mpg mpeg m4v m2ts mts vob 3gp",
  audio: "mp3 wav flac aac ogg oga opus m4a wma aiff aif mid midi",
  pdf: "pdf",
  document: "doc docx docm dot dotx odt rtf pages wps epub",
  spreadsheet: "xls xlsx xlsm xlsb xltx ods csv tsv numbers et",
  slides: "ppt pptx pptm pps ppsx odp key dps",
  archive: "zip 7z rar tar gz tgz bz2 xz zst cab iso jar",
  program: "exe msi msp msix appx appxbundle dll com scr bin",
  code: "txt md markdown log json jsonc jsonl xml ini cfg conf toml yaml yml js jsx ts tsx mts cts mjs cjs py rs go java cs c cc cpp h hpp html htm css scss sh bash ps1 bat cmd sql rb php swift kt lua",
} as const;

type FileIcon = keyof typeof fileExtensions;
type TransferIcon = FileIcon | "multi" | "folder" | "file";
export type TransferSourceKind = "files" | "folder" | "items";

const iconsByExtension = new Map<string, FileIcon>();
for (const kind of Object.keys(fileExtensions) as FileIcon[]) {
  for (const extension of fileExtensions[kind].split(" ")) {
    iconsByExtension.set(extension, kind);
  }
}

export interface ExecutionInfo {
  engine: "fast_copy" | "windows_semantic" | "same_volume_move" | "skipped" | null;
  reason: string;
  fallback: boolean;
}

const executionNames = {
  fast_copy: "FastCopy",
  windows_semantic: "Windows 文件操作",
  same_volume_move: "同卷直接移动",
  skipped: "无需写入",
};

// The task's internal engine also coordinates cancellation before any route is chosen.
// Only the execution report identifies the route used for this operation.
export function executionPresentation(execution: ExecutionInfo | null | undefined, status?: string) {
  const reason = execution?.reason?.trim() ?? "";
  const fallback = execution?.fallback === true;
  if (!execution?.engine) {
    const waiting = status === "preparing" || status === "prepared";
    const state = waiting ? "等待执行" : execution ? "未执行" : "引擎未记录";
    return { label: fallback ? `${state} · 已回退` : state, reason, fallback };
  }
  const engine = execution.engine;
  const name = executionNames[engine] ?? "未知引擎";
  const label = engine === "skipped" && !fallback ? name : `${name} · ${fallback ? "已回退" : "未回退"}`;
  return { label, reason, fallback };
}

interface TransferHeadingInput {
  command: "copy" | "move";
  status: string;
  title: string;
  source_count: number;
  source_kind?: TransferSourceKind | null;
  source_preview: readonly string[];
  current_item: string | null;
  history_action?: boolean;
}

function itemName(path: string): string {
  return path.replace(/[\\/]+$/, "").split(/[\\/]/).at(-1) ?? "";
}

function fileIcon(name: string): TransferIcon {
  const dot = name.lastIndexOf(".");
  return dot > 0 ? iconsByExtension.get(name.slice(dot + 1).toLowerCase()) ?? "file" : "file";
}

function windowsPathKey(path: string): string {
  return path.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}

export function transferHeading(task: TransferHeadingInput, showItem: boolean): {
  title: string;
  kind: TransferIcon;
  item: { label: string; name: string; path: string } | null;
} {
  const running = task.status === "running";
  const showTransferTitle = !task.history_action && (running || task.status === "preparing");
  const action = task.command === "move" ? "移动" : "复制";
  const single = task.source_count === 1;
  const folder = task.source_kind === "folder";
  const previewPath = task.source_preview[0] ?? "";
  const previewName = itemName(previewPath);
  const livePath = running && showItem ? task.current_item ?? "" : "";
  const liveName = itemName(livePath);
  const isFolder = folder && (!liveName || windowsPathKey(livePath) === windowsPathKey(previewPath));
  const kind = isFolder ? "folder" : liveName ? fileIcon(liveName)
    : !single ? "multi" : task.source_kind === "files" ? fileIcon(previewName) : "file";
  let title = task.title;
  if (showTransferTitle) {
    let subject = "文件";
    if (folder) subject = "文件夹";
    else if (single && task.source_kind === "files" && previewName) subject = ` ${previewName}`;
    else if (task.source_count > 1 && task.source_kind === "files") subject = ` ${task.source_count} 个文件`;
    title = `正在${action}${subject}`;
  }
  if (liveName) return { title, kind, item: { label: "当前项目", name: liveName, path: livePath } };
  if (showItem && showTransferTitle && previewName) {
    const labelRoot = folder ? "本次文件夹" : task.source_kind === "files" ? "本次文件" : "本次源项目";
    const label = single ? labelRoot : `${labelRoot}之一`;
    return { title, kind, item: { label, name: previewName, path: previewPath } };
  }
  return { title, kind, item: null };
}

export function completedItemCountLabel(fileCount: number, sourceCount: number, countVerified = false): string {
  if (Number.isSafeInteger(fileCount) && (fileCount > 0 || (fileCount === 0 && countVerified))) {
    return `共 ${fileCount} 个文件`;
  }
  if (Number.isSafeInteger(sourceCount) && sourceCount > 0) return `已完成 ${sourceCount} 个源项目；内部数量未计算`;
  return "数量未计算";
}

export function skippedTransferResult(task: { source_count: number; skipped_count?: number; undo_reason?: string | null }): {
  title: string;
  detail: string;
} | null {
  const count = task.skipped_count ?? 0;
  const skipped = Number.isSafeInteger(count) && count > 0 ? `跳过 ${count} 个项目` : null;
  if ((skipped && count === task.source_count) || task.undo_reason === "没有写入目标，因此无需撤销") {
    return { title: "未写入目标", detail: skipped ? `${skipped}，未写入目标` : "本次未写入目标" };
  }
  if (!skipped) return null;
  const processed = Number.isSafeInteger(task.source_count) && task.source_count > count
    ? `已处理 ${task.source_count - count} 项，` : "";
  return { title: "已处理，有项目跳过", detail: `${processed}${skipped}，请核对目标结果` };
}

function clampWindow(seconds: number): number {
  if (!Number.isFinite(seconds)) {
    return MIN_WINDOW_SECONDS;
  }
  return Math.min(MAX_WINDOW_SECONDS, Math.max(MIN_WINDOW_SECONDS, seconds));
}

export class TransferHistory {
  private readonly windowMs: number;
  private samplesList: TransferSample[] = [];
  private previousInstantaneousSpeed: number | null = null;
  private finalizedMetrics: TransferMetrics | null = null;

  constructor(windowSeconds: number) {
    this.windowMs = clampWindow(windowSeconds) * 1000;
  }

  push(sample: TransferSample): TransferMetrics {
    const list = this.samplesList;
    const last = list.length > 0 ? list[list.length - 1] : null;

    // Timestamps must be monotonic; ignore strictly out-of-order pushes.
    if (last !== null && sample.timestampMs < last.timestampMs) {
      return this.computeMetrics(false);
    }

    // Backward counters mean the underlying counter was reset: drop the old
    // baseline, seed with this sample and report a zero instantaneous speed.
    if (
      last !== null
      && (sample.transferredBytes < last.transferredBytes
        || (
          sample.completedFiles !== null
          && last.completedFiles !== null
          && sample.completedFiles < last.completedFiles
        ))
    ) {
      this.samplesList = [{ ...sample }];
      this.previousInstantaneousSpeed = null;
      return this.computeMetrics();
    }

    if (last !== null && sample.timestampMs === last.timestampMs) {
      list[list.length - 1] = { ...sample };
    } else {
      list.push({ ...sample });
    }

    this.evict(sample.timestampMs);
    return this.computeMetrics();
  }

  samples(): readonly TransferSample[] {
    return this.samplesList.map((item) => ({ ...item }));
  }

  /** Keep a recently sampled rate briefly across harmless UI-only refreshes. */
  hasFreshTransferSample(maxAgeMs = 2000, nowMs?: number): boolean {
    const samples = this.samplesList;
    const last = samples.at(-1);
    if (last === undefined) return false;
    const now = nowMs ?? last.timestampMs;
    for (let index = samples.length - 1; index > 0; index--) {
      const current = samples[index];
      const previous = samples[index - 1];
      if (now - current.timestampMs > maxAgeMs) return false;
      if (current.timestampMs > previous.timestampMs
        && current.transferredBytes > previous.transferredBytes) return true;
    }
    return false;
  }

  /** Terminal UI refreshes must not manufacture zero-speed intervals. */
  finish(sample: TransferSample): TransferMetrics {
    if (this.finalizedMetrics === null) {
      const lastTimestamp = this.samplesList.at(-1)?.timestampMs ?? sample.timestampMs;
      this.finalizedMetrics = this.push({ ...sample, timestampMs: Math.max(lastTimestamp, sample.timestampMs) });
    }
    return { ...this.finalizedMetrics };
  }

  peakBytesPerSecond(): number | null {
    let peak: number | null = null;
    for (let index = 1; index < this.samplesList.length; index++) {
      const current = this.samplesList[index];
      const previous = this.samplesList[index - 1];
      const elapsed = current.timestampMs - previous.timestampMs;
      const bytes = current.transferredBytes - previous.transferredBytes;
      if (elapsed > 0 && bytes >= 0) {
        const speed = bytes * 1000 / elapsed;
        if (Number.isFinite(speed)) peak = Math.max(peak ?? 0, speed);
      }
    }
    return peak;
  }

  reset(): void {
    this.samplesList = [];
    this.previousInstantaneousSpeed = null;
    this.finalizedMetrics = null;
  }

  private evict(nowMs: number): void {
    const cutoff = nowMs - this.windowMs;
    const list = this.samplesList;
    while (list.length > 0 && list[0].timestampMs < cutoff) {
      list.shift();
    }
  }

  private computeMetrics(updateSpeedBaseline = true): TransferMetrics {
    const list = this.samplesList;
    const last = list.length > 0 ? list[list.length - 1] : null;

    if (last === null) {
      return {
        instantaneousBytesPerSecond: 0,
        smoothedBytesPerSecond: 0,
        progressPercent: null,
        etaSeconds: null,
        speedDeltaPercent: null,
        filesPerSecond: null,
      };
    }

    // Instantaneous speed from the last two valid samples.
    let instantaneousBytesPerSecond = 0;
    let hasValidSpeedInterval = list.length >= 2
      && last.timestampMs > list[list.length - 2].timestampMs;
    if (list.length >= 2) {
      const prev = list[list.length - 2];
      const dtMs = last.timestampMs - prev.timestampMs;
      const dBytes = last.transferredBytes - prev.transferredBytes;
      if (dtMs > 0 && dBytes >= 0) {
        instantaneousBytesPerSecond = (dBytes / dtMs) * 1000;
      }
    }

    // Time-weighted smoothed speed over at most the last 5 intervals
    // (6 samples): total bytes / total time.
    const startIndex = Math.max(0, list.length - (SMOOTHED_INTERVALS + 1));
    const base = list[startIndex];
    const totalTimeMs = last.timestampMs - base.timestampMs;
    const totalBytesDelta = last.transferredBytes - base.transferredBytes;

    let smoothedBytesPerSecond = 0;
    if (totalTimeMs > 0 && totalBytesDelta >= 0) {
      smoothedBytesPerSecond = (totalBytesDelta / totalTimeMs) * 1000;
    }
    if (!Number.isFinite(smoothedBytesPerSecond) || smoothedBytesPerSecond < 0) {
      smoothedBytesPerSecond = 0;
    }

    // Completed-files rate uses the same smoothing window.
    let filesPerSecond: number | null = null;
    if (
      totalTimeMs > 0
      && last.completedFiles !== null
      && base.completedFiles !== null
    ) {
      const completedFilesDelta = last.completedFiles - base.completedFiles;
      if (completedFilesDelta >= 0) {
        filesPerSecond = (completedFilesDelta / totalTimeMs) * 1000;
      }
    }

    // Progress: unknown without a total; clamp 0..100, cap in-flight at 99.9.
    let progressPercent: number | null = null;
    if (last.totalBytes > 0) {
      const rawPercent = (last.transferredBytes / last.totalBytes) * 100;
      let percent: number;
      if (last.transferredBytes >= last.totalBytes) {
        percent = 100;
      } else {
        percent = Math.min(rawPercent, 99.9);
      }
      progressPercent = Math.min(100, Math.max(0, percent));
    }

    // ETA: only with a known total, positive smoothed speed and work left.
    let etaSeconds: number | null = null;
    if (last.totalBytes > 0) {
      const remainingBytes = last.totalBytes - last.transferredBytes;
      if (remainingBytes <= 0) {
        etaSeconds = 0;
      } else if (smoothedBytesPerSecond > 0) {
        etaSeconds = remainingBytes / smoothedBytesPerSecond;
      }
    }

    // User-facing comparison is the real-time speed change from the previous
    // published valid interval, not a change in estimated remaining seconds.
    let speedDeltaPercent: number | null = null;
    if (hasValidSpeedInterval) {
      if (
        this.previousInstantaneousSpeed !== null
        && this.previousInstantaneousSpeed > 0
      ) {
        const delta = (
          (instantaneousBytesPerSecond - this.previousInstantaneousSpeed)
          / this.previousInstantaneousSpeed
        ) * 100;
        speedDeltaPercent = Number.isFinite(delta) ? delta : null;
      }
      if (updateSpeedBaseline) {
        this.previousInstantaneousSpeed = instantaneousBytesPerSecond;
      }
    }

    return {
      instantaneousBytesPerSecond,
      smoothedBytesPerSecond,
      progressPercent,
      etaSeconds,
      speedDeltaPercent,
      filesPerSecond,
    };
  }
}
