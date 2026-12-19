import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const main = readFileSync(new URL("src/main.ts", root), "utf8").replace(/\r\n/g, "\n");

interface Contract {
  event: string;
  action: string;
  readback: string;
}

const contracts: Record<string, Contract> = {
  "panel-opacity-percent": { event: "change", action: "save_visual_preferences", readback: "glass_opacity_percent" },
  "transfer-material": { event: "change", action: "save_visual_preferences", readback: "transfer_appearance.material" },
  "transfer-frost-percent": { event: "change", action: "save_visual_preferences", readback: "transfer_appearance.frost_percent" },
  "transfer-opacity-percent": { event: "change", action: "save_visual_preferences", readback: "transfer_appearance.opacity_percent" },
  "jelly-stretch-percent": { event: "change", action: "save_visual_preferences", readback: "jelly_stretch_percent" },
  "btn-min": { event: "click", action: "appWindow.minimize", readback: "—" },
  "btn-close": { event: "click", action: "appWindow.close", readback: "close_to_tray" },
  "settings-search": { event: "input/keydown", action: "local search", readback: "—" },
  "master-enabled": { event: "change", action: "set_master_enabled(enabled)", readback: "app_enabled" },
  "restart-admin": { event: "click", action: "restart_as_administrator", readback: "process_elevated" },
  "copy-enabled": { event: "change", action: "set_operation_enabled(copy, enabled)", readback: "intercept_copy_enabled" },
  "move-enabled": { event: "change", action: "set_operation_enabled(move, enabled)", readback: "intercept_move_enabled" },
  "paste-enabled": { event: "change", action: "set_operation_enabled(paste, enabled)", readback: "explorer_paste_enabled" },
  "theme-mode": { event: "change", action: "save_appearance(themeMode, accentColor)", readback: "theme_mode" },
  "liquid-glass-experimental": { event: "change", action: "save_appearance(liquidGlassExperimental)", readback: "liquid_glass_experimental" },
  "glass-material": { event: "change", action: "save_appearance(glassMaterial, frostPercent)", readback: "glass_material" },
  "glass-frost-percent": { event: "input/change", action: "save_appearance(glassMaterial, frostPercent)", readback: "glass_frost_percent" },
  "jelly-interactions-enabled": { event: "change", action: "save_appearance(jellyInteractionsEnabled)", readback: "jelly_interactions_enabled" },
  "jelly-elasticity-percent": { event: "input/change", action: "save_appearance(jellyElasticityPercent)", readback: "jelly_elasticity_percent" },
  "custom-accent": { event: "input/change", action: "save_appearance(themeMode, accentColor)", readback: "accent_color" },
  "preview-name-input": { event: "input", action: "local preview", readback: "—" },
  "preview-kind-input": { event: "input", action: "local preview", readback: "—" },
  "preview-size-input": { event: "input", action: "local preview", readback: "—" },
  "preview-speed-input": { event: "input", action: "local preview", readback: "—" },
  "preview-progress-input": { event: "input", action: "local preview", readback: "—" },
  "autostart-enabled": { event: "change", action: "save_startup_settings(autostart)", readback: "autostart" },
  "start-minimized": { event: "change", action: "save_startup_settings(startMinimized)", readback: "start_minimized" },
  "close-to-tray": { event: "change", action: "save_behavior_settings", readback: "close_to_tray" },
  "show-progress-window": { event: "change", action: "save_behavior_settings", readback: "show_progress_window" },
  "progress-completion-policy": { event: "change", action: "save_behavior_settings", readback: "progress_completion_policy" },
  "progress-window-min-mb": { event: "change", action: "save_behavior_settings", readback: "progress_window_min_bytes" },
  "progress-window-grace-ms": { event: "change", action: "save_behavior_settings", readback: "progress_window_grace_ms" },
  "progress-completion-delay": { event: "change", action: "save_behavior_settings", readback: "progress_completion_delay_seconds" },
  "show-speed-graph": { event: "change", action: "save_progress_display_settings", readback: "show_speed_graph" },
  "show-eta": { event: "change", action: "save_progress_display_settings", readback: "show_eta" },
  "show-speed-delta": { event: "change", action: "save_progress_display_settings", readback: "show_speed_delta" },
  "show-file-rate": { event: "change", action: "save_progress_display_settings", readback: "show_file_rate" },
  "show-current-item": { event: "change", action: "save_progress_display_settings", readback: "show_current_item" },
  "remember-progress-details": { event: "change", action: "save_progress_display_settings", readback: "remember_progress_details" },
  "cancel-confirmation": { event: "change", action: "save_progress_display_settings", readback: "cancel_confirmation" },
  "safe-undo-enabled": { event: "change", action: "save_progress_display_settings", readback: "safe_undo_enabled" },
  "undo-retention-days": { event: "change", action: "save_undo_history_settings", readback: "undo_retention_days" },
  "undo-history-limit": { event: "change", action: "save_undo_history_settings", readback: "undo_history_limit" },
  "progress-graph-window": { event: "change", action: "save_progress_display_settings", readback: "progress_graph_window_seconds" },
  "engine-fastcopy": { event: "click", action: "set_engine_mode(fastcopy)", readback: "engine_mode" },
  "engine-native": { event: "click", action: "set_engine_mode(native)", readback: "engine_mode" },
  "extreme-speed-enabled": { event: "change", action: "apply_performance_profile", readback: "performance_profile + complete preset" },
  "conflict-policy": { event: "change", action: "set_conflict_policy(policy)", readback: "conflict_policy" },
  "conflict-decision-auto": { event: "click", action: "resolve_conflict_request(id, auto)", readback: "pending conflict batch" },
  "conflict-decision-keep-both": { event: "click", action: "resolve_conflict_request(id, keep_both)", readback: "pending conflict batch" },
  "conflict-decision-replace": { event: "click", action: "resolve_conflict_request(id, replace)", readback: "pending conflict batch" },
  "conflict-decision-skip": { event: "click", action: "resolve_conflict_request(id, skip)", readback: "pending conflict batch" },
  "bufsize": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.bufsize" },
  "disk-mode": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.disk_mode" },
  "speed-mode": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.speed_mode" },
  "low-io": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.low_io" },
  "verify": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.verify" },
  "copy-acl": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.acl" },
  "copy-stream": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.stream" },
  "copy-reparse": { event: "change", action: "save_fastcopy_options", readback: "fastcopy_options.reparse" },
  "shell-hook-enabled": { event: "change", action: "set_mechanism_enabled(shell_hook, enabled)", readback: "explorer_shell_hook_enabled" },
  "fail-open-locked": { event: "read-only", action: "always enabled safety invariant", readback: "actual fallback: get_runtime_status.fail_open_to_windows" },
  "destination-preflight-enabled": { event: "change", action: "set_mechanism_enabled(destination_preflight, enabled)", readback: "destination_preflight_enabled" },
  "shell-refresh-enabled": { event: "change", action: "set_mechanism_enabled(shell_refresh, enabled)", readback: "shell_refresh_enabled" },
  "exact-progress-enabled": { event: "change", action: "set_mechanism_enabled(exact_progress, enabled)", readback: "exact_progress_enabled" },
  "redetect-fastcopy": { event: "click", action: "get_runtime_status", readback: "fastcopy_available + fastcopy_path" },
  "reset-fastcopy-path": { event: "click", action: "reset_fastcopy_path", readback: "fastcopy_configured_path" },
  "open-fastcopy-settings": { event: "click", action: "open_fastcopy_settings", readback: "—" },
  "new-blacklist": { event: "keydown Enter", action: "add_blacklist(path)", readback: "path_rules.blacklist" },
  "add-blacklist": { event: "click", action: "add_blacklist(path)", readback: "path_rules.blacklist" },
  "open-progress": { event: "click", action: "open_progress_window", readback: "—" },
  "history-refresh": { event: "click", action: "list_operation_history", readback: "operation history" },
  "history-query": { event: "input/compositionend", action: "local history filtering", readback: "visible history records" },
  "recycle-refresh": { event: "click", action: "list_recycle_bin_items", readback: "recycle list" },
  "recycle-select-all": { event: "change", action: "local fresh-token selection", readback: "recycle selection" },
  "recycle-restore": { event: "click", action: "restore_recycle_bin_items", readback: "recycle list" },
  "recycle-delete": { event: "click", action: "permanently_delete_recycle_bin_items", readback: "recycle list" },
  "recycle-empty": { event: "click", action: "empty_recycle_bin", readback: "recycle list" },
  "safety-restart-admin": { event: "click", action: "restart_as_administrator", readback: "process_elevated" },
  "disable-shell-bridge": { event: "click", action: "set_engine_mode(native)", readback: "engine_mode + hook status" },
  "enable-shell-bridge": { event: "click", action: "set_engine_mode(fastcopy)", readback: "engine_mode + hook status" },
  "config-recovery-cancel": { event: "click", action: "dismiss restore dialog", readback: "dialog and restored config status" },
  "config-recovery-confirm": { event: "click", action: "restore_previous_config", readback: "dialog and restored config status" },
  "config-recovery-open": { event: "click", action: "open restore dialog", readback: "dialog and restored config status" },
  "copy-next": { event: "change", action: "set_copy_routing next", readback: "routing notice or status toast" },
  "copy-session": { event: "change", action: "set_copy_routing session", readback: "routing notice or status toast" },
  "copy-routing-retry": { event: "click", action: "get_copy_routing", readback: "routing notice or status toast" },
  "copy-runtime-diagnostics": { event: "click", action: "copy runtime diagnostics", readback: "routing notice or status toast" },
  "rehearsal-cancel": { event: "click", action: "cancel_transfer_rehearsal", readback: "rehearsal form and status" },
  "rehearsal-choose-destination": { event: "click", action: "choose_rehearsal_directory destination", readback: "rehearsal form and status" },
  "rehearsal-choose-source": { event: "click", action: "choose_rehearsal_directory source", readback: "rehearsal form and status" },
  "rehearsal-source": { event: "input", action: "source input", readback: "rehearsal form and status" },
  "rehearsal-destination": { event: "input", action: "destination input", readback: "rehearsal form and status" },
  "rehearsal-start": { event: "submit", action: "preview_transfer_rehearsal", readback: "rehearsal form and status" },
  "rehearsal-more": { event: "click", action: "expand rehearsal results", readback: "rehearsal form and status" },
  "task-routing-dismiss": { event: "click", action: "dismiss routing notice", readback: "routing notice or status toast" },
  "new-transfer": { event: "click", action: "open panel transfer dialog", readback: "transfer form and accepted task" },
  "contact-developer": { event: "click", action: "clipboard/email fallback", readback: "developer email" },
  "open-program-feedback": { event: "click", action: "show the feedback dialog", readback: "dialog open state" },
  "close-program-feedback": { event: "click", action: "close the feedback dialog", readback: "dialog open state" },
  "submit-program-feedback": { event: "form submit", action: "post program feedback", readback: "feedback status or success toast" },
};

