import type { WebActionModules } from "../protocol/WebActionModules";

export type WebActions =
  | { status: "pending" }
  | { status: "failed" }
  | ({ status: "ready" } & WebActionModules);

/** A draft before its first session has no session choice to look up. */
export const unscopedWebActions: WebActions = { status: "ready", modules: {} };

/**
 * Define one built-in action and the data its replacement may see and return.
 * Project just the chosen content in input(), including any masking and
 * omissions. Only the calling control can write the clipboard, choose a file
 * name and media type, or otherwise act on the result.
 *
 * Example — copying a heading. In the conversation component, load once with
 * const actions = webActionsFor(() => store.activeConversation). Enable the
 * button when actions().status === "ready" and report a failed lookup.
 * On a press, give heading(actions(), title) to the clipboard writer.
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
  return (actions: WebActions, value: Input): Result | Promise<Result> => {
    if (actions.status === "pending") throw new Error("This action is still loading.");
    if (actions.status === "failed") throw new Error("This action could not be loaded.");
    if (!Object.hasOwn(actions.modules, action.name)) return action.builtIn(value);
    return runModule(actions.modules[action.name], action.input(value)).then(action.result);
  };
}

// One press, one isolated instance. A trap or timeout fails that press.
// Never run a second implementation after the selected one has started.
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
