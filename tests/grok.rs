//! Grok Build parser tests through the public API, on the synthetic fixtures in
//! `tests/fixtures/grok` (see its README).

use agentparse::{Agent, EntryKind, FileOp, Origin, Part, Roots, Session, Tool, ToolStatus};
use std::path::{Path, PathBuf};

const MAIN: &str = "019b2c3d-0000-7000-8000-000000000301";
const CHILD: &str = "019b2c3d-0000-7000-8000-000000000302";

fn sessions() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/grok/sessions")
}

fn updates(id: &str) -> PathBuf {
    sessions()
        .join("%2Fwork%2Fdemo")
        .join(id)
        .join("updates.jsonl")
}

fn parse(id: &str) -> Session {
    let s = agentparse::parse_file(&updates(id)).unwrap();
    let json = serde_json::to_string(&s).unwrap();
    let back: Session = serde_json::from_str(&json).unwrap();
    assert_eq!(back, s, "JSON round trip");
    s
}

fn call<'a>(s: &'a Session, id: &str) -> &'a agentparse::ToolCall {
    s.tool_calls()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no call {id}"))
}

#[test]
fn detected_by_path_and_by_record_never_as_claude() {
    assert_eq!(agentparse::detect(&updates(MAIN)), Some(Agent::Grok));
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("stream.jsonl");
    std::fs::copy(updates(MAIN), &copy).unwrap();
    assert_eq!(agentparse::detect(&copy), Some(Agent::Grok));
}

#[test]
fn summary_gives_the_header() {
    let s = parse(MAIN);
    assert_eq!(
        (s.agent, s.id.as_str(), s.format.as_str()),
        (Agent::Grok, MAIN, "grok-acp")
    );
    assert_eq!(s.cwd.as_deref(), Some("/work/demo"));
    assert_eq!(s.title.as_deref(), Some("Demo checks"));
    assert_eq!(s.git.as_ref().unwrap().branch.as_deref(), Some("main"));
    assert_eq!(s.models, ["grok-demo"]);
    assert!(s.parent.is_none());
}

#[test]
fn chunks_merge_into_one_message_per_run() {
    let s = parse(MAIN);
    let first = s.messages().nth(1).unwrap();
    assert!(
        matches!(&first.parts[0], Part::Reasoning { text: Some(t), .. } if t == "Run the script first.")
    );
    assert!(matches!(&first.parts[1], Part::Text { text } if text == "Running them."));
    assert_eq!(first.model.as_deref(), Some("grok-demo"));
    assert_eq!(s.messages().count(), 3);
}

#[test]
fn shell_exit_code_decides_the_status() {
    let s = parse(MAIN);
    let c = call(&s, "call_1");
    let Tool::Shell(shell) = &c.tool else {
        panic!("not a shell call");
    };
    assert_eq!(
        (shell.command.as_str(), shell.cwd.as_deref()),
        ("sh test.sh", Some("/work/demo"))
    );
    // Grok writes `completed` for a non-zero exit; the exit code makes it an error.
    assert_eq!(c.status, ToolStatus::Error);
    let out = c.output.as_ref().unwrap();
    assert_eq!(out.text, "out-line\nerr-line");
    let r = out.shell.as_ref().unwrap();
    assert_eq!(
        (r.exit_code, r.stdout.as_deref()),
        (Some(3), Some("out-line\nerr-line"))
    );
    let raw = &out.data.as_ref().unwrap()["rawOutput"];
    assert!(raw.get("output").is_none(), "the byte array is dropped");
}

#[test]
fn read_edit_failure_and_subagent() {
    let s = parse(MAIN);
    assert!(matches!(&call(&s, "call_2").tool, Tool::Read { path, .. } if path == "a.txt"));
    let edit = call(&s, "call_3");
    assert_eq!(edit.status, ToolStatus::Ok);
    let file = &edit.output.as_ref().unwrap().files[0];
    assert_eq!(
        (file.path.as_str(), file.op),
        ("/work/demo/a.txt", FileOp::Update)
    );
    let failed = call(&s, "call_4");
    assert_eq!(failed.status, ToolStatus::Error);
    assert!(
        failed.output.as_ref().unwrap().files.is_empty(),
        "the proposed diff did not land"
    );
    let task = call(&s, "call_5");
    assert!(matches!(&task.tool, Tool::Task { agent_type: Some(t), .. } if t == "explore"));
    assert_eq!(task.child_session.as_deref(), Some(CHILD));
}

