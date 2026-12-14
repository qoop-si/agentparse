//! Antigravity CLI parser tests through the public API, on the synthetic fixture in
//! `tests/fixtures/antigravity` (see its README).

use agentparse::{Agent, EntryKind, Origin, Part, Role, Roots, Session, Source, Tool, ToolStatus};
use std::path::{Path, PathBuf};

const ID: &str = "7a1c0d2e-0000-4000-8000-000000000201";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity")
}

fn logs() -> PathBuf {
    root().join("brain").join(ID).join(".system_generated/logs")
}

fn parse(file: &str) -> Session {
    let s = agentparse::parse_file(&logs().join(file)).unwrap();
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
fn detected_by_path_and_by_record() {
    let full = logs().join("transcript_full.jsonl");
    assert_eq!(agentparse::detect(&full), Some(Agent::Antigravity));
    assert_eq!(
        agentparse::detect(&logs().join("transcript.jsonl")),
        Some(Agent::Antigravity)
    );
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("conversation.jsonl");
    std::fs::copy(&full, &copy).unwrap();
    assert_eq!(agentparse::detect(&copy), Some(Agent::Antigravity));
    assert_eq!(agentparse::parse_file(&copy).unwrap().id, "conversation");
}

#[test]
fn header_prompt_and_workspace() {
    let s = parse("transcript_full.jsonl");
    assert_eq!(
        (s.agent, s.id.as_str(), s.format.as_str()),
        (Agent::Antigravity, ID, "antigravity-full")
    );
    assert_eq!(
        s.cwd.as_deref(),
        Some("/work/demo"),
        "from last_conversations.json"
    );
    assert_eq!(s.title.as_deref(), Some("Run the demo checks"));
    let prompt = s.messages().next().unwrap();
    assert_eq!((prompt.role, prompt.origin), (Role::User, Origin::Human));
    assert_eq!(
        prompt.text(),
        "Run the demo checks",
        "the USER_REQUEST block only"
    );
    assert!(matches!(&prompt.parts[1], Part::Other { kind, .. } if kind == "context"));
}

#[test]
fn shell_result_pairs_by_position_with_exit_code() {
    let s = parse("transcript_full.jsonl");
    let c = call(&s, "step-1-0");
    let Tool::Shell(shell) = &c.tool else {
        panic!("not a shell call");
    };
    assert_eq!(
        (shell.command.as_str(), shell.cwd.as_deref()),
        ("sh test.sh", Some("/work/demo"))
    );
    assert_eq!(c.status, ToolStatus::Error);
    let r = c.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.stdout.as_deref(), Some("out-line\nerr-line"));
    assert_eq!(r.duration_ms, Some(1000));
}

#[test]
fn two_calls_take_the_next_two_steps_and_errors_stay_errors() {
    let s = parse("transcript_full.jsonl");
    let read = call(&s, "step-3-0");
    assert!(matches!(
        &read.tool,
        Tool::Read {
            offset: Some(1),
            limit: Some(3),
            ..
        }
    ));
    assert!(read.output.as_ref().unwrap().text.contains("3: three"));
    let edit = call(&s, "step-3-1");
    assert!(matches!(&edit.tool, Tool::Edit { edits, .. } if edits[0].new == "two edited"));
    assert_eq!(edit.status, ToolStatus::Ok);
    let missing = call(&s, "step-6-0");
    assert_eq!(missing.status, ToolStatus::Error);
    assert_eq!(missing.status_detail.as_deref(), Some("ERROR"));
    assert!(
        s.entries
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Turn(_)))
    );
}

#[test]
fn usage_sums_planner_steps() {
    let u = parse("transcript_full.jsonl").usage;
    assert_eq!((u.input, u.output, u.cache_read), (6200, 175, 4400));
}

#[test]
fn torn_last_line_is_a_warning() {
    let s = parse("transcript_full.jsonl");
    assert_eq!(s.warnings.len(), 1);
    assert_eq!(s.warnings[0].line, Some(11));
}

#[test]
fn compact_transcript_decodes_json_text_arguments() {
    let s = parse("transcript.jsonl");
    assert_eq!(s.format, "antigravity");
    let c = call(&s, "step-1-0");
    assert!(matches!(&c.tool, Tool::Shell(sh) if sh.command == "sh test.sh"));
    assert_eq!(c.input["WaitMsBeforeAsync"], 5000);
}

#[test]
fn discovery_prefers_the_full_transcript() {
    let (refs, warnings) = agentparse::discover(&Roots {
        antigravity: Some(root()),
        ..Default::default()
    });
    assert!(warnings.is_empty());
    assert_eq!(refs.len(), 1);
    assert_eq!(
        (refs[0].agent, refs[0].id.as_str()),
        (Agent::Antigravity, ID)
    );
    let full = logs().join("transcript_full.jsonl");
    assert!(matches!(&refs[0].source, Source::File { path } if path == &full));
    assert_eq!(
        agentparse::parse(&refs[0]).unwrap(),
        parse("transcript_full.jsonl")
    );
}

/// The tab-indented result text of earlier builds, with a dedicated `RUN_COMMAND` step type.
#[test]
fn older_shell_result_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript_full.jsonl");
    let call = serde_json::json!({"step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE",
        "status": "DONE", "created_at": "2026-12-13T10:00:00Z",
        "tool_calls": [{"name": "run_command", "args": {"CommandLine": "cat x", "Cwd": "/work/demo"}}]});
    let text = "Created At: 2026-12-13T10:00:01Z\nCompleted At: 2026-12-13T10:00:02Z\n\n\t\t\t\tThe command failed with exit code: 1\n\t\t\t\tOutput:\n\t\t\t\tcat: x: No such file\n";
    let result = serde_json::json!({"step_index": 1, "source": "MODEL", "type": "RUN_COMMAND",
        "status": "DONE", "created_at": "2026-12-13T10:00:02Z", "content": text});
    std::fs::write(&path, format!("{call}\n{result}\n")).unwrap();
    let s = agentparse::parse_file(&path).unwrap();
    let c = &s.tool_calls()[0];
    assert_eq!(c.status, ToolStatus::Error);
    let r = c.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(
        (r.exit_code, r.stdout.as_deref()),
        (Some(1), Some("cat: x: No such file"))
    );
}

#[test]
fn workspace_from_prompt_history() {
    let app = tempfile::tempdir().unwrap();
    let logs = app.path().join("brain/c1/.system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let full = logs.join("transcript_full.jsonl");
    std::fs::copy(
        root()
            .join("brain")
            .join(ID)
            .join(".system_generated/logs/transcript_full.jsonl"),
        &full,
    )
    .unwrap();
    let history =
        r#"{"display":"hi","timestamp":1,"workspace":"/work/other","conversationId":"c1"}"#;
    std::fs::write(app.path().join("history.jsonl"), history).unwrap();
    let s = agentparse::parse_file(&full).unwrap();
    assert_eq!(
        (s.id.as_str(), s.cwd.as_deref()),
        ("c1", Some("/work/other"))
    );
}
