//! Kiro CLI parser tests through the public API, on the synthetic fixture in `tests/fixtures/kiro`
//! (see its README).

use agentparse::{Agent, EntryKind, Origin, Part, Role, Roots, Session, Tool, ToolStatus};
use std::path::{Path, PathBuf};

const ID: &str = "sess_0b1c2d3e-0000-4000-8000-000000000401";

fn sessions() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kiro/sessions")
}

fn session_dir() -> PathBuf {
    sessions().join("111b1182b4b056ca").join(ID)
}

fn parse_path(path: &Path) -> Session {
    let s = agentparse::parse_file(path).unwrap();
    let json = serde_json::to_string(&s).unwrap();
    let back: Session = serde_json::from_str(&json).unwrap();
    assert_eq!(back, s, "JSON round trip");
    s
}

fn parse() -> Session {
    parse_path(&session_dir().join("messages.jsonl"))
}

fn call<'a>(s: &'a Session, id: &str) -> &'a agentparse::ToolCall {
    s.tool_calls()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no call {id}"))
}

#[test]
fn detected_by_path_and_by_record_never_as_codex() {
    let messages = session_dir().join("messages.jsonl");
    assert_eq!(agentparse::detect(&messages), Some(Agent::Kiro));
    let sub = session_dir().join("sub-executions/sub-1.jsonl");
    assert_eq!(agentparse::detect(&sub), Some(Agent::Kiro));
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("log.jsonl");
    std::fs::copy(&messages, &copy).unwrap();
    assert_eq!(agentparse::detect(&copy), Some(Agent::Kiro));
}

#[test]
fn session_json_gives_the_header() {
    let s = parse();
    assert_eq!(
        (s.agent, s.id.as_str(), s.format.as_str()),
        (Agent::Kiro, ID, "kiro-v3")
    );
    assert_eq!(s.title.as_deref(), Some("Demo checks"));
    assert_eq!(s.cwd.as_deref(), Some("/work/demo"));
    assert_eq!(s.models, ["kiro-demo"]);
    assert_eq!(s.extra.as_ref().unwrap()["status"], "idle");
}

#[test]
fn chunks_and_calls_of_a_turn_are_one_assistant_message() {
    let s = parse();
    let first = s.messages().nth(1).unwrap();
    assert!(matches!(&first.parts[0],
        Part::Reasoning { text: Some(t), encrypted: true } if t == "Run the script first."));
    assert!(matches!(&first.parts[1], Part::Text { text } if text == "Running them."));
    assert_eq!(first.parts.len(), 7);
    assert_eq!(s.entries[2].turn_id.as_deref(), Some("turn-1"));
}

#[test]
fn shell_result_text_gives_exit_code_and_output() {
    let s = parse();
    let c = call(&s, "act-2");
    assert!(matches!(&c.tool, Tool::Shell(sh) if sh.command == "sh test.sh"));
    assert_eq!(c.status, ToolStatus::Error);
    let r = c.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.stdout.as_deref(), Some("out-line\nerr-line"));
    assert_eq!(r.duration_ms, Some(1000));
}

#[test]
fn repeated_call_lines_denials_and_subagents() {
    let s = parse();
    let edit = call(&s, "act-4");
    assert_eq!(edit.status, ToolStatus::Ok);
    assert_eq!(s.tool_calls().iter().filter(|c| c.id == "act-4").count(), 1);
    let denied = call(&s, "act-5");
    assert_eq!(denied.status, ToolStatus::Rejected);
    assert_eq!(denied.status_detail.as_deref(), Some("denied"));
    let never_ran = denied.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(never_ran.exit_code, None, "-1 is not an exit code");
    let task = call(&s, "act-6");
    assert!(matches!(&task.tool, Tool::Task { agent_type: Some(a), .. } if a == "explorer"));
    assert_eq!(task.child_session.as_deref(), Some("sub-1"));
    assert!(s.entries.iter().any(|e| matches!(&e.kind,
        EntryKind::Turn(t) if t.status.as_deref() == Some("completed"))));
}

#[test]
fn credits_are_kept_but_no_tokens_invented() {
    let s = parse();
    assert_eq!(s.usage.total(), 0);
    // `usage_summary` comes before `turn_end`: its credits and time land on the Turn entry.
    let turn = s
        .entries
        .iter()
        .find(|e| matches!(e.kind, EntryKind::Turn(_)))
        .unwrap();
    assert!(matches!(&turn.kind, EntryKind::Turn(t) if t.duration_ms == Some(11_000)));
    let extra = turn.extra.as_ref().unwrap();
    assert_eq!(extra["promptTurnSummaries"][0]["usage"], 0.1);
    assert_eq!(extra["stopReason"], "end_turn");
    let left = |k: &str| {
        s.entries
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Other(o) if o.kind == k))
    };
    assert!(!left("usage_summary") && !left("turn_start"));
}

