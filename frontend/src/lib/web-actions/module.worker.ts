// A replacement has no imports, including no network, clock, storage or
// plugin host. Its only input is the action's UTF-8 text. It exports memory,
// alloc(length) -> address and run(address, length) -> i64, packing the
// result address in the high 32 bits and its byte length in the low 32.
//
// The heading example in index.ts, with a trailing colon (heading.c)
//
//   static char text[65536];
//   char *alloc(unsigned n) { if (n >= sizeof text) __builtin_trap(); return text; }
//   unsigned long long run(char *p, unsigned n) {
//     p[n] = ':';
//     return ((unsigned long long)(unsigned)p << 32) | (n + 1);
//   }
//
// clang --target=wasm32 -nostdlib -Wl,--no-entry,--export=alloc,--export=run -o heading.wasm heading.c
//
// Install a directory with an empty plugin.js and this plugin.toml,
// substituting the single line from `base64 -w0 heading.wasm`.
//
//   name = "punctuate"
//   version = "1"
//   description = "Adds a colon to a heading."
//   script = "plugin.js"
//   variant_of = ["web_actions.heading"]
//   [provides.web_actions]
//   heading = "<base64>"
//
// Enable the package and pin this action in config.toml before opening a
// session. Without the location the built-in serves. With the location and
// no pin, the session draws among the built-in and enabled candidates.
//
//   [experimentation.locations."web_actions.heading"]
//   forced_variant = "punctuate"

globalThis.onmessage = async ({ data: [module, input] }: MessageEvent<[string, string]>) => {
  try {
    const code = Uint8Array.from(atob(module), char => char.charCodeAt(0));
    const { instance } = await WebAssembly.instantiate(code);
    const { memory, alloc, run } = instance.exports;
    if (!(memory instanceof WebAssembly.Memory) || typeof alloc !== "function" || typeof run !== "function") {
      throw new Error("Missing web action exports");
    }
    const bytes = new TextEncoder().encode(input);
    const address = alloc(bytes.length);
    new Uint8Array(memory.buffer, address, bytes.length).set(bytes);
    const output = run(address, bytes.length);
    const start = Number(BigInt.asUintN(32, output >> 32n));
    const length = Number(output & 0xffffffffn);
    // Constructing the view checks both bounds before copying anything.
    const result = new Uint8Array(memory.buffer, start, length).slice();
    globalThis.postMessage(result.buffer, { transfer: [result.buffer] });
  } catch {
    // Never include the input, output or a module-controlled error.
    globalThis.postMessage(null);
  }
};
