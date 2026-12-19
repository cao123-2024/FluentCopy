export interface AppConfirmOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  cancelLabel?: string;
  tone?: "normal" | "danger";
}

export function confirmTransferStop(replacementRisk: boolean): Promise<boolean> {
  return showAppConfirm({
    title: replacementRisk ? "停止传输？" : "停止并回滚任务？",
    message: replacementRisk
      ? "替换或合并无法自动还原，停止后请核对两边的文件。"
      : "将停止新的写入，并尝试安全回滚。请等回滚结果显示后再退出 FluentCopy。",
    confirmLabel: replacementRisk ? "停止传输" : "停止并回滚",
    tone: "danger",
  });
}

export type AppConflictDecision = "auto" | "keep_both" | "replace" | "skip";

export interface AppConflictItem {
  source: string;
  target: string;
  target_exists: boolean;
  reserved_by_active_task: boolean;
}

export interface AppConflictRequest {
  id: number;
  task_id: number;
  command: "copy" | "move" | "delete" | "sync" | "verify";
  destination: string;
  items: AppConflictItem[];
  created_at_ms: number;
}

export interface AppConflictView {
  show(
    request: AppConflictRequest,
    decide: (decision: AppConflictDecision) => Promise<void>,
  ): void | Promise<void>;
  hide(): void;
  setSubmitting(submitting: boolean): void;
  setError(message: string | null): void;
}

export const DEFAULT_CONFLICT_DECISION: AppConflictDecision = "keep_both";

export function conflictPollDelayMs(documentHidden: boolean): number {
  return documentHidden ? 1_000 : 600;
}

interface AppConflictCoordinatorOptions {
  listRequests: () => Promise<AppConflictRequest[]>;
  resolveRequest: (id: number, decision: AppConflictDecision) => Promise<void>;
  view: AppConflictView;
  isDocumentHidden?: () => boolean;
  setTimer?: (callback: () => void, delay: number) => number;
  clearTimer?: (id: number) => void;
}

/**
 * Serializes the application-side conflict prompt. Polling is deliberately
 * self-scheduling instead of setInterval-based, so a slow IPC response can
 * never build an overlapping queue of reads.
 */
export class AppConflictCoordinator {
  private readonly listRequests: () => Promise<AppConflictRequest[]>;
  private readonly resolveRequest: (id: number, decision: AppConflictDecision) => Promise<void>;
  private readonly view: AppConflictView;
  private readonly isDocumentHidden: () => boolean;
  private readonly setTimer: (callback: () => void, delay: number) => number;
  private readonly clearTimer: (id: number) => void;
  private activeRequest: AppConflictRequest | null = null;
  private refreshInFlight: Promise<void> | null = null;
  private timer: number | null = null;
  private running = false;
  private disposed = false;
  private submitting = false;
  private refreshRequested = false;

  constructor(options: AppConflictCoordinatorOptions) {
    this.listRequests = options.listRequests;
    this.resolveRequest = options.resolveRequest;
    this.view = options.view;
    this.isDocumentHidden = options.isDocumentHidden ?? (() => document.hidden);
    this.setTimer = options.setTimer ?? ((callback, delay) => window.setTimeout(callback, delay));
    this.clearTimer = options.clearTimer ?? ((id) => window.clearTimeout(id));
  }

  start(): void {
    if (this.running || this.disposed) return;
    this.running = true;
    this.schedule(0);
  }

  stop(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.running = false;
    this.refreshRequested = false;
    if (this.timer !== null) {
      this.clearTimer(this.timer);
      this.timer = null;
    }
    this.hideActiveRequest();
  }

  requestRefresh(): void {
    if (!this.running || this.disposed) return;
    if (this.refreshInFlight) {
      this.refreshRequested = true;
      return;
    }
    this.schedule(0);
  }

  refresh(): Promise<void> {
    if (this.disposed) return Promise.resolve();
    if (this.refreshInFlight) return this.refreshInFlight;
    const refresh = this.performRefresh().finally(() => {
      if (this.refreshInFlight === refresh) this.refreshInFlight = null;
    });
    this.refreshInFlight = refresh;
    return refresh;
  }

