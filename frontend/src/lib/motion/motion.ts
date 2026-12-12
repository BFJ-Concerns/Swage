/*
  The page's movement: one frame loop, a damped spring, the pointer, and the
  helpers that hang pointer-reactive behaviour on elements. The helpers only
  publish numbers (custom properties, a scale); the styles decide what those
  numbers look like.

  The frame loop sleeps. A frame is drawn only while something is moving: a
  callback that has come to rest returns `false`, and when every callback has,
  no further frame is asked for until the pointer, a key, a resize or `wake()`
  starts the loop again. A callback that returns anything else is taken to be
  still moving, so one that never rests keeps the loop running. An idle page
  therefore costs nothing.

  With movement switched off, springs land on their targets at once, pointer
  effects are withdrawn, and ambient drawing is asked for a single still frame.
  The pointer then wakes nothing, and a loop with nothing registered on it
  never asks for a frame at all.
*/

export type FrameCallback = (dt: number, seconds: number) => boolean | void;

export interface SpringOptions {
  stiffness?: number;
  damping?: number;
  mass?: number;
}

let enabled = true;
let started = false;
let stillFrameOwed = true;
let asked = false;
let slept = true;
let last = 0;

const frameCallbacks = new Set<FrameCallback>();
const ambientCallbacks = new Set<FrameCallback>();

/** Where the pointer is, in viewport pixels. `stirred` is true for the frame after it moved. */
export const pointer = { x: -9999, y: -9999, inside: false, stirred: false };

/** Frames drawn since the page loaded: what an idle page must not add to. */
export const stats = { frames: 0 };

export class Spring {
  value: number;
  target: number;
  velocity = 0;
  stiffness: number;
  damping: number;
  mass: number;

  constructor(value = 0, { stiffness = 180, damping = 20, mass = 1 }: SpringOptions = {}) {
    this.value = value;
    this.target = value;
    this.stiffness = stiffness;
    this.damping = damping;
    this.mass = mass;
  }

  step(dt: number): number {
    if (!enabled) {
      this.value = this.target;
      this.velocity = 0;
      return this.value;
    }
    // Fixed substeps keep a stiff spring stable when a frame runs long.
    const steps = Math.max(1, Math.ceil(dt / 0.008));
    const h = dt / steps;
    for (let i = 0; i < steps; i++) {
      const force = -this.stiffness * (this.value - this.target) - this.damping * this.velocity;
      this.velocity += (force / this.mass) * h;
      this.value += this.velocity * h;
    }
    return this.value;
  }

  /** True once the spring is within `within` of its target and all but still. */
  still(within = 0.0005): boolean {
    return Math.abs(this.value - this.target) < within && Math.abs(this.velocity) < within;
  }
}

export function motionEnabled(): boolean {
  return enabled;
}

/** Asks for a frame if the loop is asleep and has something to run. */
export function wake(): void {
  if (asked || !started || typeof requestAnimationFrame === "undefined") return;
  if (frameCallbacks.size === 0 && ambientCallbacks.size === 0) return;
  asked = true;
  requestAnimationFrame(frame);
}

function frame(now: number): void {
  asked = false;
  // A frame after a sleep follows no earlier frame, so it takes a nominal step.
  const dt = slept ? 1 / 60 : Math.min(0.05, (now - last) / 1000);
  last = now;
  slept = true;
  if (document.hidden) return;
  stats.frames += 1;
  const seconds = now / 1000;
  let moving = enabled && pointer.stirred;
  for (const callback of frameCallbacks) if (callback(dt, seconds) !== false) moving = true;
  if (enabled || stillFrameOwed) {
    for (const callback of ambientCallbacks) {
      if (callback(enabled ? dt : 0, seconds) !== false && enabled) moving = true;
    }
    stillFrameOwed = false;
  }
  pointer.stirred = false;
  if (moving) {
    slept = false;
    wake();
  }
}

/** Runs every frame: interaction physics, which must also settle when movement is off. Returns its removal. */
export function onFrame(callback: FrameCallback): () => void {
  frameCallbacks.add(callback);
  wake();
  return () => frameCallbacks.delete(callback);
}

/** Runs every frame while movement is on, and once (with dt 0) whenever a still frame is owed. Returns its removal. */
export function ambient(callback: FrameCallback): () => void {
  ambientCallbacks.add(callback);
  stillFrameOwed = true;
  wake();
  return () => ambientCallbacks.delete(callback);
}

/** Owes the ambient layer one frame, for when its still picture has changed. */
export function refresh(): void {
  stillFrameOwed = true;
  wake();
}

/** Switches movement on or off for the whole page. */
export function setMotionEnabled(next: boolean): void {
  if (enabled === next) return;
  enabled = next;
  stillFrameOwed = true;
  wake();
}

// The pointer moved, or the page moved under it. Nothing follows the pointer
// while movement is off, so then it wakes nothing.
function stir(): void {
  if (!enabled) return;
  pointer.stirred = true;
  wake();
}

/**
 * Attaches the page-wide listeners that wake the loop. Safe to call more than
 * once; the listeners last as long as the page does.
 */
