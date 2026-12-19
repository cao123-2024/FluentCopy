import { invoke, Channel } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { showAppConfirm } from "./app-dialog.ts";

interface DownloadProgress { bytes: number; total: number }
type Mode = "manual" | "notify" | "automatic";
interface Release { version: string; installed: boolean; size: number; staged: boolean }
interface Environment {
  current?: string;
  installed: boolean;
  elevated: boolean;
  policy: { mode: Mode; attempted: string | null } | null;
  policy_error: string | null;
  release: Release | null;
}
interface Schedule {
  last: number;
  retry: number;
  pending: string;
  ignored: string;
  deferred: string;
  until: number;
  failed: string;
}
const day = 86_400_000;
const storageKey = "fluentcopy.update-reminders.2";
const oldKey = "fluentcopy.update-preferences.1";

// Only the native policy can authorize an automatic installation.
export function initialMode(saved: Mode | undefined, old: unknown): Mode {
  if (saved) return saved;
  return old && typeof old === "object" && "enabled" in old && old.enabled === false ? "manual" : "notify";
}

export function readSchedule(raw: string | null): Schedule {
  const p = JSON.parse(raw || "{}") ?? {};
  const time = (value: number) => Number.isSafeInteger(value) && value > 0 ? value : 0;
  const tag = (value: string) => typeof value === "string" ? value : "";
  return {
    last: time(p.last), retry: time(p.retry), pending: tag(p.pending), ignored: tag(p.ignored),
    deferred: tag(p.deferred), until: time(p.until), failed: tag(p.failed),
  };
}

export function suppressed(schedule: Schedule, version: string, now: number) {
  return !!version && (schedule.ignored === version ||
    (schedule.deferred === version && schedule.until > now));
}

export function dueUpdate(mode: Mode, schedule: Schedule, now: number, resume: boolean) {
  if (mode === "manual" || (schedule.retry > now && schedule.retry <= now + day)) return false;
  return !schedule.last || now < schedule.last || now - schedule.last >= day
    || (resume && mode === "automatic" && !!schedule.pending && schedule.failed !== schedule.pending
      && !suppressed(schedule, schedule.pending, now));
}

export function automaticStep(mode: Mode, env: Environment, schedule: Schedule, info: Release, now: number) {
  if (mode !== "automatic" || env.policy?.mode !== "automatic" || env.policy_error ||
      env.elevated || !env.installed || !info.installed || env.policy.attempted === info.version ||
      schedule.failed === info.version || suppressed(schedule, info.version, now)) return "none";
  return info.staged ? "wait" : "download";
}

