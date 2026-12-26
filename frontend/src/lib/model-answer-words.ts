import type { CapabilitySource } from "./protocol/CapabilitySource";
import type { ModelAnswer } from "./protocol/ModelAnswer";

/** How an answer reads on a model's row: the words for yes and for no. */
export interface AnswerWords {
  yes: string;
  no: string;
}

/** Where an answer came from, as a model's row names it. */
export const answerSourceWords: Record<CapabilitySource, string> = {
  model: "Set on this model",
  provider: "Set on its provider",
  listing: "From listing",
  check: "Found by a check",
  protocol_default: "Protocol default",
  not_known: "Not known",
};

/**
 * One answer the gateway settled for a model, as its row states it: where it
 * came from, then the answer. An answer a check could not reach is stated as
 * not known, beside what Swage goes by until a check can tell.
 */
export function statedAnswer(answer: ModelAnswer, words: AnswerWords): string {
  const said = answer.answer ? words.yes : words.no;
  if (answer.source === "not_known") return `${answerSourceWords.not_known} (taken as ${said})`;
  return `${answerSourceWords[answer.source]} (${said})`;
}
