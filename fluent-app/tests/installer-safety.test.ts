import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

test("installer overrides the default force-kill path for both install and uninstall", () => {
  const config = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
  assert.equal(config.bundle.windows?.nsis?.installerHooks, "installer-hooks.nsh");
  const hooks = readFileSync(new URL("../src-tauri/installer-hooks.nsh", import.meta.url), "utf8");
  assert.match(hooks, /!macroundef CheckIfAppIsRunning/);
  assert.match(hooks, /!macro CheckIfAppIsRunning executableName productName/);
  assert.match(hooks, /FindProcess/);
  assert.match(hooks, /SetErrorLevel 170/);
  // Quit must stop the complete silent installer, not only abort one page.
  assert.match(hooks, /SetErrorLevel 170\s+Quit/);
  assert.doesNotMatch(hooks, /KillProcess|TerminateProcess|taskkill|--shutdown-existing/);
});
