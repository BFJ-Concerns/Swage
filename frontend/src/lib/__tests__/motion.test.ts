// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DEFAULT_DISPLAY_PREFERENCES } from "../display-preferences";

let motion: typeof import("../motion/motion");
let hatching: typeof import("../motion/hatching-field");
let frames: FrameRequestCallback[];
let frameTime: number;
let cleanup: (() => void)[];

beforeEach(async () => {
  // The frame loop and its listeners are page-wide. Give each test a fresh page loop.
  vi.resetModules();
  motion = await import("../motion/motion");
  hatching = await import("../motion/hatching-field");
  frames = [];
  frameTime = 0;
  const bodyClass = document.body.className;
  const fontSize = document.documentElement.style.fontSize;
  const windowListeners = vi.spyOn(window, "addEventListener");
  const documentListeners = vi.spyOn(document, "addEventListener");
  cleanup = [() => {
    for (const [type, listener, options] of windowListeners.mock.calls) {
      window.removeEventListener(type, listener, options);
    }
    for (const [type, listener, options] of documentListeners.mock.calls) {
      document.removeEventListener(type, listener, options);
    }
    document.body.className = bodyClass;
    document.documentElement.style.fontSize = fontSize;
  }];
  vi.stubGlobal("requestAnimationFrame", vi.fn((callback: FrameRequestCallback) => frames.push(callback)));
  vi.spyOn(document, "hidden", "get").mockReturnValue(false);
});

afterEach(() => {
  for (const dispose of cleanup.reverse()) dispose();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function drawFrame(elapsed = 1000 / 60): void {
  const callback = frames.shift();
  expect(callback).toBeDefined();
  frameTime += elapsed;
  callback!(frameTime);
}

function pointAt(x: number, y: number): void {
  window.dispatchEvent(new MouseEvent("pointermove", { clientX: x, clientY: y }));
}

function layOut(node: HTMLElement, box: DOMRect): void {
  document.body.append(node);
  vi.spyOn(node, "getBoundingClientRect").mockReturnValue(box);
  cleanup.push(() => node.remove());
}

describe("the page frame loop", () => {
  it("coalesces wakes, sleeps at rest, and restarts on a key press", () => {
    const animate = vi.fn(() => false);
    cleanup.push(motion.onFrame(animate));
    motion.wake();
    expect(frames).toHaveLength(0);

    motion.startMotion();
    motion.wake();
    expect(frames).toHaveLength(1);
    drawFrame(1000);
    expect(animate).toHaveBeenCalledWith(1 / 60, 1);
    expect(motion.stats.frames).toBe(1);
    expect(frames).toHaveLength(0);

    motion.startMotion();
    expect(frames).toHaveLength(0);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
    drawFrame(2000);
    expect(animate).toHaveBeenLastCalledWith(1 / 60, 3);
    expect(motion.stats.frames).toBe(2);
    expect(frames).toHaveLength(0);
  });

  it("continues until every callback rests or is removed, capping a long frame step", () => {
    motion.startMotion();
    cleanup.push(motion.onFrame(() => false));
    const animate = vi.fn<() => void>();
    const remove = motion.onFrame(animate);
    drawFrame(1000);
    drawFrame(500);
    expect(animate).toHaveBeenLastCalledWith(0.05, 1.5);
    expect(frames).toHaveLength(1);

    remove();
    drawFrame();
    expect(animate).toHaveBeenCalledTimes(2);
    expect(frames).toHaveLength(0);
  });

  it("waits for the page to be visible before drawing", () => {
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    const animate = vi.fn(() => false);
    cleanup.push(motion.onFrame(animate));
    motion.startMotion();
    drawFrame();
    expect(animate).not.toHaveBeenCalled();
    expect(motion.stats.frames).toBe(0);
    expect(frames).toHaveLength(0);

    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    drawFrame();
    expect(animate).toHaveBeenCalledOnce();
  });

  it("lets a still ambient picture be refreshed once with zero elapsed time", () => {
    const draw = vi.fn(() => true);
    const settle = vi.fn(() => false);
    motion.setMotionEnabled(false);
    motion.startMotion();
    cleanup.push(motion.onFrame(settle));
    const remove = motion.ambient(draw);

    drawFrame(1000);
    expect(draw).toHaveBeenCalledExactlyOnceWith(0, 1);
    expect(settle).toHaveBeenCalledOnce();
    expect(frames).toHaveLength(0);

    motion.wake();
    drawFrame(1000);
    expect(draw).toHaveBeenCalledOnce();

    motion.refresh();
    motion.refresh();
    drawFrame(1000);
    expect(draw).toHaveBeenLastCalledWith(0, 3);
    expect(draw).toHaveBeenCalledTimes(2);
    expect(frames).toHaveLength(0);

    motion.setMotionEnabled(true);
    drawFrame(1000);
    expect(draw).toHaveBeenLastCalledWith(1 / 60, 4);
    expect(frames).toHaveLength(1);
    remove();
    drawFrame();
    expect(draw).toHaveBeenCalledTimes(3);
    expect(frames).toHaveLength(0);
  });

  it.each([
    { motion: "off", reduced: false, label: "explicitly off" },
    { motion: "system", reduced: true, label: "following system reduced motion" },
  ] as const)("schedules no animation frames with movement $label", async ({ motion: preference, reduced }) => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: reduced && query === "(prefers-reduced-motion: reduce)",
    }));
    const { applyDisplayPreferences } = await import("../apply-display-preferences");
    applyDisplayPreferences({ ...DEFAULT_DISPLAY_PREFERENCES, motion: preference });
    expect(document.body.classList.contains("motion-off")).toBe(true);
    expect(motion.motionEnabled()).toBe(false);

    motion.startMotion();
    expect.soft(requestAnimationFrame, "starting the loop without a still picture to draw").not.toHaveBeenCalled();
    if (frames.length) drawFrame();

    vi.mocked(requestAnimationFrame).mockClear();
    pointAt(30, 45);
    expect.soft(requestAnimationFrame, "moving the pointer after the loop is idle").not.toHaveBeenCalled();
    if (frames.length) drawFrame();
    expect(frames, "pointer movement must not keep the loop running").toHaveLength(0);
  });
});

