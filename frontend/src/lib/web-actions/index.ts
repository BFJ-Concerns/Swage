import type { WebActionModules } from "../protocol/WebActionModules";

export type WebActions =
  | { status: "pending" }
  | { status: "failed" }
  | ({ status: "ready" } & Pick<WebActionModules, "modules"> & Partial<Pick<WebActionModules, "plugins">>);

/** A draft before its first session has no session choice to look up. */
export const unscopedWebActions: WebActions = { status: "ready", modules: {} };

function selectedModule({ modules }: Pick<WebActionModules, "modules">, name: string) {
  return Object.hasOwn(modules, name) ? modules[name] : undefined;
}

/** A ready snapshot can still contain an unavailable individual action. */
export function webActionStatus(actions: WebActions, name: string) {
  if (actions.status !== "ready") return actions.status;
  return selectedModule(actions, name) === null ? "unavailable" : "ready";
}

/**
 * A plugin's replacement for an action did not finish. `plugin` names it
 * where the person's own settings chose it, and is absent for one a draw
 * chose. The control says whose the failure was and offers Swage's own.
 */
export class PluginActionFailure extends Error {
  constructor(readonly plugin: string | undefined) {
    super("The web action could not finish.");
  }
}

/** Whose a failed press was, for the control to say beside its button. */
export function pluginFailureWords(failure: PluginActionFailure, control: string): string {
  return failure.plugin
    ? `Plugin ${failure.plugin}, which stands in for ${control} here, could not finish.`
    : `The plugin that stands in for ${control} here could not finish.`;
}

/**
 * Define one built-in action and the data its replacement may see and return.
 * Project just the chosen content in input(), including any masking and
 * omissions. Only the calling control can write the clipboard, choose a file
 * name and media type, or otherwise act on the result.
 *
 * Example — copying a heading. In the conversation component, load once with
 * const actions = webActionsFor(() => store.activeConversation). Enable the
 * button when webActionStatus(actions(), "heading") === "ready" and report
 * a failed lookup or an unavailable action beside that button.
 * On a press, give heading(actions(), title) to the clipboard writer.
 * A press that rejects with a PluginActionFailure was the plugin's: say so
 * with pluginFailureWords and offer a button that calls
 * heading(actions(), title, true), which runs the built-in once.
 *
 *     const heading = webAction({
 *       name: "heading",
 *       input: (title: string) => title,
 *       builtIn: title => title,
 *       result: bytes => new TextDecoder("utf-8", { fatal: true }).decode(bytes),
 *     });
 *
 * A file action can encode selected passages as JSON and read its result
 * with bytes => new Blob([bytes], { type: "text/plain" }).
 */
export function webAction<Input, Result>(action: {
  name: string;
  input: (value: Input) => string;
  builtIn: (value: Input) => Result | Promise<Result>;
  result: (bytes: ArrayBuffer) => Result;
}) {
  // `own` is the person's choice of Swage's own for one press, offered
  // after the plugin's replacement failed.
  return (actions: WebActions, value: Input, own = false): Result | Promise<Result> => {
    if (actions.status === "pending") throw new Error("This action is still loading.");
    if (actions.status === "failed") throw new Error("This action could not be loaded.");
    const module = selectedModule(actions, action.name);
    if (module === undefined) return action.builtIn(value);
    if (module === null) throw new Error("This action is unavailable.");
    if (own) return action.builtIn(value);
    const plugin = Object.hasOwn(actions.plugins ?? {}, action.name) ? actions.plugins?.[action.name] : undefined;
    return runModule(module, action.input(value)).then(action.result).catch(() => {
      throw new PluginActionFailure(plugin);
    });
  };
}

// One press, one isolated instance. A trap or timeout fails that press.
// Never run a second implementation after the selected one has started:
// the built-in runs only on a further press that asks for it.
async function runModule(module: string, input: string): Promise<ArrayBuffer> {
  const worker = new Worker(new URL("./module.worker.ts", import.meta.url), { type: "module" });
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await new Promise<ArrayBuffer>((resolve, reject) => {
      const fail = () => reject(new Error("The web action could not finish."));
      timer = setTimeout(fail, 30_000);
      worker.onerror = fail;
      worker.onmessageerror = fail;
      worker.onmessage = ({ data }) => data instanceof ArrayBuffer ? resolve(data) : fail();
      worker.postMessage([module, input]);
    });
  } finally {
    clearTimeout(timer);
    worker.terminate();
  }
}