  private schedule(delay: number): void {
    if (!this.running || this.disposed) return;
    if (this.timer !== null) this.clearTimer(this.timer);
    this.timer = this.setTimer(() => {
      this.timer = null;
      void this.runScheduledRefresh();
    }, delay);
  }

  private async runScheduledRefresh(): Promise<void> {
    await this.refresh();
    if (!this.running || this.disposed) return;

    // An empty queue used to keep querying the service every 600 ms forever.
    // Conflict registration already updates the owning task, which emits the
    // `task-update` event and calls requestRefresh() below.  Do not keep an
    // idle WebView and an IPC round-trip alive solely to discover a request
    // that the task event will announce.  A visible active dialog retains a
    // low-frequency liveness poll so cancellation from another surface is
    // still reflected even if an event is missed.
    const delay = this.refreshRequested
      ? 0
      : this.activeRequest
        ? conflictPollDelayMs(this.isDocumentHidden())
        : null;
    this.refreshRequested = false;
    if (delay != null) this.schedule(delay);
  }

  private async performRefresh(): Promise<void> {
    let requests: AppConflictRequest[];
    try {
      requests = await this.listRequests();
    } catch (error) {
      if (this.activeRequest) {
        this.view.setError(`暂时无法刷新冲突状态：${errorMessage(error)}`);
      }
      return;
    }
    if (this.disposed) return;

    const request = [...requests].sort((left, right) => left.id - right.id)[0] ?? null;
    if (!request) {
      this.hideActiveRequest();
      return;
    }
    if (this.activeRequest?.id === request.id) return;

    if (this.activeRequest) this.view.hide();
    this.activeRequest = request;
    this.submitting = false;
    this.view.setSubmitting(false);
    this.view.setError(null);
    try {
      await this.view.show(request, (decision) => this.submitDecision(request.id, decision));
    } catch {
      if (this.activeRequest?.id === request.id) {
        this.activeRequest = null;
        this.submitting = false;
        this.view.setSubmitting(false);
        this.view.hide();
      }
    }
  }

  private async submitDecision(requestId: number, decision: AppConflictDecision): Promise<void> {
    if (this.disposed || this.submitting || this.activeRequest?.id !== requestId) return;
    this.submitting = true;
    this.view.setError(null);
    this.view.setSubmitting(true);

    try {
      await this.resolveRequest(requestId, decision);
    } catch (error) {
      if (!this.disposed && this.activeRequest?.id === requestId) {
        this.submitting = false;
        this.view.setSubmitting(false);
        this.view.setError(`处理选择未提交：${errorMessage(error)}。请重试。`);
        await this.refresh();
      }
      return;
    }

    if (this.disposed || this.activeRequest?.id !== requestId) return;
    this.submitting = false;
    this.view.setSubmitting(false);
    this.activeRequest = null;
    this.view.hide();
    await this.refresh();
  }

