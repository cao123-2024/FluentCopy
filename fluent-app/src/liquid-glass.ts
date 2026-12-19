/*
 * Shared-window liquid-glass optics for FluentCopy.
 *
 * The rendering model follows ReGlass' widget-based optical pipeline and the
 * Apache-2.0 AndroidLiquidGlass rounded-rectangle lens model. Unlike the old
 * compositor, this module never paints an application background. Windows
 * composition supplies transparency/blur. SVG edge displacement can sample
 * in-WebView content, not other windows or desktop pixels. Pointer velocity changes the
 * bounded edge refraction; the removed global light blob can no longer wash
 * over unrelated controls.
 *
 * ReGlass: https://github.com/sh4dowgirl/ReGlass
 *   reference commit fc1fdbfc4cf568dec224ad8b2a6cf8f7b85e7bda
 * AndroidLiquidGlass: https://github.com/Kyant0/AndroidLiquidGlass
 *   reference commit 65ab177e90e5c1d8c62e70cf7755841982da65f6
 */

const SVG_NS = "http://www.w3.org/2000/svg";
// A single Chromium SVG backdrop filter may allocate a full compositor
// surface. Two focal surfaces preserve the refraction cue in the transfer
// window without turning an otherwise idle control panel into a GPU workload.
const MAX_ACTIVE_SURFACES = 2;
const MAX_MAP_PIXELS = 260_000;
const RESIZE_DEBOUNCE_MS = 120;
type GlassMaterialMode = "liquid" | "liquid_frosted" | "frosted";

const SURFACE_SELECTORS = [
  // Never attach SVG backdrop displacement to either entire window. WebView2
  // composites that full surface on pointer movement and can briefly flash a
  // dark plane. The chart/disclosure keep the transfer optical cue bounded.
  ".panel-body .titlebar",
  ".speed-chart-card",
  ".progress-details",
  ".progress-facts",
] as const;

interface LiquidGlassController {
  refresh: () => void;
  destroy: () => void;
}

interface SurfaceInstance {
  element: HTMLElement;
  refresh: () => void;
  setFlow: (energy: number) => void;
  destroy: () => void;
}

interface MapUrl {
  url: string;
  revoke: () => void;
}

interface InstallLiquidGlassOptions {
  /** Force refraction on/off. Omit to follow the experimental UI switch. */
  enableRefraction?: boolean;
}

let sharedSvgHost: SVGSVGElement | null = null;
let sharedSvgDefs: SVGDefsElement | null = null;
let filterCount = 0;
let filterSequence = 0;

function supportsBackdropRefraction(): boolean {
  const userAgent = navigator.userAgent;
  const isSafari = /Safari/.test(userAgent) && !/Chrome|Chromium|Edg/.test(userAgent);
  const isFirefox = /Firefox/.test(userAgent);
  const reducedTransparency = matchMedia("(prefers-reduced-transparency: reduce)").matches;
  const increasedContrast = matchMedia("(prefers-contrast: more)").matches;
  return !isSafari
    && !isFirefox
    && !reducedTransparency
    && !increasedContrast
    && typeof CSS !== "undefined"
    && CSS.supports("backdrop-filter", "url(#liquid-glass-probe)");
}

function configuredMaterial(): GlassMaterialMode {
  const value = document.documentElement.dataset.glassMaterial;
  return value === "liquid" || value === "frosted" ? value : "liquid_frosted";
}

function ensureSvgDefs(): SVGDefsElement {
  if (sharedSvgDefs && sharedSvgHost?.isConnected) return sharedSvgDefs;
  sharedSvgHost = document.createElementNS(SVG_NS, "svg");
  sharedSvgHost.setAttribute("width", "0");
  sharedSvgHost.setAttribute("height", "0");
  sharedSvgHost.setAttribute("aria-hidden", "true");
  sharedSvgHost.setAttribute("data-lg-host", "");
  sharedSvgHost.style.position = "absolute";
  sharedSvgHost.style.pointerEvents = "none";
  sharedSvgDefs = document.createElementNS(SVG_NS, "defs");
  sharedSvgHost.appendChild(sharedSvgDefs);
  document.body.appendChild(sharedSvgHost);
  return sharedSvgDefs;
}

