# What a brand-new session is sent

The size of each part of a new session's first request, in tokens as the gateway
estimates them. `just measure-opening --parts` takes the figures again; write them
over these, and `git diff` sets the two beside each other.

Taken on 30 December 2026, on Linux, from a data root made for the
measurement, with no search service set up:

- **Fresh install**: the shipped settings.
- **Everything on**: every shipped skill switched on (`--switch-on email`)
  and `[tools]` with `allow = ["*", "workflow", "workflow_question"]` and
  `deny = []` (`--settings`). Those two named grants add operations to the
  workflow tools. With just the wildcard and email on, tool definitions
  cost 41,853 tokens and the request costs 43,901.

The four workflow tools together cost 3,086 tokens on a fresh install
and 3,897 with both named grants. The nine tools they replace cost
4,709. Switching off Workflow Authoring leaves the tools available.

The knowledge search and reference reader together cost 1,187 tokens.
The five tools they replace cost 1,144. The shell and Python definitions
together cost 189 more tokens with the guidance for reading on and
the applicable shell time limit.

A provider counts its own way, so what it charges for differs from these. The
orientation gives the path of the data root, so its size moves by a few tokens from
one measurement to the next. The whole is a few tokens under the sum of its parts,
which each count the start of a request.

| Part | What it holds | Fresh install | Everything on |
|---|---|---:|---:|
| orientation | what Swage is, where the session is, the skills it can load | 1,299 | 1,368 |
| working_norms | how to work | 202 | 202 |
| memory | the index of what is remembered, empty here | 450 | 450 |
| prompts | instructions and guidance files, none here | 0 | 0 |
| skills | skills in use, none here | 0 | 0 |
| history | the words "Hello." and the time they were sent | 36 | 36 |
| tool definitions | 53 tools, each below | 41,853 | 42,664 |
| **everything** |  | 43,831 | 44,711 |

## The tools

| Tool | Fresh install | Everything on |
|---|---:|---:|
| `schedule` | 3,518 | 3,518 |
| `security_settings` | 2,406 | 2,406 |
| `model_provider` | 2,257 | 2,257 |
| `conversation` | 1,752 | 1,752 |
| `topic` | 1,453 | 1,453 |
| `agent_definition` | 1,375 | 1,375 |
| `surface_write` | 1,324 | 1,324 |
| `plugin_package` | 1,155 | 1,155 |
| `pending_question` | 1,147 | 1,147 |
| `shell` | 1,143 | 1,143 |
| `workflow_inspect` | 1,122 | 1,376 |
| `secret` | 1,074 | 1,074 |
| `login` | 1,022 | 1,022 |
| `settings` | 996 | 996 |
| `file_edit` | 900 | 900 |
| `task_definition` | 891 | 891 |
| `turn_graph` | 879 | 879 |
| `conversation_turn` | 851 | 851 |
| `delegate` | 849 | 849 |
| `surface_library` | 846 | 846 |
| `administrator_command` | 813 | 813 |
| `browser_act` | 739 | 739 |
| `workflow_run` | 736 | 731 |
| `plugin_settings` | 735 | 735 |
| `python_execute` | 703 | 703 |
| `knowledge_search` | 681 | 681 |
| `workflow_scripts` | 627 | 782 |
| `remembered_answer` | 625 | 625 |
| `workflow_control` | 601 | 1,008 |
| `channel` | 579 | 579 |
| `recovery_export` | 579 | 579 |
| `skill` | 578 | 578 |
| `browser_hand_over` | 545 | 545 |
| `session_effort` | 520 | 520 |
| `reference_read` | 506 | 506 |
| `url_fetch` | 476 | 476 |
| `file_write` | 468 | 468 |
| `file_read` | 448 | 448 |
| `model_list` | 435 | 435 |
| `surface_read` | 414 | 414 |
| `memory_save` | 405 | 405 |
| `browser_navigate` | 383 | 383 |
| `knowledge_record` | 369 | 369 |
| `memory_edit` | 355 | 355 |
| `wake_me_later` | 282 | 282 |
| `skill_activate` | 222 | 222 |
| `memory_read` | 211 | 211 |
| `memory_delete` | 165 | 165 |
| `knowledge_curate` | 158 | 158 |
| `knowledge_curate_orientation` | 156 | 156 |
| `knowledge_cite` | 144 | 144 |
| `session_values` | 127 | 127 |
| `browser_snapshot` | 108 | 108 |
