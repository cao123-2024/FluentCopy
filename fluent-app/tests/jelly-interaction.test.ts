import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import {
  advanceJellySpring,
  jellyPressTarget,
  jellyRestState,
  jellyStateIsResting,
} from "../src/jelly-interaction.ts";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const main = readFileSync(new URL("src/main.ts", root), "utf8");
const progress = readFileSync(new URL("src/progress.ts", root), "utf8");
const css = readFileSync(new URL("src/styles/fluent.css", root), "utf8");

test("stretch is independent, has a real off state and respects large-card bounds", () => {
  const base = { dx: 40, dy: 0, width: 120, height: 40, strength: 72 };
  assert.deepEqual(jellyPressTarget({ ...base, stretch: 0 }), jellyRestState());
  assert.ok(jellyPressTarget({ ...base, stretch: 90 }).scaleX > jellyPressTarget({ ...base, stretch: 30 }).scaleX);
  const large = jellyPressTarget({ ...base, width: 900, dx: 450, stretch: 100 });
  assert.ok((large.scaleX - 1) * 900 <= 10.00001);
});

test("zero strength is an actual off position and invalid pointer coordinates stay finite", () => {
  assert.deepEqual(jellyPressTarget({ dx: 40, dy: 20, width: 120, height: 40, strength: 0 }), jellyRestState());
  const invalid = jellyPressTarget({ dx: NaN, dy: Infinity, width: NaN, height: 0, strength: 72 });
  for (const value of Object.values(invalid)) assert.ok(Number.isFinite(value));
});

test("a centered click stays compact while drag direction controls the deformation axis", () => {
  const pressed = jellyPressTarget({ dx: 0, dy: 0, width: 120, height: 40, strength: 72 });
  const dragged = jellyPressTarget({ dx: 0, dy: 24, width: 120, height: 40, strength: 72 });

  assert.ok(pressed.scaleX > 1 && pressed.scaleY > 1, "a centered press should make a compact local pulse");
  assert.ok(Math.abs(pressed.scaleX - pressed.scaleY) < 0.002, "a centered click must not become the same long bar every time");
  assert.ok(dragged.scaleY > pressed.scaleY, "vertical dragging should stretch the jelly vertically");
  assert.ok(dragged.scaleY > dragged.scaleX, "vertical force should dominate the vertical shape");
  assert.ok(dragged.translateY > 0, "the surface should follow the pointer without leaving its hit target");
});

test("the pointer location controls bounded force, light and expansion origin", () => {
  const left = jellyPressTarget({ dx: -80, dy: 0, width: 120, height: 40, strength: 72 });
  const right = jellyPressTarget({ dx: 80, dy: 0, width: 120, height: 40, strength: 72 });
  const outside = jellyPressTarget({ dx: 4_000, dy: -4_000, width: 120, height: 40, strength: 100 });

  assert.ok(left.translateX < 0 && right.translateX > 0);
  assert.ok(left.glowX < 50 && right.glowX > 50);
  assert.ok(outside.glowX <= 96 && outside.glowY >= 4);
  assert.ok(Math.abs(outside.translateX) <= 1.8 && Math.abs(outside.translateY) <= 1.8);
});

test("the damped spring returns to an exact finite resting state", () => {
  let state = jellyPressTarget({ dx: 30, dy: -18, width: 120, height: 40, strength: 84 });
  const target = jellyRestState();

  for (let frame = 0; frame < 360 && !jellyStateIsResting(state); frame += 1) {
    state = advanceJellySpring(state, target, 1 / 60, 84);
  }

  assert.ok(jellyStateIsResting(state), "release animation must park instead of running forever");
  for (const value of Object.values(state)) assert.ok(Number.isFinite(value));
});

test("panel and transfer window share one optional low-cost interaction controller", () => {
  assert.match(main, /installJellyInteractions/);
  assert.match(progress, /installJellyInteractions/);
  assert.match(html, /id="jelly-interactions-enabled"/);
  assert.match(html, /id="jelly-elasticity-percent"/);
  assert.match(css, /\.jelly-control\.is-jelly-active/);
  assert.match(main, /\.switch:not\(\.safety-locked\) \.slider/);
  assert.match(main, /selectors:\s*\[[\s\S]*?"button"/);
  assert.match(progress, /selectors:\s*\[[\s\S]*?"button"/);
  assert.match(css, /\.jelly-press-light\s*\{[\s\S]*?inset:\s*0;/);
  assert.doesNotMatch(css, /\.jelly-press-light\s*\{[\s\S]*?inset:\s*-/);
  assert.match(css, /prefers-reduced-motion:\s*reduce/);
  assert.match(readFileSync(new URL("src/jelly-interaction.ts", root), "utf8"), /window\.addEventListener\("blur", onInteractionInterrupted\)/);
  assert.match(readFileSync(new URL("src/jelly-interaction.ts", root), "utf8"), /MINIMUM_VISIBLE_PRESS_MS\s*=\s*72/);
  assert.match(css, /\.jelly-control\s*\{[\s\S]*?overflow:\s*hidden;[\s\S]*?overflow:\s*clip;[\s\S]*?contain:\s*paint;/);
  assert.match(css, /data-jelly-interactions="enabled"[^}]*?\.jelly-control:active[\s\S]*?transform:\s*none/);
  assert.doesNotMatch(css, /animation:\s*jelly[^;]*infinite/);
});

test("public material names expose the three OriginOS 7-style readability choices", () => {
  assert.match(html, />自然 · 极致通透</);
  assert.match(html, />真实 · 通透易读</);
  assert.match(html, />柔和 · 清晰通透</);
});
