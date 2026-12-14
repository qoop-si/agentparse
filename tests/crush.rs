//! Crush parser tests through the public API. The database is built from the synthetic
//! `tests/fixtures/crush/crush.sql` in a project's `.crush` folder (see the fixture README).

use agentparse::{
    Agent, EntryKind, Error, FileOp, Origin, Roots, Session, Source, Tool, ToolStatus, crush,
};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const SQL: &str = include_str!("fixtures/crush/crush.sql");
const MAIN: &str = "c0ffee00-0000-4000-8000-000000000501";
const CHILD: &str = "msg-a1$$call-5";

/// A project with its `.crush/crush.db`.
struct Project {
    dir: TempDir,
}

impl Project {
    fn new() -> Project {
        let dir = TempDir::new().unwrap();
        let data = dir.path().join("demo/.crush");
        std::fs::create_dir_all(&data).unwrap();
        Connection::open(data.join("crush.db"))
            .unwrap()
            .execute_batch(SQL)
            .unwrap();
        Project { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("demo")
    }

    fn db(&self) -> PathBuf {
        self.path().join(".crush/crush.db")
    }

    fn parse(&self, id: &str) -> Session {
        let s = crush::parse_db(&self.db(), id).unwrap();
        let json = serde_json::to_string(&s).unwrap();
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s, "JSON round trip of {id}");
        s
    }
}

fn call<'a>(s: &'a Session, id: &str) -> &'a agentparse::ToolCall {
    s.tool_calls()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no call {id}"))
}

#[test]
fn list_and_lookup() {
    let p = Project::new();
    let refs = crush::list(&p.db()).unwrap();
    let got: Vec<(&str, Option<&str>)> = refs
        .iter()
        .map(|r| (r.id.as_str(), r.parent_id.as_deref()))
        .collect();
    assert_eq!(got, [(MAIN, None), (CHILD, Some(MAIN))]);
    assert_eq!(refs[0].updated_at, Some(1_797_156_020_000));
    for r in &refs {
        assert_eq!(agentparse::parse(r).unwrap(), p.parse(&r.id));
    }
    assert!(matches!(
        crush::parse_db(&p.db(), "nope"),
        Err(Error::NotFound(_))
    ));
    assert_eq!(agentparse::detect(&p.db()), Some(Agent::Crush));
    assert!(matches!(
        agentparse::parse_file(&p.db()),
        Err(Error::NotASession(_))
    ));
}

#[test]
fn session_header_and_cost() {
    let p = Project::new();
    let s = p.parse(MAIN);
    assert_eq!((s.agent, s.format.as_str()), (Agent::Crush, "crush"));
    assert_eq!(s.title.as_deref(), Some("Demo checks"));
    assert_eq!(
        s.cwd.as_deref(),
        Some(p.path().to_str().unwrap()),
        "the project of .crush"
    );
    assert_eq!(s.started_at, Some(1_797_156_000_000));
    assert_eq!(s.models, ["demo-model"]);
    // Crush keeps no per-message tokens; the row's counts are the last call's context size.
    assert_eq!(s.usage.total(), 0);
    assert!((s.usage.cost_usd.unwrap() - 0.0123).abs() < 1e-12);
    let extra = s.extra.as_ref().unwrap();
    assert_eq!(extra["prompt_tokens"], 5000);
    assert_eq!(extra["todos"][0]["status"], "completed");
}

#[test]
fn bash_result_text_gives_exit_code_and_duration() {
    let p = Project::new();
    let s = p.parse(MAIN);
    let c = call(&s, "call-1");
    let Tool::Shell(shell) = &c.tool else {
        panic!("not a shell call");
    };
    assert_eq!(shell.command, "sh test.sh");
    assert_eq!(shell.cwd.as_deref(), Some(p.path().to_str().unwrap()));
    // Crush records a non-zero exit as a plain result; the exit code makes it an error.
    assert_eq!(c.status, ToolStatus::Error);
    let r = c.output.as_ref().unwrap().shell.as_ref().unwrap();
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.stdout.as_deref(), Some("out-line\n\nerr-line"));
    assert_eq!(r.duration_ms, Some(1000));
    assert_eq!(
        (c.started_at, c.ended_at),
        (Some(1_797_156_003_000), Some(1_797_156_004_000))
    );
}

