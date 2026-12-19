import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const css = readFileSync(new URL("../src/styles/fluent.css", import.meta.url), "utf8");
const html = readFileSync(new URL("../index.html", import.meta.url), "utf8");
const component = readFileSync(new URL("../src/styled-select.ts", import.meta.url), "utf8");
const panel = readFileSync(new URL("../src/main.ts", import.meta.url), "utf8");
const visualPreferences = readFileSync(new URL("../src/visual-preferences.ts", import.meta.url), "utf8");

test("every settings picker has one themed in-page popup with the original select as model", () => {
  const selects = [...html.matchAll(/<select\b[^>]*>/g)].map((match) => match[0]);
  assert.ok(selects.length >= 8, "settings should expose every existing picker");
  for (const select of selects) {
    assert.match(select, /class="(?:select|select-control)"|id="preview-kind-input"/);
  }
  assert.match(css, /\.panel-body select\.select-control[\s\S]*?appearance:\s*none/);
  assert.match(css, /\.styled-select-menu\s*\{[^}]*color:\s*var\(--text\)[^}]*background:[^;]*var\(--surface\)/);
  assert.match(css, /\.panel-body select option,\s*\.panel-body select optgroup\s*\{[^}]*color:\s*var\(--text\);[^}]*background-color:\s*var\(--surface\)/);
  assert.match(css, /\.panel-body select option:checked/);
  assert.match(panel, /installStyledSelects\(\)/);
  assert.match(component, /select\.dispatchEvent\(new Event\("change", \{ bubbles: true \}\)\)/);
  assert.match(component, /event\.key === "Escape"/);
  assert.match(component, /event\.key === "ArrowDown"/);
  assert.match(component, /event\.key === "Tab"/);
  assert.match(component, /select\.disabled/);
  assert.match(css, /\.styled-select-menu\s*\{/);
  assert.match(css, /\.styled-select-option\.is-active/);
  assert.match(css, /\.styled-select-trigger:focus-visible/);
});

test("persisted transfer material and failed-save rollback refresh the visible picker", () => {
  assert.match(visualPreferences, /el<HTMLSelectElement>\("transfer-material"\)\.value = current\.transfer\.material;\s*refreshStyledSelects\(\)/);
  assert.match(visualPreferences, /current = structuredClone\(committed\);\s*render\(\);/);
});
