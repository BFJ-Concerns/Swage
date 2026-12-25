# What a brand-new session is sent

The size of each part of a new session's first request, in tokens as the gateway
estimates them. `just measure-opening --parts` takes the figures again; write them
over these, and `git diff` sets the two beside each other.

Taken on 25 December 2026, on Linux, from a data root made for the
measurement, with no search service set up:

- **Fresh install**: the shipped settings.
- **Everything on**: every shipped skill switched on
  (`--switch-on assembly --switch-on commission --switch-on maestro
  --switch-on shakedown --switch-on project-docs`) and `[tools]` with `allow = ["*"]`
  and `deny = []` (`--settings`). The wildcard lists no more tools than the shipped
  settings do, because the tools it leaves out are given to an agent only by name.

A provider counts its own way, so what it charges for differs from these. The
orientation gives the path of the data root, so its size moves by a few tokens from
one measurement to the next. The whole is a few tokens under the sum of its parts,
which each count the start of a request.

| Part | What it holds | Fresh install | Everything on |
|---|---|---:|---:|
| orientation | what Swage is, where the session is, the skills it can load | 1,296 | 2,164 |
| working_norms | how to work | 202 | 202 |
| memory | the index of what is remembered, empty here | 450 | 450 |
| prompts | instructions and guidance files, none here | 0 | 0 |
| skills | skills in use, none here | 0 | 0 |
| history | the words "Hello." and the time they were sent | 36 | 36 |
| tool definitions | 54 tools, each below | 37,514 | 37,514 |
| **everything** | | 39,489 | 40,357 |

## The tools

| Tool | Fresh install | Everything on |
|---|---:|---:|
| `model_provider` | 5,111 | 5,111 |
| `topic` | 2,409 | 2,409 |
| `agent_definition` | 2,292 | 2,292 |
| `conversation` | 1,944 | 1,944 |
| `schedule` | 1,875 | 1,875 |
| `plugin_package` | 1,425 | 1,425 |
| `surface` | 1,337 | 1,337 |
| `session_effort` | 1,163 | 1,163 |
| `workflow` | 1,025 | 1,025 |
| `remembered_answer` | 1,013 | 1,013 |
| `surface_write` | 1,003 | 1,003 |
| `recovery_export` | 918 | 918 |
| `skill` | 908 | 908 |
| `browser_act` | 880 | 880 |
| `delegate` | 849 | 849 |
| `python_execute` | 834 | 834 |
| `workflow_save` | 744 | 744 |
| `file_edit` | 733 | 733 |
| `workflow_run` | 714 | 714 |
| `task_definition` | 710 | 710 |
| `file_search` | 536 | 536 |
| `plugin_settings` | 527 | 527 |
| `shell` | 517 | 517 |
| `model_list` | 499 | 499 |
| `file_list` | 441 | 441 |
| `url_fetch` | 431 | 431 |
| `memory_save` | 405 | 405 |
| `file_read` | 397 | 397 |
| `knowledge_record` | 369 | 369 |
| `memory_edit` | 355 | 355 |
| `web_search` | 320 | 320 |
| `tool_result_read` | 319 | 319 |
| `workflow_run_status` | 314 | 314 |
| `surface_library` | 311 | 311 |
| `file_write` | 294 | 294 |
| `wake_me_later` | 282 | 282 |
| `run_event_post` | 281 | 281 |
| `docs_read` | 255 | 255 |
| `browser_navigate` | 251 | 251 |
| `material_read` | 227 | 227 |
| `skill_activate` | 222 | 222 |
| `knowledge_search` | 220 | 220 |
| `surface_read` | 219 | 219 |
| `memory_read` | 211 | 211 |
| `memory_delete` | 165 | 165 |
| `workflow_run_account` | 161 | 161 |
| `knowledge_curate` | 158 | 158 |
| `knowledge_curate_orientation` | 156 | 156 |
| `workflow_list` | 153 | 153 |
| `workflow_hold` | 151 | 151 |
| `knowledge_cite` | 144 | 144 |
| `session_values` | 127 | 127 |
| `knowledge_orient` | 123 | 123 |
| `browser_snapshot` | 86 | 86 |
