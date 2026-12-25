// @ts-expect-error Vitest supplies Node APIs; the application has browser types.
import { readFileSync } from "node:fs";
import { compile } from "svelte/compiler";

const themeCss = ["tokens.css", "primitives.css"]
  .map((sheet) => readFileSync(`src/lib/styles/${sheet}`, "utf8"))
  .join("\n");

/**
 * A component's production stylesheet, which Vitest mounts the markup without.
 * Returns the sheet with its scoped rules bound to the component mounted
 * around `element`.
 *
 * Compiling a large component can take over a second, and several times that
 * while other work shares the machine. Call this as the test file loads, so
 * that no test's time limit counts it.
 */
export function componentStyles(source: string, filename: string): (element: Element) => string {
  const fixtureScope = "svelte-stylesheet-fixture";
  const css = compile(source, { filename, css: "external", cssHash: () => fixtureScope }).css!.code;
  return (element) => {
    const scope = [...element.classList].find((name) => name.startsWith("svelte-"));
    if (!scope) throw new Error(`The element given for ${filename} carries no component scope`);
    return css.replaceAll(fixtureScope, scope);
  };
}

/** Apply production CSS with theme tokens resolved for jsdom's CSS engine. */
export function renderedStyles(componentCss = ""): HTMLStyleElement {
  const style = document.createElement("style");
  style.textContent = themeCss + componentCss;
  document.head.append(style);
  // jsdom does not resolve custom properties inside border shorthands.
  // Read the real theme's root values rather than supplying test colours.
  const theme = getComputedStyle(document.documentElement);
  style.textContent = style.textContent.replace(/var\((--[\w-]+)\)/g, (original, token) =>
    theme.getPropertyValue(token).trim() || original,
  );
  return style;
}
