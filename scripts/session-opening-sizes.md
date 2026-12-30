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
| orientation | 1,300 | 2,312 | 2,333 |
| working norms | 202 | 202 | 202 |
| memory index | 450 | 450 | 450 |
| prompts | 0 | 0 | 0 |
| active skills | 0 | 0 | 0 |
| history | 36 | 36 | 36 |
| tool definitions | 43,258 | 6,254 | 6,254 |
| **everything** | **45,237** | **9,245** | **9,266** |

The total counts the start of a request once. Each part counts it too.
Before the change the same fresh install measured 45,233 tokens.

## Tool definitions in the default request

The full list carries 62 definitions. The default carries ten of those
and three for finding, reading up on and calling the rest. The orientation
includes the short list. Search still covers entries that do not fit.

| Tool | Tokens |
|---|---:|
| `shell` | 1,046 |
| `file_edit` | 900 |
| `delegate` | 849 |
| `python_execute` | 611 |
| `url_fetch` | 476 |
| `file_write` | 468 |
| `file_read` | 448 |
| `memory_save` | 405 |
| `skill_activate` | 226 |
| `knowledge_search` | 220 |
| `tool_search` | 218 |
| `tool_help` | 204 |
| `tool_call` | 183 |
