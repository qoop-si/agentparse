# Crush parser fixture

`crush.sql` builds a synthetic Crush database (`sqlite3 crush.db < crush.sql`); the tests put it at
`<project>/.crush/crush.db`, where Crush keeps it by default, and write a `projects.json` naming that project and one
that no longer exists. Every value is fake: paths under `/work/demo`, a `demo-model` model, placeholder prompts. The
tables keep the columns the parser reads from Crush's migrations up to 2026-12 (`sessions`, `messages`, plus an
unused `files`); the `parts` JSON follows `internal/message/message.go` (`{type, data}` wrappers) and the tool results
follow `internal/agent/tools/bash.go` (`Exit code N`, `<cwd>` tag, metadata). No real database was copied, and a real
Crush session is still to be captured (see `VERIFICATION.md`).

Times in rows are Unix seconds; parts carry milliseconds.

Session `c0ffee00-0000-4000-8000-000000000501` (`Demo checks`, cost 0.0123, the last call's context 5000 / 120
tokens, one todo):

| message | role | what it checks |
|---|---|---|
| `msg-u1` | user | the prompt |
| `msg-a1` | assistant | signed reasoning, text, five calls: `bash` (`call-1`), `view`, `edit`, a denied `bash`, `agent` |
| `msg-t1` | tool | five results: `Exit code 3` with metadata start and end 1000 ms apart, the read text, edit metadata +1 -1, `outcome: denied`, the subagent's answer |
| `msg-a2` | assistant | final text, `end_turn` |
| `msg-u2` | user | a `!ls` in bang mode (`shell_command`, exit 0) |
| `msg-bad` | user | unreadable `parts`: a warning |
| `msg-s1` | assistant | `is_summary_message = 1`: a compaction |
| `msg-a3` | assistant | `finish` with reason `error`: an error entry |

Session `msg-a1$$call-5` (`Look around`) is the subagent `call-5` spawned: `parent_session_id` is the main session,
and its id names the spawning message and call, as Crush builds it.