export function startMotion(): void {
  if (started || typeof window === "undefined") return;
  started = true;
  const passive = { passive: true } as const;
  window.addEventListener("pointermove", (event) => {
    pointer.x = event.clientX;
    pointer.y = event.clientY;
    pointer.inside = true;
    stir();
  }, passive);
  document.addEventListener("pointerleave", () => {
    pointer.inside = false;
    stir();
  });
  window.addEventListener("scroll", stir, { passive: true, capture: true });
  window.addEventListener("resize", refresh);
  // A choice made by key or click can move something a spring follows; a page
  // coming back into view owes a frame.
  for (const type of ["click", "keydown", "change", "pointerdown", "pointerup"]) {
    window.addEventListener(type, wake, passive);
  }
  document.addEventListener("visibilitychange", wake);
  wake();
}

/**
 * Publishes the pointer to every element matching `selector` that it is on or
 * near: `--mx`/`--my` in the element's own pixels, `--ux`/`--uy` as the same
 * point in fractions of its box, and `--near`, 1 over the element falling to 0
 * at `reach` pixels away. Returns its removal.
 */
export function trackSurfaces(selector: string, { reach = 90 }: { reach?: number } = {}): () => void {
  let lit = new Set<HTMLElement>();
  return onFrame(() => {
    if (!pointer.stirred && enabled) return false;
    const seen = new Set<HTMLElement>();
    if (pointer.inside && enabled) {
      for (const element of document.querySelectorAll<HTMLElement>(selector)) {
        const box = element.getBoundingClientRect();
        if (box.width === 0) continue;
        const dx = Math.max(box.left - pointer.x, 0, pointer.x - box.right);
        const dy = Math.max(box.top - pointer.y, 0, pointer.y - box.bottom);
        const distance = Math.hypot(dx, dy);
        if (distance > reach) continue;
        element.style.setProperty("--mx", `${(pointer.x - box.left).toFixed(1)}px`);
        element.style.setProperty("--my", `${(pointer.y - box.top).toFixed(1)}px`);
        element.style.setProperty("--ux", ((pointer.x - box.left) / box.width).toFixed(3));
        element.style.setProperty("--uy", ((pointer.y - box.top) / box.height).toFixed(3));
        element.style.setProperty("--near", (1 - distance / reach).toFixed(3));
        seen.add(element);
      }
    }
    for (const element of lit) if (!seen.has(element)) element.style.setProperty("--near", "0");
    lit = seen;
    return false;
  });
}

/**
 * Gives matching controls a sprung press: they give under the pointer and
 * recover with a little overshoot. Returns its removal.
 */
export function press(
  selector: string,
  { depth = 0.96, stiffness = 520, damping = 22 }: { depth?: number } & SpringOptions = {},
): () => void {
  const live = new Map<HTMLElement, Spring>();
  const down = (event: PointerEvent) => {
    if (!enabled) return;
    const element = (event.target as Element | null)?.closest?.<HTMLElement>(selector);
    if (!element || element.matches(":disabled, [aria-disabled='true']")) return;
    let spring = live.get(element);
    if (!spring) {
      spring = new Spring(1, { stiffness, damping });
      live.set(element, spring);
    }
    spring.target = depth;
  };
  const release = () => {
    for (const spring of live.values()) spring.target = 1;
  };
  document.addEventListener("pointerdown", down);
  window.addEventListener("pointerup", release);
  window.addEventListener("pointercancel", release);
  const removeFrame = onFrame((dt) => {
    if (!enabled) {
      // A press held while movement is switched off is let go of at once.
      for (const element of live.keys()) element.style.scale = "";
      live.clear();
      return false;
    }
    for (const [element, spring] of live) {
      element.style.scale = spring.step(dt).toFixed(4);
      if (spring.still() && spring.target === 1) {
        element.style.scale = "";
        live.delete(element);
      }
    }
    return live.size > 0;
  });
  return () => {
    document.removeEventListener("pointerdown", down);
    window.removeEventListener("pointerup", release);
    window.removeEventListener("pointercancel", release);
    removeFrame();
    for (const element of live.keys()) element.style.scale = "";
    live.clear();
  };
}

/** Smooth value noise in two dimensions plus time, in 0..1: the slow drift behind the background field. */
export function noise(x: number, y: number, t = 0): number {
  const hash = (i: number, j: number, k: number) => {
    const s = Math.sin(i * 127.1 + j * 311.7 + k * 74.7) * 43758.5453;
    return s - Math.floor(s);
  };
  const xi = Math.floor(x), yi = Math.floor(y), ti = Math.floor(t);
  const xf = x - xi, yf = y - yi, tf = t - ti;
  const ease = (v: number) => v * v * (3 - 2 * v);
  const u = ease(xf), v = ease(yf), w = ease(tf);
  const mix = (a: number, b: number, m: number) => a + (b - a) * m;
  const plane = (k: number) => mix(
    mix(hash(xi, yi, k), hash(xi + 1, yi, k), u),
    mix(hash(xi, yi + 1, k), hash(xi + 1, yi + 1, k), u),
    v,
  );
  return mix(plane(ti), plane(ti + 1), w);
}
