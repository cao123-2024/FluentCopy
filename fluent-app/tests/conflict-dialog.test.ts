import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  AppConflictCoordinator,
  DEFAULT_CONFLICT_DECISION,
  conflictPollDelayMs,
  type AppConflictDecision,
  type AppConflictRequest,
  type AppConflictView,
} from "../src/app-dialog.ts";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const main = readFileSync(new URL("src/main.ts", root), "utf8");
const glass = readFileSync(new URL("src/liquid-glass.ts", root), "utf8");
const css = readFileSync(new URL("src/styles/fluent.css", root), "utf8");

function request(id = 7): AppConflictRequest {
  return {
    id,
    task_id: 91,
    command: "copy",
    destination: String.raw`D:\目标`,
    created_at_ms: 1_770_000_000_000,
    items: [
      {
        source: String.raw`G:\来源\报告.docx`,
        target: String.raw`D:\目标\报告.docx`,
        target_exists: true,
        reserved_by_active_task: false,
      },
      {
        source: String.raw`G:\来源\照片.jpg`,
        target: String.raw`D:\目标\照片.jpg`,
        target_exists: false,
        reserved_by_active_task: true,
      },
    ],
  };
}

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

class RecordingConflictView implements AppConflictView {
  shown: AppConflictRequest[] = [];
  hidden = 0;
  submitting: boolean[] = [];
  errors: Array<string | null> = [];
  private decide: ((decision: AppConflictDecision) => Promise<void>) | null = null;

  async show(
    pending: AppConflictRequest,
    decide: (decision: AppConflictDecision) => Promise<void>,
  ): Promise<void> {
    this.shown.push(pending);
    this.decide = decide;
  }

  hide(): void {
    this.hidden += 1;
    this.decide = null;
  }

  setSubmitting(value: boolean): void {
    this.submitting.push(value);
  }

  setError(message: string | null): void {
    this.errors.push(message);
  }

  choose(decision: AppConflictDecision): Promise<void> {
    assert.ok(this.decide, "the conflict dialog must be visible before choosing");
    return this.decide(decision);
  }
}

test("an empty conflict queue stays silent and a pending batch is presented once", async () => {
  const view = new RecordingConflictView();
  let pending: AppConflictRequest[] = [];
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => pending,
    resolveRequest: async () => {},
    view,
  });

  await coordinator.refresh();
  assert.equal(view.shown.length, 0);
  assert.equal(view.hidden, 0, "an idle poll must not disturb the page");

  pending = [request()];
  await coordinator.refresh();
  await coordinator.refresh();
  assert.deepEqual(view.shown.map((value) => value.id), [7]);
});

test("a rapid double click submits exactly one decision and disables every action", async () => {
  const view = new RecordingConflictView();
  const resolution = deferred<void>();
  const calls: Array<{ id: number; decision: AppConflictDecision }> = [];
  let pending: AppConflictRequest[] = [request()];
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => pending,
    resolveRequest: async (id, decision) => {
      calls.push({ id, decision });
      await resolution.promise;
      pending = [];
    },
    view,
  });

  await coordinator.refresh();
  const first = view.choose("keep_both");
  const duplicate = view.choose("replace");
  assert.deepEqual(calls, [{ id: 7, decision: "keep_both" }]);
  assert.equal(view.submitting.at(-1), true);

  resolution.resolve();
  await Promise.all([first, duplicate]);
  assert.equal(view.hidden, 1);
  assert.equal(view.submitting.at(-1), false);
});

test("a failed submission remains visible and can be retried", async () => {
  const view = new RecordingConflictView();
  let attempt = 0;
  let pending: AppConflictRequest[] = [request()];
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => pending,
    resolveRequest: async () => {
      attempt += 1;
      if (attempt === 1) throw new Error("服务暂时不可用");
      pending = [];
    },
    view,
  });

  await coordinator.refresh();
  await view.choose("skip");
  assert.equal(attempt, 1);
  assert.match(view.errors.at(-1) ?? "", /服务暂时不可用/);
  assert.equal(view.hidden, 0);
  assert.equal(view.submitting.at(-1), false);

  await view.choose("skip");
  assert.equal(attempt, 2);
  assert.equal(view.hidden, 1);
});

test("a request removed by cancellation closes the stale dialog", async () => {
  const view = new RecordingConflictView();
  let pending: AppConflictRequest[] = [request()];
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => pending,
    resolveRequest: async () => {},
    view,
  });

  await coordinator.refresh();
  pending = [];
  await coordinator.refresh();
  assert.equal(view.hidden, 1);
});

