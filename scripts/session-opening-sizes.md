# What a brand-new session is sent

The size of each part of a new session's first request, in tokens as the gateway
estimates them. `just measure-opening --parts` takes the figures again; write them
over these, and `git diff` sets the two beside each other.

Taken on 29 December 2026, on Linux, from a data root made for the
measurement, with no search service set up:

- **Fresh install**: the shipped settings.
- **Everything on**: every shipped skill switched on
  (`--switch-on assembly --switch-on commission --switch-on maestro
  --switch-on shakedown --switch-on project-docs --switch-on workflow-authoring`)
  and `[tools]` with `allow = ["*"]` and `deny = []` (`--settings`). The wildcard
  itself lists no more tools than the shipped settings do, because the tools it
  leaves out are given to an agent only by name. The skills bring theirs with them:
  a dash marks a tool a fresh install is not told of.

A provider counts its own way, so what it charges for differs from these. The
orientation gives the path of the data root, so its size moves by a few tokens from
one measurement to the next. The whole is a few tokens under the sum of its parts,
which each count the start of a request.

| Part | What it holds | Fresh install | Everything on |
|---|---|---:|---:|
| orientation | what Swage is, where the session is, the skills it can load | 1,190 | 2,150 |
| working_norms | how to work | 202 | 202 |
| memory | the index of what is remembered, empty here | 450 | 450 |
| prompts | instructions and guidance files, none here | 0 | 0 |
| skills | skills in use, none here | 0 | 0 |
| history | the words "Hello." and the time they were sent | 36 | 36 |
| tool definitions | 54 tools, or 61, each below | 55,071 | 58,914 |
| **everything** | | 56,940 | 61,743 |

## The tools

| Tool | Fresh install | Everything on |
|---|---:|---:|
| `model_provider` | 5,407 | 5,407 |
| `schedule` | 4,234 | 4,234 |
| `security_settings` | 3,331 | 3,331 |
| `conversation` | 2,693 | 2,693 |
| `topic` | 2,594 | 2,594 |
| `agent_definition` | 2,417 | 2,417 |
| `secret` | 2,345 | 2,345 |
| `settings` | 2,309 | 2,309 |
| `surface` | 1,589 | 1,589 |
| `conversation_turn` | 1,563 | 1,563 |
| `plugin_package` | 1,486 | 1,486 |
| `turn_graph` | 1,480 | 1,480 |
| `shell` | 1,381 | 1,381 |
| `workflow_question` | — | 1,226 |
| `login` | 1,199 | 1,199 |
| `pending_question` | 1,119 | 1,119 |
| `session_effort` | 1,097 | 1,097 |
| `browser_act` | 1,077 | 1,077 |
| `surface_write` | 1,060 | 1,060 |
| `remembered_answer` | 1,044 | 1,044 |
| `workflow` | — | 1,042 |
| `python_execute` | 968 | 968 |
| `channel` | 922 | 922 |
| `recovery_export` | 918 | 918 |
| `skill` | 908 | 908 |
| `task_definition` | 891 | 891 |
| `workflow_run_status` | 886 | 886 |
| `delegate` | 849 | 849 |
| `file_edit` | 807 | 807 |
| `workflow_save` | — | 744 |
| `plugin_settings` | 735 | 735 |
| `workflow_run` | 684 | 684 |
| `browser_hand_over` | 545 | 545 |
| `url_fetch` | 491 | 491 |
| `model_list` | 435 | 435 |
| `memory_save` | 405 | 405 |
| `file_read` | 400 | 400 |
| `surface_library` | 384 | 384 |
| `browser_navigate` | 383 | 383 |
| `file_write` | 375 | 375 |
| `knowledge_record` | 369 | 369 |
| `memory_edit` | 355 | 355 |
| `tool_result_read` | 319 | 319 |
| `run_event_post` | — | 297 |
| `wake_me_later` | 282 | 282 |
| `docs_read` | 255 | 255 |
| `material_read` | 227 | 227 |
| `skill_activate` | 222 | 222 |
| `knowledge_search` | 220 | 220 |
| `workflow_hold` | — | 220 |
| `surface_read` | 219 | 219 |
| `memory_read` | 211 | 211 |
| `memory_delete` | 165 | 165 |
| `workflow_run_account` | — | 161 |
| `knowledge_curate` | 158 | 158 |
| `knowledge_curate_orientation` | 156 | 156 |
| `workflow_list` | — | 153 |
| `knowledge_cite` | 144 | 144 |
| `session_values` | 127 | 127 |
| `knowledge_orient` | 123 | 123 |
| `browser_snapshot` | 108 | 108 |
