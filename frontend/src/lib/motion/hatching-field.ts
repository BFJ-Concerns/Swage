/*
  The background field: engraver's hatching laid over a terrain, in three
  tones (bare, hatched, hatched twice as close). It is drawn by one fragment
  shader on a canvas behind the page.

  The pointer does two things to it. It presses a deeper tone into whatever
  lies under it, fading out around it, and it pushes a small simulated gas
  whose movement carries the hatching's bands with it. What the gas carries
  eases back to where it came from, so the field returns exactly to its
  resting picture and then stops being drawn.

  A page's column of text has no box around it, so there the field draws
  nothing: the element holding the column marks it a clearing
  (`fieldClearing`), and the hatching thins out towards it: first the closer tone goes, then every second line, then all
  but every fourth, each line ending at a length of its own, so the field has
  a feathered edge and no boundary. Under the pointer the lines reach a little
  further in, and their ends drift with the gas; none enters the clearing.

  The field draws only while something is moving: the pointer, the gas, or the
  moment after `stirField()` is called for something that happened on the page.
  At rest it asks for no frames.
*/

import { ambient, motionEnabled, noise, pointer, refresh, Spring, wake } from "./motion";

/*
  How the gas behaves. `reach` is how far from the pointer a push is felt
  (pixels); `linger` how long the gas keeps moving once pushed and `ease` how
  long what it carried takes to come back (seconds, to fall to about a third);
  `carry` the furthest anything is carried (pixels); `swirl` how many passes
  are spent keeping the gas from piling up, which is what turns a push into
  eddies and spreads it.
*/
const GAS = { reach: 28, linger: 0.26, ease: 0.55, carry: 80, swirl: 8 };
const GAS_COLUMNS = 160;
/** How far from text the hatching is whole again, in rems. */
const FEATHER_REMS = 10;
/** Seconds between the slow breaths an untouched, focused page takes. */
const IDLE_BREATH_SECONDS = 45;

const VERTEX_SHADER = `#version 300 es
in vec2 corner;
void main() { gl_Position = vec4(corner, 0.0, 1.0); }`;