#[test]
fn turn_usage_lands_on_the_last_assistant_message() {
    let s = parse(MAIN);
    let u = s.usage;
    assert_eq!(
        (u.input, u.output, u.reasoning, u.cache_read, u.cache_write),
        (400, 60, 10, 1000, 100)
    );
    assert!((u.cost_usd.unwrap() - 0.0025).abs() < 1e-12);
    let turn = s.entries.iter().find_map(|e| match &e.kind {
        EntryKind::Turn(t) => Some(t),
        _ => None,
    });
    assert_eq!(turn.unwrap().duration_ms, Some(13_000));
}

#[test]
fn torn_last_line_is_a_warning() {
    let s = parse(MAIN);
    assert_eq!(s.warnings.len(), 1);
    assert_eq!(s.warnings[0].line, Some(20));
}

#[test]
fn child_session_links_its_parent() {
    let s = parse(CHILD);
    let parent = s.parent.as_ref().unwrap();
    assert_eq!(
        (parent.session_id.as_str(), parent.agent_type.as_deref()),
        (MAIN, Some("subagent"))
    );
    assert_eq!(s.messages().next().unwrap().origin, Origin::Agent);
}

#[test]
fn discovery_finds_both_with_the_parent() {
    let (refs, warnings) = agentparse::discover(&Roots {
        grok: Some(sessions().parent().unwrap().to_path_buf()),
        ..Default::default()
    });
    assert!(warnings.is_empty());
    let got: Vec<(&str, Option<&str>)> = refs
        .iter()
        .map(|r| (r.id.as_str(), r.parent_id.as_deref()))
        .collect();
    assert_eq!(got, [(MAIN, None), (CHILD, Some(MAIN))]);
    assert_eq!(agentparse::parse(&refs[0]).unwrap(), parse(MAIN));
}

/// A temporary session folder with `summary.json` and `updates.jsonl` lines built from updates.
fn session_with(dir: &Path, summary: serde_json::Value, updates: &[serde_json::Value]) -> PathBuf {
    let session = dir.join("sessions/%2Fwork%2Fdemo/s1");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("summary.json"), summary.to_string()).unwrap();
    let lines: Vec<String> = updates
        .iter()
        .map(|u| {
            serde_json::json!({"timestamp": 1797156001, "method": "session/update",
            "params": {"sessionId": "s1", "update": u}})
            .to_string()
        })
        .collect();
    let path = session.join("updates.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn user(text: &str, index: u64, hidden: bool) -> serde_json::Value {
    serde_json::json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text},
        "_meta": {"promptIndex": index, "hideFromScrollback": hidden}})
}

#[test]
fn a_fork_keeps_its_human_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let summary = serde_json::json!({"info": {"id": "s1", "cwd": "/work/demo"},
        "parent_session_id": MAIN, "session_kind": "fork"});
    let path = session_with(dir.path(), summary, &[user("Try another way", 0, false)]);
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(s.parent.as_ref().unwrap().session_id, MAIN);
    assert_eq!(s.messages().next().unwrap().origin, Origin::Human);
}

#[test]
fn user_chunks_of_different_prompts_stay_apart() {
    let dir = tempfile::tempdir().unwrap();
    let summary = serde_json::json!({"info": {"id": "s1", "cwd": "/work/demo"}});
    let path = session_with(
        dir.path(),
        summary,
        &[
            user("context ", 0, true),
            user("note", 0, true),
            user("first", 0, false),
            user("queued", 1, false),
        ],
    );
    let s = agentparse::parse_file(&path).unwrap();
    let got: Vec<(Origin, String)> = s
        .messages()
        .map(|m| match &m.parts[..] {
            [Part::Text { text }] => (m.origin, text.clone()),
            other => panic!("unexpected parts {other:?}"),
        })
        .collect();
    assert_eq!(
        got,
        [
            (Origin::Context, "context note".to_string()),
            (Origin::Human, "first".to_string()),
            (Origin::Human, "queued".to_string()),
        ]
    );
}

// Grok Build 2.x: the `agent-host` session store, built from `fixtures/grok/agent-host/`.

const STORE_ID: &str = "0b5e0000-0000-4000-8000-000000000601";

