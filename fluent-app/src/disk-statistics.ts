import { invoke } from "@tauri-apps/api/core";

export interface DiskUsage {
  root: string;
  label: string;
  file_system: string;
  total_bytes: number;
  used_bytes: number;
  free_bytes: number;
  used_percent: number;
}

export function createDiskStatisticsRefresh(
  activity: HTMLElement,
  renderCapacity: (disks: DiskUsage[]) => void,
): () => void {
  let capacityPending = false;
  let activityPending = false;
  return () => {
    if (!capacityPending) {
      capacityPending = true;
      void invoke<DiskUsage[]>("get_disk_usage")
        .then(renderCapacity, () => renderCapacity([]))
        .finally(() => { capacityPending = false; });
    }
    if (!activityPending) {
      activityPending = true;
      void invoke<number | null>("get_disk_activity")
        .then((percent) => {
          activity.textContent = percent === null ? "磁盘活动率采样中" : `磁盘活动 ${percent.toFixed(0)}%`;
        }, () => {
          activity.textContent = "磁盘活动率暂不可用";
        })
        .finally(() => { activityPending = false; });
    }
  };
}
