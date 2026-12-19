export interface JellyState {
  translateX: number;
  translateY: number;
  scaleX: number;
  scaleY: number;
  glow: number;
  glowX: number;
  glowY: number;
  velocityX: number;
  velocityY: number;
  velocityScaleX: number;
  velocityScaleY: number;
  velocityGlow: number;
  velocityGlowX: number;
  velocityGlowY: number;
}

interface JellyPressInput {
  dx: number;
  dy: number;
  width: number;
  height: number;
  strength: number;
  stretch?: number;
}

interface JellyInteractionOptions {
  selectors: readonly string[];
  enabled?: boolean;
  strength?: number;
}

interface StablePressRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface JellyInteractionController {
  configure(enabled: boolean, strength: number, stretch?: number): void;
  destroy(): void;
}

const MOTION_QUERY = "(prefers-reduced-motion: reduce)";
const POSITION_EPSILON = 0.0025;
const VELOCITY_EPSILON = 0.0035;
const MINIMUM_VISIBLE_PRESS_MS = 72;

function clamp(value: number, minimum: number, maximum: number): number {
  return Math.min(maximum, Math.max(minimum, value));
}

function finite(value: number, fallback: number): number {
  return Number.isFinite(value) ? value : fallback;
}

export function jellyRestState(): JellyState {
  return {
    translateX: 0,
    translateY: 0,
    scaleX: 1,
    scaleY: 1,
    glow: 0,
    glowX: 50,
    glowY: 50,
    velocityX: 0,
    velocityY: 0,
    velocityScaleX: 0,
    velocityScaleY: 0,
    velocityGlow: 0,
    velocityGlowX: 0,
    velocityGlowY: 0,
  };
}

export function jellyPressTarget(input: JellyPressInput): JellyState {
  const width = Math.max(1, finite(input.width, 1));
  const height = Math.max(1, finite(input.height, 1));
  const strength = clamp(finite(input.strength, 72), 0, 100) / 100;
  const stretch = clamp(finite(input.stretch ?? 60, 60), 0, 100) / 60;
  if (strength === 0 || stretch === 0) return jellyRestState();
  const horizontal = clamp(finite(input.dx, 0) / (width * 0.5), -1, 1);
  const vertical = clamp(finite(input.dy, 0) / (height * 0.5), -1, 1);
  const horizontalStretch = Math.abs(horizontal) * strength;
  const verticalStretch = Math.abs(vertical) * strength;
  const radialForce = Math.min(1, Math.hypot(horizontal, vertical));
  const baseExpansion = 0.012 + strength * 0.024;
  const horizontalDominance = Math.max(0, horizontalStretch - verticalStretch);
  const verticalDominance = Math.max(0, verticalStretch - horizontalStretch);
  const state = jellyRestState();

  // The stable press point is both the light origin and CSS transform origin.
  // A press near an edge therefore expands mostly away from that edge instead
  // of scaling every control from its centre. Pointer capture may continue
  // outside the component, but every force and optical coordinate is bounded.
  state.translateX = clamp(finite(input.dx, 0) * (0.008 + strength * 0.009), -1.8, 1.8);
  state.translateY = clamp(finite(input.dy, 0) * (0.01 + strength * 0.011), -1.8, 1.8);
  // Maximum extension is bounded in pixels as well as percent; a wide card
  // must not invade its neighbours just because it is wider than a switch.
  state.scaleX = 1 + Math.min(10 / width, (baseExpansion + horizontalDominance * 0.055 - verticalDominance * 0.008) * stretch);
  state.scaleY = 1 + Math.min(10 / height, (baseExpansion + verticalDominance * 0.055 - horizontalDominance * 0.008) * stretch);
  state.glow = 0.22 + strength * 0.3 + radialForce * 0.08;
  state.glowX = clamp(50 + horizontal * 45, 5, 95);
  state.glowY = clamp(50 + vertical * 45, 5, 95);
  return state;
}

function springValue(
  value: number,
  velocity: number,
  target: number,
  deltaSeconds: number,
  stiffness: number,
  damping: number,
): [number, number] {
  const acceleration = (target - value) * stiffness - velocity * damping;
  const nextVelocity = velocity + acceleration * deltaSeconds;
  return [value + nextVelocity * deltaSeconds, nextVelocity];
}

