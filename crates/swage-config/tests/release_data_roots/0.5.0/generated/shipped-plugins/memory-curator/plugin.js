// A curation pass is one turn of the curator over the brief the kernel
// composed. This filler names no instructions, so the turn runs under the
// ones the curator's definition holds; a variant of this slot that words
// them differently passes `instructions` beside the message. The pass's
// account is read off the turn the host ran: the pages written are the
// `memory_write` calls that succeeded, in the order the curator made them.
swage.provide.slot("curator", async (input) => {
  const turn = await swage.runTurn({ message: input.brief });
  return {
    curator_session_id: turn.session_id,
    turn_id: turn.turn_id,
    reply: turn.reply,
    entries_written: turn.tool_calls
      .filter((call) => call.name === "memory_write" && call.succeeded)
      .map((call) => call.arguments.reference),
  };
});
