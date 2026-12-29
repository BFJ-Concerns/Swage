# What a brand-new session is sent

The size of each part of a new session's first request, in tokens as the gateway
estimates them. `just measure-opening --parts` takes the figures again; write them
over these, and `git diff` sets the two beside each other.

Taken on 29 December 2026, on Linux, from a data root made for the
measurement, with no search service set up:

- **Fresh install**: the shipped settings.
- **Everything on**: every shipped skill switched on (`--switch-on email`)
  and `[tools]` with `allow = ["*"]` and `deny = []` (`--settings`). It is told
  of the same tools as a fresh install, because the tools the wildcard leaves
  out are given to an agent only by name.

The seven tools that come with the `workflow-authoring` skill (`workflow`,
`workflow_hold`, `workflow_list`, `workflow_question`, `workflow_run_account`,
`workflow_save` and `run_event_post`) are left out where that skill is switched
off.

A provider counts its own way, so what it charges for differs from these. The
orientation gives the path of the data root, so its size moves by a few tokens from
one measurement to the next. The whole is a few tokens under the sum of its parts,
which each count the start of a request.

| Part | What it holds | Fresh install | Everything on |
|---|---|---:|---:|
| orientation | what Swage is, where the session is, the skills it can load | 1,282 | 1,355 |
| working_norms | how to work | 202 | 202 |
| memory | the index of what is remembered, empty here | 450 | 450 |
| prompts | instructions and guidance files, none here | 0 | 0 |
| skills | skills in use, none here | 0 | 0 |
| history | the words "Hello." and the time they were sent | 36 | 36 |
| tool definitions | 62 tools, each below | 43,071 | 43,071 |
| **everything** | | 45,032 | 45,105 |

## The tools

| Tool | Tokens |
|---|---:|
| `schedule` | 3,518 |
| `security_settings` | 2,406 |
| `model_provider` | 2,257 |
| `conversation` | 1,752 |
| `topic` | 1,453 |
| `agent_definition` | 1,375 |
| `surface` | 1,250 |
| `plugin_package` | 1,155 |
| `pending_question` | 1,154 |
| `secret` | 1,074 |
| `shell` | 1,046 |
| `login` | 1,022 |
| `settings` | 996 |
| `workflow_question` | 974 |
| `task_definition` | 891 |
| `turn_graph` | 879 |
| `conversation_turn` | 851 |
| `delegate` | 849 |
| `file_edit` | 833 |
| `administrator_command` | 812 |
| `workflow` | 790 |
| `workflow_save` | 744 |
| `workflow_run_status` | 743 |
| `browser_act` | 739 |
| `plugin_settings` | 735 |
| `surface_write` | 734 |
| `workflow_run` | 627 |
| `remembered_answer` | 625 |
| `python_execute` | 611 |
| `channel` | 579 |
| `recovery_export` | 579 |
| `skill` | 578 |
| `browser_hand_over` | 545 |
| `session_effort` | 520 |
| `url_fetch` | 476 |
| `model_list` | 435 |
| `memory_save` | 405 |
| `file_write` | 401 |
| `file_read` | 400 |
| `surface_library` | 384 |
| `browser_navigate` | 383 |
| `knowledge_record` | 369 |
| `memory_edit` | 355 |
| `tool_result_read` | 319 |
| `run_event_post` | 297 |
| `wake_me_later` | 282 |
| `docs_read` | 255 |
| `material_read` | 227 |
| `skill_activate` | 222 |
| `knowledge_search` | 220 |
| `workflow_hold` | 220 |
| `surface_read` | 219 |
| `memory_read` | 211 |
| `memory_delete` | 165 |
| `workflow_run_account` | 161 |
| `knowledge_curate` | 158 |
| `knowledge_curate_orientation` | 156 |
| `workflow_list` | 153 |
| `knowledge_cite` | 144 |
| `session_values` | 127 |
| `knowledge_orient` | 123 |
| `browser_snapshot` | 108 |
