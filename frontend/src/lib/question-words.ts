// What a question to the person is about, and how far an answer to it
// reaches, in the words the page shows: the approval card's answers and the
// list of remembered answers both read them from here.
import type { AnswerScope } from "./protocol/AnswerScope";
import type { QuestionSubject } from "./protocol/QuestionSubject";
import type { RememberedFor } from "./protocol/RememberedFor";
import type { Resource } from "./protocol/Resource";

/** Where an answer of a remembered scope reaches, as the card says it. */
const REACH: Record<Exclude<AnswerScope, "once">, string> = {
  session: "for this session",
  topic: "in this topic",
  everywhere: "everywhere",
};

/** What a question about a tool call names: the tool, and where the tool is
 *  asked about one action at a time, the action the answer is for. */
function toolCallWords(subject: Extract<QuestionSubject, { kind: "tool_call" }>): string {
  if (subject.action == null) return subject.tool;
  return subject.action === "" ? `${subject.tool} with no action named` : `${subject.tool} ${subject.action}`;
}

/** What a question about a named thing calls it. */
function resourceWords({ machine, item }: Resource): string {
  const where = machine == null ? "" : ` on ${machine}`;
  switch (item.kind) {
    case "folder":
      return `${item.access === "write" ? "read and write" : "read"} ${item.path}${where}`;
    case "tool":
      return `run ${item.name}${where}`;
    case "login":
      return `use the login ${item.name}${where}`;
    case "setting":
      return `change ${item.name}${where}`;
    case "site":
      return `use the browser on ${item.host}${where}`;
    case "local_service":
      return `connect to ${item.path}${where}`;
    case "administrator":
      return `run commands as an administrator${where}`;
    case "unconfined":
      return `run something outside Swage's limits${where}`;
  }
}

/** The card's button for allowing `subject` with `scope`. */
export function allowLabel(subject: QuestionSubject, scope: AnswerScope): string {
  // Asked for something only the person can do, they go and do it.
  if (subject.kind === "sign_in") return "Open the page";
  if (scope === "once") return subject.kind === "unrestricted" ? "Switch" : "Allow once";
  const reach = REACH[scope];
  switch (subject.kind) {
    case "skill":
      return `Trust ${subject.name} ${reach}`;
    case "tool_call":
      return `Allow ${toolCallWords(subject)} ${reach}`;
    case "location":
      return `Allow ${subject.access === "write" ? "writing" : "reading"} here ${reach}`;
    case "site":
      return `Allow ${subject.host} ${reach}`;
    case "secret":
      return `Allow ${subject.name} on ${subject.site} ${reach}`;
    case "resource":
      return `Allow this ${reach}`;
    case "unsandboxed":
      return `Run without the sandbox ${reach}`;
    case "unrestricted":
      return "Switch, and don't ask again";
  }
}

/** The button for not allowing `subject`, at rest and while the answer is on its way. */
export function refuseLabel(subject: QuestionSubject, sending: boolean): string {
  if (subject.kind === "sign_in") return sending ? "Telling the agent…" : "Not now";
  return sending ? "Denying…" : "Deny";
}

/** What a remembered answer allows, in a line of the list. */
export function allowedWords(subject: QuestionSubject): string {
  switch (subject.kind) {
    case "tool_call":
      return `Run ${toolCallWords(subject)}`;
    case "skill":
      return `Trust ${subject.name} and its scripts (${subject.directory}, version ${subject.digest.slice(0, 12)})`;
    case "location":
      return `${subject.access === "write" ? "Read and write" : "Read"} ${subject.path}`;
    case "site":
      return `Use the browser on ${subject.host}`;
    case "secret":
      return `Enter the secret ${subject.name} on ${subject.site}`;
    case "resource": {
      const words = resourceWords(subject.resource);
      return words.charAt(0).toUpperCase() + words.slice(1);
    }
    case "unsandboxed":
      return "Run commands without the sandbox";
    case "sign_in":
      return `Use ${subject.site} yourself when an agent asks`;
    case "unrestricted":
      return "Switch a session to unrestricted without confirming";
  }
}

/** Where a remembered answer applies, in a line of the list. `topicName`
 *  and `sessionName` name a topic or a session by its id where the list
 *  knows it. */
export function rememberedForWords(
  rememberedFor: RememberedFor,
  topicName: (topicId: string) => string | undefined = () => undefined,
  sessionName: (sessionId: string) => string | undefined = () => undefined,
): string {
  switch (rememberedFor.scope) {
    case "session": {
      const name = sessionName(rememberedFor.session_id);
      return name ? `in the session “${name}”` : `in session ${rememberedFor.session_id}`;
    }
    case "topic": {
      const name = topicName(rememberedFor.topic_id);
      return name ? `in the topic ${name}` : `in topic ${rememberedFor.topic_id}`;
    }
    case "everywhere":
      return "everywhere";
  }
}
