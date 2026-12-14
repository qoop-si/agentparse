//! Pi parser tests through the public API, on the synthetic fixture in `tests/fixtures/pi`
//! (see its README for what each entry is).

use agentparse::{
    Agent, EntryKind, FileOp, Origin, Part, Role, Roots, Session, Source, Tool, ToolStatus,
};
use std::path::{Path, PathBuf};

const ID: &str = "0199e0a0-0000-7000-8000-000000000101";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pi/sessions/--work-demo--")
        .join(format!("2026-12-13T10-00-00-000Z_{ID}.jsonl"))
}

fn parse() -> Session {
    let s = agentparse::parse_file(&fixture()).unwrap();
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
fn detected_by_path_and_by_header() {
    assert_eq!(agentparse::detect(&fixture()), Some(Agent::Pi));
    // The header alone is enough once the file leaves Pi's layout; it is not a Codex rollout.
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("session.jsonl");
    std::fs::copy(fixture(), &copy).unwrap();
    assert_eq!(agentparse::detect(&copy), Some(Agent::Pi));
    assert_eq!(agentparse::parse_file(&copy).unwrap().agent, Agent::Pi);
}

#[test]
fn header_title_and_active_branch() {
    let s = parse();
    assert_eq!(
        (s.agent, s.id.as_str(), s.format.as_str()),
        (Agent::Pi, ID, "pi-v3")
    );
    assert_eq!(s.cwd.as_deref(), Some("/work/demo"));
    assert_eq!(s.title.as_deref(), Some("Demo checks"), "session_info name");
    assert_eq!(s.models, ["demo-model"]);
    // The abandoned branch (b0000001, b0000002) is not in the timeline, only counted.
    let ids: Vec<&str> = s.entries.iter().filter_map(|e| e.id.as_deref()).collect();
    assert!(!ids.iter().any(|i| i.starts_with('b')), "{ids:?}");
    assert_eq!(s.extra.as_ref().unwrap()["off_branch_entries"], 2);
    let human: Vec<String> = s
        .messages()
        .filter(|m| m.is_human())
        .map(|m| m.text())
        .collect();
    assert_eq!(human, ["Run the demo checks", "thanks"]);
}

#[test]
fn shell_call_carries_exit_code_and_output() {
    let s = parse();
    let c = call(&s, "call_1");
    let Tool::Shell(shell) = &c.tool else {
        panic!("not a shell call");
    };
    assert_eq!(shell.command, "sh test.sh");
    assert_eq!(shell.timeout_ms, Some(30_000));
    assert_eq!(shell.cwd.as_deref(), Some("/work/demo"));
    assert_eq!(c.status, ToolStatus::Error);
    let result = c.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(result.exit_code, Some(3));
    assert_eq!(result.stdout.as_deref(), Some("out-line\nerr-line"));
    assert_eq!(result.duration_ms, Some(40));
}

#[test]
fn read_and_edit_calls_are_typed_with_the_file_change() {
    let s = parse();
    let read = call(&s, "call_2");
    assert!(matches!(&read.tool, Tool::Read { path, .. } if path == "a.txt"));
    assert_eq!(read.status, ToolStatus::Ok);
    assert_eq!(read.output.as_ref().unwrap().text, "one\ntwo\nthree");
    let edit = call(&s, "call_3");
    let Tool::Edit { edits, .. } = &edit.tool else {
        panic!("not an edit");
    };
    assert_eq!(
        (edits[0].old.as_str(), edits[0].new.as_str()),
        ("two", "two edited")
    );
    let file = &edit.output.as_ref().unwrap().files[0];
    assert_eq!(
        (file.op, file.additions, file.deletions),
        (FileOp::Update, Some(1), Some(1))
    );
}

#[test]
fn user_shell_command_compaction_and_reasoning() {
    let s = parse();
    let command = s
        .messages()
        .find(|m| m.origin == Origin::Command)
        .expect("bash execution message");
    assert_eq!(command.kind.as_deref(), Some("bash_execution"));
    let Part::ToolCall(ls) = &command.parts[0] else {
        panic!("no call in the command message");
    };
    assert_eq!(
        ls.output
            .as_ref()
            .unwrap()
            .shell
            .as_ref()
            .unwrap()
            .exit_code,
        Some(0)
    );
    assert!(s.entries.iter().any(|e| matches!(&e.kind,
        EntryKind::Compaction(c) if c.tokens_before == Some(5000))));
    let first = s.messages().find(|m| m.role == Role::Assistant).unwrap();
    assert!(matches!(
        &first.parts[0],
        Part::Reasoning {
            text: Some(_),
            encrypted: true
        }
    ));
}

#[test]
fn skill_block_is_split_from_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let header = r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-12-13T10:00:00.000Z","cwd":"/work/demo"}"#;
    let text = "<skill name=\"review\" location=\"/skills/review/SKILL.md\">\nRead the diff.\n</skill>\n\nreview a.txt";
    let user = serde_json::json!({"type": "message", "id": "u1", "parentId": null,
        "timestamp": "2026-12-13T10:00:01.000Z",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]}});
    std::fs::write(&path, format!("{header}\n{user}\n")).unwrap();
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(s.title.as_deref(), Some("review a.txt"));
    let m = s.messages().next().unwrap();
    assert!(
        matches!(&m.parts[0], Part::Other { kind, data } if kind == "skill" && data["name"] == "review")
    );
}