export function initUpdates() {
  const root = document.getElementById("app-updates")!;
  if (!root || root.childElementCount) return;
  void import("./styles/updates.css");
  root.innerHTML = `
    <div class="update-row">
      <div class="update-copy">
        <h3>软件更新</h3>
        <p id="update-status" role="status" aria-live="polite">正在读取更新设置…</p>
        <progress hidden aria-label="下载更新" max="100"></progress>
      </div>
      <button class="secondary-button" id="update-check" disabled>检查更新</button>
      <button class="primary-button" id="update-action" hidden></button>
    </div>
    <fieldset class="update-modes" disabled>
      <legend>更新方式</legend>
      <label><input type="radio" name="update-mode" value="notify"><span>检查后通知<small>每天检查，由你下载安装</small></span></label>
      <label><input type="radio" name="update-mode" value="manual"><span>手动检查<small>仅在点击检查时连接 GitHub</small></span></label>
      <label><input type="radio" name="update-mode" value="automatic"><span>空闲时自动安装<small>自动下载，安装前可取消</small></span></label>
    </fieldset>
    <p id="update-detail"></p>
    <p id="update-storage" role="alert" hidden></p>
    <div class="update-row update-reminders" hidden>
      <button class="secondary-button small" id="update-later">明天提醒</button>
      <button class="secondary-button small" id="update-skip">本版不再提示</button>
    </div>`;
  const banner = document.createElement("aside");
  banner.id = "update-notice";
  banner.hidden = true;
  banner.innerHTML = `<span role="status"></span><button class="secondary-button small">查看更新</button>
    <button class="secondary-button small">明天提醒</button><button class="secondary-button small">本版不再提示</button>`;
  document.body.append(banner);
  const [view, defer, skip] = Array.from(banner.querySelectorAll("button"));
  const notice = banner.querySelector("span")!;
  const button = (id: string) => document.getElementById(id) as HTMLButtonElement;
  const check = button("update-check");
  const action = button("update-action");
  const later = button("update-later");
  const ignore = button("update-skip");
  const modes = root.querySelector("fieldset")!;
  const options = Array.from(modes.querySelectorAll("input"));
  const progress = root.querySelector("progress")!;
  const status = document.getElementById("update-status")!;
  const detail = document.getElementById("update-detail")!;
  const storage = document.getElementById("update-storage")!;
  const about = document.querySelector<HTMLButtonElement>('[data-page-target="about"]');
  if (!window.__TAURI_INTERNALS__) {
    status.textContent = "请在桌面应用中检查更新";
    return;
  }

  let mode: Mode = "manual";
  let env: Environment | null = null;
  let release: Release | null = null;
  let schedule = readSchedule(null);
  let legacy: unknown;
  let storageOk = true;
  let busy = true;
  let waiting = false;
  let countdown = 0;
  let timer: number | undefined;
  let generation = 0;
  let announcing = false;
  let autoInstalling = false;
  let nextArm = 0;
  let error = "";
  const visible = () => !document.hidden && document.hasFocus() && !document.querySelector("dialog[open]");
  const restricted = () => !env?.installed || env.elevated;
  const invokeInstall = (operation: "manual" | "arm" | "automatic" | "cancel", version: string) =>
    invoke<boolean>("install_update", { action: operation, version });
  function storageFailure() {
    storageOk = false;
    storage.hidden = false;
    storage.textContent = "本地提醒记录无法读写，已暂停自动安装。本次提醒选择仅在当前窗口生效。";
  }
  try {
    schedule = readSchedule(localStorage.getItem(storageKey));
    legacy = JSON.parse(localStorage.getItem(oldKey) || "null");
  } catch { storageFailure(); }
  function save() {
    try { localStorage.setItem(storageKey, JSON.stringify(schedule)); }
    catch { storageFailure(); }
  }
  function render() {
    const version = release?.version || schedule.pending;
    const remind = !!version && !suppressed(schedule, version, Date.now());
    about?.classList.toggle("has-update", remind);
    about?.setAttribute("aria-label", remind ? "关于，有新版本" : "关于");
    modes.disabled = busy;
    for (const option of options) {
      option.checked = !!env && !env.policy_error && option.value === mode;
      option.disabled = option.value === "automatic" && (restricted() || !storageOk);
    }
    check.disabled = busy || !!countdown;
    action.disabled = busy || !!countdown;
    action.hidden = !release;
    action.textContent = !env?.installed ? "查看便携版" : env.elevated ? "查看发布页"
      : release?.staged ? "安装更新" : "下载更新";
    later.parentElement!.hidden = !release || !remind || (busy && !autoInstalling);
    const restriction = !env ? "尚未确认安装位置。" : !env.installed
      ? "便携版或安装记录不匹配。请从正式发布页获取 ZIP，解压到新目录。"
      : env.elevated ? "当前以管理员运行。请以普通用户身份重新打开安装版，再下载和安装。"
      : mode === "automatic" && storageOk
        ? "每日检查。下载校验后，任务空闲且控制面板可见时倒计时 30 秒，再退出、更新并重新打开。"
        : "仅从 GitHub 正式发布页下载。安装前会再次校验 SHA-256 并确认传输已结束。";
    detail.textContent = restriction;
    if (!busy) {
      const held = schedule.ignored === version && version ? " · 本版已忽略"
        : !remind && version ? " · 已延后提醒" : "";
      const hint = waiting ? " · 等待任务空闲和面板可见" : countdown ? " · 即将自动安装"
        : version && (env?.policy?.attempted === version || schedule.failed === version) ? " · 自动操作已暂停，可手动重试" : "";
      status.textContent = error || (release ? "发现 " + release.version +
        (release.staged ? " · 安装包已校验" : restricted() ? "" : " · " + (release.size / 1048576).toFixed(1) + " MB") + held + hint
        : remind ? "有新版本 " + version + "，点击检查以继续"
        : schedule.last ? "上次检查 " + new Date(schedule.last).toLocaleString() : "尚未检查更新");
    }
    const urgent = !!countdown || autoInstalling;
    banner.hidden = !urgent && !(announcing && remind && release);
    view.hidden = urgent;
    defer.textContent = urgent ? "取消安装，明天提醒" : "明天提醒";
    const message = autoInstalling ? "正在复核安装包和任务状态…"
      : countdown ? `FluentCopy ${version} 将在 ${countdown} 秒后自动安装并重新打开`
      : "FluentCopy " + version + " 已发布";
    if (notice.textContent !== message) notice.textContent = message;
  }
  function cancelTimer() {
    generation++;
    window.clearTimeout(timer);
    if ((countdown || autoInstalling) && release) {
      void invokeInstall("cancel", release.version).catch(() => {
        error = "未能确认取消，请检查安装状态。";
        render();
      });
    }
    countdown = 0;
    waiting = false;
    announcing = false;
  }
  function postpone(forever: boolean) {
    if (!release) return;
    cancelTimer();
    autoInstalling = false;
    if (forever) schedule.ignored = release.version;
    else {
      schedule.deferred = release.version;
      schedule.until = Date.now() + day;
    }
    save();
    error = "";
    render();
  }
  later.onclick = defer.onclick = () => postpone(false);
  ignore.onclick = skip.onclick = () => postpone(true);
  view.onclick = () => {
    announcing = false;
    render();
    about?.click();
    root.scrollIntoView({ block: "center" });
    if (!action.disabled) action.focus({ preventScroll: true });
  };

  async function stage(info: Release) {
    const channel = new Channel<DownloadProgress>();
    progress.hidden = false;
    progress.removeAttribute("value");
    status.textContent = "正在下载 " + info.version;
    channel.onmessage = ({ bytes, total }) => {
      if (progress.hidden || total <= 0) return;
      progress.value = Math.floor(100 * bytes / total);
      if (bytes === total) status.textContent = "正在核对安装包…";
    };
    try {
      release = await invoke<Release>("download_update", { version: info.version, progress: channel });
    } finally { progress.hidden = true; }
  }

  async function planAuto() {
    if (!release || !env || !storageOk) return;
    const info = release;
    const step = automaticStep(mode, env, schedule, info, Date.now());
    if (step === "none") return;
    if (step === "download") {
      try { await stage(info); }
      catch (e) {
        schedule.failed = info.version;
        save();
        throw e;
      }
    }
    waiting = true;
    nextArm = 0;
  }

  async function checkLatest(manual: boolean) {
    if (busy || countdown) return;
    busy = true;
    error = "";
    cancelTimer();
    release = null;
    status.textContent = "正在检查 GitHub 正式版…";
    render();
    try {
      const data = await invoke<Environment>("check_for_update", { localOnly: false });
      if (env) Object.assign(env, { installed: data.installed, elevated: data.elevated });
      else env = { ...data, policy_error: "尚未确认更新偏好" };
      release = data.release;
      schedule.last = Date.now();
      schedule.retry = 0;
      schedule.pending = release?.version ?? "";
      save();
      if (!release) error = "当前已是最新正式版";
      else {
        announcing = !manual && mode !== "manual" && !root.closest(".page.active");
        await planAuto();
      }
    } catch (e) {
      schedule.retry = Date.now() + 3_600_000;
      save();
      error = String(e) + " 可稍后手动重试。";
    } finally {
      busy = false;
      render();
      if (waiting) void arm();
    }
  }

  function pauseAutomatic(message: string) {
    if (release) schedule.failed = release.version;
    save();
    error = message;
    waiting = false;
  }

  async function launch(info: Release, automatic: boolean) {
    const token = generation;
    autoInstalling = automatic;
    busy = true;
    countdown = 0;
    status.textContent = "正在复核正式版、安装包和任务状态…";
    render();
    try {
      await invokeInstall(automatic ? "automatic" : "manual", info.version);
      status.textContent = "安装程序已启动，正在退出…";
    } catch (e) {
      if (token === generation) pauseAutomatic(String(e) + " 请重新检查更新或手动重试。");
      busy = false;
    } finally {
      autoInstalling = false;
      render();
    }
  }

  async function arm() {
    if (busy || countdown || !waiting || !visible() || !release || Date.now() < nextArm) return;
    const info = release;
    const token = ++generation;
    busy = true;
    nextArm = Date.now() + 30_000;
    render();
    try {
      if (!await invokeInstall("arm", info.version)) return;
      if (token !== generation || !visible()) {
        await invokeInstall("cancel", info.version);
        return;
      }
      waiting = false;
      announcing = false;
      const start = performance.now();
      function tick() {
        if (generation !== token) return;
        const elapsed = performance.now() - start;
        if (!visible() || elapsed > 35_000) {
          cancelTimer();
          waiting = true;
          render();
          return;
        }
        countdown = Math.max(0, Math.ceil((30_000 - elapsed) / 1000));
        if (countdown === 0) { void launch(info, true); return; }
        render();
        timer = window.setTimeout(tick, 1000);
      }
      tick();
    } catch (e) {
      if (token === generation) pauseAutomatic(String(e));
    } finally {
      busy = false;
      render();
    }
  }

  async function choose(next: Mode) {
    if (busy || (next === mode && env && !env.policy_error)) { render(); return; }
    cancelTimer();
    busy = true;
    render();
    try {
      if (next === "automatic" && !await showAppConfirm({
        title: "开启空闲时自动安装？",
        message: "每天检查 GitHub 正式版并自动下载。安装包通过校验且没有传输时，控制面板将显示 30 秒倒计时。届时可取消，否则将退出并更新 FluentCopy。",
        confirmLabel: "开启自动安装",
      })) return;
      const saved = await invoke<Environment>("check_for_update", { localOnly: true, mode: next });
      if (saved.policy?.mode !== next) throw new Error(saved.policy_error || "未能确认更新设置，请重试。");
      env = saved;
      mode = next;
      error = release ? "" : "更新方式已保存";
      if (release && next === "automatic") {
        error = "";
        await planAuto();
      }
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
      render();
      if (waiting) void arm();
      else due(false);
    }
  }

  async function act() {
    if (busy || countdown || !release) return;
    const info = release;
    busy = true;
    cancelTimer();
    error = "";
    render();
    try {
      if (restricted()) await invoke("open_update_page");
      else if (!info.staged) await stage(info);
      else if (await showAppConfirm({
        title: "安装 FluentCopy " + info.version + "？",
        message: "将再次检查安装包和传输状态。确认空闲后退出当前程序，原位更新并重新打开。请先保存未提交的设置和建议。",
        confirmLabel: "退出并安装",
      })) {
        await launch(info, false);
        return;
      }
    } catch (e) { error = String(e) + " 可重新检查更新。"; }
    busy = false;
    render();
  }

  function due(resume: boolean) {
    if (busy || countdown || !env || env.policy_error) return;
    if (dueUpdate(mode, schedule, Date.now(), resume && !restricted() && storageOk && !release
      && env.policy?.attempted !== schedule.pending)) void checkLatest(false);
    else void arm();
  }

  async function start() {
    try {
      env = await invoke<Environment>("check_for_update", { localOnly: true });
      if (schedule.pending && env.current === schedule.pending) {
        schedule.pending = "";
        save();
      }
      if (env.policy_error) error = env.policy_error;
      else mode = initialMode(env.policy?.mode, legacy);
    } catch (e) { error = "无法确认更新设置，已暂停自动操作。" + String(e); }
    busy = false;
    render();
    window.setTimeout(() => due(true), 4000);
  }
  check.onclick = () => void checkLatest(true);
  action.onclick = () => void act();
  for (const option of options) option.onchange = () => void choose(option.value as Mode);
  function suspend() {
    if (!countdown && !autoInstalling) return;
    cancelTimer();
    if (!autoInstalling) waiting = true;
    else autoInstalling = false;
    render();
  }
  window.addEventListener("blur", suspend);
  document.addEventListener("visibilitychange", () => document.hidden ? suspend() : due(false));
  window.addEventListener("focus", () => due(false));
  void listen("task-update", () => {
    if (countdown || autoInstalling) suspend();
  }).catch(() => { /* Rust also checks task revision and reserves admission. */ });
  window.setInterval(() => { if (waiting && visible()) void arm(); }, 30_000);
  window.setInterval(() => due(false), 3_600_000);
  void start();
}
