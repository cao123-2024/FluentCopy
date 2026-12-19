import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolveGlassMaterialSettings } from "../src/glass-material.ts";

const root = new URL("../", import.meta.url);
const glass = readFileSync(new URL("src/liquid-glass.ts", root), "utf8");
const css = readFileSync(new URL("src/styles/fluent.css", root), "utf8");
const panel = readFileSync(new URL("src/main.ts", root), "utf8");
const progress = readFileSync(new URL("src/progress.ts", root), "utf8");

test("liquid glass uses real edge displacement without a continuous render loop", () => {
  assert.doesNotMatch(glass, /className = "liquid-glass-canvas"/);
  assert.doesNotMatch(glass, /requestAnimationFrame\(render\)/);
  assert.match(glass, /feDisplacementMap/);
  assert.match(glass, /data-lg-active/);
  assert.match(css, /backdrop-filter:\s*var\(--lg-filter-url\)/);
});

test("three material modes share one bounded optical surface set without a global light blob", () => {
  for (const mode of ["liquid", "liquid_frosted", "frosted"]) {
    assert.match(glass, new RegExp(`\\b${mode}\\b`));
    assert.match(css, new RegExp(`data-glass-material="${mode}"`));
  }
  assert.match(glass, /MAX_ACTIVE_SURFACES\s*=\s*[1-2]/);
  assert.match(glass, /MAX_MAP_PIXELS\s*=\s*260_000/);
  const candidateSet = glass.match(/const SURFACE_SELECTORS = \[([\s\S]*?)\] as const/)?.[1] ?? "";
  assert.doesNotMatch(candidateSet, /"\.progress-window"/, "full-window SVG displacement can flash dark and keep a large compositor surface alive");
  assert.match(candidateSet, /"\.speed-chart-card"/, "the transfer chart keeps a bounded optical cue");
  assert.match(candidateSet, /"\.progress-details"/, "the disclosure keeps a bounded optical cue");
  assert.doesNotMatch(candidateSet, /\.app-window/, "never filter the entire control panel");
  assert.match(candidateSet, /\.panel-body \.titlebar/, "panel experiment stays bounded");
  assert.doesNotMatch(glass, /"\.sidebar"/);
  assert.doesNotMatch(glass, /className = "glass-light-field"/);
  assert.doesNotMatch(css, /\.glass-light-field/);
  assert.match(glass, /let opticsEngaged = false/);
  assert.match(glass, /const refractionSupported = allowRefraction && supportsBackdropRefraction\(\)/);
  assert.match(glass, /opticsEngaged && instances\.size > 0/);
  assert.match(glass, /destroySurfaces\(\);/);
  assert.doesNotMatch(glass, /material !== "frosted"/);
  assert.match(glass, /signedDistance/);
  assert.match(glass, /normalX \* lens/);
  const edgeRule = css.match(/\[data-lg-active\]::after\s*\{[^}]*\}/)?.[0] ?? "";
  assert.doesNotMatch(edgeRule, /radial-gradient/);
  assert.match(edgeRule, /linear-gradient/);
  assert.doesNotMatch(glass, /attributeFilter:\s*\[[^\]]*"style"/);
  assert.match(css, /:root\.liquid-glass-engaged \[data-lg-active\]/);
  const bodyMaterial = css.match(/\.panel-body, \.progress-body\s*\{[^}]*\}/)?.[0] ?? "";
  const windowMaterial = css.match(/\.app-window, \.progress-window\s*\{[^}]*\}/)?.[0] ?? "";
  assert.doesNotMatch(bodyMaterial, /radial-gradient/);
  assert.match(bodyMaterial, /background:\s*transparent/);
  assert.match(windowMaterial, /background:\s*transparent/);
});

