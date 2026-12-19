import test from "node:test";
import assert from "node:assert/strict";
import { installJellyInteractions } from "../src/jelly-interaction.ts";

// Only the host DOM/clock are replaced. Production event handlers, force model,
// spring integration and CSS writes all run, without opening a browser/window.
function interactionHost() {
  let time = 0;
  let sequence = 0;
  const frames = new Map<number, FrameRequestCallback>();
  const timers = new Map<number, { callback: () => void; at: number }>();
  class HostElement extends EventTarget {
    disabled = false;
    isConnected = true;
    dataset = {};
    values = new Map<string, string>();
    classes = new Set<string>();
    classList = { add: (...names: string[]) => names.forEach(n => this.classes.add(n)), remove: (...names: string[]) => names.forEach(n => this.classes.delete(n)), contains: (n: string) => this.classes.has(n) };
    style = { setProperty: (n: string, v: string) => this.values.set(n, v), removeProperty: (n: string) => this.values.delete(n) };
    matches(selector: string) { return selector.includes(":disabled") && this.disabled; }
    closest(selector: string) { return selector === ".switch" ? null : this; }
    querySelector() { return null; }
    append() {}
    setAttribute() {}
    setPointerCapture() {}
    releasePointerCapture() {}
    getBoundingClientRect() {
      const sx = Number(this.values.get("--jelly-scale-x") ?? 1);
      const sy = Number(this.values.get("--jelly-scale-y") ?? 1);
      return { left: 100 + parseFloat(this.values.get("--jelly-translate-x") ?? "0"), top: 100 + parseFloat(this.values.get("--jelly-translate-y") ?? "0"), width: 120 * sx, height: 40 * sy };
    }
  }
  const documentHost = Object.assign(new EventTarget(), { hidden: false, documentElement: new HostElement(), createElement: () => new HostElement() });
  const media = Object.assign(new EventTarget(), { matches: false });
  const windowHost = Object.assign(new EventTarget(), {
    matchMedia: () => media,
    requestAnimationFrame: (f: FrameRequestCallback) => { const id = ++sequence; frames.set(id, f); return id; },
    cancelAnimationFrame: (id: number) => frames.delete(id),
    setTimeout: (callback: () => void, delay: number) => { const id = ++sequence; timers.set(id, { callback, at: time + delay }); return id; },
    clearTimeout: (id: number) => timers.delete(id),
  });
  const replacements = { window: windowHost, document: documentHost, Element: HostElement, HTMLInputElement: class {}, performance: { now: () => time } };
  const descriptors = new Map(Object.keys(replacements).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(replacements)) Object.defineProperty(globalThis, key, { configurable: true, value });
  const button = new HostElement();
  const controller = installJellyInteractions({ selectors: ["button"], strength: 72 });
  return {
    button, controller,
    dispatch(type: string, x = 205, y = 110) {
      const event = new Event(type);
      Object.defineProperties(event, { target: { value: button }, button: { value: 0 }, pointerId: { value: 1 }, clientX: { value: x }, clientY: { value: y } });
      documentHost.dispatchEvent(event);
    },
    advance(count: number) {
      for (let i = 0; i < count; i++) {
        time += 1000 / 60;
        for (const [id, timer] of [...timers]) if (timer.at <= time) { timers.delete(id); timer.callback(); }
        const batch = [...frames];
        frames.clear();
        batch.forEach(([, callback]) => callback(time));
      }
    },
    dispose() {
      controller.destroy();
      for (const [key, descriptor] of descriptors) {
        if (descriptor) Object.defineProperty(globalThis, key, descriptor);
        else Reflect.deleteProperty(globalThis, key);
      }
    },
  };
}

test("repeated edge clicks during rebound never feed animated bounds into force", () => {
  const host = interactionHost();
  try {
    host.dispatch("pointerdown");
    host.advance(120);
    const first = Object.fromEntries(host.button.values);
    for (let repeat = 0; repeat < 5; repeat++) {
      host.dispatch("pointerup");
      host.advance(1);
      host.dispatch("pointerdown");
      host.advance(120);
      assert.deepEqual(Object.fromEntries(host.button.values), first);
    }
  } finally { host.dispose(); }
});

test("a button disabled mid-press loses its movement immediately", () => {
  const host = interactionHost();
  try {
    host.dispatch("pointerdown");
    host.advance(3);
    host.button.disabled = true;
    host.advance(1);
    assert.equal(host.button.values.get("--jelly-scale-x"), "1.00000");
    assert.equal(host.button.classList.contains("is-jelly-active"), false);
  } finally { host.dispose(); }
});