describe("motion helpers", () => {
  it("keeps a spring stable through a long step and settles at its target", () => {
    const spring = new motion.Spring(2, { stiffness: 520, damping: 30, mass: 2 });
    expect(spring.still()).toBe(true);
    spring.target = 5;
    const firstStep = spring.step(0.05);
    expect(firstStep).toBeGreaterThan(2);
    expect(firstStep).toBeLessThan(5);
    expect(spring.still()).toBe(false);

    for (let step = 0; step < 180; step++) spring.step(1 / 60);
    expect(spring.value).toBeCloseTo(5);
    expect(spring.still()).toBe(true);
    spring.target += 0.01;
    expect(spring.still()).toBe(false);
    expect(spring.still(0.02)).toBe(true);
  });

  it("snaps a moving spring to its target when motion is switched off", () => {
    const spring = new motion.Spring();
    spring.target = 1;
    spring.step(1 / 60);
    expect(spring.velocity).toBeGreaterThan(0);
    motion.setMotionEnabled(false);
    expect(spring.step(0)).toBe(1);
    expect(spring.still()).toBe(true);
    expect(spring.velocity).toBe(0);
  });

  it("publishes local pointer coordinates and fades or clears the effect by distance", () => {
    const surface = document.createElement("div");
    surface.className = "reactive";
    layOut(surface, new DOMRect(10, 20, 100, 80));
    const collapsed = document.createElement("div");
    collapsed.className = "reactive";
    layOut(collapsed, new DOMRect(10, 20, 0, 80));

    motion.startMotion();
    cleanup.push(motion.trackSurfaces(".reactive", { reach: 20 }));
    pointAt(35, 60);
    expect(motion.pointer).toMatchObject({ x: 35, y: 60, inside: true, stirred: true });
    drawFrame();
    expect(motion.pointer.stirred).toBe(false);
    expect(surface.style.getPropertyValue("--mx")).toBe("25.0px");
    expect(surface.style.getPropertyValue("--my")).toBe("40.0px");
    expect(Number(surface.style.getPropertyValue("--ux"))).toBe(0.25);
    expect(Number(surface.style.getPropertyValue("--uy"))).toBe(0.5);
    expect(Number(surface.style.getPropertyValue("--near"))).toBe(1);
    expect(collapsed.style.getPropertyValue("--near")).toBe("");

    pointAt(120, 60);
    drawFrame();
    expect(Number(surface.style.getPropertyValue("--near"))).toBe(0.5);
    pointAt(131, 60);
    drawFrame();
    expect(surface.style.getPropertyValue("--near")).toBe("0");

    pointAt(35, 60);
    drawFrame();
    document.dispatchEvent(new Event("pointerleave"));
    drawFrame();
    expect(motion.pointer.inside).toBe(false);
    expect(surface.style.getPropertyValue("--near")).toBe("0");
    drawFrame();
    expect(frames).toHaveLength(0);
  });

  it("withdraws surface effects when switched off and stops tracking on removal", () => {
    const surface = document.createElement("div");
    surface.className = "reactive";
    layOut(surface, new DOMRect(0, 0, 100, 100));
    motion.startMotion();
    const remove = motion.trackSurfaces(".reactive");
    cleanup.push(remove);
    pointAt(50, 50);
    drawFrame();

    motion.setMotionEnabled(false);
    drawFrame();
    expect(surface.style.getPropertyValue("--near")).toBe("0");

    remove();
    motion.setMotionEnabled(true);
    pointAt(50, 50);
    // Nothing is left on the loop, so the pointer asks for no frame.
    expect(frames).toHaveLength(0);
    expect(surface.style.getPropertyValue("--near")).toBe("0");
  });

  it.each(["pointerup", "pointercancel"])("springs back with overshoot after %s and releases its styles", (releaseEvent) => {
    const button = document.createElement("button");
    button.innerHTML = "<span>Send</span>";
    layOut(button, new DOMRect());
    motion.startMotion();
    cleanup.push(motion.press("button"));

    button.firstElementChild!.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
    drawFrame();
    expect(Number(button.style.scale)).toBeGreaterThan(0);
    expect(Number(button.style.scale)).toBeLessThan(1);

    window.dispatchEvent(new Event(releaseEvent));
    let peak = 0;
    for (let step = 0; step < 180 && frames.length; step++) {
      drawFrame();
      peak = Math.max(peak, Number(button.style.scale));
    }
    expect(peak).toBeGreaterThan(1);
    expect(button.style.scale).toBe("");
    expect(frames).toHaveLength(0);
  });

  it("ignores disabled and aria-disabled controls and removes an active press on teardown", () => {
    const button = document.createElement("button");
    layOut(button, new DOMRect());
    motion.startMotion();
    const remove = motion.press("button");
    cleanup.push(remove);
    const pressButton = () => button.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));

    button.disabled = true;
    pressButton();
    drawFrame();
    expect(button.style.scale).toBe("");

    button.disabled = false;
    button.setAttribute("aria-disabled", "true");
    pressButton();
    drawFrame();
    expect(button.style.scale).toBe("");

    button.removeAttribute("aria-disabled");
    pressButton();
    drawFrame();
    expect(button.style.scale).not.toBe("");
    remove();
    expect(button.style.scale).toBe("");
    pressButton();
    drawFrame();
    expect(button.style.scale).toBe("");
  });

  it("withdraws a held press when motion is switched off", () => {
    const button = document.createElement("button");
    layOut(button, new DOMRect());
    motion.startMotion();
    cleanup.push(motion.press("button"));
    button.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
    drawFrame();
    expect(button.style.scale).not.toBe("");

    motion.setMotionEnabled(false);
    drawFrame();
    expect.soft(button.style.scale).toBe("");
    expect(frames).toHaveLength(0);
  });

  it("produces repeatable, smooth, bounded noise across space and time", () => {
    const { noise } = motion;
    const samples = [-2.1, -0.5, 0, 0.6, 1.8];
    for (const x of samples) for (const y of samples) for (const t of samples) {
      const value = noise(x, y, t);
      expect(value).toBeGreaterThanOrEqual(0);
      expect(value).toBeLessThanOrEqual(1);
      expect(noise(x, y, t)).toBe(value);
    }

    expect(noise(0.35, 0.6)).toBe(noise(0.35, 0.6, 0));
    expect(noise(0.35, 0.6, 1)).not.toBeCloseTo(noise(0.35, 0.6, 0), 4);
    expect(noise(0.9999, -0.2, 0.6)).toBeCloseTo(noise(1.0001, -0.2, 0.6), 6);
    expect(noise(0.35, 0.6, -0.0001)).toBeCloseTo(noise(0.35, 0.6, 0.0001), 6);
  });
});

