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

For the last column, use `--switch-on email --settings FILE` with
`[tools]`, `allow = ["*"]` and `deny = []` on separate lines. This switches
on every shipped skill. The wildcard still leaves out tools that have to
be given by name.

| Part | Full list | Default | Default with all skills |
|---|---:|---:|---:|
| orientation | 1,298 | 2,293 | 2,312 |
| working norms | 202 | 202 | 202 |
| memory index | 450 | 450 | 450 |
| prompts | 0 | 0 | 0 |
| active skills | 0 | 0 | 0 |
| history | 36 | 36 | 36 |
| tool definitions | 44,079 | 6,096 | 6,096 |
| **everything** | **46,056** | **9,068** | **9,087** |

The total counts the start of a request once. Each part counts it too.
Before the change the same fresh install measured 45,233 tokens.

## Tool definitions in the default request

The full list carries 62 definitions. The default carries eleven of those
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