const FRAGMENT_SHADER = `#version 300 es
precision highp float;
uniform vec2 uSize;        // the page, in CSS pixels
uniform float uScale;      // buffer pixels to a CSS pixel
uniform sampler2D uCarry;  // where what lies at each point came from (xy, CSS pixels) and how fast the gas moves there (z)
uniform vec2 uGrid;
uniform vec3 uPointer;     // x, y, presence
uniform vec3 uInk;
uniform vec3 uAccent;
uniform float uStrength;
uniform vec4 uClearing[8]; // the columns of text on the page: left, top, right, bottom (CSS pixels)
uniform int uClearings;
uniform float uFeather;    // how far from a clearing the hatching is whole again (CSS pixels)
out vec4 colour;

float hash(vec2 p) { return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453); }
float noise(vec2 p) {
  vec2 i = floor(p), f = fract(p), e = f * f * (3.0 - 2.0 * f);
  return mix(mix(hash(i), hash(i + vec2(1.0, 0.0)), e.x), mix(hash(i + vec2(0.0, 1.0)), hash(i + vec2(1.0, 1.0)), e.x), e.y);
}
float terrain(vec2 p) { return noise(p * 0.0021 + vec2(7.3, 2.1)) * 0.74 + noise(p * 0.0062 + vec2(40.0, 11.0)) * 0.26; }
// The carry is kept on a coarse grid; reading it as a smooth surface (cubic, from four blended samples) keeps lines drawn through it from kinking at every cell.
vec3 carried(vec2 at) {
  vec2 st = at / uSize * uGrid - 0.5, i = floor(st), f = st - i;
  vec2 w0 = (1.0 - f) * (1.0 - f) * (1.0 - f) / 6.0, w1 = (3.0 * f * f * f - 6.0 * f * f + 4.0) / 6.0, w3 = f * f * f / 6.0;
  vec2 g0 = w0 + w1, g1 = 1.0 - g0;
  vec2 a = (i - 0.5 + w1 / g0) / uGrid, b = (i + 1.5 + w3 / g1) / uGrid;
  return ((texture(uCarry, a) * g0.x + texture(uCarry, vec2(b.x, a.y)) * g1.x) * g0.y
    + (texture(uCarry, vec2(a.x, b.y)) * g0.x + texture(uCarry, b) * g1.x) * g1.y).xyz;
}
// How much of this pixel a line one CSS pixel wide covers, where the lines are the whole numbers of f.
float ruled(float f) {
  return clamp(uScale * 0.5 + 0.5 - abs(fract(f - 0.5) - 0.5) / max(fwidth(f), 1e-5), 0.0, 1.0);
}

// How far a point is from the nearest clearing, as a share of the feather: 0 inside one, 1 well away from all.
float openness(vec2 at) {
  float nearest = 1e6;
  for (int i = 0; i < 8; i++) {
    if (i >= uClearings) break;
    vec4 box = uClearing[i];
    vec2 away = max(max(box.xy - at, at - box.zw), 0.0);
    nearest = min(nearest, length(away));
  }
  return clamp(nearest / uFeather, 0.0, 1.0);
}
// How much of a line is drawn this near a clearing. A line is drawn from where the field is whole to a
// point of its own: reach is how near a clearing its kind comes, and each line stops a little short of or past that.
float drawn(float line, float reach, float open) {
  float from = reach + (hash(vec2(line, 3.7)) - 0.5) * 0.2;
  return smoothstep(from, from + 0.1, open);
}

void main() {
  vec2 at = vec2(gl_FragCoord.x, uSize.y * uScale - gl_FragCoord.y) / uScale;
  float near = uPointer.z * max(0.0, 1.0 - length(at - uPointer.xy) / 190.0);
  near *= near;

  vec3 moved = carried(at);
  vec2 p = at + moved.xy;
  // The tone is a quantity, not a kind: the second tone is the first with a line added between each
  // pair, so a tone can deepen by degrees. The pointer does not move the bands; it presses a deeper
  // tone into whatever lies under it.
  float band = mod(terrain(p) * 12.0, 3.0), edge = 0.05;
  float along = band < edge ? band + 3.0 : band;
  float tone = smoothstep(1.0 - edge, 1.0 + edge, along) + smoothstep(2.0 - edge, 2.0 + edge, along) - 2.0 * smoothstep(3.0 - edge, 3.0 + edge, along);
  tone = min(2.0, tone + min(near * 1.5, 0.95));
  float stripe = (at.x + at.y) / 14.1421;
  // Towards a clearing the lines thin out: every fourth comes nearest, every second less near, the rest
  // and the lines of the closer tone stop sooner. The edge is read where the gas has carried it from, so
  // it drifts with the gas, and the pointer draws the lines further in.
  float open = min(1.0, openness(p) * (1.0 + near * 1.6));
  float line = floor(stripe + 0.5), between = floor(stripe + 1.0);
  float reach = mod(line, 4.0) < 0.5 ? 0.1 : (mod(line, 2.0) < 0.5 ? 0.38 : 0.62);
  float a = (ruled(stripe) * clamp(tone, 0.0, 1.0) * drawn(line, reach, open)
    + ruled(stripe + 0.5) * clamp(tone - 1.0, 0.0, 1.0) * drawn(between + 0.5, 0.76, open)) * (0.15 + 0.1 * near);
  a *= smoothstep(0.0, 0.05, openness(at)); // whatever the gas carries, nothing is drawn in a clearing
  a *= 1.0 + min(moved.z / 320.0, 1.0) * 0.7; // lines brighten a little where the gas is moving
  a *= uStrength;
  // Under the pointer the lines warm only half-way to the accent.
  float warm = near * 0.5;
  float inked = a * (1.0 - warm), warmed = min(a * 3.2, 0.9) * warm;
  colour = vec4(uInk * inked + uAccent * warmed, clamp(inked + warmed, 0.0, 1.0));
}`;

interface Gas {
  nx: number;
  ny: number;
  cell: number;
  resting: boolean;
  vx: Float32Array;
  vy: Float32Array;
  ax: Float32Array;
  ay: Float32Array;
  cx: Float32Array;
  cy: Float32Array;
  bx: Float32Array;
  by: Float32Array;
  pressure: Float32Array;
  spread: Float32Array;
  map: Float32Array;
}

