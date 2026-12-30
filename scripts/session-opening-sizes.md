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
and email on, the default request costs 8,971 tokens.

| Part | Full list | Default | Full list with everything on | Default with everything on |
|---|---:|---:|---:|---:|
| orientation | 1,295 | 2,178 | 1,370 | 2,197 |
| working norms | 202 | 202 | 202 | 202 |
| memory index | 450 | 450 | 450 | 450 |
| prompts | 0 | 0 | 0 | 0 |
| active skills | 0 | 0 | 0 | 0 |
| history | 36 | 36 | 36 | 36 |
| tool definitions | 42,478 | 6,096 | 43,351 | 6,096 |
| **everything** | **44,452** | **8,953** | **45,400** | **8,972** |

The total counts the start of a request once. Each part counts it too.
In the full list, the four workflow definitions together cost 3,194 tokens
by default and 4,067 with both named grants. Switching off Workflow Authoring
leaves the tools available.

## Tool definitions in the default request

The full list carries 56 definitions. The default carries eleven of those
and three for finding, reading up on and calling the rest. The orientation
includes the short list. Search still covers entries that do not fit.

| Tool | Tokens |
|---|---:|
| `shell` | 1,046 |
| `file_edit` | 900 |
| `delegate` | 849 |
| `file_write` | 468 |
| `url_fetch` | 459 |
| `file_read` | 448 |
| `memory_save` | 405 |
| `skill_activate` | 378 |
| `knowledge_search` | 220 |
| `tool_search` | 217 |
| `memory_read` | 211 |
| `tool_help` | 204 |
| `tool_call` | 183 |
| `browser_snapshot` | 108 |

## Starting-agent choice with the full list

A separate measurement on 30 December used the single starting-agent
choice before the action help and shorter default list were integrated.
The 56 definitions cost 41,873 tokens on a fresh install and 42,684 with
everything on. Of those, `agent_definition` used 1,662 tokens and
`topic` used 1,267 in both configurations.