test("a transient presentation failure is cleared so the next poll can retry", async () => {
  const base = new RecordingConflictView();
  let presentationAttempts = 0;
  const view: AppConflictView = {
    ...base,
    show: async (pending, decide) => {
      presentationAttempts += 1;
      if (presentationAttempts === 1) throw new Error("dialog is temporarily busy");
      await base.show(pending, decide);
    },
    hide: () => base.hide(),
    setSubmitting: (value) => base.setSubmitting(value),
    setError: (message) => base.setError(message),
  };
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => [request()],
    resolveRequest: async () => {},
    view,
  });

  await coordinator.refresh();
  await coordinator.refresh();
  assert.equal(presentationAttempts, 2);
  assert.deepEqual(base.shown.map((value) => value.id), [7]);
});

test("idle conflict discovery is event-driven, coalesces reads, and stop clears its timer", async () => {
  const view = new RecordingConflictView();
  const listing = deferred<AppConflictRequest[]>();
  let listCalls = 0;
  const timers = new Map<number, { callback: () => void; delay: number }>();
  let timerId = 0;
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => {
      listCalls += 1;
      return listing.promise;
    },
    resolveRequest: async () => {},
    view,
    isDocumentHidden: () => false,
    setTimer: (callback, delay) => {
      const id = ++timerId;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimer: (id) => { timers.delete(id); },
  });

  coordinator.start();
  const [immediateId, immediate] = [...timers.entries()][0];
  assert.equal(immediate.delay, 0);
  timers.delete(immediateId);
  immediate.callback();
  const overlapping = coordinator.refresh();
  assert.equal(listCalls, 1);
  listing.resolve([]);
  await overlapping;
  await new Promise<void>((resolve) => queueMicrotask(resolve));
  assert.equal(timers.size, 0, "an empty queue must not keep a background IPC poll alive");

  coordinator.requestRefresh();
  assert.equal([...timers.values()].at(-1)?.delay, 0, "a task event must still restart discovery immediately");

  coordinator.stop();
  assert.equal(timers.size, 0);
  assert.equal(view.hidden, 0, "stopping an idle coordinator must not flash a dialog");
  assert.equal(conflictPollDelayMs(false), 600);
  assert.equal(conflictPollDelayMs(true), 1_000);
});

test("a task event received during an IPC read queues one immediate follow-up read", async () => {
  const view = new RecordingConflictView();
  const firstListing = deferred<AppConflictRequest[]>();
  const timers = new Map<number, { callback: () => void; delay: number }>();
  let timerId = 0;
  let calls = 0;
  const coordinator = new AppConflictCoordinator({
    listRequests: async () => {
      calls += 1;
      return calls === 1 ? firstListing.promise : [request()];
    },
    resolveRequest: async () => {},
    view,
    isDocumentHidden: () => false,
    setTimer: (callback, delay) => {
      const id = ++timerId;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimer: (id) => { timers.delete(id); },
  });

  coordinator.start();
  const [initialId, initial] = [...timers.entries()][0];
  timers.delete(initialId);
  initial.callback();
  coordinator.requestRefresh();
  firstListing.resolve([]);
  await new Promise<void>((resolve) => setTimeout(resolve, 0));

  assert.equal([...timers.values()].at(-1)?.delay, 0);
  coordinator.stop();
});

test("the in-app dialog exposes four explicit decisions and a batch-wide safety explanation", () => {
  assert.equal(DEFAULT_CONFLICT_DECISION, "keep_both");
  for (const [id, decision] of [
    ["conflict-decision-auto", "auto"],
    ["conflict-decision-keep-both", "keep_both"],
    ["conflict-decision-replace", "replace"],
    ["conflict-decision-skip", "skip"],
  ]) {
    assert.match(html, new RegExp(`id="${id}"[^>]*data-conflict-decision="${decision}"`));
  }
  assert.match(html, /data-conflict-source/);
  assert.match(html, /data-conflict-target/);
  assert.match(html, /data-conflict-count/);
  assert.match(html, /应用到本批剩余项目/);
  assert.match(main, /list_conflict_requests/);
  assert.match(main, /resolve_conflict_request/);
  assert.match(css, /\.app-conflict-dialog\s*\{/);
  assert.match(glass, /refractionAllowed/);
  assert.doesNotMatch(main, /window\.(?:alert|confirm|prompt)/);
});
