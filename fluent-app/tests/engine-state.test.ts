import test from "node:test";
import assert from "node:assert/strict";

import {
  bridgeConfirmationMatches,
  bridgeShouldRun,
  deriveEnginePresentation,
  engineChangeMessage,
} from "../src/engine-state.ts";

test("partial readiness remains visible even when another Explorer instance reports an error", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: true,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeCoverage: { ready: 1, total: 2 },
    bridgeError: "another build is still resident",
  });
  assert.equal(presentation.bridgeStatusLabel, "部分就绪（1/2）");
  assert.match(presentation.actualEngineLabel, /部分使用 FluentCopy/);
  assert.doesNotMatch(engineChangeMessage("fastcopy", presentation), /桥接已恢复/);
});

test("bridge switching confirms the requested state across all instances", () => {
  const partial = { ready: 1, total: 2 };
  assert.equal(bridgeConfirmationMatches(true, false, partial, false), false);
  assert.equal(bridgeConfirmationMatches(false, false, partial, true), false);
  assert.equal(bridgeConfirmationMatches(false, false, { ready: 0, total: 0 }, false), false);
  assert.equal(bridgeConfirmationMatches(false, false, { ready: 0, total: 0 }, true), true);
  assert.equal(bridgeConfirmationMatches(true, true, { ready: 2, total: 2 }, false), true);
  assert.equal(bridgeConfirmationMatches(false, false, null, false), false);
  assert.equal(bridgeConfirmationMatches(false, false), true);
});

test("native selection stays pending until Explorer confirms that capture has stopped", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: true,
    engineMode: "native",
    bridgePreferenceEnabled: true,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeCoverage: { ready: 0, total: 0 },
    bridgeStopConfirmed: false,
    bridgeError: null,
  });
  assert.equal(presentation.actualEngineLabel, "正在交还 Windows");
  assert.equal(presentation.bridgeStatusLabel, "正在确认停用");
});

test("the fastcopy mode selects managed operation without promising a specific engine", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: true,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: true,
    bridgeError: null,
  });

  assert.equal(presentation.fastCopySelected, true);
  assert.equal(presentation.actualEngineLabel, "FluentCopy");
  assert.equal(presentation.bridgeStatusLabel, "桥接已就绪");
  assert.match(engineChangeMessage("fastcopy", presentation), /已启用/);
});

test("Windows mode visibly disables the bridge and FastCopy restores it", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: true,
    engineMode: "native",
    bridgePreferenceEnabled: false,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeError: null,
  });

  assert.equal(presentation.fastCopySelected, false);
  assert.equal(presentation.actualEngineLabel, "Windows 原生复制");
  assert.equal(presentation.bridgePreferenceChecked, false);
  assert.match(presentation.bridgePreferenceCaption, /重新选择 FluentCopy 时会自动恢复/);
  assert.equal(bridgeShouldRun({ appEnabled: true, engineMode: "native", bridgePreferenceEnabled: false }), false);
});

test("an unavailable bridge is shown as an active Windows fail-open state", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: true,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: false,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeError: "service unavailable",
  });

  assert.equal(presentation.actualEngineLabel, "Windows（故障回退）");
  assert.equal(presentation.bridgeStatusLabel, "故障回退中");
  assert.match(presentation.summaryDetail, /Windows/);
});

test("the master pause state never claims that FastCopy is currently active", () => {
  const presentation = deriveEnginePresentation({
    appEnabled: false,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: true,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeError: null,
  });

  assert.equal(presentation.actualEngineLabel, "Windows（接管已暂停）");
  assert.match(presentation.masterCaption, /Windows/);
});

test("selecting FastCopy is described as restoring the master takeover automatically", () => {
  const stalePresentation = deriveEnginePresentation({
    appEnabled: false,
    engineMode: "fastcopy",
    bridgePreferenceEnabled: true,
    serviceReady: false,
    fastCopyAvailable: true,
    bridgeReady: false,
    bridgeError: null,
  });
  const message = engineChangeMessage("fastcopy", stalePresentation);
  assert.match(message, /恢复总接管/);
  assert.doesNotMatch(message, /仍暂停|另开|手动开启/);
});

test("built-in transfer stays ready with confirmed capture, including older status payloads", () => {
  const base = {
    appEnabled: true, engineMode: "fastcopy" as const, bridgePreferenceEnabled: true,
    serviceReady: true, fastCopyAvailable: false, bridgeReady: true, bridgeError: null,
  };
  for (const bridgeCoverage of [undefined, { ready: 2, total: 2 }]) {
    const state = deriveEnginePresentation({ ...base, bridgeCoverage });
    assert.equal(state.tone, "ready");
    assert.match(state.summaryDetail, /内置 Windows 文件操作/);
    assert.match(engineChangeMessage("fastcopy", state), /FluentCopy 接管已启用/);
  }
  assert.equal(deriveEnginePresentation({ ...base, engineMode: "native", bridgeReady: false }).actualEngineLabel, "Windows 原生复制");
  assert.equal(deriveEnginePresentation({ ...base, bridgeCoverage: { ready: 1, total: 2 } }).tone, "warning");
  assert.equal(deriveEnginePresentation({ ...base, bridgeCoverage: null }).tone, "starting");
  assert.equal(deriveEnginePresentation({ ...base, bridgeCoverage: { ready: 0, total: 2 } }).tone, "warning");
  assert.equal(deriveEnginePresentation({ ...base, bridgeError: "error" }).tone, "warning");
});