function layGas(previous: Gas | null): Gas {
  const nx = GAS_COLUMNS;
  const ny = Math.max(8, Math.round((nx * window.innerHeight) / window.innerWidth));
  if (previous && previous.nx === nx && previous.ny === ny) {
    previous.cell = window.innerWidth / nx;
    return previous;
  }
  const cells = () => new Float32Array(nx * ny);
  return {
    nx, ny, cell: window.innerWidth / nx, resting: true,
    vx: cells(), vy: cells(), ax: cells(), ay: cells(), cx: cells(), cy: cells(), bx: cells(), by: cells(),
    pressure: cells(), spread: cells(), map: new Float32Array(nx * ny * 4),
  };
}

/** Reads `field` at a point between cells. */
function between(gas: Gas, field: Float32Array, x: number, y: number): number {
  const { nx, ny } = gas;
  x = Math.min(nx - 1.001, Math.max(0, x));
  y = Math.min(ny - 1.001, Math.max(0, y));
  const i = Math.floor(x), j = Math.floor(y), fx = x - i, fy = y - j, at = j * nx + i;
  return (field[at] * (1 - fx) + field[at + 1] * fx) * (1 - fy) + (field[at + nx] * (1 - fx) + field[at + nx + 1] * fx) * fy;
}

/** Gives the gas near a point a velocity, in pixels a second. */
function push(gas: Gas, px: number, py: number, pvx: number, pvy: number): void {
  const { nx, ny, cell, vx, vy } = gas, reach = GAS.reach / cell;
  const ci = px / cell - 0.5, cj = py / cell - 0.5;
  for (let j = Math.max(0, Math.floor(cj - reach * 2)); j <= Math.min(ny - 1, Math.ceil(cj + reach * 2)); j++) {
    for (let i = Math.max(0, Math.floor(ci - reach * 2)); i <= Math.min(nx - 1, Math.ceil(ci + reach * 2)); i++) {
      const weight = Math.exp(-((i - ci) ** 2 + (j - cj) ** 2) / (2 * reach * reach)) * 0.5;
      vx[j * nx + i] += (pvx - vx[j * nx + i]) * weight;
      vy[j * nx + i] += (pvy - vy[j * nx + i]) * weight;
    }
  }
  gas.resting = false;
}

/** Sets the whole of the gas turning slowly in a few wide eddies. */
function breathe(gas: Gas, strength: number): void {
  const { nx, ny, vx, vy } = gas, seed = Math.random() * 100;
  const swirl = (i: number, j: number) => noise(i * 0.04, j * 0.04, seed);
  for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    vx[j * nx + i] += (swirl(i, j + 1) - swirl(i, j - 1)) * strength * 3200;
    vy[j * nx + i] -= (swirl(i + 1, j) - swirl(i - 1, j)) * strength * 3200;
  }
  gas.resting = false;
}