#[test]
fn usage_sums_messages_and_usage_entries() {
    let u = parse().usage;
    assert_eq!(
        (u.input, u.output, u.reasoning, u.cache_read, u.cache_write),
        (350, 35, 5, 1150, 10)
    );
    assert!((u.cost_usd.unwrap() - 0.004).abs() < 1e-9);
}

#[test]
fn torn_last_line_is_a_warning() {
    let s = parse();
    assert_eq!(s.warnings.len(), 1);
    assert_eq!(s.warnings[0].line, Some(18));
}

#[test]
fn discovered_under_the_sessions_dir() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/sessions");
    let (refs, warnings) = agentparse::discover(&Roots {
        pi: Some(root),
        ..Default::default()
    });
    assert!(warnings.is_empty());
    assert_eq!(refs.len(), 1);
    assert_eq!((refs[0].agent, refs[0].id.as_str()), (Agent::Pi, ID));
    assert!(matches!(&refs[0].source, Source::File { path } if path == &fixture()));
    assert_eq!(agentparse::parse(&refs[0]).unwrap(), parse());
}

/// A temporary Pi file from a header and entries given as JSON values.
fn pi_file(dir: &Path, entries: &[serde_json::Value]) -> PathBuf {
    let header = serde_json::json!({"type": "session", "version": 3, "id": "s1",
        "timestamp": "2026-12-13T10:00:00.000Z", "cwd": "/work/demo"});
    let lines: Vec<String> = std::iter::once(&header)
        .chain(entries)
        .map(|v| v.to_string())
        .collect();
    let path = dir.join("s.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn prompt(id: Option<&str>, parent: Option<&str>, text: &str) -> serde_json::Value {
    serde_json::json!({"type": "message", "id": id, "parentId": parent,
        "timestamp": "2026-12-13T10:00:01.000Z",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
}

fn texts(s: &Session) -> Vec<String> {
    s.messages()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            Part::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn one_entry_without_an_id_keeps_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let mut no_id = prompt(None, None, "stray");
    no_id.as_object_mut().unwrap().remove("id");
    let path = pi_file(
        dir.path(),
        &[
            prompt(Some("a"), None, "root"),
            prompt(Some("b"), Some("a"), "abandoned"),
            no_id,
            prompt(Some("c"), Some("a"), "kept"),
        ],
    );
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(texts(&s), ["root", "kept"]);
    assert_eq!(s.extra.as_ref().unwrap()["off_branch_entries"], 2);
}

#[test]
fn a_missing_parent_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = pi_file(
        dir.path(),
        &[
            prompt(Some("a"), None, "lost"),
            prompt(Some("c"), Some("gone"), "kept"),
        ],
    );
    let s = agentparse::parse_file(&path).unwrap();
    assert_eq!(texts(&s), ["kept"]);
    assert_eq!(s.warnings.len(), 1);
    assert_eq!(s.warnings[0].line, Some(3));
    assert!(s.warnings[0].message.contains("gone"));
}

/// Pi 1.10 writes the system prompt as named sections beside an empty `content`.
#[test]
fn system_prompt_sections_become_text() {
    let dir = tempfile::tempdir().unwrap();
    let system = serde_json::json!({"type": "message", "id": "s", "parentId": null,
        "timestamp": "2026-12-13T10:00:01.000Z", "message": {"role": "system", "content": "",
        "sections": {"preamble": "You are a coding assistant.", "cwd": "<cwd>\n/work/demo\n</cwd>"}}});
    let path = pi_file(dir.path(), &[system, prompt(Some("u"), Some("s"), "hi")]);
    let s = agentparse::parse_file(&path).unwrap();
    let m = s.messages().next().unwrap();
    assert_eq!(m.role, Role::System);
    let texts: Vec<&str> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        ["You are a coding assistant.", "<cwd>\n/work/demo\n</cwd>"]
    );
}
