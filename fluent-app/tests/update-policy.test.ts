import test from "node:test";
import assert from "node:assert/strict";
import { automaticStep, dueUpdate, initialMode, readSchedule, suppressed } from "../src/updates.ts";

const now = 10 * 86_400_000;
const pkg = { version: "1.2.0", installed: true, staged: false, size: 1234 };
const env = { installed: true, elevated: false, release: null, policy_error: null,
  policy: { mode: "automatic" as const, attempted: null } };
const blank = readSchedule(null);

test("legacy opt-in to downloading cannot authorize setup", () => {
  assert.equal(initialMode(undefined, null), "notify");
  assert.equal(initialMode(undefined, { enabled: true, download: true }), "notify");
  assert.equal(initialMode(undefined, { enabled: false, download: true }), "manual");
  assert.equal(initialMode("manual", { enabled: true }), "manual");
  assert.equal(automaticStep("automatic", { ...env, policy: null }, blank, pkg, now), "none");
  assert.equal(automaticStep("notify", env, blank, pkg, now), "none");
});

test("manual checks do not run on startup or resume, daily checks honor backoff", () => {
  const pending = { ...blank, last: now - 30_000, pending: pkg.version };
  for (const resume of [false, true]) {
    assert.equal(dueUpdate("manual", blank, now, resume), false);
    assert.equal(dueUpdate("manual", pending, now, resume), false);
    assert.equal(dueUpdate("notify", pending, now, resume), false);
    assert.equal(dueUpdate("notify", pending, now + 86_400_000, resume), true);
    assert.equal(dueUpdate("automatic", { ...pending, retry: now + 1000 }, now, resume), false);
  }
  assert.equal(dueUpdate("automatic", pending, now, true), true);
  assert.equal(dueUpdate("automatic", { ...pending, failed: pkg.version }, now, true), false);
});

test("snooze expires and skipping does not block the following version", () => {
  const later = { ...blank, deferred: pkg.version, until: now + 600 };
  assert.equal(suppressed(later, pkg.version, now + 599), true);
  assert.equal(suppressed(later, pkg.version, now + 600), false);
  assert.equal(automaticStep("automatic", env, later, pkg, now), "none");
  const skip = { ...blank, ignored: pkg.version };
  assert.equal(automaticStep("automatic", env, skip, pkg, now), "none");
  assert.equal(automaticStep("automatic", env, skip, { ...pkg, version: "1.2.1" }, now), "download");
});

test("only eligible installs may arm an idle countdown and never relaunch a failed version", () => {
  const staged = { ...pkg, staged: true };
  assert.equal(automaticStep("automatic", env, blank, staged, now), "wait");
  for (const state of [
    { ...env, elevated: true }, { ...env, installed: false },
    { ...env, policy_error: "unreadable" }, { ...env, policy: { ...env.policy, attempted: pkg.version } },
  ]) {
    assert.equal(automaticStep("automatic", state, blank, staged, now), "none");
  }
  assert.equal(automaticStep("automatic", env, { ...blank, failed: pkg.version }, staged, now), "none");
  assert.equal(automaticStep("automatic", env, blank, { ...pkg, installed: false }, now), "none");
});