function createFilter(scales: readonly number[]): {
  id: string;
  image: SVGFEImageElement;
  displacements: SVGFEDisplacementMapElement[];
  remove: () => void;
} {
  const id = `fluentcopy-liquid-glass-${++filterSequence}`;
  const filter = document.createElementNS(SVG_NS, "filter");
  filter.setAttribute("id", id);
  filter.setAttribute("x", "0");
  filter.setAttribute("y", "0");
  filter.setAttribute("width", "100%");
  filter.setAttribute("height", "100%");
  // SVG filters default to linearRGB. sRGB keeps 128 gray neutral so the
  // centre of the surface is not accidentally displaced.
  filter.setAttribute("color-interpolation-filters", "sRGB");

  const image = document.createElementNS(SVG_NS, "feImage");
  image.setAttribute("x", "0");
  image.setAttribute("y", "0");
  image.setAttribute("result", "map");
  image.setAttribute("preserveAspectRatio", "none");
  filter.appendChild(image);

  const channelMatrices = [
    "1 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 1 0",
    "0 0 0 0 0  0 1 0 0 0  0 0 0 0 0  0 0 0 1 0",
    "0 0 0 0 0  0 0 0 0 0  0 0 1 0 0  0 0 0 1 0",
  ];
  const displacements: SVGFEDisplacementMapElement[] = [];
  scales.forEach((scale, index) => {
    const displacement = document.createElementNS(SVG_NS, "feDisplacementMap");
    displacement.setAttribute("in", "SourceGraphic");
    displacement.setAttribute("in2", "map");
    displacement.setAttribute("scale", String(scale));
    displacement.setAttribute("xChannelSelector", "R");
    displacement.setAttribute("yChannelSelector", "B");
    displacement.setAttribute("result", `displaced-${index}`);
    filter.appendChild(displacement);
    displacements.push(displacement);

    const channel = document.createElementNS(SVG_NS, "feColorMatrix");
    channel.setAttribute("in", `displaced-${index}`);
    channel.setAttribute("type", "matrix");
    channel.setAttribute("values", channelMatrices[index] ?? channelMatrices[1]);
    channel.setAttribute("result", `channel-${index}`);
    filter.appendChild(channel);
  });

  const firstBlend = document.createElementNS(SVG_NS, "feBlend");
  firstBlend.setAttribute("in", "channel-0");
  firstBlend.setAttribute("in2", "channel-1");
  firstBlend.setAttribute("mode", "screen");
  firstBlend.setAttribute("result", "channels-rg");
  filter.appendChild(firstBlend);

  const secondBlend = document.createElementNS(SVG_NS, "feBlend");
  secondBlend.setAttribute("in", "channels-rg");
  secondBlend.setAttribute("in2", "channel-2");
  secondBlend.setAttribute("mode", "screen");
  filter.appendChild(secondBlend);

  ensureSvgDefs().appendChild(filter);
  filterCount += 1;
  let removed = false;
  return {
    id,
    image,
    displacements,
    remove: () => {
      if (removed) return;
      removed = true;
      filter.remove();
      filterCount -= 1;
      if (filterCount === 0) {
        sharedSvgHost?.remove();
        sharedSvgHost = null;
        sharedSvgDefs = null;
      }
    },
  };
}

function resolveRadius(element: HTMLElement, width: number, height: number): number {
  const raw = getComputedStyle(element).borderTopLeftRadius || "0px";
  const value = Number.parseFloat(raw) || 0;
  const radius = raw.trim().endsWith("%") ? value / 100 * Math.min(width, height) : value;
  return Math.min(radius, width / 2, height / 2);
}

