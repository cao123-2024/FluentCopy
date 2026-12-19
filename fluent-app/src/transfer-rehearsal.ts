import { Channel, invoke } from "@tauri-apps/api/core";

type EntryKind = "file" | "directory" | "reparse_point" | "other";
type StopReason = "cancelled" | "entry_limit" | "time_limit";
type BlockedReason = "same_directory" | "destination_inside_source" | "writes_back_to_source";

interface ScanProgress {
  entries: number;
  files: number;
  directories: number;
  logical_bytes: number;
  conflict_count: number;
}

interface Conflict {
  relative_path: string;
  source_kind: EntryKind;
  target_kind: EntryKind;
}

interface RehearsalResult {
  planned_path: string;
  available_bytes: number | null;
  exceeds_available_space: boolean;
  progress: ScanProgress;
  conflicts: Conflict[];
  issue_count: number;
  issues: { relative_path: string; message: string }[];
  stop: StopReason | null;
  blocked: BlockedReason | null;
}

const labels: Record<EntryKind, string> = {
  file: "文件",
  directory: "文件夹",
  reparse_point: "目录联接、链接或其他重解析点",
  other: "其他类型",
};

const stopped: Record<StopReason, string> = {
  cancelled: "已停止扫描",
  entry_limit: "达到 100,000 项扫描上限",
  time_limit: "达到扫描时间上限",
};

const blocked: Record<BlockedReason, string> = {
  same_directory: "目标与源是同一个文件夹，请另选目标。",
  destination_inside_source: "目标在源文件夹下，复制会进入源目录，请另选目标。",
  writes_back_to_source: "这个目标会将文件夹写回原位置，请另选目标。",
};

const PAGE_SIZE = 24;
const count = new Intl.NumberFormat("zh-CN");

function addRow(list: HTMLElement, path: string, detail: string): void {
  const row = document.createElement("li");
  const name = document.createElement("strong");
  const explanation = document.createElement("span");
  name.textContent = path;
  explanation.textContent = detail;
  row.append(name, explanation);
  list.append(row);
}

function collisionLabel(entry: Conflict): string {
  if (entry.source_kind === "directory" && entry.target_kind === "directory") return "同名文件夹，可逐项检查其内容";
  if (entry.source_kind === "file" && entry.target_kind === "file") return "同名文件，实际处理取决于复制时的选择";
  return `源为${labels[entry.source_kind]}，目标为${labels[entry.target_kind]}`;
}

