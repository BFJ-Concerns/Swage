// The endpoint publishes a catalogue of engines and accepts one JSON request
// per generation round. Its answer contains ordered pieces and an ending.
swage.provide.provider("catalogue", {
    models(catalogue) {
        return catalogue.engines.map(engine => ({
            id: engine.key,
            name: engine.label,
            context_window: engine.window,
        }));
    },

    request(input) {
        return {
            engine: input.model,
            transcript: input.messages.map(message => ({
                speaker: message.role,
                name: message.name,
                parts: message.tool_replay ?? message.content,
                calls: message.tool_calls,
                answers: message.tool_call_id,
            })),
            actions: input.tool_definitions,
            output_limit: input.max_tokens ?? undefined,
            temperature: input.temperature ?? undefined,
            stop_at: input.stop_sequences ?? undefined,
            thinking: input.effort?.kind === "omitted" ? undefined : input.effort ?? undefined,
        };
    },

    reply(answer) {
        const output = answer.pieces.map(piece => {
            switch (piece.type) {
                case "words":
                    return { kind: "text", content: piece.value };
                case "thought":
                    return { kind: "reasoning", content: piece.value, details: piece.details };
                case "action":
                    return {
                        kind: "tool_call",
                        call_id: piece.ticket,
                        name: piece.action,
                        arguments: piece.args,
                    };
                default:
                    throw new Error(`Unknown generation piece '${piece.type}'`);
            }
        });
        const endings = new Map([
            ["complete", "stop"],
            ["await_action", "tool_use"],
            ["out_of_space", "length"],
            ["declined", "refusal"],
            ["filtered", "content_filter"],
        ]);
        return {
            output,
            finish_reason: endings.get(answer.ending) ?? "unknown",
            provider_stop_reason: answer.ending,
            usage: answer.tokens == null ? null : {
                input_tokens: answer.tokens.read,
                output_tokens: answer.tokens.written,
            },
        };
    },
});