/// A `GROK_HOME` with one 2.x session: `agent-host/sessions/<id>/{session.sqlite,meta.json,usage.json}`.
fn grok_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/grok/agent-host");
    let dir = home.path().join("agent-host/sessions").join(STORE_ID);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["meta.json", "usage.json"] {
        std::fs::copy(fixture.join(name), dir.join(name)).unwrap();
    }
    let sql = std::fs::read_to_string(fixture.join("session.sql")).unwrap();
    rusqlite::Connection::open(dir.join("session.sqlite"))
        .unwrap()
        .execute_batch(&sql)
        .unwrap();
    home
}

fn store(home: &Path) -> PathBuf {
    home.join("agent-host/sessions")
        .join(STORE_ID)
        .join("session.sqlite")
}

fn parse_store(home: &Path) -> Session {
    let s = agentparse::parse_file(&store(home)).unwrap();
    let json = serde_json::to_string(&s).unwrap();
    let back: Session = serde_json::from_str(&json).unwrap();
    assert_eq!(back, s, "JSON round trip");
    s
}

#[test]
fn store_header_and_messages_follow_the_root_blob() {
    let home = grok_home();
    assert_eq!(agentparse::detect(&store(home.path())), Some(Agent::Grok));
    let s = parse_store(home.path());
    assert_eq!(
        (s.id.as_str(), s.format.as_str()),
        (STORE_ID, "grok-agent-host")
    );
    assert_eq!(
        (s.title.as_deref(), s.cwd.as_deref()),
        (Some("Demo checks"), Some("/work/demo"))
    );
    assert_eq!(
        (s.started_at, s.updated_at),
        (Some(1_797_156_000_000), Some(1_797_156_070_000))
    );
    // Each message's own model (with its effort) first, the turn's model for the rest.
    assert_eq!(s.models, ["grok-demo-medium", "grok-demo"]);
    let got: Vec<(Origin, String)> = s
        .messages()
        .filter(|m| m.role != agentparse::Role::Assistant)
        .map(|m| match &m.parts[0] {
            Part::Text { text } => (m.origin, text.clone()),
            other => panic!("unexpected part {other:?}"),
        })
        .collect();
    // The system prompt is left out; the older draft is not in the latest root.
    assert_eq!(
        got,
        [
            (
                Origin::Context,
                "<user_info>\nWorkspace Path: /work/demo\n</user_info>".to_string()
            ),
            (
                Origin::Context,
                "<timestamp>Sunday, Dec 13, 2026, 10:00 AM (UTC+0)</timestamp>".to_string()
            ),
            (Origin::Human, "Run the demo checks".to_string()),
            (
                Origin::Context,
                "<timestamp>Sunday, Dec 13, 2026, 10:01 AM (UTC+0)</timestamp>".to_string()
            ),
            (Origin::Human, "Thanks.".to_string()),
        ]
    );
    assert_eq!(s.title.as_deref(), Some("Demo checks"));
    assert!(s.warnings.is_empty());
}

#[test]
fn store_tool_results_are_paired_and_typed() {
    let home = grok_home();
    let s = parse_store(home.path());
    let shell = call(&s, "call-1\nfc_1");
    assert!(
        matches!(&shell.tool, Tool::Shell(sh) if sh.command == "sh test.sh" && sh.cwd.as_deref() == Some("/work/demo"))
    );
    let r = shell.output.as_ref().unwrap().shell.as_ref().unwrap();
    let recorded = (
        r.exit_code,
        r.stdout.as_deref(),
        r.stderr.as_deref(),
        r.duration_ms,
    );
    assert_eq!(
        recorded,
        (Some(3), Some("out-line\n"), Some("err-line\n"), Some(40))
    );
    assert_eq!(
        shell.status,
        ToolStatus::Error,
        "a non-zero exit is an error"
    );
    let read = call(&s, "call-2\nfc_2");
    assert!(matches!(&read.tool, Tool::Read { path, .. } if path == "/work/demo/a.txt"));
    assert_eq!(read.status, ToolStatus::Ok);
    let edit = call(&s, "call-3\nfc_3");
    assert!(matches!(&edit.tool, Tool::Edit { path, .. } if path == "/work/demo/b.txt"));
    assert_eq!(edit.status, ToolStatus::Error);
    assert!(
        matches!(&call(&s, "call-4\nfc_4").tool, Tool::Glob { pattern, .. } if pattern == "*.txt")
    );
}

