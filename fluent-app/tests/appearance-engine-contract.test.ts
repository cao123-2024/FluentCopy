import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const html = readFileSync(new URL("index.html", root), "utf8");
const main = readFileSync(new URL("src/main.ts", root), "utf8");
const css = readFileSync(new URL("src/styles/fluent.css", root), "utf8");

test("the two copy engines are an exclusive radio group", () => {
  assert.match(html, /id="engine-choice" role="radiogroup"/);
  assert.match(html, /id="engine-fastcopy" role="radio" aria-checked="true"/);
  assert.match(html, /id="engine-native" role="radio" aria-checked="false"/);
  assert.match(main, /classList\.toggle\("is-selected", presentation\.fastCopySelected\)/);
  assert.match(main, /classList\.toggle\("is-selected", !presentation\.fastCopySelected\)/);
  assert.doesNotMatch(css, /\.active \.radio-dot/);
  assert.match(css, /\.engine-option\.is-selected \.radio-dot/);
});

test("each material card is keyboard-accessible and persists the same material setting", () => {
  for (const material of ["liquid", "liquid_frosted", "frosted"]) {
    assert.match(html, new RegExp(`<button[^>]*data-material-guide="${material}"[^>]*role="radio"`));
  }
  assert.match(main, /querySelectorAll<HTMLButtonElement>\("\[data-material-guide\]"\)/);
  assert.match(main, /guide\.addEventListener\("click"/);
  assert.match(main, /saveAppearance\([\s\S]*material,/);
  assert.match(main, /glass-material-summary/);
});

test("the experimental switch changes refraction scope without overriding the selected material", () => {
  assert.match(html, /id="liquid-glass-experimental"[^>]*checked/);
  assert.match(main, /liquidGlassExperimental/);
  assert.match(main, /liquidGlassExperimental: experimental/);
  assert.match(main, /dataset\.liquidGlassExperimental/);
  assert.match(main, /resolveGlassMaterialSettings\(selectedMaterial, normalizedFrost, visualPreferences\.panelOpacity\)/);
  assert.match(main, /guide\.disabled = false/);
  assert.doesNotMatch(main, /experimental \? "liquid" : selectedMaterial/);
});