  private hideActiveRequest(): void {
    if (!this.activeRequest) return;
    this.activeRequest = null;
    this.submitting = false;
    this.view.setSubmitting(false);
    this.view.hide();
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

interface InstallAppConflictDialogOptions {
  listRequests: () => Promise<AppConflictRequest[]>;
  resolveRequest: (id: number, decision: AppConflictDecision) => Promise<void>;
  beforeShow?: () => void | Promise<void>;
}

export interface InstalledAppConflictDialog {
  coordinator: AppConflictCoordinator;
  dispose: () => void;
}

class DomAppConflictView implements AppConflictView {
  private readonly dialog: HTMLDialogElement;
  private readonly count: HTMLElement;
  private readonly source: HTMLElement;
  private readonly target: HTMLElement;
  private readonly details: HTMLDetailsElement;
  private readonly detailsSummary: HTMLElement;
  private readonly items: HTMLOListElement;
  private readonly batchNote: HTMLElement;
  private readonly autoDescription: HTMLElement;
  private readonly error: HTMLElement;
  private readonly status: HTMLElement;
  private readonly buttons: HTMLButtonElement[];
  private readonly beforeShow: () => void | Promise<void>;
  private decide: ((decision: AppConflictDecision) => Promise<void>) | null = null;
  private previouslyFocused: HTMLElement | null = null;

  constructor(beforeShow: () => void | Promise<void> = () => {}) {
    this.dialog = requiredElement<HTMLDialogElement>("[data-app-conflict]");
    this.count = requiredChild<HTMLElement>(this.dialog, "[data-conflict-count]");
    this.source = requiredChild<HTMLElement>(this.dialog, "[data-conflict-source]");
    this.target = requiredChild<HTMLElement>(this.dialog, "[data-conflict-target]");
    this.details = requiredChild<HTMLDetailsElement>(this.dialog, "[data-conflict-details]");
    this.detailsSummary = requiredChild<HTMLElement>(this.dialog, "[data-conflict-details-summary]");
    this.items = requiredChild<HTMLOListElement>(this.dialog, "[data-conflict-items]");
    this.batchNote = requiredChild<HTMLElement>(this.dialog, "[data-conflict-batch-note]");
    this.autoDescription = requiredChild<HTMLElement>(this.dialog, "[data-conflict-auto-description]");
    this.error = requiredChild<HTMLElement>(this.dialog, "[data-conflict-error]");
    this.status = requiredChild<HTMLElement>(this.dialog, "[data-conflict-status]");
    this.buttons = [...this.dialog.querySelectorAll<HTMLButtonElement>("[data-conflict-decision]")];
    this.beforeShow = beforeShow;

    for (const button of this.buttons) {
      button.addEventListener("click", () => {
        const decision = button.dataset.conflictDecision as AppConflictDecision | undefined;
        if (!decision || !this.decide) return;
        void this.decide(decision);
      });
    }
    this.dialog.addEventListener("cancel", (event) => {
      event.preventDefault();
      this.status.textContent = "请选择一种处理方式。如需停止传输，请打开任务窗口。";
    });
  }

  show(
    request: AppConflictRequest,
    decide: (decision: AppConflictDecision) => Promise<void>,
  ): void {
    try {
      void Promise.resolve(this.beforeShow()).catch((error) => {
        console.warn("prepare application conflict dialog", error);
      });
    } catch (error) {
      console.warn("prepare application conflict dialog", error);
    }
    this.decide = decide;
    const itemCount = request.items.length;
    const first = request.items[0];
    this.count.textContent = `${operationLabel(request.command)}任务中有 ${itemCount} 个同名项目等待处理`;
    this.source.textContent = first?.source ?? "来源路径不可用";
    this.target.textContent = first?.target ?? request.destination;
    this.details.open = false;
    this.details.hidden = itemCount <= 1;
    this.detailsSummary.textContent = `查看本批 ${itemCount} 个冲突项目`;
    this.batchNote.textContent = itemCount > 1
      ? `此选择会应用到本批剩余 ${itemCount} 个同名项目`
      : "此选择会应用到本批这个同名项目";
    this.autoDescription.textContent = request.command === "move"
      ? "移动时跳过冲突，避免覆盖目标"
      : "复制时自动改名并保留两者";
    this.items.replaceChildren(...request.items.map((item, index) => conflictItemRow(item, index)));
    this.status.textContent = "请选择一种处理方式；任务会在后台安全等待。";
    this.setError(null);
    this.setSubmitting(false);

    if (activeDialog?.open) activeDialog.close("cancel");
    if (!this.dialog.open) {
      this.previouslyFocused = document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
      this.dialog.showModal();
    }
    this.buttons.find((button) => button.dataset.conflictDecision === DEFAULT_CONFLICT_DECISION)?.focus();
  }

  hide(): void {
    this.decide = null;
    if (this.dialog.open) this.dialog.close();
    const focusTarget = this.previouslyFocused;
    this.previouslyFocused = null;
    if (focusTarget?.isConnected) focusTarget.focus();
  }

  setSubmitting(submitting: boolean): void {
    for (const button of this.buttons) {
      button.disabled = submitting;
      if (submitting) button.setAttribute("aria-busy", "true");
      else button.removeAttribute("aria-busy");
    }
    this.status.textContent = submitting
      ? "正在提交处理选择，请稍候…"
      : "请选择一种处理方式；任务会在后台安全等待。";
  }

  setError(message: string | null): void {
    this.error.hidden = !message;
    this.error.textContent = message ?? "";
  }
}

export function installAppConflictDialog(
  options: InstallAppConflictDialogOptions,
): InstalledAppConflictDialog {
  const view = new DomAppConflictView(options.beforeShow);
  const coordinator = new AppConflictCoordinator({
    listRequests: options.listRequests,
    resolveRequest: options.resolveRequest,
    view,
  });
  const refreshWhenVisible = () => {
    if (!document.hidden) coordinator.requestRefresh();
  };
  const dispose = () => {
    document.removeEventListener("visibilitychange", refreshWhenVisible);
    window.removeEventListener("beforeunload", dispose);
    coordinator.stop();
  };
  document.addEventListener("visibilitychange", refreshWhenVisible);
  window.addEventListener("beforeunload", dispose, { once: true });
  coordinator.start();
  return { coordinator, dispose };
}

function requiredElement<T extends Element>(selector: string): T {
  const value = document.querySelector<T>(selector);
  if (!value) throw new Error(`Missing conflict dialog element: ${selector}`);
  return value;
}

function requiredChild<T extends Element>(parent: ParentNode, selector: string): T {
  const value = parent.querySelector<T>(selector);
  if (!value) throw new Error(`Missing conflict dialog child: ${selector}`);
  return value;
}

function operationLabel(command: AppConflictRequest["command"]): string {
  return ({ copy: "复制", move: "移动", delete: "删除", sync: "同步", verify: "校验" })[command];
}

function conflictItemRow(item: AppConflictItem, index: number): HTMLLIElement {
  const row = document.createElement("li");
  const heading = document.createElement("strong");
  heading.textContent = `冲突 ${index + 1}${item.reserved_by_active_task ? " · 另一传输任务正在使用此名称" : ""}`;
  const source = document.createElement("code");
  source.textContent = `来源：${item.source}`;
  const target = document.createElement("code");
  target.textContent = `目标：${item.target}`;
  row.append(heading, source, target);
  return row;
}

let activeConfirmation: ((accepted: boolean) => void) | null = null;

export function dismissAppConfirm(): void {
  activeConfirmation?.(false);
}

export function showAppConfirm(options: AppConfirmOptions): Promise<boolean> {
  const dialog = document.querySelector<HTMLDialogElement>("[data-app-confirm]");
  if (!dialog) return Promise.resolve(false);

  const title = dialog.querySelector<HTMLElement>("[data-dialog-title]");
  const message = dialog.querySelector<HTMLElement>("[data-dialog-message]");
  const confirm = dialog.querySelector<HTMLButtonElement>("[data-dialog-confirm]");
  const cancel = dialog.querySelector<HTMLButtonElement>("[data-dialog-cancel]");
  if (!title || !message || !confirm || !cancel) return Promise.resolve(false);

  dismissAppConfirm();
  dialog.returnValue = "cancel";
  title.textContent = options.title;
  message.textContent = options.message;
  confirm.textContent = options.confirmLabel ?? "确定";
  cancel.textContent = options.cancelLabel ?? "取消";
  confirm.className = options.tone === "danger" ? "danger-button" : "primary-button";
  dialog.dataset.tone = options.tone ?? "normal";

  return new Promise<boolean>((resolve) => {
    let settled = false;
    const finish = (accepted: boolean) => {
      if (settled) return;
      settled = true;
      confirm.removeEventListener("click", accept);
      cancel.removeEventListener("click", reject);
      dialog.removeEventListener("cancel", onCancel);
      dialog.removeEventListener("close", onClose);
      if (dialog.open) dialog.close(accepted ? "confirm" : "cancel");
      if (activeConfirmation === finish) activeConfirmation = null;
      resolve(accepted);
    };
    const accept = () => finish(true);
    const reject = () => finish(false);
    const onCancel = (event: Event) => { event.preventDefault(); finish(false); };
    const onClose = () => {
      // The preceding request's close event may arrive after showModal().
      if (!dialog.open) finish(dialog.returnValue === "confirm");
    };
    confirm.addEventListener("click", accept);
    cancel.addEventListener("click", reject);
    dialog.addEventListener("cancel", onCancel);
    dialog.addEventListener("close", onClose);
    activeConfirmation = finish;
    dialog.showModal();
    message.scrollTop = 0;
    message.tabIndex = message.scrollHeight > message.clientHeight ? 0 : -1;
    cancel.focus();
  });
}