#[test]
fn store_usage_is_per_turn_without_cache_in_input() {
    let home = grok_home();
    let s = parse_store(home.path());
    let u = s.usage;
    let got = (u.input, u.output, u.reasoning, u.cache_read, u.cache_write);
    assert_eq!(got, (400 + 300, 65, 10, 1000, 100));
    let last = s.messages().last().unwrap();
    assert_eq!(last.usage.as_ref().map(|u| u.input), Some(300));
}

#[test]
fn hook_transcript_path_reads_the_store() {
    let home = grok_home();
    let transcripts = home
        .path()
        .join("agent-host/projects/work-demo/agent-transcripts")
        .join(STORE_ID);
    std::fs::create_dir_all(&transcripts).unwrap();
    let transcript = transcripts.join(format!("{STORE_ID}.jsonl"));
    std::fs::write(
        &transcript,
        "{\"role\":\"user\",\"message\":{\"content\":[]}}\n",
    )
    .unwrap();
    assert_eq!(agentparse::detect(&transcript), Some(Agent::Grok));
    let s = agentparse::parse_file(&transcript).unwrap();
    assert_eq!(s, parse_store(home.path()));
}

#[test]
fn discovery_finds_the_store() {
    let home = grok_home();
    let (refs, warnings) = agentparse::discover(&Roots {
        grok: Some(home.path().to_path_buf()),
        ..Default::default()
    });
    assert!(warnings.is_empty());
    assert_eq!(refs.len(), 1);
    assert_eq!(
        (refs[0].agent, refs[0].id.as_str()),
        (Agent::Grok, STORE_ID)
    );
    assert_eq!(
        agentparse::parse(&refs[0]).unwrap(),
        parse_store(home.path())
    );
}

/// A store of `messages` (in root order) in `<dir>/agent-host/sessions/s9/`, with no meta.json
/// or usage.json. Each message is a raw SQLite value: text, a blob, or anything else.
fn store_of(dir: &Path, messages: Vec<rusqlite::types::Value>, with_root: bool) -> PathBuf {
    let session = dir.join("agent-host/sessions/s9");
    std::fs::create_dir_all(&session).unwrap();
    let path = session.join("session.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
         CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
    )
    .unwrap();
    let root_hex = "ff".repeat(32);
    // Stored as bytes here; the fixture store has it as text.
    let manifest = serde_json::json!({"latestRootBlobIdHex": root_hex}).to_string();
    db.execute(
        "INSERT INTO ItemTable VALUES ('agentHost:sessionManifest', ?1)",
        [manifest.into_bytes()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO ItemTable VALUES ('agentHost:turnModel', '{\"modelId\":\"grok-demo\"}')",
        [],
    )
    .unwrap();
    let mut root = Vec::new();
    for (i, value) in messages.into_iter().enumerate() {
        let id = [i as u8 + 1; 32];
        root.extend([0x0a, 0x20]);
        root.extend(id);
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            rusqlite::params![format!("agentKv:blob:{hex}"), value],
        )
        .unwrap();
    }
    if with_root {
        db.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            rusqlite::params![format!("agentKv:blob:{root_hex}"), root],
        )
        .unwrap();
    }
    path
}

fn blob(v: serde_json::Value) -> rusqlite::types::Value {
    rusqlite::types::Value::Blob(v.to_string().into_bytes())
}

fn texts_of(m: &agentparse::Message) -> Vec<String> {
    m.parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn store_keeps_text_around_the_prompt_and_plain_string_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_of(
        dir.path(),
        vec![
            blob(
                serde_json::json!({"role": "user", "content": "<timestamp>Sunday</timestamp>\n<user_query>\nHi\n</user_query>\n<attached>a.txt</attached>"}),
            ),
            blob(serde_json::json!({"role": "assistant", "content": "Hello."})),
        ],
        true,
    );
    let s = agentparse::parse_file(&path).unwrap();
    let got: Vec<(Origin, Vec<String>)> = s.messages().map(|m| (m.origin, texts_of(m))).collect();
    assert_eq!(
        got,
        [
            (
                Origin::Context,
                vec!["<timestamp>Sunday</timestamp>\n<attached>a.txt</attached>".to_string()]
            ),
            (Origin::Human, vec!["Hi".to_string()]),
            (Origin::Model, vec!["Hello.".to_string()]),
        ]
    );
    assert!(s.warnings.is_empty());
}

