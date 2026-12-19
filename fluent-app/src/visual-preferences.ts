import { invoke } from "@tauri-apps/api/core";
import { resolveGlassMaterialSettings, type GlassMaterialMode } from "./glass-material";
import { refreshStyledSelects } from "./styled-select";

export interface WindowAppearance {
  material: GlassMaterialMode;
  frost_percent: number;
  opacity_percent: number;
}

interface VisualConfig {
  glass_material: GlassMaterialMode;
  glass_frost_percent: number;
  glass_opacity_percent?: number;
  transfer_appearance?: WindowAppearance;
  jelly_stretch_percent?: number;
}

export function installVisualPreferences(onApply: () => void, feedback: (message: string, failed: boolean) => void) {
  const el = <T extends HTMLElement>(id: string): T => document.getElementById(id) as T;
  let committed = { panelOpacity: 100, stretch: 60, transfer: { material: "liquid_frosted", frost_percent: 34, opacity_percent: 100 } as WindowAppearance };
  let current = structuredClone(committed);
  let pending = false;
  let revision = 0;
  let queue: Promise<void> = Promise.resolve();

  const render = () => {
    for (const [id, value] of [["panel-opacity", current.panelOpacity], ["jelly-stretch", current.stretch], ["transfer-frost", current.transfer.frost_percent], ["transfer-opacity", current.transfer.opacity_percent]] as const) {
      el<HTMLInputElement>(`${id}-percent`).value = String(value);
      el<HTMLOutputElement>(`${id}-output`).textContent = `${value}%`;
    }
    el<HTMLSelectElement>("transfer-material").value = current.transfer.material;
    refreshStyledSelects();
    el<HTMLInputElement>("transfer-frost-percent").disabled = current.transfer.material === "liquid";
    const appearance = current.transfer;
    const settings = resolveGlassMaterialSettings(appearance.material, appearance.frost_percent, appearance.opacity_percent);
    const preview = el<HTMLElement>("theme-preview");
    preview.dataset.glassMaterial = appearance.material;
    preview.style.setProperty("--glass-material-opacity", `${settings.surfaceOpacityPercent}%`);
    preview.style.setProperty("--panel-surface-opacity", `${settings.panelSurfaceOpacityPercent}%`);
    onApply();
  };

  const save = () => {
    const read = (id: string) => Math.min(100, Math.max(0, Math.round(Number(el<HTMLInputElement>(`${id}-percent`).value) || 0)));
    current = { panelOpacity: read("panel-opacity"), stretch: read("jelly-stretch"), transfer: { material: el<HTMLSelectElement>("transfer-material").value as GlassMaterialMode, frost_percent: read("transfer-frost"), opacity_percent: read("transfer-opacity") } };
    const requested = structuredClone(current);
    const requestRevision = ++revision;
    pending = true;
    render();
    queue = queue.catch(() => undefined).then(async () => {
      try {
        await invoke("save_visual_preferences", { panelOpacityPercent: requested.panelOpacity, transferAppearance: requested.transfer, jellyStretchPercent: requested.stretch });
        committed = requested;
        if (requestRevision === revision) { pending = false; feedback("窗口设置已保存", false); }
      } catch (error) {
        if (requestRevision === revision) {
          pending = false;
          current = structuredClone(committed);
          render();
          feedback(`窗口设置未保存：${String(error)}`, true);
        }
      }
    });
  };

  for (const id of ["panel-opacity-percent", "jelly-stretch-percent", "transfer-frost-percent", "transfer-opacity-percent", "transfer-material"]) {
    el(id).addEventListener("change", save);
    // During a drag only update the local number; persist once on release.
    if (id.endsWith("-percent")) el(id).addEventListener("input", () => { el<HTMLOutputElement>(id.replace("-percent", "-output")).textContent = `${el<HTMLInputElement>(id).value}%`; });
  }

  return {
    get panelOpacity() { return current.panelOpacity; },
    get stretch() { return current.stretch; },
    renderConfig(config: VisualConfig) {
      if (pending) return;
      committed = { panelOpacity: config.glass_opacity_percent ?? 100, stretch: config.jelly_stretch_percent ?? 60, transfer: config.transfer_appearance ?? { material: config.glass_material, frost_percent: config.glass_frost_percent, opacity_percent: config.glass_opacity_percent ?? 100 } };
      current = structuredClone(committed);
      render();
    },
  };
}