function stepGas(gas: Gas, dt: number): void {
  const { nx, ny, cell, vx, vy, ax, ay, cx, cy, bx, by, pressure, spread, map } = gas;
  const step = dt / cell; // pixels a second into cells a frame
  // The velocity is carried along by itself, and dies away.
  const fade = Math.exp(-dt / GAS.linger);
  for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    const at = j * nx + i, x = i - vx[at] * step, y = j - vy[at] * step;
    ax[at] = between(gas, vx, x, y) * fade;
    ay[at] = between(gas, vy, x, y) * fade;
  }
  // Gas cannot pile up: what flows into a cell must flow out, which turns a push into eddies.
  for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    const at = j * nx + i, l = i ? at - 1 : at, r = i < nx - 1 ? at + 1 : at, u = j ? at - nx : at, d = j < ny - 1 ? at + nx : at;
    spread[at] = 0.5 * (ax[r] - ax[l] + ay[d] - ay[u]);
    pressure[at] = 0;
  }
  for (let pass = 0; pass < GAS.swirl; pass++) for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    const at = j * nx + i, l = i ? at - 1 : at, r = i < nx - 1 ? at + 1 : at, u = j ? at - nx : at, d = j < ny - 1 ? at + nx : at;
    pressure[at] = (pressure[l] + pressure[r] + pressure[u] + pressure[d] - spread[at]) * 0.25;
  }
  for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    const at = j * nx + i, l = i ? at - 1 : at, r = i < nx - 1 ? at + 1 : at, u = j ? at - nx : at, d = j < ny - 1 ? at + nx : at;
    vx[at] = ax[at] - 0.5 * (pressure[r] - pressure[l]);
    vy[at] = ay[at] - 0.5 * (pressure[d] - pressure[u]);
  }
  // The carry moves with the gas, grows by what the gas has just moved, and eases back.
  let fastest = 0, furthest = 0;
  for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
    const at = j * nx + i, x = i - vx[at] * step, y = j - vy[at] * step;
    let mx = between(gas, cx, x, y) - vx[at] * dt, my = between(gas, cy, x, y) - vy[at] * dt;
    const far = Math.hypot(mx, my);
    if (far > 0) {
      const eased = Math.min(GAS.carry, Math.max(0, far * Math.exp(-dt / GAS.ease) - 12 * dt)) / far;
      mx *= eased;
      my *= eased;
    }
    bx[at] = mx;
    by[at] = my;
    const speed = Math.hypot(vx[at], vy[at]);
    fastest = Math.max(fastest, speed);
    furthest = Math.max(furthest, far);
    map[at * 4] = mx;
    map[at * 4 + 1] = my;
    map[at * 4 + 2] = speed;
  }
  gas.cx = bx; gas.bx = cx;
  gas.cy = by; gas.by = cy;
  if (fastest < 0.8 && furthest < 0.3) {
    gas.vx.fill(0); gas.vy.fill(0); gas.cx.fill(0); gas.cy.fill(0);
    map.fill(0);
    gas.resting = true;
  }
}

