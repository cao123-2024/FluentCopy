export type GlassMaterialMode = "liquid" | "liquid_frosted" | "frosted";

export interface GlassWindowAppearance {
  material: GlassMaterialMode;
  frost_percent: number;
  opacity_percent: number;
}

export function resolveTransferAppearance(
  explicit: GlassWindowAppearance | undefined,
  panel: GlassWindowAppearance,
): GlassWindowAppearance {
  return explicit ?? { ...panel, opacity_percent: Math.min(panel.opacity_percent, 60) };
}

export interface GlassMaterialSettings {
  material: GlassMaterialMode;
  frostPercent: number;
  blurPx: number;
  surfaceOpacityPercent: number;
  panelWindowOpacityPercent: number;
  panelSurfaceOpacityPercent: number;
  panelReadingOpacityPercent: number;
  readingOpacityPercent: number;
  saturation: number;
}

export const glassMaterialLabels: Record<GlassMaterialMode, string> = {
  liquid: "自然 · 极致通透",
  liquid_frosted: "真实 · 通透易读",
  frosted: "柔和 · 清晰通透",
};

function clamp(value: number, minimum: number, maximum: number): number {
  return Math.min(maximum, Math.max(minimum, value));
}

/**
 * Resolve the three public material presets without changing their persisted
 * enum keys. Zero means no central veil, not merely a lower alpha on an
 * always-blurred backdrop. Native Windows effects follow the same zero rule.
 */
export function resolveGlassMaterialSettings(
  material: GlassMaterialMode,
  frostPercent: number,
  opacityPercent = 100,
): GlassMaterialSettings {
  const opacity = clamp(Number.isFinite(opacityPercent) ? opacityPercent : 100, 0, 100) / 100;
  const frost = clamp(Math.round(Number.isFinite(frostPercent) ? frostPercent : 0), 0, 100) * opacity;
  const veil = Math.min(1, frost / 34);
  // The panel sits over arbitrary desktop windows, including high-contrast text.
  // Linear frost left a 25% user setting only ~71% opaque in the WebView,
  // making the underlying window legible. Keep the explicit 0% clear choice,
  // but reach a safe reading plane by the ordinary 25% setting.
  const panelReadingVeil = 1 - (1 - veil) ** 3;
  switch (material) {
    case "liquid":
      return {
        material,
        frostPercent: 0,
        blurPx: 0,
        surfaceOpacityPercent: 0,
        panelWindowOpacityPercent: 0,
        panelSurfaceOpacityPercent: 0,
        panelReadingOpacityPercent: 0,
        readingOpacityPercent: 0,
        saturation: 1.42,
      };
    case "liquid_frosted":
      return {
        material,
        frostPercent: frost,
        blurPx: frost * 0.024,
        surfaceOpacityPercent: (3 + frost * 0.026) * veil,
        panelWindowOpacityPercent: (3 + frost * 0.032) * veil,
        panelSurfaceOpacityPercent: (4 + frost * 0.038) * veil,
        panelReadingOpacityPercent: 97 * panelReadingVeil,
        readingOpacityPercent: 97 * veil,
        saturation: 1.32,
      };
    case "frosted":
      return {
        material,
        frostPercent: frost,
        blurPx: frost * 0.044,
        surfaceOpacityPercent: (5.5 + frost * 0.06) * veil,
        panelWindowOpacityPercent: (5.5 + frost * 0.065) * veil,
        panelSurfaceOpacityPercent: (6 + frost * 0.075) * veil,
        panelReadingOpacityPercent: 98.5 * panelReadingVeil,
        readingOpacityPercent: 98.5 * veil,
        saturation: 1.22,
      };
  }
}
