# Antigravity CLI parser fixture

One synthetic conversation in the layout `agy` uses under `~/.gemini/antigravity-cli/`: the transcript pair in
`brain/<id>/.system_generated/logs/` and the workspace map in `cache/last_conversations.json`. Every value is fake:
paths under `/work/demo`, placeholder prompts, made-up token counts. The step shapes follow the step records named in
the `agy` 1.5.30 binary (enum and file names) and public write-ups of the format; no real conversation was copied,
and a real `agy` session is still to be captured (see `VERIFICATION.md`).

`transcript_full.jsonl`:

| line | step | what it checks |
|---:|---|---|
| 1 | 0 `USER_INPUT` | `<USER_REQUEST>` is the prompt; `<ADDITIONAL_METADATA>` stays as context |
| 2 | 1 `PLANNER_RESPONSE` | thinking, one `run_command` call, tokens 1200 / 0 / 85 |
| 3 | 2 `GENERIC` | its result: `Command exited with code 3.`, CRLF output, 1 s between the header times |
| 4 | 3 `PLANNER_RESPONSE` | two calls: `view_file` (lines 1 to 3) and `replace_file_content` |
| 5, 6 | 4, 5 `GENERIC` | their results, in call order |
| 7 | 6 `PLANNER_RESPONSE` | a `view_file` of a missing file |
| 8 | 7 `GENERIC` `ERROR` | the failed result |
| 9 | 8 `PLANNER_RESPONSE` | final text |
| 10 | 9 `FINISH` | the turn ends |
| 11 | torn line | a warning, not a failure |

`transcript.jsonl` is the compact twin of the first three steps: call arguments written as JSON text, as `agy` writes
them there. Usage of the full file: input 6200, output 175, cache read 4400.
