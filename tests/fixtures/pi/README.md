# Pi parser fixture

One synthetic session (`sessions/--work-demo--/<timestamp>_<id>.jsonl`). Every value is fake: paths under
`/work/demo`, a `demo-model` model, placeholder prompts, an 8 hex entry id per line, a fake base64 signature.
The record shapes follow Pi's session format docs and source (`packages/coding-agent/docs/session-format.md`,
`message-types.md`, `src/core/session-manager.ts`, `src/core/tools/bash.ts`), session version 3. No real session
was copied: a real Pi session is still to be captured (see `VERIFICATION.md`).

| line | entry | what it checks |
|---:|---|---|
| 1 | `session` header | id, cwd, start time |
| 2 | `a0000001` system message | prompt sections and tools stay in `extra` |
| 3 | `a0000002` `model_change` | a settings entry |
| 4 | `a0000003` user | the first prompt |
| 5, 6 | `b0000001`, `b0000002` | an abandoned branch: off the leaf's ancestor chain, counted, not shown |
| 7 | `a0000004` assistant | thinking with a signature, text, `bash` call `call_1` |
| 8 | `a0000005` tool result | `Command exited with code 3`, `isError`, 40 ms |
| 9 | `a0000006` assistant | `read` call `call_2`, `edit` call `call_3` |
| 10, 11 | results | read text; edit `details.patch` (+1 -1) |
| 12 | `a0000009` assistant | final text |
| 13 | `a0000010` `bashExecution` | a `!ls` the user ran, exit 0 |
| 14 | `a0000011` `compaction` | summary, 5000 tokens before |
| 15 | `a0000012` `session_info` | the title `Demo checks` |
| 16 | `a0000013` `usage` | a cache warm: counts toward the session usage |
| 17 | `a0000014` user | the leaf |
| 18 | torn line | a warning, not a failure |

Usage: input 350, output 35 (reasoning 5), cache read 1150, cache write 10, cost 0.004 (three assistant messages on
the branch plus the usage entry).