export function advanceJellySpring(
  previous: JellyState,
  target: JellyState,
  deltaSeconds: number,
  strength: number,
): JellyState {
  if (Object.values(previous).some((value) => !Number.isFinite(value))) return jellyRestState();
  const normalizedStrength = clamp(finite(strength, 72), 0, 100) / 100;
  const stiffness = 240 + normalizedStrength * 150;
  const damping = 25 + normalizedStrength * 5;
  const clampedDelta = clamp(finite(deltaSeconds, 1 / 60), 1 / 240, 1 / 24);
  const substeps = Math.max(1, Math.ceil(clampedDelta / (1 / 120)));
  const step = clampedDelta / substeps;
  let next = { ...previous };

  for (let index = 0; index < substeps; index += 1) {
    [next.translateX, next.velocityX] = springValue(next.translateX, next.velocityX, target.translateX, step, stiffness, damping);
    [next.translateY, next.velocityY] = springValue(next.translateY, next.velocityY, target.translateY, step, stiffness, damping);
    [next.scaleX, next.velocityScaleX] = springValue(next.scaleX, next.velocityScaleX, target.scaleX, step, stiffness, damping);
    [next.scaleY, next.velocityScaleY] = springValue(next.scaleY, next.velocityScaleY, target.scaleY, step, stiffness, damping);
    [next.glow, next.velocityGlow] = springValue(next.glow, next.velocityGlow, target.glow, step, stiffness * 1.1, damping);
    [next.glowX, next.velocityGlowX] = springValue(next.glowX, next.velocityGlowX, target.glowX, step, stiffness, damping);
    [next.glowY, next.velocityGlowY] = springValue(next.glowY, next.velocityGlowY, target.glowY, step, stiffness, damping);
  }

  if (Object.values(next).some((value) => !Number.isFinite(value))) return jellyRestState();
  if (jellyStateIsResting(next, target)) {
    return {
      ...target,
      velocityX: 0,
      velocityY: 0,
      velocityScaleX: 0,
      velocityScaleY: 0,
      velocityGlow: 0,
      velocityGlowX: 0,
      velocityGlowY: 0,
    };
  }
  return next;
}

export function jellyStateIsResting(state: JellyState, target = jellyRestState()): boolean {
  return (
    Math.abs(state.translateX - target.translateX) < POSITION_EPSILON
    && Math.abs(state.translateY - target.translateY) < POSITION_EPSILON
    && Math.abs(state.scaleX - target.scaleX) < POSITION_EPSILON
    && Math.abs(state.scaleY - target.scaleY) < POSITION_EPSILON
    && Math.abs(state.glow - target.glow) < POSITION_EPSILON
    && Math.abs(state.glowX - target.glowX) < POSITION_EPSILON
    && Math.abs(state.glowY - target.glowY) < POSITION_EPSILON
    && Math.abs(state.velocityX) < VELOCITY_EPSILON
    && Math.abs(state.velocityY) < VELOCITY_EPSILON
    && Math.abs(state.velocityScaleX) < VELOCITY_EPSILON
    && Math.abs(state.velocityScaleY) < VELOCITY_EPSILON
    && Math.abs(state.velocityGlow) < VELOCITY_EPSILON
    && Math.abs(state.velocityGlowX) < VELOCITY_EPSILON
    && Math.abs(state.velocityGlowY) < VELOCITY_EPSILON
  );
}

function eligibleTarget(target: EventTarget | null, selector: string): HTMLElement | null {
  if (!(target instanceof Element)) return null;
  const element = target.closest<HTMLElement>(selector);
  if (!element || element.matches(":disabled, [aria-disabled='true'], [aria-busy='true']")) return null;
  if (element.matches(".slider")) {
    const input = element.previousElementSibling;
    if (input instanceof HTMLInputElement && input.disabled) return null;
    if (element.closest(".switch")?.classList.contains("is-busy")) return null;
  }
  return element;
}

function setVisualState(element: HTMLElement, state: JellyState): void {
  element.style.setProperty("--jelly-translate-x", `${clamp(state.translateX, -1.8, 1.8).toFixed(3)}px`);
  element.style.setProperty("--jelly-translate-y", `${clamp(state.translateY, -1.8, 1.8).toFixed(3)}px`);
  element.style.setProperty("--jelly-scale-x", state.scaleX.toFixed(5));
  element.style.setProperty("--jelly-scale-y", state.scaleY.toFixed(5));
  element.style.setProperty("--jelly-glow", clamp(state.glow, 0, 1).toFixed(4));
  element.style.setProperty("--jelly-light-x", `${clamp(state.glowX, 5, 95).toFixed(2)}%`);
  element.style.setProperty("--jelly-light-y", `${clamp(state.glowY, 5, 95).toFixed(2)}%`);
}

