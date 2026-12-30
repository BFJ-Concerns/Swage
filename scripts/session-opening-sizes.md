# What a brand-new session is sent

The first request for “Hello.” on Linux, estimated by the gateway on
30 December 2026. Each measurement uses a new data root with no search
service set up. The provider counts tokens its own way. The orientation
includes a path and time, so the figures vary slightly between runs.

Run `just measure-opening --parts` for the default. To measure the full
list add `--settings FILE` with this TOML in the file.

```toml
[experimentation.locations."context.tool_offer"]
enabled = true
forced_variant = "in-full"
```

For the last two columns, use `--switch-on email --settings FILE` with
`[tools]`, `allow = ["*", "workflow", "workflow_question"]` and
`deny = []` on separate lines. This switches on every shipped skill and
adds two grants that extend the workflow tools. With the wildcard alone
and email on, the default request costs 9,160 tokens.

| Part | Full list | Default | Full list with everything on | Default with everything on |
|---|---:|---:|---:|---:|
| orientation | 1,289 | 2,151 | 1,356 | 2,175 |
| working norms | 202 | 202 | 202 | 202 |
| memory index | 450 | 450 | 450 | 450 |
| prompts | 0 | 0 | 0 | 0 |
| active skills | 0 | 0 | 0 | 0 |
| history | 36 | 36 | 36 | 36 |
| tool definitions | 42,710 | 6,313 | 43,728 | 6,313 |
| **everything** | **44,678** | **9,143** | **45,763** | **9,167** |

The total counts the start of a request once. Each part counts it too.
In the full list, the four workflow definitions together cost 3,194 tokens
by default and 4,212 with both named grants. Switching off Workflow Authoring
leaves the tools available.

## Tool definitions in the default request

The full list carries 53 definitions. The default carries nine of those
and three for finding, reading up on and calling the rest. The orientation
includes the short list. Search still covers entries that do not fit.

| Tool | Tokens |
|---|---:|
| `shell` | 1,143 |
| `file_edit` | 900 |
| `delegate` | 849 |
| `knowledge_search` | 659 |
| `file_write` | 468 |
| `url_fetch` | 459 |
| `file_read` | 448 |
| `memory_save` | 405 |
| `skill_activate` | 378 |
| `tool_search` | 217 |
| `tool_help` | 204 |
| `tool_call` | 183 |
