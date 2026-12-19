import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

test("shutdown-only command cannot fall through to a runtime or a version dialog", () => {
  const source = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const run = source.slice(source.indexOf("pub fn run()"));
  const command = run.indexOf("if shutdown_request {");
  const startup = run.indexOf("match replacement_parent_pid");
  assert.ok(command >= 0 && command < startup,
    "shutdown-only requests must terminate before normal startup, including replacement waits");
  const branch = run.slice(command, startup);
  assert.match(branch, /signal_existing\(true, false\)/);
  assert.match(branch, /std::process::exit\(if signaled \{ 0 \} else \{ 3 \}\)/);
  assert.doesNotMatch(branch, /MessageBox|Command::new|acquire_native_instance_guard/);
});

test("a second launch cannot initialize Tauri while the primary is still starting", () => {
  const source = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const startup = source.slice(source.indexOf("pub fn run()"));
  const guardStart = startup.indexOf("let native_instance_guard = loop");
  const configStart = startup.indexOf("let (initial_config", guardStart);
  assert.ok(guardStart >= 0 && configStart > guardStart);
  const guard = startup.slice(guardStart, configStart);
  assert.doesNotMatch(guard, /tauri::Builder/);
  assert.match(guard, /wait_for_existing_activation\(background_launch\)/);
  assert.match(guard, /Ok\(Some\(guard\)\) => break guard/);
  assert.match(guard, /if !background_launch/);
  const retryStart = source.indexOf("fn wait_for_existing_activation(");
  assert.ok(retryStart >= 0);
  const retry = source.slice(retryStart, source.indexOf("\nfn ", retryStart + 3));
  assert.match(retry, /signal_existing\(false, background_launch\)/);
  assert.match(retry, /acquire_native_instance_guard\(\)/);
  assert.match(retry, /deadline/);
});

test("startup settings distinguish the app preference from Windows disabling launch", () => {
  const root = new URL("../", import.meta.url);
  const backend = readFileSync(new URL("src-tauri/src/lib.rs", root), "utf8");
  const frontend = readFileSync(new URL("src/main.ts", root), "utf8");
  const page = readFileSync(new URL("index.html", root), "utf8");
  assert.match(backend, /autostart_blocked_by_windows:\s*config\.autostart\s*&&\s*startup::windows_startup_is_disabled\(\)/);
  assert.match(page, /id="autostart-enabled"[^>]*aria-describedby="autostart-system-status"/);
  assert.match(frontend, /status\.autostart_blocked_by_windows\s*\?\s*"Windows 已在启动应用中关闭 FluentCopy/);
  assert.doesNotMatch(frontend, /"已启用开机启动，并在登录时/);
});