// The clearing measurement is private. Record the rectangles sent to the shader
// at the canvas boundary without compiling shaders or needing a GPU.
function recordClearings(): () => number[][] {
  const ignore = () => {};
  let boxes: number[] = [];
  let count = 0;
  const context = {
    createShader: () => ({}),
    shaderSource: ignore,
    compileShader: ignore,
    getShaderParameter: () => true,
    createProgram: () => ({}),
    attachShader: ignore,
    linkProgram: ignore,
    getProgramParameter: () => true,
    useProgram: ignore,
    bindBuffer: ignore,
    createBuffer: () => ({}),
    bufferData: ignore,
    getAttribLocation: () => 0,
    enableVertexAttribArray: ignore,
    vertexAttribPointer: ignore,
    getUniformLocation: (_program: unknown, name: string) => name,
    bindTexture: ignore,
    createTexture: () => ({}),
    texParameteri: ignore,
    viewport: ignore,
    clearColor: ignore,
    clear: ignore,
    texImage2D: ignore,
    uniform1f: ignore,
    uniform2f: ignore,
    uniform3f: ignore,
    uniform1i(name: string, value: number) {
      if (name === "uClearings") count = value;
    },
    uniform4fv(name: string, value: Float32Array) {
      if (name === "uClearing") boxes = Array.from(value);
    },
    drawArrays: ignore,
  };
  const canvas = document.createElement("canvas");
  vi.spyOn(canvas, "getContext").mockReturnValue(context as unknown as WebGL2RenderingContext);

  motion.startMotion();
  const stop = hatching.mountHatchingField(canvas);
  expect(stop).not.toBeNull();
  cleanup.push(stop!);
  return () => Array.from({ length: count }, (_, index) => boxes.slice(index * 4, index * 4 + 4));
}

