import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { refreshStyledSelects } from "./styled-select";

const choiceNames = {
  auto: "自动",
  fast_copy: "FastCopy",
  windows_semantic: "Windows 文件操作",
};
export type CopyPreference = keyof typeof choiceNames;
interface CopyRouting {
  session: CopyPreference;
  next: CopyPreference | null;
}

function showRoutingError(element: HTMLElement, message: string): void {
  element.parentElement!.hidden = !message;
  if (element.textContent !== message) element.textContent = message;
}

export function installCopyRouting(): () => Promise<void> {
  const session = document.querySelector<HTMLSelectElement>("#copy-session")!;
  const next = document.querySelector<HTMLSelectElement>("#copy-next")!;
  const error = document.getElementById("copy-routing-error")!;
  const retry = document.querySelector<HTMLButtonElement>("#copy-routing-retry")!;
  let revision = 0;
  let saving = false;
  let confirmed: CopyRouting | null = null;
  let saveError = "";

  function render(): void {
    if (confirmed) {
      session.value = confirmed.session;
      next.value = confirmed.next ?? "";
    } else {
      session.selectedIndex = next.selectedIndex = -1;
    }
    session.disabled = next.disabled = saving || !confirmed;
    retry.disabled = saving;
    refreshStyledSelects();
  }

  async function refresh(): Promise<void> {
    if (saving) return;
    const request = ++revision;
    try {
      const routing = await invoke<CopyRouting>("get_copy_routing");
      if (request !== revision) return;
      confirmed = routing;
      showRoutingError(error, saveError);
    } catch (cause) {
      if (request !== revision) return;
      confirmed = null;
      showRoutingError(error, [saveError, `无法读取复制方式：${String(cause)}`].filter(Boolean).join(" "));
    }
    render();
  }

  async function save(scope: keyof CopyRouting, value: string): Promise<void> {
    if (saving || !confirmed || (!value && scope === "session")) return;
    if (value === "fast_copy" && session.querySelector<HTMLOptionElement>('option[value="fast_copy"]')?.disabled) {
      render();
      showRoutingError(error, "FastCopy 状态已变化，请在检查扩展后重新选择。");
      return;
    }
    saving = true;
    ++revision;
    session.disabled = next.disabled = retry.disabled = true;
    saveError = "";
    showRoutingError(error, "");
    try {
      confirmed = await invoke<CopyRouting>("set_copy_routing", { scope, preference: value || null });
    } catch (cause) {
      saveError = `未能更改复制方式：${String(cause)}`;
      showRoutingError(error, saveError);
    } finally {
      saving = false;
      render();
      // A queued copy may have consumed the next choice during the write.
      void refresh();
    }
  }

  session.addEventListener("change", () => { void save("session", session.value); });
  next.addEventListener("change", () => { void save("next", next.value); });
  retry.addEventListener("click", () => {
    saveError = "";
    void refresh();
  });
  const refreshIfVisible = () => {
    if (session.closest(".page.active") && !document.hidden) void refresh();
  };
  window.addEventListener("focus", refreshIfVisible);
  document.addEventListener("visibilitychange", refreshIfVisible);
  listen("copy-routing-changed", refreshIfVisible).catch(console.error);
  document.getElementById("task-routing-dismiss")!.addEventListener("click", () => {
    showRoutingError(document.getElementById("task-routing-error")!, "");
  });
  render();
  return refresh;
}

const savingChoices = new Set<number>();

export function createTaskCopyChoice(
  taskId: number,
  title: string,
  current: CopyPreference,
  refreshTasks: () => Promise<void>,
): HTMLElement {
  const group = document.createElement("div");
  group.className = "task-copy-choice";
  group.id = `copy-choice-${taskId}`;
  group.setAttribute("role", "group");
  group.setAttribute("aria-label", `${title}，仅更改此任务的复制方式`);
  const label = document.createElement("span");
  label.textContent = "仅此任务";
  group.appendChild(label);
  for (const [preference, name] of Object.entries(choiceNames)) {
    const button = document.createElement("button");
    button.type = "button";
    button.dataset.taskAction = `choice-${preference}`;
    button.dataset.taskId = String(taskId);
    button.textContent = name;
    button.setAttribute("aria-pressed", String(preference === current));
    button.addEventListener("click", async () => {
      if (savingChoices.has(taskId) || preference === current) return;
      savingChoices.add(taskId);
      setChoiceBusy(group, true);
      const error = document.getElementById("task-routing-error")!;
      try {
        await invoke<void>("set_task_copy_choice", { taskId, preference });
        if (error.dataset.taskId === String(taskId)) showRoutingError(error, "");
      } catch (cause) {
        error.dataset.taskId = String(taskId);
        showRoutingError(error, `${title} · 复制方式未更改：${String(cause)}`);
      } finally {
        await refreshTasks();
        savingChoices.delete(taskId);
        // A task event can replace the original controls before the reply.
        const liveGroup = document.getElementById(group.id);
        if (liveGroup) setChoiceBusy(liveGroup, false);
      }
    });
    group.appendChild(button);
  }
  setChoiceBusy(group, savingChoices.has(taskId));
  return group;
}

function setChoiceBusy(group: HTMLElement, busy: boolean): void {
  group.setAttribute("aria-busy", String(busy));
  group.querySelectorAll("button").forEach((button) => button.setAttribute("aria-disabled", String(busy)));
}
