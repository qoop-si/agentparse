# Kiro CLI parser fixture

One synthetic V3 session in the layout `kiro-cli` uses under `~/.kiro/sessions/<bucket>/sess_<uuid>/`. The bucket is
the first 16 hex characters of the SHA-256 of the workspace path `/work/demo`. Every value is fake: paths under
`/work/demo`, a `kiro-demo` model, placeholder prompts. Payload shapes follow the session store schemas in the
`kiro-cli` 3.10.2 engine bundle and a third-party reference of the format; no real session was copied. A real
`kiro-cli` 3.10.2 session was captured and parsed on 2026-12-13 (`VERIFICATION.md` section 7); the bookkeeping
records it showed are covered by tests in `tests/kiro.rs`.

`messages.jsonl` (`session.json` beside it holds the id, title, workspace, model, status):

| line | payload | what it checks |
|---:|---|---|
| 1 | `user` | the prompt |
| 2 | `turn_start` | dropped (a real one names its prompt by `userMessageTag`, which then gets the turn id) |
| 3, 4 | `assistant` `Reasoning` | two chunks, one reasoning part, a signature |
| 5 | `assistant` `Say` | text in the same message |
| 6, 7 | `execute_bash` call and result | `Output:` text with `Exit Code: 3`, `success: false`, 1000 ms |
| 8, 9 | `read_file` | a read and its text |
| 10, 11 | `str_replace` call twice | the same `toolCallId` moves from `awaiting_approval` to `completed`: one call |
| 12 | its result | success |
| 13, 14 | denied `execute_bash` | `status: denied`, `Exit Code: -1` (never ran) |
| 15 to 17 | `invoke_sub_agent`, `sub_agent_start`, result | the call links `sub-1` |
| 18 | `assistant` `Say` | final text |
| 19 | `usage_summary` | credits only, no tokens |
| 20 | `turn_end` | `end_turn` |
| 21 | torn line | a warning, not a failure |

`sub-executions/sub-1.jsonl` is the subagent's own run: two lines.