function ensureGlow(element: HTMLElement): void {
  element.classList.add("jelly-control");
  if (element.querySelector(":scope > .jelly-press-light")) return;
  const light = document.createElement("span");
  light.className = "jelly-press-light";
  light.setAttribute("aria-hidden", "true");
  element.append(light);
}

export function installJellyInteractions(options: JellyInteractionOptions): JellyInteractionController {
  const selector = options.selectors.join(",");
  const reducedMotion = window.matchMedia(MOTION_QUERY);
  let enabled = options.enabled ?? true;
  let strength = clamp(options.strength ?? 72, 0, 100);
  let stretch = 60;
  let element: HTMLElement | null = null;
  let pointerId: number | null = null;
  let state = jellyRestState();
  let target = jellyRestState();
  let frame = 0;
  let previousFrameTime = 0;
  let pressed = false;
  let pressRect: StablePressRect | null = null;
  let pressStartedAt = 0;
  let releaseTimer: number | null = null;

  const clearElement = () => {
    if (releaseTimer != null) window.clearTimeout(releaseTimer);
    releaseTimer = null;
    if (!element) return;
    setVisualState(element, jellyRestState());
    element.style.removeProperty("--jelly-anchor-x");
    element.style.removeProperty("--jelly-anchor-y");
    element.classList.remove("is-jelly-active", "is-jelly-settling");
    state = jellyRestState();
    target = jellyRestState();
    previousFrameTime = 0;
    element = null;
    pointerId = null;
    pressed = false;
    pressRect = null;
  };

  const tick = (time: number) => {
    frame = 0;
    if (!element || !element.isConnected || !enabled || strength === 0 || reducedMotion.matches || !eligibleTarget(element, selector)) {
      clearElement();
      return;
    }
    const delta = previousFrameTime ? (time - previousFrameTime) / 1000 : 1 / 60;
    previousFrameTime = time;
    state = advanceJellySpring(state, target, delta, strength);
    setVisualState(element, state);
    const resting = jellyStateIsResting(state, target);
    if (!resting) {
      frame = window.requestAnimationFrame(tick);
      return;
    }
    if (pressed) return;
    clearElement();
  };

  const schedule = () => {
    if (!frame) frame = window.requestAnimationFrame(tick);
  };

  const updatePressTarget = (clientX: number, clientY: number) => {
    if (!element || !pressRect) return;
    target = jellyPressTarget({
      dx: clientX - (pressRect.left + pressRect.width / 2),
      dy: clientY - (pressRect.top + pressRect.height / 2),
      width: pressRect.width,
      height: pressRect.height,
      strength,
      stretch,
    });
    schedule();
  };

  const releaseNow = () => {
    if (!element) return;
    pressed = false;
    pointerId = null;
    target = jellyRestState();
    element.classList.remove("is-jelly-active");
    element.classList.add("is-jelly-settling");
    schedule();
  };

  const release = () => {
    if (!element) return;
    pointerId = null;
    const remaining = Math.max(0, MINIMUM_VISIBLE_PRESS_MS - (performance.now() - pressStartedAt));
    if (remaining > 0) {
      if (releaseTimer != null) window.clearTimeout(releaseTimer);
      releaseTimer = window.setTimeout(() => {
        releaseTimer = null;
        releaseNow();
      }, remaining);
      return;
    }
    releaseNow();
  };

  const onPointerDown = (event: PointerEvent) => {
    if (!enabled || strength === 0 || reducedMotion.matches || event.button !== 0 || event.isPrimary === false) return;
    if (pointerId != null && pointerId !== event.pointerId) return;
    const nextElement = eligibleTarget(event.target, selector);
    if (!nextElement) return;
    if (releaseTimer != null) window.clearTimeout(releaseTimer);
    releaseTimer = null;
    if (element && element !== nextElement) clearElement();
    element = nextElement;
    // Never feed the element's animated bounding box back into its own force
    // calculation, including a second click before the rebound has settled.
    if (!pressRect) {
      const rect = element.getBoundingClientRect();
      pressRect = { left: rect.left, top: rect.top, width: rect.width, height: rect.height };
      element.style.setProperty("--jelly-anchor-x", `${clamp((event.clientX - rect.left) / Math.max(1, rect.width) * 100, 5, 95)}%`);
      element.style.setProperty("--jelly-anchor-y", `${clamp((event.clientY - rect.top) / Math.max(1, rect.height) * 100, 5, 95)}%`);
    }
    pointerId = event.pointerId;
    pressed = true;
    pressStartedAt = performance.now();
    previousFrameTime = 0;
    ensureGlow(element);
    element.classList.remove("is-jelly-settling");
    element.classList.add("is-jelly-active");
    try { element.setPointerCapture(event.pointerId); } catch { /* capture is optional */ }
    updatePressTarget(event.clientX, event.clientY);
  };

  const onPointerMove = (event: PointerEvent) => {
    if (!pressed || event.pointerId !== pointerId) return;
    updatePressTarget(event.clientX, event.clientY);
  };

  const onPointerRelease = (event: PointerEvent) => {
    if (event.pointerId !== pointerId) return;
    release();
  };

  const onKeyDown = (event: KeyboardEvent) => {
    if (!enabled || strength === 0 || pointerId != null || reducedMotion.matches || event.repeat || (event.key !== "Enter" && event.key !== " ")) return;
    const nextElement = eligibleTarget(event.target, selector);
    if (!nextElement) return;
    if (releaseTimer != null) window.clearTimeout(releaseTimer);
    releaseTimer = null;
    if (element && element !== nextElement) clearElement();
    element = nextElement;
    if (!pressRect) {
      const rect = element.getBoundingClientRect();
      pressRect = { left: rect.left, top: rect.top, width: rect.width, height: rect.height };
    }
    pressed = true;
    pressStartedAt = performance.now();
    previousFrameTime = 0;
    ensureGlow(element);
    element.classList.add("is-jelly-active");
    target = jellyPressTarget({ dx: 0, dy: 0, width: pressRect.width, height: pressRect.height, strength, stretch });
    schedule();
  };

  const onKeyUp = (event: KeyboardEvent) => {
    if (event.key === "Enter" || event.key === " ") release();
  };

  const onMotionPreferenceChange = () => {
    if (reducedMotion.matches) {
      if (frame) window.cancelAnimationFrame(frame);
      frame = 0;
      clearElement();
    }
  };

  // Pointer capture is normally released by pointerup/pointercancel, but a
  // window deactivation or task switch can prevent either event from reaching
  // WebView2. Clear immediately so a button can never remain stretched while
  // FluentCopy is hidden in the background.
  const onInteractionInterrupted = () => {
    if (releaseTimer != null) window.clearTimeout(releaseTimer);
    releaseTimer = null;
    if (frame) window.cancelAnimationFrame(frame);
    frame = 0;
    previousFrameTime = 0;
    state = jellyRestState();
    target = jellyRestState();
    clearElement();
  };
  const onVisibilityChange = () => {
    if (document.hidden) onInteractionInterrupted();
  };

  document.addEventListener("pointerdown", onPointerDown, true);
  document.addEventListener("pointermove", onPointerMove, { passive: true, capture: true });
  document.addEventListener("pointerup", onPointerRelease, true);
  document.addEventListener("pointercancel", onPointerRelease, true);
  document.addEventListener("keydown", onKeyDown, true);
  document.addEventListener("keyup", onKeyUp, true);
  document.addEventListener("visibilitychange", onVisibilityChange);
  document.addEventListener("scroll", onInteractionInterrupted, true);
  window.addEventListener("blur", onInteractionInterrupted);
  window.addEventListener("resize", onInteractionInterrupted);
  reducedMotion.addEventListener("change", onMotionPreferenceChange);

  return {
    configure(nextEnabled, nextStrength, nextStretch = 60) {
      enabled = nextEnabled;
      const previousStrength = strength;
      const previousStretch = stretch;
      stretch = clamp(finite(nextStretch, 60), 0, 100);
      strength = clamp(finite(nextStrength, 72), 0, 100);
      document.documentElement.dataset.jellyInteractions = enabled ? "enabled" : "disabled";
      document.documentElement.style.setProperty("--jelly-strength", String(strength / 100));
      if (!enabled || strength === 0 || stretch === 0 || strength !== previousStrength || stretch !== previousStretch) {
        if (frame) window.cancelAnimationFrame(frame);
        frame = 0;
        clearElement();
      }
    },
    destroy() {
      if (releaseTimer != null) window.clearTimeout(releaseTimer);
      releaseTimer = null;
      if (frame) window.cancelAnimationFrame(frame);
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("pointermove", onPointerMove, true);
      document.removeEventListener("pointerup", onPointerRelease, true);
      document.removeEventListener("pointercancel", onPointerRelease, true);
      document.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("keyup", onKeyUp, true);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      document.removeEventListener("scroll", onInteractionInterrupted, true);
      window.removeEventListener("blur", onInteractionInterrupted);
      window.removeEventListener("resize", onInteractionInterrupted);
      reducedMotion.removeEventListener("change", onMotionPreferenceChange);
      frame = 0;
      clearElement();
    },
  };
}