test("every id-based input/select/button has exactly one documented behavior and readback", () => {
  const ids = [...html.matchAll(/<(?:input|select|button)\b[^>]*\bid="([^"]+)"[^>]*>/g)].map((match) => match[1]);
  assert.equal(new Set(ids).size, ids.length, "interactive ids must be unique");
  assert.deepEqual(Object.keys(contracts).sort(), [...ids].sort());
  for (const [id, contract] of Object.entries(contracts)) {
    assert.ok(contract.event && contract.action && contract.readback, `${id} must document event, action, and readback`);
  }
});

test("anonymous controls belong only to explicitly wired selector groups", () => {
  const anonymous = [...html.matchAll(/<(?:input|select|button)\b([^>]*)>/g)]
    .map((match) => match[1])
    .filter((attributes) => !/\bid="/.test(attributes));
  const allowed = /class="secondary-button small history-attention-filter"|data-page-target=|data-jump=|data-color=|data-profile=|data-material-guide=|value="(?:cancel|confirm)"|data-dialog-(?:cancel|confirm)/;
  const feedbackKind = /^\s+type="radio" name="kind" value="(?:bug|feature)" required\s*\/\s*$/;
  assert.equal(anonymous.every((attributes) => allowed.test(attributes) || feedbackKind.test(attributes)), true);
  assert.match(main, /feedbackForm\.addEventListener\("submit"/);
  assert.match(main, /data\.get\("kind"\)/);
  for (const selector of ["[data-page-target]", "[data-jump]", ".color-swatch", "[data-profile]", "[data-material-guide]"]) {
    assert.match(main, new RegExp(selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")));
  }
});

test("the wiring map records the atomic startup API and in-app conflict policy", () => {
  assert.equal(contracts["autostart-enabled"].action, "save_startup_settings(autostart)");
  assert.equal(contracts["start-minimized"].action, "save_startup_settings(startMinimized)");
  assert.match(main, /invoke\("save_startup_settings", change\)/);
  const backend = readFileSync(new URL("src-tauri/src/lib.rs", root), "utf8");
  assert.match(backend, /fn save_startup_settings\(\s*autostart: Option<bool>,\s*start_minimized: Option<bool>,[\s\S]*?commit_startup_config\(/);
  assert.match(main, /selectedPolicy === "ask_app"/);
  assert.doesNotMatch(main, /set_autostart_enabled/);
});

test("Explorer submission switch explains that it gates both copy and move", () => {
  assert.match(html, /id="paste-enabled"[^>]*aria-label="Explorer 全部文件操作提交"/);
  assert.match(html, /关闭此总入口后，复制与移动开关仅保留偏好，不会接管新任务/);
  assert.match(main, /"paste-enabled": \{ effect: "[^"]*复制、移动和拖放[^"]*总入口/);
});

test("bridge-related switches wait their turn instead of silently dropping a change", () => {
  const masterMutation = main.match(/async function setMasterEnabled[\s\S]*?\n}\n\nasync function setShellBridgeEnabled/)?.[0] ?? "";
  const shellMutation = main.match(/async function setShellBridgeEnabled[\s\S]*?\n}\n\nelement<HTMLInputElement>\("shell-hook-enabled"\)/)?.[0] ?? "";
  assert.ok(masterMutation);
  assert.ok(shellMutation);
  assert.match(masterMutation, /while \(bridgeMutationPending\) await sleep\(50\)/);
  assert.match(shellMutation, /while \(bridgeMutationPending\) await sleep\(50\)/);
  assert.doesNotMatch(masterMutation, /if \(bridgeMutationPending[^\n]*\)[\s\S]{0,80}return/);
  assert.doesNotMatch(shellMutation, /if \(bridgeMutationPending[^\n]*\)[\s\S]{0,80}return/);
});

test("the control panel refreshes when progress behavior changes outside its current save call", () => {
  assert.match(main, /listen\("progress-behavior-changed", loadConfig\)/);
});

test("task cards name the real Windows transaction engine without ambiguous branding", () => {
  assert.match(main, /windows_semantic: "FluentCopy 内置 Windows 文件操作（由 FluentCopy 管理）"/);
  assert.doesNotMatch(main, /Windows兼容语义引擎/);
});
