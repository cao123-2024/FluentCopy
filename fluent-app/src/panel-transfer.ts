import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import "./styles/panel-transfer.css";

const limit = 1024;
const leaf = (path: string) => path.split(/[\\/]/).pop() || path;

export function mountPanelTransfer(desktop: boolean, onAccepted: () => void) {
  const launch = document.querySelector<HTMLButtonElement>("#new-transfer")!;
  const dialog = document.createElement("dialog");
  dialog.className = "panel-transfer";
  dialog.setAttribute("aria-labelledby", "transfer-heading");
  dialog.innerHTML = `
    <header><div><span class="eyebrow">内置传输</span><h2 id="transfer-heading">新建传输</h2></div>
      <button type="button" class="secondary-button" data-close aria-label="关闭">关闭</button></header>
    <div class="transfer-mode" role="group" aria-label="传输方式">
      <button type="button" data-copy aria-pressed="true">复制</button>
      <button type="button" data-move aria-pressed="false">移动</button>
    </div>
    <div class="transfer-line"><strong data-count>源项目</strong>
      <button type="button" class="secondary-button" data-files>添加文件</button>
      <button type="button" class="secondary-button" data-folders>添加文件夹</button>
    </div>
    <div class="transfer-items" aria-label="源项目列表"></div>
    <div class="transfer-line"><strong>目标文件夹</strong>
      <button type="button" data-destination class="secondary-button">选择位置</button>
    </div>
    <p data-path>尚未选择</p>
    <p role="status" aria-live="polite"></p>
    <footer>
      <button class="secondary-button" type="button" data-clear>清空</button>
      <button class="primary-button" type="button" data-start>开始复制</button>
    </footer>`;
  document.body.appendChild(dialog);
  const button = (name: string) => dialog.querySelector<HTMLButtonElement>("[data-" + name + "]")!;
  const target = dialog.querySelector<HTMLElement>("[data-path]")!;
  const info = dialog.querySelector<HTMLElement>("[role=status]")!;
  const items = dialog.querySelector<HTMLElement>(".transfer-items")!;
  const count = dialog.querySelector<HTMLElement>("[data-count]")!;
  const selected = new Set<string>();
  let destination = "";
  let moving = false;
  let confirm = false;
  let busy = false;
  function render(warning = "") {
    for (const control of dialog.querySelectorAll("button")) control.disabled = busy;
    button("copy").setAttribute("aria-pressed", String(!moving));
    button("move").setAttribute("aria-pressed", String(moving));
    button("start").disabled = busy || !selected.size || !destination || !desktop;
    button("start").textContent = moving ? confirm ? "确认移动" : "开始移动" : "开始复制";
    count.textContent = selected.size ? "已选 " + selected.size + " 项" : "源项目";
    target.textContent = destination || "尚未选择";
    info.classList.toggle("needs-attention", Boolean(warning || confirm));
    info.textContent = warning || (busy ? "正在处理，请稍候…" : confirm
      ? "将移动 " + selected.size + " 项，成功后它们将离开原位置。请核对目标文件夹。"
      : "同名时先询问。无需等待资源管理器接管。");
  }
  function draw() {
    items.replaceChildren();
    if (!selected.size) items.textContent = "将文件或文件夹拖到这里";
    for (const path of selected) {
      const row = document.createElement("div");
      const title = document.createElement("span");
      title.textContent = leaf(path);
      const location = document.createElement("small");
      location.textContent = path;
      title.append(location);
      title.title = path;
      const remove = document.createElement("button");
      remove.type = "button";
      remove.textContent = "移除";
      remove.setAttribute("aria-label", "移除 " + leaf(path));
      remove.onclick = () => { selected.delete(path); confirm = false; draw(); };
      row.append(title, remove);
      items.append(row);
    }
    render();
  }
  function open() {
    if (!dialog.open) dialog.showModal();
    confirm = false;
    draw();
  }
  function add(paths: string[]) {
    const merged = new Set([...selected, ...paths]);
    if (merged.size > limit) {
      render("一次最多选择 1024 项，可直接添加上层文件夹。未加入本批项目。");
      return;
    }
    for (const path of paths) selected.add(path);
    draw();
  }
  function clear() {
    selected.clear();
    destination = "";
    moving = confirm = false;
    draw();
  }
  async function pick(kind: "files" | "folders" | "destination") {
    if (!desktop || busy) return;
    confirm = false;
    busy = true;
    render();
    let warning = "";
    try {
      if (kind === "destination") {
        const path = await invoke<string | null>("choose_rehearsal_directory", { source: false });
        if (path) destination = path;
      } else {
        const paths = await invoke<string[]>("choose_transfer_items", { folders: kind === "folders" });
        if (new Set([...selected, ...paths]).size > limit) throw new Error("一次最多选择 1024 项，请改选上层文件夹。");
        add(paths);
      }
    } catch (e) { warning = String(e); }
    finally { busy = false; render(warning); }
  }
  async function submit() {
    if (busy || !selected.size || !destination || !desktop) return;
    if (moving && !confirm) { confirm = true; render(); return; }
    busy = true;
    confirm = false;
    render();
    try {
      await invoke<number>("submit_panel_transfer", { sources: [...selected], destination, moving });
    } catch (e) {
      busy = false;
      render(String(e));
      return;
    }
    busy = false;
    clear();
    dialog.close();
    onAccepted();
  }
  launch.addEventListener("click", open);
  button("copy").onclick = () => { moving = confirm = false; render(); };
  button("move").onclick = () => { moving = true; confirm = false; render(); };
  button("clear").onclick = clear;
  button("start").onclick = () => void submit();
  button("close").onclick = () => dialog.close();
  for (const kind of ["files","folders","destination"] as const) button(kind).onclick = () => void pick(kind);
  dialog.addEventListener("cancel", event => { if (busy) event.preventDefault(); });
  dialog.addEventListener("close", clear);
  if (!desktop) return;
  void getCurrentWebview().onDragDropEvent(({payload}) => {
    if (payload.type !== "drop" || busy || !payload.paths.length || document.querySelector("dialog[open]:not(.panel-transfer)")) return;
    open();
    add(payload.paths);
  }).catch(() => { launch.title = "请通过添加文件或文件夹选择项目"; });
}
