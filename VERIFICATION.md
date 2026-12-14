# Verification

How the parser was checked against real transcripts before the first release.

Summary:
1. 230 tests green; `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings` clean.
2. A local corpus of 19,395 real sessions across four products: 0 failures, 0 panics, 53 s, peak RSS 310 MB.
3. Codex oracles from Codex's own databases: usage 135/135, titles 135/135, turn counts 133/133 finished sessions.
4. Fresh real sessions: `sh test.sh` gives exit 3, status error, and both `out-line` and `err-line` in Claude, Codex, OpenCode.
5. Regression harness: 535 frozen inputs parse to byte-identical JSON before and after a cleanup pass.

All numbers measured on 2026-10-13 on one developer machine with the release build.

## 1. Build checks

| Check | Result |
|---|---|
| `cargo test` | 230 passed, 0 failed (lib 24, claude 29, codex 33, gemini 82, opencode 61, doc 1) |
| `cargo clippy --all-targets -- -D warnings` | clean |
| `cargo fmt --check` | clean (default rustfmt config) |

## 2. Corpus run (`agentparse stats --json`, `/usr/bin/time -l`)

| Product | Sessions | Failures | Warnings | Orphan results | Entries | p50 ms | p99 ms | MB/s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Claude Code | 19,188 | 0 | 42 | 13 | 1,309,384 | 1.62 | 21.84 | 256 |
| Codex | 135 | 0 | 0 | 0 | 4,215 | 2.03 | 4.51 | 213 |
| OpenCode | 70 | 0 | 0 | 0 | 340 | 0.42 | 0.61 | n/a (SQLite) |
| Gemini CLI | 2 | 0 | 0 | 0 | 2 | 0.37 | 0.37 | n/a |

Wall time 53.2 s (28.9 s user CPU), peak RSS 310 MB. Claude tool calls: ok 541,086, error 17,459, rejected 1,435,
interrupted 751, pending 38. Claude shell exit codes: 0 260,577, unknown 75,170 (backgrounded, interrupted, soft
failures), 1 8,524, 2 630, 143 402. Orphan results (13) are results whose call lives in another file (resumed copies).
The Claude fixtures cite an earlier format survey of 17,826 transcript files (1,341 main sessions, 7,046 subagents,
9,439 workflow subagents); that was a separate scan made before this run, so its count differs from the 19,188 here.

## 3. Oracles

| Oracle | Source | Result |
|---|---|---|
| Codex usage | last `thread_token_usage` per rollout vs `Session.usage` (input + cache = input_tokens, output) | 135/135 |
| Codex titles | `state_5.sqlite threads.title` | 135/135 (first 50 chars) |
| Codex turns | `thread_history_1.sqlite thread_turns` | 133/133 finished; 2 sessions were being written during the run |
| Codex item ids | every `thread_items.item_id` found in the parsed session | 2130/2130 |
| OpenCode usage | `session_v2.tokens_*` | 60/64 at the time; the 4 others are root v2 sessions with an extra model call that has no stored row |
| Claude counts | independent jq/Python scan of 400 random files: assistant messages, usage per message id, tool_use count, human prompts | all equal |

## 4. Real sessions made for this check

A scratch git project with a 3 line `a.txt` and a `test.sh` that prints `out-line` to stdout, `err-line` to stderr
and exits 3. Each CLI ran the prompt "Run `ls -la`, then run `sh test.sh` and tell me its exit code, then read a.txt
and change its second line to 'two edited'." A stricter variant asked for exactly `sh test.sh` as the whole command,
because models like to append `; echo $?`, which hides the real exit code.

| Product | Command | Status | Exit | Output |
|---|---|---|---|---|
| Claude Code | `sh test.sh` | error | 3 | `out-line` and `err-line` in the single text stream |
| Codex | `sh test.sh` (argv `/bin/zsh -lc`) | error | 3 | both markers in `stdout`, `stderr` None; `apply_patch` -> `a.txt` update +1 -1 |
| OpenCode | `sh test.sh` | error | 3 | both markers in `stdout`; a background `sleep 2; echo bg-done` job completed with exit 0 after 3.0 s |
| Gemini CLI | not run | | | the CLI had no login on that machine; the 2 local sessions and 3 upstream-faithful fixtures are covered |