/** A CSS colour as the shader wants it: three numbers in 0..1. */
function colourOf(value: string, fallback: [number, number, number]): [number, number, number] {
  const hex = value.trim().match(/^#([0-9a-f]{6})$/i)?.[1];
  if (!hex) return fallback;
  return [0, 2, 4].map((at) => parseInt(hex.slice(at, at + 2), 16) / 255) as [number, number, number];
}

let breathOwed = 0;
let fieldsMounted = 0;

/*
  The clearings the page has marked. Each is a column of text: the middle of
  the marked element, as wide as its `--band`, from its top to its bottom.
  Text that already sits in a solid box (a pane, a header, a card) needs no
  clearing; the hatching runs up to the box.
*/
const CLEARING_LIMIT = 8; // as many as the shader reads
const clearings = new Set<HTMLElement>();
/** Set while a field is mounted: owes it a frame because a clearing may have changed. */
let clearingsChanged: (() => void) | null = null;

/**
 * Marks an element as holding a column of text `--band` wide, so the field
 * draws nothing behind the column and thins out towards it. A Svelte action.
 */
export function fieldClearing(node: HTMLElement) {
  clearings.add(node);
  const resized = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(() => clearingsChanged?.());
  resized?.observe(node);
  clearingsChanged?.();
  return {
    destroy() {
      resized?.disconnect();
      clearings.delete(node);
      clearingsChanged?.();
    },
  };
}

/** The clearings as the shader reads them: four numbers a box. */
function measureClearings(): { boxes: Float32Array; count: number } {
  const boxes = new Float32Array(CLEARING_LIMIT * 4);
  let count = 0;
  for (const node of clearings) {
    if (count === CLEARING_LIMIT) break;
    const box = node.getBoundingClientRect();
    if (box.width === 0 || box.height === 0) continue;
    // `--band` is a registered length, so its computed value is in pixels.
    const band = parseFloat(getComputedStyle(node).getPropertyValue("--band"));
    const width = band > 0 ? Math.min(band, box.width) : box.width;
    const left = (box.left + box.right - width) / 2;
    boxes.set([left, box.top, left + width, box.bottom], count * 4);
    count++;
  }
  return { boxes, count };
}

/**
 * Sets the field turning for a moment, for something that happened on the
 * page: a message sent, a tool call starting, a turn ending. `amount` is in
 * 0..1. Does nothing while movement is off or no field is mounted.
 */
export function stirField(amount: number): void {
  if (!motionEnabled() || fieldsMounted === 0) return;
  breathOwed = Math.max(breathOwed, amount);
  wake();
}

/**
 * Draws the field on `canvas`, which is expected to cover the viewport.
 * Returns the function that stops it, or null where WebGL 2 is unavailable,
 * in which case the page simply has no field.
 */
export function mountHatchingField(canvas: HTMLCanvasElement): (() => void) | null {
  const gl = canvas.getContext("webgl2", { alpha: true, premultipliedAlpha: true, antialias: false });
  if (!gl) return null;

  const uniform: Record<string, WebGLUniformLocation | null> = {};
  function kindle(): void {
    const compile = (type: number, source: string) => {
      const shader = gl!.createShader(type)!;
      gl!.shaderSource(shader, source);
      gl!.compileShader(shader);
      if (!gl!.getShaderParameter(shader, gl!.COMPILE_STATUS)) throw new Error(gl!.getShaderInfoLog(shader) ?? "shader failed to compile");
      return shader;
    };
    const program = gl!.createProgram()!;
    gl!.attachShader(program, compile(gl!.VERTEX_SHADER, VERTEX_SHADER));
    gl!.attachShader(program, compile(gl!.FRAGMENT_SHADER, FRAGMENT_SHADER));
    gl!.linkProgram(program);
    if (!gl!.getProgramParameter(program, gl!.LINK_STATUS)) throw new Error(gl!.getProgramInfoLog(program) ?? "shader failed to link");
    gl!.useProgram(program);
    gl!.bindBuffer(gl!.ARRAY_BUFFER, gl!.createBuffer());
    gl!.bufferData(gl!.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl!.STATIC_DRAW); // one triangle that covers the canvas
    const corner = gl!.getAttribLocation(program, "corner");
    gl!.enableVertexAttribArray(corner);
    gl!.vertexAttribPointer(corner, 2, gl!.FLOAT, false, 0, 0);
    for (const name of ["uSize", "uScale", "uCarry", "uGrid", "uPointer", "uInk", "uAccent", "uStrength", "uClearing", "uClearings", "uFeather"]) {
      uniform[name] = gl!.getUniformLocation(program, name);
    }
    gl!.bindTexture(gl!.TEXTURE_2D, gl!.createTexture());
    gl!.texParameteri(gl!.TEXTURE_2D, gl!.TEXTURE_MIN_FILTER, gl!.LINEAR);
    gl!.texParameteri(gl!.TEXTURE_2D, gl!.TEXTURE_MAG_FILTER, gl!.LINEAR);
    gl!.texParameteri(gl!.TEXTURE_2D, gl!.TEXTURE_WRAP_S, gl!.CLAMP_TO_EDGE);
    gl!.texParameteri(gl!.TEXTURE_2D, gl!.TEXTURE_WRAP_T, gl!.CLAMP_TO_EDGE);
    gl!.uniform1i(uniform.uCarry, 0);
  }
  try {
    kindle();
  } catch (error) {
    console.error("The background field could not start:", error);
    return null;
  }

  let owed = true; // the canvas has to be drawn afresh whatever else is still
  const onContextLost = (event: Event) => event.preventDefault();
  const onContextRestored = () => {
    kindle();
    owed = true;
    refresh();
  };
  canvas.addEventListener("webglcontextlost", onContextLost);
  canvas.addEventListener("webglcontextrestored", onContextRestored);

  // The picture depends on the theme's colours; a change of theme or contrast owes a frame.
  const themeWatcher = new MutationObserver(() => {
    owed = true;
    refresh();
  });
  themeWatcher.observe(document.body, { attributes: true, attributeFilter: ["class"] });
  const onResize = () => {
    owed = true;
  };
  window.addEventListener("resize", onResize);

  // A clearing that is marked, unmarked or resized changes the still picture.
  clearingsChanged = () => {
    owed = true;
    refresh();
  };

  let gas: Gas | null = null;
  const presence = new Spring(0, { stiffness: 30, damping: 9 });
  const hillX = new Spring(window.innerWidth / 2, { stiffness: 46, damping: 11 });
  const hillY = new Spring(window.innerHeight / 2, { stiffness: 46, damping: 11 });
  let seen: { x: number; y: number } | null = null;

  function draw(hx: number, hy: number, lift: number): void {
    const scale = Math.min(window.devicePixelRatio || 1, 2);
    const width = Math.max(1, Math.round(window.innerWidth * scale));
    const height = Math.max(1, Math.round(window.innerHeight * scale));
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    const style = getComputedStyle(document.body);
    gl!.viewport(0, 0, width, height);
    gl!.clearColor(0, 0, 0, 0);
    gl!.clear(gl!.COLOR_BUFFER_BIT);
    gl!.texImage2D(gl!.TEXTURE_2D, 0, gl!.RGBA16F, gas!.nx, gas!.ny, 0, gl!.RGBA, gl!.FLOAT, gas!.map);
    gl!.uniform2f(uniform.uGrid, gas!.nx, gas!.ny);
    gl!.uniform2f(uniform.uSize, width / scale, height / scale);
    gl!.uniform1f(uniform.uScale, scale);
    gl!.uniform3f(uniform.uPointer, hx, hy, lift);
    gl!.uniform3f(uniform.uInk, ...colourOf(style.getPropertyValue("--field-ink"), [0.816, 0.855, 0.933]));
    gl!.uniform3f(uniform.uAccent, ...colourOf(style.getPropertyValue("--field-accent"), [1, 0.416, 0.239]));
    gl!.uniform1f(uniform.uStrength, Number(style.getPropertyValue("--field-strength")) || 1);
    const { boxes, count } = measureClearings();
    gl!.uniform4fv(uniform.uClearing, boxes);
    gl!.uniform1i(uniform.uClearings, count);
    gl!.uniform1f(uniform.uFeather, FEATHER_REMS * (parseFloat(getComputedStyle(document.documentElement).fontSize) || 16));
    gl!.drawArrays(gl!.TRIANGLES, 0, 3);
  }

  const stop = ambient((dt) => {
    gas = layGas(gas);
    const moving = motionEnabled();
    const live = pointer.inside && moving;

    // What the pointer did since the last frame.
    const moved = live && seen ? [pointer.x - seen.x, pointer.y - seen.y] : [0, 0];
    const travel = Math.hypot(moved[0], moved[1]);
    if (live) {
      hillX.target = pointer.x;
      hillY.target = pointer.y;
    }
    presence.target = live ? 1 : 0;
    const hx = hillX.step(dt), hy = hillY.step(dt), lift = presence.step(dt);
    seen = live ? { x: pointer.x, y: pointer.y } : null;

    // The pointer pushes the gas, and something happening on the page sets the whole of it turning.
    let stepped = false; // the gas moved this frame, its last movement included
    if (moving) {
      if (travel > 0.5) {
        const pace = Math.min(1, 2200 / (travel / Math.max(dt, 0.004))) / Math.max(dt, 0.004); // pixels a second, held to a sane speed
        push(gas, pointer.x, pointer.y, moved[0] * pace, moved[1] * pace);
      }
      if (breathOwed) breathe(gas, breathOwed);
      if (!gas.resting && dt > 0) {
        stepGas(gas, dt);
        stepped = true;
      }
    } else if (!gas.resting) {
      // Movement was switched off part-way through: the still picture is the resting one.
      gas.vx.fill(0); gas.vy.fill(0); gas.cx.fill(0); gas.cy.fill(0); gas.map.fill(0);
      gas.resting = true;
      owed = true;
    }
    breathOwed = 0;

    const following = !(hillX.still(0.05) && hillY.still(0.05) && presence.still(0.002));
    const changing = following || stepped;
    if (owed || changing || dt === 0) draw(hx, hy, lift);
    owed = false;
    return changing;
  });

  // Left alone, the field takes one slow breath in a long while, and only while the page is being looked at.
  const idleBreath = window.setInterval(() => {
    if (!document.hidden && document.hasFocus()) stirField(0.5);
  }, IDLE_BREATH_SECONDS * 1000);

  fieldsMounted += 1;
  return () => {
    fieldsMounted -= 1;
    stop();
    window.clearInterval(idleBreath);
    themeWatcher.disconnect();
    window.removeEventListener("resize", onResize);
    clearingsChanged = null;
    canvas.removeEventListener("webglcontextlost", onContextLost);
    canvas.removeEventListener("webglcontextrestored", onContextRestored);
  };
}