function drawDisplacementMap(
  context: CanvasRenderingContext2D,
  width: number,
  height: number,
  radius: number,
  material: GlassMaterialMode,
): void {
  const shortSide = Math.min(width, height);
  const thicknessRatio = material === "liquid" ? 0.125 : material === "liquid_frosted" ? 0.098 : 0.074;
  const thickness = Math.max(6, Math.min(30, shortSide * thicknessRatio));
  const image = context.createImageData(width, height);
  const pixels = image.data;
  const halfWidth = width / 2;
  const halfHeight = height / 2;
  const roundedRadius = Math.max(0, Math.min(radius, halfWidth, halfHeight));
  const straightHalfWidth = halfWidth - roundedRadius;
  const straightHalfHeight = halfHeight - roundedRadius;

  // AndroidLiquidGlass computes a rounded-rectangle signed distance and uses
  // its local normal only in a thin rim. Encoding that normal directly into the
  // R/B displacement channels leaves the centre optically neutral instead of
  // turning the whole window into a blurred translucent sheet.
  for (let y = 0; y < height; y += 1) {
    const localY = y + 0.5 - halfHeight;
    const signY = localY < 0 ? -1 : 1;
    for (let x = 0; x < width; x += 1) {
      const localX = x + 0.5 - halfWidth;
      const signX = localX < 0 ? -1 : 1;
      const qx = Math.abs(localX) - straightHalfWidth;
      const qy = Math.abs(localY) - straightHalfHeight;
      const outsideX = Math.max(qx, 0);
      const outsideY = Math.max(qy, 0);
      const outsideLength = Math.hypot(outsideX, outsideY);
      const signedDistance = outsideLength + Math.min(Math.max(qx, qy), 0) - roundedRadius;
      const depth = -signedDistance;
      let normalX = 0;
      let normalY = 0;
      let lens = 0;

      if (depth >= 0 && depth < thickness) {
        if (outsideLength > 0.0001) {
          normalX = signX * outsideX / outsideLength;
          normalY = signY * outsideY / outsideLength;
        } else if (qx > qy) {
          normalX = signX;
        } else {
          normalY = signY;
        }
        const edge = 1 - depth / thickness;
        lens = 1 - Math.sqrt(Math.max(0, 1 - edge * edge));
      }

      const index = (y * width + x) * 4;
      pixels[index] = Math.round(128 + normalX * lens * 118);
      pixels[index + 1] = 128;
      pixels[index + 2] = Math.round(128 + normalY * lens * 118);
      pixels[index + 3] = 255;
    }
  }
  context.putImageData(image, 0, 0);
}

async function createMapUrl(
  element: HTMLElement,
  width: number,
  height: number,
  material: GlassMaterialMode,
): Promise<MapUrl> {
  const resolutionScale = Math.min(1, Math.sqrt(MAX_MAP_PIXELS / Math.max(1, width * height)));
  const mapWidth = Math.max(2, Math.round(width * resolutionScale));
  const mapHeight = Math.max(2, Math.round(height * resolutionScale));
  const canvas = document.createElement("canvas");
  canvas.width = mapWidth;
  canvas.height = mapHeight;
  const context = canvas.getContext("2d");
  if (!context) throw new Error("2D displacement canvas unavailable");
  drawDisplacementMap(
    context,
    mapWidth,
    mapHeight,
    resolveRadius(element, width, height) * resolutionScale,
    material,
  );

  const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve));
  if (!blob) return { url: canvas.toDataURL(), revoke: () => undefined };
  const url = URL.createObjectURL(blob);
  return { url, revoke: () => URL.revokeObjectURL(url) };
}

function installSurface(
  element: HTMLElement,
  material: GlassMaterialMode,
): SurfaceInstance {
  const shortSide = Math.max(1, Math.min(element.offsetWidth, element.offsetHeight));
  const scaleFactor = material === "liquid" ? 0.72 : material === "liquid_frosted" ? 0.57 : 0.43;
  const scaleFloor = material === "liquid" ? 82 : material === "liquid_frosted" ? 64 : 46;
  const scaleCeiling = material === "liquid" ? 148 : material === "liquid_frosted" ? 116 : 88;
  const scale = -Math.max(scaleFloor, Math.min(scaleCeiling, shortSide * scaleFactor));
  const chromaFactor = material === "liquid" ? 0.034 : material === "liquid_frosted" ? 0.024 : 0.016;
  const chroma = Math.max(1.8, Math.min(7.6, shortSide * chromaFactor));
  const baseScales = [scale, scale + chroma, scale + chroma * 2];
  const filter = createFilter(baseScales);
  let generation = 0;
  let lastWidth = 0;
  let lastHeight = 0;
  let destroyed = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let revokeMap: (() => void) | null = null;

  const regenerate = async (force: boolean): Promise<void> => {
    const width = Math.round(element.offsetWidth);
    const height = Math.round(element.offsetHeight);
    if (destroyed || width < 2 || height < 2) return;
    if (!force && Math.abs(width - lastWidth) < 1 && Math.abs(height - lastHeight) < 1) return;
    lastWidth = width;
    lastHeight = height;
    const currentGeneration = ++generation;
    try {
      const map = await createMapUrl(element, width, height, material);
      if (destroyed || currentGeneration !== generation) {
        map.revoke();
        return;
      }
      revokeMap?.();
      revokeMap = map.revoke;
      filter.image.setAttribute("href", map.url);
      filter.image.setAttribute("width", String(width));
      filter.image.setAttribute("height", String(height));
      element.style.setProperty("--lg-filter-url", `url(#${filter.id})`);
      element.setAttribute("data-lg-active", "");
      element.setAttribute("data-lg-quality", "high");
    } catch (error) {
      console.warn("Liquid glass surface fell back to native Mica/CSS", error);
      element.removeAttribute("data-lg-active");
      document.documentElement.classList.add("liquid-glass-fallback");
    }
  };

  const resizeObserver = new ResizeObserver(() => {
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => void regenerate(false), RESIZE_DEBOUNCE_MS);
  });
  resizeObserver.observe(element);
  void regenerate(true);

  return {
    element,
    refresh: () => void regenerate(false),
    setFlow: (energy) => {
      const impulse = 1 + Math.min(1, Math.max(0, energy)) * 0.16;
      filter.displacements.forEach((displacement, index) => {
        displacement.setAttribute("scale", String(baseScales[index] * impulse));
      });
    },
    destroy: () => {
      if (destroyed) return;
      destroyed = true;
      generation += 1;
      resizeObserver.disconnect();
      if (timer) clearTimeout(timer);
      revokeMap?.();
      filter.remove();
      element.style.removeProperty("--lg-filter-url");
      element.removeAttribute("data-lg-active");
      element.removeAttribute("data-lg-quality");
    },
  };
}

