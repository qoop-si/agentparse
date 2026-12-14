# Grok Build parser fixtures

Two synthetic sessions in the layout `grok` uses under `~/.grok/sessions/<url-encoded cwd>/<id>/`: a main session
and the subagent it spawned. Every value is fake: paths under `/work/demo`, a `grok-demo` model, placeholder
prompts, made-up token counts. The line shapes follow the Grok Build source (`xai-grok-shell` session storage,
`acp_conversion.rs`, `extensions/notification.rs`) and the Agent Client Protocol schema; no real session was copied,
and a real `grok` 2.x session is still to be captured (see `VERIFICATION.md`).

`019b...0301/updates.jsonl` (the main session; `summary.json` beside it holds the id, cwd, title, model, branch):

| line | update | what it checks |
|---:|---|---|
| 1 | `user_message_chunk` | the prompt; `_meta.modelId` names the model |
| 2, 3 | `agent_thought_chunk` | two chunks, one reasoning part |
| 4 | `agent_message_chunk` | text in the same assistant message |
| 5 to 7 | `tool_call`, two `tool_call_update` | `run_terminal_cmd`, `completed` with `exit_code` 3 |
| 8, 9 | read | `read_file` of `a.txt` |
| 10, 11 | edit | `search_replace`, a `diff` content block |
| 12 to 14 | failed edit | a proposed `diff` before the result, then `status: failed`: no file change |
| 15 to 17 | subagent | `spawn_subagent`, `subagent_spawned` naming the child, the call's result |
| 18 | `agent_message_chunk` | final text |
| 19 | `turn_completed` | usage: input 1500 (1000 cache read and 100 cache write inside), output 60, reasoning 10, 0.0025 USD in ticks |
| 20 | torn line | a warning, not a failure |

`019b...0302/` is the child: `summary.json` with `parent_session_id` and `session_kind: subagent`, three lines.

## Grok Build 2.x store (`agent-host/`)

Grok 2.0.21 keeps each session in `~/.grok/agent-host/sessions/<id>/`: `session.sqlite`, `meta.json` and
`usage.json`. `session.sql` rebuilds a synthetic `session.sqlite` with the tables and key layout of a real 2.0.21
session (`ItemTable`, and `cursorDiskKV` with `agentKv:blob:<hex>` keys); every message, path and number in it is
made up. The tests copy `meta.json` and `usage.json` beside the built database.

- The root blob `ff..ff` (named by `agentHost:sessionManifest`) is protobuf: field 1 lists messages `01..01` to
  `0b..0b` in order, then a workspace URI (field 9) and a number (field 26) that the parser skips.
- `01` system prompt (left out), `02` a `<user_info>` context message, `03` and `0a` prompts in `<user_query>`
  with the `requestId` that `usage.json` keys its turns by.
- `04` an assistant message with signed reasoning, text and four calls: `Shell`, `Read`, `StrReplace`, `Glob`.
- `05` to `08` their results: a shell `failure` digest with exit 3, stdout, stderr and 40 ms; a read; an edit with
  `isError`; a glob.
- `ee..ee`, a message no root lists, and the empty blob: never read as messages.
