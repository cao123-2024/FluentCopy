import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const script = readFileSync(new URL("src/main.ts", root), "utf8").replace(/\r\n/g, "\n");
const styles = readFileSync(new URL("src/styles/fluent.css", root), "utf8");
const tauriBackend = readFileSync(new URL("src-tauri/src/lib.rs", root), "utf8");

test("five complete performance profiles and the extreme-speed switch are visible", () => {
  for (const profile of ["maximum_speed", "speed_priority", "balanced", "responsiveness", "integrity"]) {
    assert.match(html, new RegExp(`data-profile="${profile}"`));
  }
  assert.match(html, /id="extreme-speed-enabled"/);
  assert.match(script, /apply_performance_profile/);
});

test("conflict and progress behavior controls are connected to persistent commands", () => {
  for (const id of [
    "conflict-policy", "show-speed-graph", "show-eta", "show-speed-delta",
    "show-file-rate", "show-current-item", "remember-progress-details",
    "cancel-confirmation", "safe-undo-enabled", "progress-graph-window",
  ]) {
    assert.match(html, new RegExp(`id="${id}"`), `missing ${id}`);
  }
  assert.match(script, /set_conflict_policy/);
  assert.match(script, /save_progress_display_settings/);
});

test("OriginOS-style material choices are persistent, explicit, and adjustable", () => {
  assert.match(html, /id="glass-material"/);
  for (const mode of ["liquid", "liquid_frosted", "frosted"]) {
    assert.match(html, new RegExp(`value="${mode}"`));
  }
  assert.match(html, /id="glass-frost-percent"/);
  assert.match(script, /glass_material/);
  assert.match(script, /glass_frost_percent/);
  assert.match(tauriBackend, /parse_glass_material_mode/);
});

test("advanced engine controls are collapsed and every setting receives explainable help", () => {
  const disclosure = html.match(/<details\b[^>]*id="engine-advanced"[^>]*>/)?.[0] ?? "";
  assert.ok(disclosure);
  assert.doesNotMatch(disclosure, /\bopen\b/);
  assert.match(html, /id="setting-help-dialog"/);
  assert.match(script, /setting-help-button/);
  assert.match(script, /举个例子|setting-help-example/);
});

test("every visible setting row has a dedicated effect and example explanation", () => {
  const rows = html.split('<div class="setting-row').slice(1).map((row) => row.split("</section>")[0]);
  assert.ok(rows.length > 30);
  for (const row of rows) {
    const id = row.match(/<(?:input|select|button)[^>]*\bid="([^"]+)"/)?.[1];
    assert.ok(id, `setting row needs a stable control id: ${row.trim()}`);
    assert.match(script, new RegExp(`"${id}"\\s*:`), `missing dedicated help for ${id}`);
  }
});

test("setting mutations expose per-row saving feedback and restore the previous value on failure", () => {
  assert.match(script, /function setControlFeedback\(/);
  assert.match(script, /aria-live", "polite"/);
  assert.match(script, /const previousValue = readSavedToggleValue\(input\)/);
  assert.match(script, /input\.checked = previousValue/);
  assert.match(script, /设置未生效，已恢复/);
});

test("locking related controls does not leave unrelated rows stuck on saving", () => {
  const busyHelper = script.match(/function setControlBusy[\s\S]*?\n}\n\ntype ControlFeedbackTone/)?.[0] ?? "";
  assert.ok(busyHelper);
  assert.doesNotMatch(busyHelper, /setControlFeedback/);
  assert.match(script, /setControlFeedback\(input, "saving", "正在保存"\)/);
});

test("engine failure copy reports a rollback instead of claiming that the selection was saved", () => {
  assert.doesNotMatch(script, /引擎选择已保存，但实际桥接状态未确认/);
  assert.match(script, /引擎切换未完成，已回读实际状态/);
});

test("profile changes lock the whole preset surface until the backend is read back", () => {
  assert.match(html, /id="profile-save-state"[^>]*aria-live="polite"/);
  assert.match(script, /function setProfileControlsBusy\(/);
  assert.match(script, /document\.querySelectorAll<HTMLButtonElement>\("\[data-profile\]"\)/);
});

test("manual advanced overrides do not leave the extreme preset falsely enabled", () => {
  assert.match(script, /performanceProfileHasOverrides/);
  assert.match(script, /config\.performance_profile === "maximum_speed" && !profileHasOverrides/);
  assert.match(script, /有单项调整/);
});

test("replace conflicts stay managed without promising a Windows conflict prompt", () => {
  assert.match(html, /value="replace">3\. 替换现有项目（会覆盖）/);
  assert.match(script, /在应用内决定如何处理同名项目/);
  assert.doesNotMatch(html, /替换现有项目（Windows 安全确认）/);
});

test("help and settings remain usable in narrow control-panel layouts", () => {
  assert.match(html, /id="fail-open-locked"/);
  assert.match(html, /aria-label="关闭说明"[\s\S]*?<svg/);
  assert.match(styles, /@media \(max-width: 720px\)/);
  assert.match(styles, /\.setting-save-state/);
});

test("the custom titlebar has a WebView2-safe native drag fallback", () => {
  assert.match(html, /class="titlebar"/);
  assert.doesNotMatch(html, /data-tauri-drag-region/);
  assert.match(script, /nativeTitlebar\?\.addEventListener\("pointerdown"/);
  assert.match(script, /appWindow\.startDragging\(\)/);
  assert.match(script, /target\.closest\("button, input, select, textarea, a, \[role='button'\]"\)/);
});

test("the tray exit action explicitly warns that Windows will take back transfers", () => {
  assert.match(html, /退出并交还 Windows/);
  assert.match(tauriBackend, /\.text\("quit", "退出并交还 Windows"\)/);
});