The Codex session, sanitized, is `tests/fixtures/codex/exit3.jsonl`.

## 5. Regression harness

300 real Claude files, all Codex rollouts, every OpenCode session in the live database, the Gemini sessions and every
fixture, parsed with `show --json` before and after a cleanup pass and the final fixes: 535 outputs, 0 differ. (It
caught one regression, a JSON-storage id leak, which was reverted and now has its own test.)

## 6. Docs

The `docs/` site was rendered in a headless browser (`introduction` and `shell` pages checked by screenshot); every
Rust snippet in the README and docs compiles against the crate; every example output comes from the fixtures.

## 7. Antigravity CLI, Pi, Grok Build, Crush, Kiro CLI (added 2026-12-13)

One real session per CLI, made on 2026-12-13 with the section 4 project and prompt (`sh test.sh`, then "Thanks."),
parsed read-only where each CLI keeps it (`agentparse stats --agent <name>` over the default roots, and `show` on
the `transcriptPath` each CLI's hooks reported). Captures: `plans/2026-12-13-five-agents-evidence/captures/`.

| Product (version) | Store read | Sessions | Failures | Warnings | Entries | Tool calls | Shell exit recorded |
|---|---|---:|---:|---:|---:|---|---|
| Antigravity CLI (`agy` 1.5.30) | `brain/<id>/.system_generated/logs/transcript_full.jsonl` (the hooks' `transcriptPath`) | 1 | 0 | 0 | 5 | shell 1, error | 3 |
| Pi (1.10.0) | `~/.pi/agent/sessions/--<cwd>--/<ts>_<id>.jsonl` | 1 | 0 | 0 | 8 | shell 1, error | 3 |
| Grok Build (2.0.21) | `~/.grok/agent-host/sessions/<id>/session.sqlite`; the hooks' `agent-transcripts/<id>/<id>.jsonl` is read through it | 1 | 0 | 0 | 8 | glob 1, shell 1, both ok | 0 (the model ran `sh test.sh; echo "EXIT_CODE:$?"`, so the shell itself exited 0; `EXIT_CODE:3` is in its stdout) |
| Crush (v1.0.0) | `<project>/.crush/crush.db` through `projects.json` | 1 | 0 | 0 | 5 | shell 1, error | 3 |
| Kiro CLI (3.10.2) | `~/.kiro/sessions/<bucket>/sess_<id>/messages.jsonl` | 1 | 0 | 0 | 26 | shell 1 (approved at a prompt), error | 3 |

Every session holds both `out-line` and `err-line`. Findings from the real files, now in the parsers:
- Grok 2.x writes no `updates.jsonl`: its store is a content-addressed SQLite blob table whose latest root lists the
  messages; tool results carry the shell outcome. The 1.x `updates.jsonl` reader stays for older installs. Of the 8
  entries, 3 are context: the `<user_info>` note and the `<timestamp>` wrapped around each of the two prompts.
- The store is opened without creating anything beside it: through the existing `-wal`/`-shm` of a live agent,
  as `immutable` when there is no `-wal`, and from a temporary copy when a `-wal` has no `-shm`.
- Kiro prompts carry no turn id; the `turn_start` naming their `userMessageTag` gives it (all 3 prompts here).
- Kiro writes many bookkeeping rows (turn starts, pauses, running credit splits, context gauges); they are dropped,
  credits and turn time go on the `Turn` entry, hook runs become `Hook` entries, context notes become context messages,
  and `...` reasoning with a signature is redacted reasoning. Of the 26 entries, 2 stay `Other` (the approval prompt
  and its answer).
- Pi 1.10 writes the system prompt as named `sections` with an empty `content`; each section is now a text part.
- Antigravity also keeps `logs/chunks/transcript_full/00000000.jsonl`, identical to `transcript_full.jsonl` here;
  discovery reads only the latter.

Still unverified on a real session: subagents and compaction for all five, Pi branches, Kiro `sub-executions`,
Grok 2.x subagent sessions, Antigravity `CHECKPOINT` steps.