export function installTransferRehearsal(formatBytes: (bytes: number) => string): void {
  const root = document.querySelector<HTMLElement>('[data-page="rehearsal"]');
  if (!root) return;
  function get<T extends HTMLElement>(id: string): T {
    return root!.querySelector<T>(`#rehearsal-${id}`)!;
  }
  const form = get<HTMLFormElement>("form");
  const source = get<HTMLInputElement>("source");
  const destination = get<HTMLInputElement>("destination");
  const chooseSource = get<HTMLButtonElement>("choose-source");
  const chooseDestination = get<HTMLButtonElement>("choose-destination");
  const start = get<HTMLButtonElement>("start");
  const cancel = get<HTMLButtonElement>("cancel");
  const status = get("status");
  const progress = get("progress");
  const result = get("result");
  const summary = get("summary");
  const conflictList = get("conflicts");
  const issueList = get("issues");
  const issueSection = get("issue-section");
  const more = get<HTMLButtonElement>("more");
  const conflictNote = get("conflict-note");
  let selecting = false;
  let scanning = false;
  let stopping = false;
  let activeChannel: Channel<ScanProgress> | null = null;
  let conflicts: Conflict[] = [];
  let shown = 0;

  function refreshControls(): void {
    const busy = scanning || selecting;
    source.disabled = destination.disabled = chooseSource.disabled = chooseDestination.disabled = busy;
    start.disabled = busy || !source.value.trim() || !destination.value.trim();
    cancel.hidden = !scanning;
  }

  function setStatus(message: string, state = "idle"): void {
    status.textContent = message;
    status.dataset.state = state;
  }

  function resetResult(): void {
    result.hidden = true;
    issueSection.hidden = true;
    progress.hidden = true;
    conflicts = [];
    shown = 0;
    conflictList.replaceChildren();
    issueList.replaceChildren();
    more.hidden = true;
  }

  function showMore(): void {
    const end = Math.min(conflicts.length, shown + PAGE_SIZE);
    for (const entry of conflicts.slice(shown, end)) {
      addRow(conflictList, entry.relative_path, collisionLabel(entry));
    }
    shown = end;
    more.hidden = shown >= conflicts.length;
  }

  function render(report: RehearsalResult): void {
    const partial = report.issue_count > 0 || report.stop !== null;
    get("planned").textContent = report.planned_path;
    result.hidden = false;
    summary.hidden = report.blocked !== null;
    if (report.blocked) {
      setStatus(blocked[report.blocked], "error");
      return;
    }
    setStatus(partial
      ? `${report.stop ? `${stopped[report.stop]}。 ` : ""}扫描不完整，以下统计仅包括已检查项。`
      : "彩排完成。正式复制前，文件和可用空间仍可能变化。", partial ? "warning" : "success");
    const stats = report.progress;
    get("size-label").textContent = partial ? "已统计源文件用量" : "预计源文件用量";
    get("size").textContent = formatBytes(stats.logical_bytes);
    get("space").textContent = report.available_bytes === null ? "无法读取" : formatBytes(report.available_bytes);
    get("counts").textContent = `${count.format(stats.files)} 个文件 · ${count.format(stats.directories)} 个文件夹`;
    get("capacity").textContent = report.available_bytes === null ? "无法判断可用空间。"
      : report.exceeds_available_space ? "已统计用量超过目标可用空间。"
      : partial ? "完成扫描前无法判断目标空间是否足够。"
      : "按当前估算，源文件用量未超过目标可用空间。";
    get("capacity").dataset.state = report.exceeds_available_space ? "warning" : "idle";
    conflicts = report.conflicts;
    const total = count.format(stats.conflict_count);
    conflictNote.textContent = conflicts.length < stats.conflict_count
      ? `发现 ${total} 项，保留前 ${count.format(conflicts.length)} 项路径。`
      : conflicts.length > 0 ? `发现 ${total} 项。` : partial ? "已检查范围内未发现同名项。" : "未发现同名项。";
    showMore();
    report.issues.forEach(issue => addRow(issueList, issue.relative_path, issue.message));
    get("issue-note").textContent = `${count.format(report.issue_count)} 处无法完整检查，显示前 ${count.format(report.issues.length)} 处。`;
    issueSection.hidden = report.issue_count === 0;
  }

  async function choose(input: HTMLInputElement): Promise<void> {
    selecting = true;
    refreshControls();
    try {
      const path = await invoke<string | null>("choose_rehearsal_directory", { source: input === source });
      if (path !== null) {
        input.value = path;
        resetResult();
        setStatus("选好两个位置后开始彩排。");
      }
    } catch (error) {
      setStatus(String(error), "error");
    } finally {
      selecting = false;
      refreshControls();
    }
  }

  async function scan(): Promise<void> {
    if (scanning || selecting || !source.value.trim() || !destination.value.trim()) return;
    resetResult();
    scanning = true;
    stopping = false;
    cancel.disabled = true;
    refreshControls();
    setStatus("正在扫描文件夹…");
    progress.hidden = false;
    progress.textContent = "正在核对源与目标位置。";
    const channel = new Channel<ScanProgress>();
    activeChannel = channel;
    channel.onmessage = (update) => {
      if (activeChannel !== channel) return;
      if (!stopping) cancel.disabled = false;
      progress.textContent = `已检查 ${count.format(update.entries)} 项 · ${formatBytes(update.logical_bytes)} · ${count.format(update.conflict_count)} 项同名`;
    };
    try {
      const report = await invoke<RehearsalResult>("preview_transfer_rehearsal", {
        source: source.value,
        destination: destination.value,
        progress: channel,
      });
      render(report);
    } catch (error) {
      setStatus(String(error), "error");
    } finally {
      scanning = false;
      activeChannel = null;
      progress.hidden = true;
      refreshControls();
    }
  }

  chooseSource.addEventListener("click", () => void choose(source));
  chooseDestination.addEventListener("click", () => void choose(destination));
  for (const field of [source, destination]) {
    field.addEventListener("input", () => {
      resetResult();
      setStatus("选好两个位置后开始彩排。");
      refreshControls();
    });
  }
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    void scan();
  });
  cancel.addEventListener("click", async () => {
    const channel = activeChannel;
    if (!channel) return;
    stopping = true;
    cancel.disabled = true;
    try {
      const requested = await invoke<boolean>("cancel_transfer_rehearsal", { scanId: channel.id });
      if (activeChannel !== channel) return;
      if (requested) setStatus("正在停止扫描…");
      else {
        stopping = false;
        cancel.disabled = false;
      }
    } catch (error) {
      if (activeChannel === channel) {
        stopping = false;
        setStatus(String(error), "error");
        cancel.disabled = false;
      }
    }
  });
  more.addEventListener("click", showMore);
  refreshControls();
}