/// Records of a real Kiro 3.10 session that are not messages: hook runs, context notes, credit
/// splits, pauses, a redacted reasoning chunk between a call and the next text.
#[test]
fn bookkeeping_records_are_mapped_or_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sessions/_global/sess_b1");
    std::fs::create_dir_all(&session).unwrap();
    let row = |id: &str, payload: serde_json::Value| {
        serde_json::json!({"id": id, "timestamp": "2026-12-13T10:00:01.000Z", "payload": payload})
            .to_string()
    };
    let lines = [
        row(
            "h1",
            serde_json::json!({"type": "ContextualHookInvoked", "hookId": "hooks.json#hook-1",
            "name": "notify-UserPromptSubmit", "hookActionType": "runCommand", "status": "completed",
            "command": "notify", "exitCode": 0}),
        ),
        row(
            "n1",
            serde_json::json!({"type": "agent_note", "content": "<session_context>\nModel: auto\n</session_context>"}),
        ),
        row(
            "u1",
            serde_json::json!({"type": "user", "content": "Run it", "source": "chat"}),
        ),
        row(
            "t1-start",
            serde_json::json!({"type": "turn_start", "turnId": "t1", "executionId": "t1"}),
        ),
        row(
            "a1",
            serde_json::json!({"type": "assistant", "content": "Running.", "operationType": "Say", "turnId": "t1"}),
        ),
        row(
            "c1",
            serde_json::json!({"type": "tool_call", "toolCallId": "c1", "toolName": "execute_bash",
            "args": {"command": "sh test.sh"}, "status": "executing", "turnId": "t1"}),
        ),
        row(
            "m1",
            serde_json::json!({"type": "session_metadata", "key": "creditSplit", "value": {"main": 0.01}}),
        ),
        row(
            "a2",
            serde_json::json!({"type": "assistant", "content": "...", "operationType": "Reasoning",
            "reasoningSignature": "sig", "turnId": "t1"}),
        ),
        row(
            "p1",
            serde_json::json!({"type": "session_event", "category": "session_pause", "context": {"turnId": "t1"}}),
        ),
        row(
            "t1-end",
            serde_json::json!({"type": "turn_end", "stopReason": "end_turn", "turnId": "t1"}),
        ),
        row(
            "s1",
            serde_json::json!({"type": "session_start", "agentType": "default-v2", "content": "# System prompt (contd.)"}),
        ),
    ];
    std::fs::write(session.join("messages.jsonl"), lines.join("\n") + "\n").unwrap();
    let s = parse_path(&session.join("messages.jsonl"));
    let kinds: Vec<String> = s
        .entries
        .iter()
        .map(|e| match &e.kind {
            EntryKind::Message(m) => format!("{:?}/{}", m.role, m.kind.as_deref().unwrap_or("-")),
            EntryKind::Hook(h) => format!("hook {}", h.name.as_deref().unwrap_or("-")),
            EntryKind::Turn(_) => "turn".into(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "hook notify-UserPromptSubmit",
            "User/agent_note",
            "User/-",
            "Assistant/-",
            "turn",
            "System/session_start",
        ]
    );
    let assistant = s.messages().find(|m| m.role == Role::Assistant).unwrap();
    assert!(matches!(
        &assistant.parts[..],
        [
            Part::Text { .. },
            Part::ToolCall(_),
            Part::Reasoning {
                text: None,
                encrypted: true
            },
        ]
    ));
}

#[test]
fn torn_last_line_is_a_warning() {
    let s = parse();
    assert_eq!(s.warnings.len(), 1);
    assert_eq!(s.warnings[0].line, Some(21));
}

#[test]
fn sub_execution_is_a_child_session() {
    let s = parse_path(&session_dir().join("sub-executions/sub-1.jsonl"));
    assert_eq!(s.id, "sub-1");
    assert_eq!(s.parent.as_ref().unwrap().session_id, ID);
    assert_eq!(s.messages().next().unwrap().origin, Origin::Agent);
}

