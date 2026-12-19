export interface FileProfile {
  target: boolean;
  coverage: "complete" | "top_level" | "limit" | "time" | "read_error" | "reparse" | "busy" | "changed";
  elapsed_ms?: number;
  queue_ms?: number;
  entries: number;
  files: number;
  bytes: number;
  types: number[];
  sizes: number[];
}

const fileGroups = ["图片", "视频", "音频", "文档", "压缩包", "程序", "代码与配置", "其他", "无扩展名"];
const sizeGroups = ["<64 KiB", "64 KiB 至 <1 MiB", "1 至 <64 MiB", "≥64 MiB"];
const limits = {
  complete: "",
  top_level: "仅检查顶层，未展开文件夹",
  limit: "达到条目、路径或深度上限",
  time: "达到统计时间上限",
  read_error: "路径已变化或无法读取",
  reparse: "遇到链接或重解析点，未跟随",
  busy: "后台统计繁忙，已跳过",
  changed: "与完成结果不符，已舍弃分布",
};

interface ProfileTask {
  file_profile?: FileProfile | null;
  verified_totals?: boolean;
  file_count: number;
  source_count: number;
  skipped_count?: number;
  replacement_risk?: boolean;
  status: string;
}

interface MetricsTask {
  file_profile?: { target?: boolean; coverage: string } | null;
  file_count: number;
  skipped_count?: number;
  replacement_risk?: boolean;
  completed_target_stats?: boolean;
  verified_totals?: boolean;
  completion_bytes_explicit?: boolean;
  status: string;
}

export function hasFileCount(task: MetricsTask): boolean {
  if (task.replacement_risk) return false;
  if (task.verified_totals ?? task.completed_target_stats) return true;
  return !task.skipped_count && !task.file_profile?.target
    && (task.file_count > 0 || task.file_profile?.coverage === "complete");
}

export function estimatedPayload(task: MetricsTask): boolean {
  return task.status === "completed" && !task.completion_bytes_explicit
    && !(task.verified_totals ?? task.completed_target_stats) && !task.replacement_risk && !task.skipped_count;
}

export function fileProfileRows(task: ProfileTask): [string, string][] {
  const profile = task.file_profile;
  const allSkipped = task.skipped_count && task.skipped_count === task.source_count;
  const basis = task.verified_totals ? `核验总数 ${task.file_count} 个文件 · ` : "";
  if (!profile) {
    const reason = allSkipped ? "全部跳过" : task.replacement_risk ? "未统计合并后的目录"
      : ["preparing", "running", "verifying"].includes(task.status) ? "尚未取得元数据" : "无可用元数据";
    return [["文件分布", basis + "未知 · " + reason]];
  }
  const full = profile.coverage === "complete";
  const scope = profile.target ? "目标" : "源";
  const count = profile.files;
  const valid = (values: number[], labels: string[]) => values.length === labels.length
    && values.every((n) => Number.isSafeInteger(n) && n >= 0)
    && values.reduce((sum, n) => sum + n, 0) === count;
  if (!valid(profile.types, fileGroups) || !valid(profile.sizes, sizeGroups)) {
    return [["文件分布", basis + "未知 · 统计不完整"]];
  }
  const coverage = full ? "完整" : count ? "抽样" : "未知";
  const explanation = limits[profile.coverage];
  const observed = full || count ? `，${count} 个文件` : "";
  const rows: [string, string][] = [["文件分布", basis + `${scope}元数据 · ${coverage} · 检查 ${profile.entries} 项` + observed
    + (explanation ? " · " + explanation : "")]];
  const notes: string[] = [];
  if (profile.coverage !== "changed" && task.verified_totals && task.file_count > 0 && count <= task.file_count) {
    notes.push(`观察 ${count} / ${task.file_count} 个文件`);
  } else if (!full && count) notes.push("仅列已读取文件，未推算总数");
  if (profile.queue_ms) notes.push(`排队 ${profile.queue_ms} ms`);
  if (profile.elapsed_ms != null && profile.coverage !== "busy") {
    notes.push(`扫描 ${profile.elapsed_ms || "<1"} ms`);
  }
  if (profile.target && (count || full)) notes.push("完成后的目标快照，可能含后续变化，不计入均速");
  else if (task.replacement_risk) notes.push("仅统计源，无法从合并目标推算写入量");
  else if (full) notes.push("源元数据已遍历，分布不代表内容核验");
  if (!count) {
    if (notes.length) rows.push(["统计依据", notes.join(" · ")]);
    return rows;
  }
  const groups = (values: number[], labels: string[]) => labels
    .flatMap((label, i) => values[i] ? [label + " " + values[i]] : []).join("　");
  rows.push(["按扩展名", groups(profile.types, fileGroups)], ["按文件大小", groups(profile.sizes, sizeGroups)]);
  if (notes.length) rows.push(["统计依据", notes.join(" · ")]);
  return rows;
}

export function appendFileProfile(parent: HTMLElement, task: ProfileTask): void {
  const list = document.createElement("dl");
  list.className = "task-file-profile";
  for (const [label, text] of fileProfileRows(task)) {
    const term = document.createElement("dt");
    const detail = document.createElement("dd");
    term.textContent = label;
    detail.textContent = text;
    list.append(term, detail);
  }
  parent.appendChild(list);
}