function visibleSurfaceCandidates(): HTMLElement[] {
  const candidates: HTMLElement[] = [];
  const seen = new Set<HTMLElement>();
  for (const selector of SURFACE_SELECTORS) {
    for (const element of document.querySelectorAll<HTMLElement>(selector)) {
      if (seen.has(element) || element.hidden || element.getClientRects().length === 0) continue;
      seen.add(element);
      candidates.push(element);
      if (candidates.length >= MAX_ACTIVE_SURFACES) return candidates;
    }
  }
  return candidates;
}

export function installLiquidGlass(options: InstallLiquidGlassOptions = {}): LiquidGlassController {
  const refractionAllowed = (): boolean => options.enableRefraction
    ?? (
      document.body.classList.contains("progress-body")
      || document.documentElement.dataset.liquidGlassExperimental === "enabled"
    );
  const instances = new Map<HTMLElement, SurfaceInstance>();
  let disposed = false;
  let rescanTimer: ReturnType<typeof setTimeout> | null = null;
  let settleTimer: ReturnType<typeof setTimeout> | null = null;
  let opticsSettleTimer: ReturnType<typeof setTimeout> | null = null;
  let pointerFrame = 0;
  let pendingPointer: PointerEvent | null = null;
  let lastPointer = { x: 0, y: 0, time: performance.now() };
  let activeMaterial: GlassMaterialMode | null = null;
  let opticsEngaged = false;
  const windowRoot = document.querySelector<HTMLElement>(".app-window, .progress-window");

  // SVG displacement is the expensive part of liquid glass.  Keep the native
  // Acrylic/material layer at rest and wake refraction only while a real pointer
  // interaction is in progress.  The surface retains its geometry and resumes
  // instantly without a background compositor loop.
  const deactivateOptics = (): void => {
    opticsSettleTimer = null;
    opticsEngaged = false;
    document.documentElement.classList.remove("liquid-glass-engaged");
    // The filter definitions stay cached, but the engaged class is the only CSS
    // path that attaches them to the compositor. This avoids both idle GPU work
    // and a full rounded-distance-field rebuild on every short mouse movement.
  };
  const engageOptics = (): void => {
    if (!refractionAllowed()) return;
    if (!opticsEngaged) {
      opticsEngaged = true;
      rescan();
    }
    document.documentElement.classList.add("liquid-glass-engaged");
    if (opticsSettleTimer) clearTimeout(opticsSettleTimer);
    opticsSettleTimer = setTimeout(deactivateOptics, 360);
  };

  const destroySurfaces = (): void => {
    for (const instance of instances.values()) instance.destroy();
    instances.clear();
  };

  const rescan = (): void => {
    if (disposed) return;
    const material = configuredMaterial();
    if (material !== activeMaterial) {
      destroySurfaces();
      activeMaterial = material;
    }
    const allowRefraction = refractionAllowed();
    const refractionSupported = allowRefraction && supportsBackdropRefraction();
    document.documentElement.classList.toggle("frosted-glass-mode", material === "frosted");
    document.documentElement.classList.toggle(
      "liquid-glass-fallback",
      allowRefraction && !refractionSupported,
    );
    if (!refractionSupported) {
      destroySurfaces();
      document.documentElement.classList.remove("has-liquid-glass");
      document.documentElement.classList.remove("liquid-glass-engaged");
      opticsEngaged = false;
      return;
    }
    const desired = new Set(visibleSurfaceCandidates());
    for (const [element, instance] of instances) {
      if (!desired.has(element) || !element.isConnected) {
        instance.destroy();
        instances.delete(element);
      }
    }
    for (const element of desired) {
      if (!instances.has(element)) instances.set(element, installSurface(element, material));
    }
    document.documentElement.classList.toggle("has-liquid-glass", instances.size > 0);
    document.documentElement.classList.toggle("liquid-glass-engaged", opticsEngaged && instances.size > 0);
  };

  const scheduleRescan = (): void => {
    if (rescanTimer) clearTimeout(rescanTimer);
    rescanTimer = setTimeout(rescan, 20);
  };
  const refresh = (): void => {
    rescan();
    for (const instance of instances.values()) instance.refresh();
  };
  const onPointerMove = (event: PointerEvent): void => {
    if (!refractionAllowed() || !supportsBackdropRefraction()) return;
    // Settings browsing and window dragging must not wake a compositor filter
    // on every hover frame. The panel's optical cue is short-press only.
    if (document.body.classList.contains("panel-body")
      && (event.buttons === 0 || (event.target instanceof Element && event.target.closest(".titlebar")))) return;
    engageOptics();
    pendingPointer = event;
    if (pointerFrame) return;
    pointerFrame = requestAnimationFrame(() => {
      pointerFrame = 0;
      const sample = pendingPointer;
      pendingPointer = null;
      if (!sample || !windowRoot) return;
      const bounds = windowRoot.getBoundingClientRect();
      const x = sample.clientX - bounds.left;
      const y = sample.clientY - bounds.top;
      const now = performance.now();
      const elapsed = Math.max(8, now - lastPointer.time);
      const distance = Math.hypot(x - lastPointer.x, y - lastPointer.y);
      const energy = Math.min(1, distance / elapsed / 1.8);
      const angle = Math.atan2(y - lastPointer.y, x - lastPointer.x) * 180 / Math.PI + 90;
      document.documentElement.style.setProperty("--glass-flow-angle", `${angle.toFixed(1)}deg`);
      for (const instance of instances.values()) instance.setFlow(energy);
      engageOptics();
      lastPointer = { x, y, time: now };
      if (settleTimer) clearTimeout(settleTimer);
      settleTimer = setTimeout(() => {
        for (const instance of instances.values()) instance.setFlow(0);
      }, 90);
    });
  };

  const onPointerDown = (event: PointerEvent): void => {
    if (!document.body.classList.contains("panel-body") || event.button !== 0) return;
    if (event.target instanceof Element && event.target.closest(".titlebar")) return;
    if (refractionAllowed() && supportsBackdropRefraction()) engageOptics();
  };

  const mutationObserver = new MutationObserver(scheduleRescan);
  mutationObserver.observe(document.body, {
    subtree: true,
    attributes: true,
    // Do not observe `style`: jelly interactions update local CSS variables on
    // pointer frames, which must never trigger a DOM-wide surface rescan.
    attributeFilter: ["class", "hidden", "open"],
  });
  window.addEventListener("pointermove", onPointerMove, { passive: true });
  window.addEventListener("pointerdown", onPointerDown, { passive: true });
  window.addEventListener("liquidglass:refresh", refresh);
  rescan();

  return {
    refresh,
    destroy: () => {
      disposed = true;
      mutationObserver.disconnect();
      if (rescanTimer) clearTimeout(rescanTimer);
      if (settleTimer) clearTimeout(settleTimer);
      if (opticsSettleTimer) clearTimeout(opticsSettleTimer);
      if (pointerFrame) cancelAnimationFrame(pointerFrame);
      window.removeEventListener("pointermove", onPointerMove);
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("liquidglass:refresh", refresh);
      destroySurfaces();
      document.documentElement.classList.remove("has-liquid-glass");
      document.documentElement.classList.remove("liquid-glass-engaged");
      document.documentElement.classList.remove("liquid-glass-fallback");
      document.documentElement.classList.remove("frosted-glass-mode");
    },
  };
}