#[test]
fn discovery_finds_the_session_and_its_sub_execution() {
    let (refs, warnings) = agentparse::discover(&Roots {
        kiro: Some(sessions().parent().unwrap().to_path_buf()),
        ..Default::default()
    });
    assert!(warnings.is_empty());
    let got: Vec<(&str, Option<&str>)> = refs
        .iter()
        .map(|r| (r.id.as_str(), r.parent_id.as_deref()))
        .collect();
    assert_eq!(got, [(ID, None), ("sub-1", Some(ID))]);
    assert_eq!(agentparse::parse(&refs[0]).unwrap(), parse());
}

#[test]
fn a_session_made_for_a_person_keeps_its_human_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sessions/_global/sess_t1");
    std::fs::create_dir_all(&session).unwrap();
    let header = serde_json::json!({"id": "sess_t1", "workspacePaths": ["/work/demo"],
        "parentSessionId": ID, "createdReason": "tangent"});
    std::fs::write(session.join("session.json"), header.to_string()).unwrap();
    let line = serde_json::json!({"id": "u1", "timestamp": "2026-12-13T10:00:01.000Z",
        "payload": {"type": "user", "content": "Side question", "source": "chat"}});
    std::fs::write(session.join("messages.jsonl"), format!("{line}\n")).unwrap();
    let s = parse_path(&session.join("messages.jsonl"));
    assert_eq!(s.parent.as_ref().unwrap().session_id, ID);
    assert_eq!(s.messages().next().unwrap().origin, Origin::Human);
}

/// A temporary session from payloads, one row each.
fn session_from(payloads: &[serde_json::Value]) -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sessions/_global/sess_c1");
    std::fs::create_dir_all(&session).unwrap();
    let lines: Vec<String> = payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            serde_json::json!({"id": format!("r{i}"), "timestamp": "2026-12-13T10:00:01.000Z", "payload": p})
                .to_string()
        })
        .collect();
    std::fs::write(session.join("messages.jsonl"), lines.join("\n") + "\n").unwrap();
    let s = parse_path(&session.join("messages.jsonl"));
    (dir, s)
}

#[test]
fn a_prompt_gets_the_turn_its_turn_start_names() {
    let (_dir, s) = session_from(&[
        serde_json::json!({"type": "user", "content": "Run it", "_meta": {"kiro": {"userMessageTag": "prompt_1"}}}),
        serde_json::json!({"type": "turn_start", "turnId": "t1", "userMessageTag": "prompt_1"}),
        serde_json::json!({"type": "assistant", "content": "Done.", "operationType": "Say", "turnId": "t1"}),
    ]);
    let turns: Vec<Option<&str>> = s.entries.iter().map(|e| e.turn_id.as_deref()).collect();
    assert_eq!(turns, [Some("t1"), Some("t1")]);
}

#[test]
fn a_result_without_success_is_judged_by_its_exit_code() {
    let (_dir, s) = session_from(&[
        serde_json::json!({"type": "tool_call", "toolCallId": "a", "toolName": "read_file", "args": {"path": "/w/a"}, "turnId": "t"}),
        serde_json::json!({"type": "tool_result", "toolCallId": "a", "content": "text", "turnId": "t"}),
        serde_json::json!({"type": "tool_call", "toolCallId": "b", "toolName": "execute_bash", "args": {"command": "false"}, "turnId": "t"}),
        serde_json::json!({"type": "tool_result", "toolCallId": "b", "content": "Output:\n\n\nExit Code: 1", "turnId": "t"}),
        serde_json::json!({"type": "tool_call", "toolCallId": "c", "toolName": "execute_bash", "args": {"command": "true"}, "turnId": "t"}),
        serde_json::json!({"type": "tool_result", "toolCallId": "c", "content": "Output:\n\n\nExit Code: 0", "turnId": "t"}),
    ]);
    let status = |id: &str| {
        s.tool_calls()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
            .status
    };
    assert_eq!(
        (status("a"), status("b"), status("c")),
        (ToolStatus::Ok, ToolStatus::Error, ToolStatus::Ok)
    );
}

#[test]
fn content_given_as_parts_is_read() {
    let (_dir, s) = session_from(&[
        serde_json::json!({"type": "user", "content": [{"type": "text", "text": "one"}, "two"]}),
        serde_json::json!({"type": "user", "content": [{"type": "image"}]}),
    ]);
    let texts: Vec<&str> = s
        .messages()
        .filter_map(|m| match &m.parts[0] {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["one\ntwo", ""]);
    assert_eq!(s.warnings.len(), 1, "the part without text is reported");
}