function clearing(box: DOMRect, band?: string) {
  const node = document.createElement("section");
  if (band !== undefined) node.style.setProperty("--band", band);
  layOut(node, box);
  const action = hatching.fieldClearing(node);
  cleanup.push(action.destroy);
  return { node, destroy: action.destroy };
}

describe("the hatching field", () => {
  it("leaves the page without a field when WebGL 2 is unavailable", () => {
    const canvas = document.createElement("canvas");
    vi.spyOn(canvas, "getContext").mockReturnValue(null);
    expect(hatching.mountHatchingField(canvas)).toBeNull();
  });

  it("does not ask for a frame when stirred with movement off", () => {
    motion.setMotionEnabled(false);
    motion.startMotion();
    if (frames.length) drawFrame();
    hatching.stirField(0.5);
    expect(frames).toHaveLength(0);
  });

  it("does not ask for a frame when stirred without a mounted field", () => {
    motion.startMotion();
    hatching.stirField(0.5);
    expect(frames).toHaveLength(0);
  });

  it("starts drawing again when a mounted field is stirred at rest", () => {
    recordClearings();
    drawFrame();
    expect(frames).toHaveLength(0);
    hatching.stirField(0.5);
    drawFrame();
    expect(frames).toHaveLength(1);
  });

  it("registers an action's centred band and removes it on destroy", () => {
    const read = recordClearings();
    drawFrame();
    expect(read()).toEqual([]);

    const action = clearing(new DOMRect(24, 30, 200, 150), "80px");
    drawFrame();
    expect(read()).toEqual([[84, 30, 164, 180]]);

    action.destroy();
    drawFrame();
    expect(read()).toEqual([]);
  });

  it("redraws a still clearing on resize and stops observing on destroy", () => {
    const observe = vi.fn();
    const disconnect = vi.fn();
    let resize = () => {};
    vi.stubGlobal("ResizeObserver", class {
      constructor(callback: () => void) {
        resize = callback;
      }
      observe = observe;
      disconnect = disconnect;
    });

    motion.setMotionEnabled(false);
    const { node, destroy } = clearing(new DOMRect(20, 30, 100, 40), "50px");
    const read = recordClearings();
    drawFrame();
    expect(read()).toEqual([[45, 30, 95, 70]]);
    expect(observe).toHaveBeenCalledWith(node);
    expect(frames).toHaveLength(0);

    vi.mocked(node.getBoundingClientRect).mockReturnValue(new DOMRect(20, 30, 140, 80));
    resize();
    drawFrame();
    expect(read()).toEqual([[65, 30, 115, 110]]);
    expect(frames).toHaveLength(0);

    destroy();
    expect(disconnect).toHaveBeenCalledOnce();
  });

  it.each(["240px", "0px", undefined])("uses the node's full width for a band of %s", (band) => {
    clearing(new DOMRect(-10, 40, 120, 200), band);
    const read = recordClearings();
    drawFrame();
    expect(read()).toEqual([[-10, 40, 110, 240]]);
  });

  it("skips collapsed nodes and sends at most eight visible clearings", () => {
    clearing(new DOMRect(10, 0, 0, 40), "20px");
    clearing(new DOMRect(20, 0, 100, 0), "20px");
    for (let i = 0; i < 9; i++) {
      clearing(new DOMRect(0, i * 10, 100, 10), "20px");
    }

    const read = recordClearings();
    drawFrame();
    expect(read()).toEqual(Array.from({ length: 8 }, (_, i) => [40, i * 10, 60, i * 10 + 10]));
  });
});