#[test]
fn store_keeps_each_messages_own_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_of(
        dir.path(),
        vec![
            blob(
                serde_json::json!({"role": "assistant", "content": [{"type": "reasoning", "text": "",
                "providerOptions": {"cursor": {"modelName": "grok-demo-high"}}}, {"type": "text", "text": "a"}]}),
            ),
            blob(
                serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": "b"}]}),
            ),
        ],
        true,
    );
    let s = agentparse::parse_file(&path).unwrap();
    let models: Vec<Option<&str>> = s.messages().map(|m| m.model.as_deref()).collect();
    assert_eq!(models, [Some("grok-demo-high"), Some("grok-demo")]);
}

#[test]
fn batched_results_each_get_their_own_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = |digest: serde_json::Value| serde_json::json!({"cursor": {"highLevelToolCallResult": {"outputDigest": digest, "isError": false}}});
    let path = store_of(
        dir.path(),
        vec![
            blob(serde_json::json!({"role": "assistant", "content": [
                {"type": "tool-call", "toolCallId": "r", "toolName": "Read", "args": {"path": "/w/a"}},
                {"type": "tool-call", "toolCallId": "sh", "toolName": "Shell", "args": {"command": "true"}}]})),
            blob(serde_json::json!({"role": "tool", "content": [
                {"type": "tool-result", "toolCallId": "r", "result": "no such file",
                 "providerOptions": outcome(serde_json::json!({"failure": {"errorMessage": "no such file"}}))},
                {"type": "tool-result", "toolCallId": "sh", "result": "ok",
                 "providerOptions": outcome(serde_json::json!({"success": {"exitCode": 0, "stdout": "ok\n"}}))}]})),
        ],
        true,
    );
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(
        call(&s, "r").status,
        ToolStatus::Error,
        "a read failure is an error"
    );
    let shell = call(&s, "sh");
    assert_eq!(shell.status, ToolStatus::Ok);
    let r = shell.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(
        (r.exit_code, r.stdout.as_deref()),
        (Some(0), Some("ok\n")),
        "the second part keeps its digest"
    );
}

#[test]
fn text_rows_are_read_and_other_values_are_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let as_text = serde_json::json!({"role": "assistant", "content": "stored as text"}).to_string();
    let path = store_of(
        dir.path(),
        vec![
            rusqlite::types::Value::Text(as_text),
            rusqlite::types::Value::Integer(7),
            blob(serde_json::json!({"role": "tool", "content": "not parts"})),
        ],
        true,
    );
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(texts_of(s.messages().next().unwrap()), ["stored as text"]);
    let warnings: Vec<&str> = s.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("not text or bytes"));
    assert!(warnings[1].contains("tool message content is a string"));
}

#[test]
fn store_without_its_root_blob_is_not_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_of(
        dir.path(),
        vec![blob(serde_json::json!({"role": "user", "content": "x"}))],
        false,
    );
    let err = agentparse::parse_file(&path).unwrap_err();
    assert!(matches!(err, agentparse::Error::NotASession(m) if m.contains("root blob is missing")));
}

#[test]
fn bad_json_blob_is_a_warning_and_meta_json_is_optional() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_of(
        dir.path(),
        vec![
            rusqlite::types::Value::Blob(b"{not json".to_vec()),
            blob(serde_json::json!({"role": "assistant", "content": "still read"})),
        ],
        true,
    );
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(s.id, "s9", "no meta.json: the folder names the session");
    assert_eq!(
        (s.title.as_deref(), s.cwd.as_deref(), s.started_at),
        (None, None, None)
    );
    assert_eq!(s.warnings.len(), 1);
    assert!(s.warnings[0].message.contains("not a JSON object"));
    assert_eq!(texts_of(s.messages().next().unwrap()), ["still read"]);
}

#[test]
fn a_blob_over_the_byte_cap_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    // 22.5 million characters, 67.5 MB as UTF-8: over the 64 MiB cap in bytes, under it in characters.
    let big = rusqlite::types::Value::Text("\u{20ac}".repeat(22_500_000));
    let path = store_of(dir.path(), vec![big], true);
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(s.warnings.len(), 1);
    assert!(
        s.warnings[0].message.contains("byte limit"),
        "{}",
        s.warnings[0].message
    );
}
