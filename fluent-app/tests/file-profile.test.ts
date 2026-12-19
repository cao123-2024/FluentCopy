import test from "node:test";
import assert from "node:assert/strict";
import { estimatedPayload, hasFileCount, fileProfileRows, type FileProfile } from "../src/file-profile.ts";

const profile: FileProfile = {
  target: true, coverage: "limit", entries: 4, files: 2, bytes: 90000,
  types: [1, 0, 0, 0, 0, 0, 0, 1, 0], sizes: [1, 1, 0, 0],
};
const task = { file_count: 9001, verified_totals: true, source_count: 1, status: "completed" };

test("verified totals are independent of a limited target distribution", () => {
  const rows = fileProfileRows({ ...task, file_profile: profile });
  assert.match(rows[0][1], /核验总数 9001 个文件.*目标元数据.*抽样.*检查 4 项，2 个文件/);
  assert.match(rows[1][1], /图片 1.*其他 1/);
  assert.match(rows[2][1], /<64 KiB 1.*64 KiB 至 <1 MiB 1/);
});

test("verified empty and unobserved are distinct", () => {
  const empty = { ...profile, files: 0, entries: 1, bytes: 0, types: Array(9).fill(0), sizes: Array(4).fill(0) };
  const known = fileProfileRows({ ...task, file_count: 0, file_profile: { ...empty, coverage: "complete" } });
  const missing = fileProfileRows({ ...task, file_profile: { ...empty, coverage: "read_error" } });
  assert.match(known[0][1], /完整.*0 个文件/);
  assert.match(missing[0][1], /未知.*无法读取/);
  assert.equal(missing.length, 2);
  assert.equal(missing[1][0], "统计依据");
  assert.match(missing[1][1], /观察 0 \/ 9001 个文件/);
});

test("a malformed distribution cannot be presented as complete", () => {
  const rows = fileProfileRows({ ...task, file_profile: { ...profile, coverage: "complete", sizes: [1, 0, 0, 0] } });
  assert.match(rows[0][1], /未知/);
  assert.equal(rows.length, 1);
});

test("snapshot observations cannot confer a verified count or speed", () => {
  const snapshot = { ...profile, coverage: "complete" as const, queue_ms: 31, elapsed_ms: 12 };
  const observed = { ...task, file_count: 0, verified_totals: false, file_profile: snapshot };
  assert.equal(hasFileCount(observed), false);
  assert.equal(estimatedPayload(observed), true);
  assert.equal(estimatedPayload({ ...observed, completion_bytes_explicit: true }), false);
  assert.equal(hasFileCount({ ...task, replacement_risk: true }), false);
  const rows = fileProfileRows(observed);
  assert.match(rows[3][1], /排队 31 ms.*扫描 12 ms.*不计入均速/);
  assert.match(fileProfileRows({ ...task, file_profile: profile })[3][1], /观察 2 \/ 9001/);
});
