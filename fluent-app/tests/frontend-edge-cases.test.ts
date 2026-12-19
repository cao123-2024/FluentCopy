import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { transformSync } from "esbuild";

const readSource = (file: string) => readFileSync(new URL(`../src/${file}`, import.meta.url), "utf8");
const execute = (source: string, context: object) => runInNewContext(
  transformSync(source, { loader: "ts", target: "es2022" }).code,
  context,
);

test("Escape-dismissed settings results cannot be activated with Enter", () => {
  const source = readSource("main.ts");
  const listener = source.match(/^settingsSearch\.addEventListener\("keydown", [\s\S]*?^}\);/m)?.[0];
  assert.ok(listener);
  let onKeyDown!: (event: { key: string; preventDefault(): void }) => void;
  let activations = 0;
  const settingsSearchResults = {
    hidden: false,
    querySelectorAll: () => [{ click: () => { activations++; } }],
  };
  execute(listener, {
    settingsSearch: { addEventListener: (_event: string, handler: typeof onKeyDown) => { onKeyDown = handler; } },
    settingsSearchResults,
    closeSettingSearchResults: () => { settingsSearchResults.hidden = true; },
  });
  const press = (key: string) => onKeyDown({ key, preventDefault() {} });
  press("Enter");
  assert.equal(activations, 1);
  press("Escape");
  assert.equal(settingsSearchResults.hidden, true);
  press("Enter");
  assert.equal(activations, 1);
});

test("a busy settings picker retains keyboard focus during save and readback", () => {
  const refresh = readSource("styled-select.ts").match(/^    const refresh = \(\): void => \{[\s\S]*?^    };/m)?.[0];
  assert.ok(refresh);
  const select = { disabled: true, selectedOptions: [{ textContent: "自动" }], getAttribute: () => "策略" };
  let focused = true;
  const attributes = new Map<string, string>();
  const trigger = {
    set disabled(value: boolean) { if (value) focused = false; },
    setAttribute: (name: string, value: string) => attributes.set(name, value),
  };
  const run = execute(`${refresh}\nrefresh;`, { select, trigger, label: {}, openSelect: null });
  run();
  assert.equal(focused, true);
  assert.equal(attributes.get("aria-disabled"), "true");
  select.disabled = false;
  run();
  assert.equal(focused, true);
  assert.equal(attributes.get("aria-disabled"), "false");
});

for (const outcome of ["resolve", "reject"] as const) {
  test(`an obsolete progress config ${outcome} cannot override the current completion policy`, async () => {
    const refresh = readSource("progress.ts").match(/^async function refreshConfig\(\)[\s\S]*?^}/m)?.[0];
    assert.ok(refresh);
    const config = { progress_completion_policy: "delayed", progress_completion_delay_seconds: 2 };
    const themedPolicies: string[] = [];
    const errors: string[] = [];
    let resolveOld!: (value: object) => void;
    let rejectOld!: (reason: Error) => void;
    const oldConfig = new Promise((resolve, reject) => { resolveOld = resolve; rejectOld = reject; });
    let reads = 0;
    const host = {
      invoke: () => reads++ === 0 ? oldConfig : Promise.resolve(config),
      applyTheme: (settings: typeof config) => themedPolicies.push(settings.progress_completion_policy),
      render: () => {},
      cancelScheduledClose: () => {},
      speedDeltaHost: () => "hidden",
      byId: () => ({ parentElement: {}, querySelector: () => null }),
      showProgressError: (message: string) => errors.push(message),
    };
    const refreshConfig = execute(`
      let progressDisposed = false, configRequestRevision = 0;
      const currentTask = { status: "completed" };
      let completionPolicy = "keep_visible", completionConfigReady = true, completionDelaySeconds = 5;
      let handledCompletionTaskId, heldOpenTaskId, showSpeedGraph, showEta, showSpeedDelta, showFileRate, showCurrentItem;
      let rememberProgressDetails, cancelConfirmation, safeUndoEnabled, graphWindowSeconds = 60;
      ${refresh}
      refreshConfig;
    `, host);
    const pending = refreshConfig();
    await refreshConfig();
    if (outcome === "resolve") resolveOld({ ...config, progress_completion_policy: "immediate" });
    else rejectOld(new Error("timed out"));
    await pending;
    assert.deepEqual(themedPolicies, ["delayed"]);
    assert.deepEqual(errors, []);
  });
}
