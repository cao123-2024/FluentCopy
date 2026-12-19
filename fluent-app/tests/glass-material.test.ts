import test from "node:test";
import assert from "node:assert/strict";

import { resolveGlassMaterialSettings, resolveTransferAppearance } from "../src/glass-material.ts";

test("inherited transfer glass is balanced while an explicit opacity remains authoritative", () => {
  const panel = { material: "liquid_frosted" as const, frost_percent: 34, opacity_percent: 100 };
  const inherited = resolveTransferAppearance(undefined, panel);
  assert.equal(inherited.opacity_percent, 60);
  const readingOpacity = resolveGlassMaterialSettings(inherited.material, inherited.frost_percent, inherited.opacity_percent).readingOpacityPercent;
  assert.ok(readingOpacity > 55 && readingOpacity < 65, "inherited glass should visibly show the desktop while retaining a text plane");
  assert.equal(resolveTransferAppearance(panel, panel).opacity_percent, 100);
});

test("opacity zero removes the native-linked veil independently of the saved frost", () => {
  for (const mode of ["liquid", "liquid_frosted", "frosted"] as const) {
    const setting = resolveGlassMaterialSettings(mode, 100, 0);
    assert.equal(setting.blurPx, 0);
    assert.equal(setting.panelWindowOpacityPercent, 0);
    assert.equal(setting.panelSurfaceOpacityPercent, 0);
    assert.equal(setting.readingOpacityPercent, 0);
    assert.equal(setting.panelReadingOpacityPercent, 0);
  }
  assert.ok(resolveGlassMaterialSettings("frosted", 100, 100).blurPx > 0);
});

test("all three presets are more transparent than beta.9's old frosted range", () => {
  const natural = resolveGlassMaterialSettings("liquid", 100);
  const real = resolveGlassMaterialSettings("liquid_frosted", 34);
  const soft = resolveGlassMaterialSettings("frosted", 34);

  assert.equal(natural.frostPercent, 0);
  assert.ok(natural.surfaceOpacityPercent < real.surfaceOpacityPercent);
  assert.ok(real.surfaceOpacityPercent < soft.surfaceOpacityPercent);
  assert.ok(soft.surfaceOpacityPercent <= 8, "the everyday soft preset must not exceed the former clearest surface");
  assert.ok(soft.blurPx <= 1.5, "the everyday soft preset must not exceed the former clearest blur");
});

test("zero frost really removes central blur and tint in every preset", () => {
  for (const mode of ["liquid", "liquid_frosted", "frosted"] as const) {
    const settings = resolveGlassMaterialSettings(mode, 0);
    assert.equal(settings.blurPx, 0, mode);
    assert.equal(settings.surfaceOpacityPercent, 0, mode);
    assert.equal(settings.panelWindowOpacityPercent, 0, mode);
    assert.equal(settings.panelSurfaceOpacityPercent, 0, mode);
    assert.equal(settings.readingOpacityPercent, 0, mode);
    assert.equal(settings.panelReadingOpacityPercent, 0, mode);
  }
});

test("explicit full-opacity transfer material separates clear, readable, and soft choices", () => {
  const clear = resolveGlassMaterialSettings("liquid", 34, 100);
  const readable = resolveGlassMaterialSettings("liquid_frosted", 34, 100);
  const soft = resolveGlassMaterialSettings("frosted", 34, 100);
  const half = resolveGlassMaterialSettings("liquid_frosted", 34, 50);

  assert.equal(clear.readingOpacityPercent, 0, "the transparent liquid center must stay clear");
  assert.ok(readable.readingOpacityPercent >= 97, "explicit full opacity must hide high-contrast desktop text");
  assert.ok(readable.readingOpacityPercent < 100, "the default transfer glass must remain translucent");
  assert.ok(readable.readingOpacityPercent < soft.readingOpacityPercent, "the third mode must visibly improve readability");
  assert.ok(soft.readingOpacityPercent < 100, "even the softest mode must retain some desktop visibility");
  assert.ok(half.readingOpacityPercent < readable.readingOpacityPercent, "the opacity control must change the transfer window");
});

test("control panel owns a separate static reading layer with an explicit clear choice", () => {
  const clear = resolveGlassMaterialSettings("liquid", 34, 100);
  const readable = resolveGlassMaterialSettings("liquid_frosted", 34, 100);
  const soft = resolveGlassMaterialSettings("frosted", 34, 100);
  const half = resolveGlassMaterialSettings("liquid_frosted", 34, 50);

  assert.equal(clear.panelReadingOpacityPercent, 0);
  assert.ok(readable.panelReadingOpacityPercent >= 97, "default control text must hide high-contrast desktop text");
  assert.ok(readable.panelReadingOpacityPercent < 100, "the default control glass must remain translucent");
  assert.ok(soft.panelReadingOpacityPercent > readable.panelReadingOpacityPercent);
  assert.ok(soft.panelReadingOpacityPercent < 100, "control panel must retain some visible wallpaper");
  assert.ok(half.panelReadingOpacityPercent < readable.panelReadingOpacityPercent);
});

test("a lower everyday frost value still keeps text behind the control panel illegible", () => {
  const configured = resolveGlassMaterialSettings("liquid_frosted", 25, 100);
  const reduced = resolveGlassMaterialSettings("liquid_frosted", 8, 100);
  const clear = resolveGlassMaterialSettings("liquid_frosted", 25, 0);

  assert.ok(configured.panelReadingOpacityPercent >= 94, "25% frost must not expose desktop text through the control panel");
  assert.ok(configured.panelReadingOpacityPercent < 100, "the control panel remains slightly translucent");
  assert.ok(reduced.panelReadingOpacityPercent < configured.panelReadingOpacityPercent, "frost remains adjustable");
  assert.equal(clear.panelReadingOpacityPercent, 0, "opacity 0 remains a true clear option");
});

test("frost controls are bounded and only add a small readability veil", () => {
  const low = resolveGlassMaterialSettings("liquid_frosted", -500);
  const high = resolveGlassMaterialSettings("liquid_frosted", 500);
  const softHigh = resolveGlassMaterialSettings("frosted", 100);

  assert.equal(low.frostPercent, 0);
  assert.equal(high.frostPercent, 100);
  assert.ok(high.surfaceOpacityPercent < 7);
  assert.ok(softHigh.surfaceOpacityPercent <= 14);
  assert.ok(softHigh.blurPx <= 7);
});