#[test]
fn view_edit_denial_and_subagent() {
    let p = Project::new();
    let s = p.parse(MAIN);
    assert!(
        matches!(&call(&s, "call-2").tool, Tool::Read { path, .. } if path == "/work/demo/a.txt")
    );
    let file = &call(&s, "call-3").output.as_ref().unwrap().files[0];
    assert_eq!(
        (file.op, file.additions, file.deletions),
        (FileOp::Update, Some(1), Some(1))
    );
    let denied = call(&s, "call-4");
    assert_eq!(denied.status, ToolStatus::Rejected);
    assert_eq!(denied.status_detail.as_deref(), Some("denied"));
    let task = call(&s, "call-5");
    assert!(matches!(&task.tool, Tool::Task { prompt: Some(t), .. } if t == "List the files"));
    assert_eq!(task.child_session.as_deref(), Some(CHILD));
}

#[test]
fn bang_command_summary_and_error() {
    let p = Project::new();
    let s = p.parse(MAIN);
    let command = s.messages().find(|m| m.origin == Origin::Command).unwrap();
    assert_eq!(command.kind.as_deref(), Some("shell_command"));
    assert!(s.entries.iter().any(|e| matches!(&e.kind,
        EntryKind::Compaction(c) if c.summary.as_deref() == Some("Ran the demo checks and edited a.txt."))));
    assert!(s.entries.iter().any(|e| matches!(&e.kind,
        EntryKind::Error(err) if err.message == "provider overloaded")));
}

#[test]
fn unreadable_parts_are_a_warning() {
    let s = Project::new().parse(MAIN);
    assert_eq!(s.warnings.len(), 1);
    assert!(s.warnings[0].message.contains("msg-bad"));
}

#[test]
fn child_session_links_its_spawning_call() {
    let s = Project::new().parse(CHILD);
    let parent = s.parent.as_ref().unwrap();
    assert_eq!(
        (parent.session_id.as_str(), parent.call_id.as_deref()),
        (MAIN, Some("call-5"))
    );
    assert_eq!(s.messages().next().unwrap().origin, Origin::Agent);
}

#[test]
fn rows_still_in_the_wal_are_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("crush.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    writer.execute_batch(SQL).unwrap();
    // The writer stays open, so nothing has been checkpointed into the main file.
    let wal = std::fs::metadata(path.with_extension("db-wal"))
        .unwrap()
        .len();
    assert!(wal > 0);
    assert_eq!(crush::list(&path).unwrap().len(), 2);
    assert_eq!(crush::parse_db(&path, MAIN).unwrap().tool_calls().len(), 6);
    drop(writer);
}

/// `projects.json` in the global data dir, naming the fixture project and one that is gone.
fn global(project: &Path) -> TempDir {
    let dir = TempDir::new().unwrap();
    let registry = serde_json::json!({"projects": [
        {"path": project, "data_dir": project.join(".crush"), "last_accessed": "2026-12-13T10:00:00Z"},
        {"path": "/nonexistent/gone", "data_dir": "/nonexistent/gone/.crush", "last_accessed": "2026-12-01T10:00:00Z"},
    ]});
    std::fs::write(dir.path().join("projects.json"), registry.to_string()).unwrap();
    dir
}

#[test]
fn discovery_reads_projects_json_and_warns_on_a_missing_project() {
    let p = Project::new();
    let data = global(&p.path());
    let (refs, warnings) = agentparse::discover(&Roots {
        crush: Some(data.path().to_path_buf()),
        ..Default::default()
    });
    assert_eq!(refs.len(), 2);
    assert!(refs.iter().all(|r| r.agent == Agent::Crush));
    assert!(
        matches!(&refs[0].source, Source::Sqlite { path, session_id } if path == &p.db() && session_id == MAIN)
    );
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].message.contains("/nonexistent/gone"));
}
