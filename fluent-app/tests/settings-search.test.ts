import test from "node:test";
import assert from "node:assert/strict";

import { rankSettingSearchEntries } from "../src/settings-search.ts";

const entries = [
  { label: "复制接管", category: "文件操作", page: "integration", target: "copy-enabled", keywords: "copy 右键 工具栏 拖拽" },
  { label: "切回 Windows 或恢复 FastCopy", category: "安全诊断", page: "safety", target: "disable-shell-bridge", keywords: "安全 卸载 dll 重启 卡住 故障" },
  { label: "FastCopy 高速引擎", category: "复制引擎", page: "engine", target: "engine-fastcopy", keywords: "速度 原生 模式" },
];

test("exact keyword ranks ahead of an incidental label substring", () => {
  const matches = rankSettingSearchEntries(entries, "copy");
  assert.equal(matches[0]?.target, "copy-enabled");
  assert.deepEqual(matches.map((entry) => entry.target), [
    "copy-enabled",
    "engine-fastcopy",
    "disable-shell-bridge",
  ]);
});

test("blank queries return no results", () => {
  assert.deepEqual(rankSettingSearchEntries(entries, "  "), []);
});

test("result limits are enforced after relevance sorting", () => {
  assert.deepEqual(
    rankSettingSearchEntries(entries, "copy", 1).map((entry) => entry.target),
    ["copy-enabled"],
  );
});