test("the control panel follows the explicit experimental refraction switch", () => {
  assert.match(panel, /installLiquidGlass\(\)/);
  assert.match(progress, /installLiquidGlass\(\)/);
  assert.match(glass, /document\.body\.classList\.contains\("progress-body"\)/);
  assert.match(glass, /dataset\.liquidGlassExperimental === "enabled"/);
  assert.match(css, /\.panel-body \.sidebar[\s\S]*backdrop-filter: none/);
  assert.match(css, /\.progress-body \.progress-window::before/);
  assert.doesNotMatch(css, /\.has-liquid-glass \.app-window\s*\{[^}]*background:\s*transparent/);
});

test("only the transfer window receives the bounded reading layer", () => {
  assert.match(progress, /--glass-reading-opacity/);
  assert.doesNotMatch(panel, /--glass-reading-opacity/);
  const transferLayer = css.match(/\.progress-body \.progress-window::before\s*\{[^}]*\}/)?.[0] ?? "";
  assert.match(transferLayer, /--glass-reading-opacity/);
  assert.doesNotMatch(transferLayer, /backdrop-filter:\s*blur/);
  assert.doesNotMatch(css, /\.panel-body \.app-window::before\s*\{[^}]*--glass-reading-opacity/);
});

test("the control panel has its own opacity-controlled reading layer", () => {
  assert.match(panel, /--panel-reading-opacity/);
  assert.doesNotMatch(progress, /--panel-reading-opacity/);
  const panelLayer = css.match(/\.panel-body \.app-window::before\s*\{[^}]*\}/)?.[0] ?? "";
  assert.match(panelLayer, /--panel-reading-opacity/);
  assert.doesNotMatch(panelLayer, /backdrop-filter:\s*blur/);
  assert.doesNotMatch(css, /\.liquid-glass-fallback \.app-window\s*\{[^}]*background:\s*color-mix/);
});

test("default control panel text surfaces attenuate a high-contrast backdrop while clear mode stays clear", () => {
  const defaultMaterial = resolveGlassMaterialSettings("liquid_frosted", 34, 100);
  const clearMaterial = resolveGlassMaterialSettings("liquid_frosted", 34, 0);
  const surfaces = [
    /\.panel-body \.titlebar,\s*\.panel-body \.sidebar\s*\{([^}]*)\}/,
    /\.panel-body \.sidebar-master,[\s\S]*?\.panel-body \.safety-grid article\s*\{([^}]*)\}/,
  ];
  for (const surface of surfaces) {
    const body = css.match(surface)?.[1] ?? "";
    assert.match(body, /background:\s*color-mix\(in srgb, var\(--(?:rail|surface)\) var\(--panel-reading-opacity\), transparent\)/);
    assert.doesNotMatch(body, /backdrop-filter:\s*blur/, "static text surfaces must not re-enable the costly blur");
    const defaultAlpha = defaultMaterial.panelReadingOpacityPercent / 100;
    const effectiveAlpha = 1 - (1 - defaultAlpha) ** 2;
    assert.ok(effectiveAlpha >= 0.993, "default cards should suppress recognizable desktop text");
    assert.equal(clearMaterial.panelReadingOpacityPercent, 0, "opacity zero must remain a genuine clear choice");
  }
  assert.match(css, /\.panel-body \.settings-search input\s*\{[^}]*background:\s*var\(--control\)/);
});

test("the control panel uses one static reading background instead of a pseudo-layer", () => {
  const panelWindow = css.match(/\.panel-body \.app-window\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(panelWindow, /background:\s*color-mix\(in srgb, var\(--page\) var\(--panel-reading-opacity\), transparent\)/);
  const pseudo = css.match(/\.panel-body \.app-window::before\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(pseudo, /content:\s*none/);
});

test("accessibility and compatibility paths remain functional without refraction", () => {
  assert.match(glass, /prefers-reduced-transparency/);
  assert.match(glass, /prefers-contrast:\s*more/);
  assert.match(css, /@media \(forced-colors: active\)/);
  assert.match(glass, /liquid-glass-fallback/);
  assert.doesNotMatch(css, /\.liquid-glass-fallback \.app-window\s*\{[^}]*background:\s*transparent/);
});
