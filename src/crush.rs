//! Crush sessions: the SQLite database each project keeps in its data dir
//! (`<project>/.crush/crush.db`), listed in `projects.json` of Crush's global data dir.
//!
//! A `sessions` row and its `messages` rows, whose `parts` column is a JSON list of
//! `{type, data}`. Tool results come in `tool` messages and fold into the calls they answer. A
//! subagent's session has a `parent_session_id` and the id `<message id>$$<tool call id>` of the
//! call that spawned it. Row times are Unix seconds; parts carry milliseconds.
//!
//! The session row's `prompt_tokens` and `completion_tokens` are the size of the last model call,
//! not totals, so they stay in `Session.extra`; `cost` is the running total and becomes the
//! session cost. Crush records no per-message token counts.

use crate::sqlite::{has_table, open, rows_as_maps, sql_err};
use crate::util::{
    Obj, as_extra, base64_len, diff_stat, mcp_tool, str_field, stripped, take_bool, take_f64,
    take_i64, take_str, u64_field,
};
use crate::{
    Agent, Asked, Compaction, Entry, EntryKind, Error, ErrorInfo, FileChange, FileOp, Media,
    Message, Origin, ParentLink, Part, ProcessAction, Result, Role, Session, SessionRef, Shell,
    ShellResult, Source, TextEdit, TodoItem, Tool, ToolCall, ToolOutput, ToolResult, ToolStatus,
    Warning,
};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

/// Every session in a Crush database, newest first.
pub fn list(db: &Path) -> Result<Vec<SessionRef>> {
    let conn = open(db)?;
    if !has_table(&conn, "sessions")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT id, parent_session_id, updated_at FROM sessions ORDER BY 3 DESC, 1")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(sql_err)?;
    let mut refs = Vec::new();
    for row in rows {
        let (id, parent_id, updated_at) = row.map_err(sql_err)?;
        refs.push(SessionRef {
            agent: Agent::Crush,
            source: Source::Sqlite {
                path: db.to_path_buf(),
                session_id: id.clone(),
            },
            id,
            parent_id: parent_id.filter(|p| !p.is_empty()),
            updated_at: updated_at.map(seconds),
        });
    }
    Ok(refs)
}

/// One session from a Crush database. `Error::NotFound` when no row has that id.
pub fn parse_db(db: &Path, session_id: &str) -> Result<Session> {
    let conn = open(db)?;
    // One deferred read transaction pins a single snapshot for every query below.
    let conn = conn.unchecked_transaction().map_err(sql_err)?;
    if !has_table(&conn, "sessions")? {
        return Err(Error::NotFound(session_id.to_string()));
    }
    let mut row = rows_as_maps(&conn, "SELECT * FROM sessions WHERE id = ?1", session_id)?
        .pop()
        .ok_or_else(|| Error::NotFound(session_id.to_string()))?;
    let rows = if has_table(&conn, "messages")? {
        rows_as_maps(
            &conn,
            "SELECT * FROM messages WHERE session_id = ?1 ORDER BY created_at, rowid",
            session_id,
        )?
    } else {
        Vec::new()
    };
    let children: HashSet<String> = {
        let mut stmt = conn
            .prepare("SELECT id FROM sessions WHERE parent_session_id = ?1")
            .map_err(sql_err)?;
        let ids = stmt
            .query_map([session_id], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        ids.collect::<std::result::Result<_, _>>()
            .map_err(sql_err)?
    };

    let mut build = Build::default();
    for message in rows {
        build.message(message);
    }
    for entry in &mut build.entries {
        let (EntryKind::Message(m), Some(mid)) = (&mut entry.kind, &entry.id) else {
            continue;
        };
        for part in &mut m.parts {
            if let Part::ToolCall(call) = part {
                let child = format!("{mid}$${}", call.id);
                if children.contains(&child) {
                    call.child_session = Some(child);
                }
            }
        }
    }

    let mut session = Session::new(
        Agent::Crush,
        session_id,
        Source::Sqlite {
            path: db.to_path_buf(),
            session_id: session_id.to_string(),
        },
        "crush",
    );
    row.remove("id");
    session.title = take_str(&mut row, "title").filter(|t| !t.is_empty());
    session.started_at = take_i64(&mut row, "created_at").map(seconds);
    session.updated_at = take_i64(&mut row, "updated_at").map(seconds);
    session.usage.cost_usd = take_f64(&mut row, "cost").filter(|c| *c > 0.0);
    session.parent = take_str(&mut row, "parent_session_id")
        .filter(|p| !p.is_empty())
        .map(|parent| ParentLink {
            call_id: session_id
                .split_once("$$")
                .map(|(_, call)| call.to_string()),
            session_id: parent,
            agent_type: None,
        });
    // The default data dir is `<project>/.crush`; a moved one does not name its project.
    session.cwd = db
        .parent()
        .filter(|d| d.file_name() == Some(".crush".as_ref()))
        .and_then(Path::parent)
        .map(|p| p.display().to_string());
    if let Some(todos) = row
        .get("todos")
        .and_then(Value::as_str)
        .and_then(|t| serde_json::from_str::<Value>(t).ok())
    {
        row.insert("todos".into(), todos);
    }
    row.retain(|_, v| !v.is_null());
    session.extra = as_extra(row);
    let mut first_prompt = session.parent.is_some();
    for entry in &mut build.entries {
        let EntryKind::Message(m) = &mut entry.kind else {
            continue;
        };
        if first_prompt && m.is_human() {
            m.origin = Origin::Agent;
            first_prompt = false;
        }
        for part in &mut m.parts {
            if let Part::ToolCall(ToolCall {
                tool: Tool::Shell(shell),
                ..
            }) = part
            {
                shell.cwd = shell.cwd.take().or_else(|| session.cwd.clone());
            }
        }
    }
    session.entries = build.entries;
    session.warnings = build.warnings;
    Ok(session.finish())
}

/// Crush writes Unix seconds (`strftime('%s', 'now')`); a value already in milliseconds is kept.
fn seconds(s: i64) -> i64 {
    // Seconds stay below 1e11 until the year 5138, so a larger value is milliseconds.
    if s.abs() >= 100_000_000_000 {
        s
    } else {
        s.saturating_mul(1000)
    }
}

#[derive(Default)]
struct Build {
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
}

impl Build {
    fn message(&mut self, mut row: Obj) {
        let id = take_str(&mut row, "id").unwrap_or_default();
        let role = take_str(&mut row, "role").unwrap_or_default();
        let ts = take_i64(&mut row, "created_at").map(seconds);
        let parts: Vec<Obj> = match take_str(&mut row, "parts").map(|p| serde_json::from_str(&p)) {
            Some(Ok(Value::Array(parts))) => parts
                .into_iter()
                .filter_map(|p| match p {
                    Value::Object(p) => Some(p),
                    _ => None,
                })
                .collect(),
            _ => {
                self.warnings.push(Warning {
                    line: None,
                    message: format!("message {id}: unreadable parts"),
                });
                return;
            }
        };
        let summary = take_i64(&mut row, "is_summary_message").is_some_and(|v| v != 0);
        for key in ["session_id", "updated_at"] {
            row.remove(key);
        }
        if role == "tool" {
            return self.tool_results(id, ts, parts);
        }
        let model = take_str(&mut row, "model").filter(|m| !m.is_empty());
        let mut message = match role.as_str() {
            "assistant" => Message::new(Role::Assistant, Origin::Model, Vec::new()),
            "system" => Message::new(Role::System, Origin::Context, Vec::new()),
            _ => Message::new(Role::User, Origin::Human, Vec::new()),
        };
        message.model = model.filter(|_| role == "assistant");
        let mut error = None;
        let mut hidden = 0;
        for mut part in parts {
            let ty = take_str(&mut part, "type").unwrap_or_default();
            let mut data = match part.remove("data") {
                Some(Value::Object(d)) => d,
                _ => Obj::new(),
            };
            match ty.as_str() {
                "text" => {
                    hidden += usize::from(take_bool(&mut data, "hidden"));
                    if let Some(context) = take_str(&mut data, "context").filter(|c| !c.is_empty())
                    {
                        message.parts.push(Part::Other {
                            kind: "context".into(),
                            data: Value::String(context),
                        });
                    }
                    let text = take_str(&mut data, "text").unwrap_or_default();
                    message.parts.push(Part::Text { text });
                }
                "reasoning" => {
                    let blob = |d: &Obj, k: &str| {
                        d.get(k).is_some_and(|v| match v {
                            Value::String(s) => !s.is_empty(),
                            v => !v.is_null(),
                        })
                    };
                    let encrypted = ["signature", "thought_signature", "responses_data"]
                        .iter()
                        .any(|k| blob(&data, k));
                    message.parts.push(Part::Reasoning {
                        text: take_str(&mut data, "thinking").filter(|t| !t.is_empty()),
                        encrypted,
                    });
                }
                "image_url" => message.parts.push(Part::Attachment(Media {
                    url: take_str(&mut data, "url"),
                    ..Default::default()
                })),
                "binary" => message.parts.push(Part::Attachment(Media {
                    mime: take_str(&mut data, "MIMEType"),
                    name: take_str(&mut data, "Path"),
                    bytes: take_str(&mut data, "Data").map(|d| base64_len(&d)),
                    url: None,
                })),
                "tool_call" => message.parts.push(Part::ToolCall(tool_call(data))),
                "finish" => {
                    let reason = take_str(&mut data, "reason");
                    if reason.as_deref() == Some("error") {
                        let text = take_str(&mut data, "message");
                        error = Some(ErrorInfo {
                            kind: take_str(&mut data, "details").filter(|d| !d.is_empty()),
                            message: text.unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                    message.stop_reason = reason;
                }
                "shell_command" => {
                    if message.role == Role::User {
                        message.origin = Origin::Command;
                        message.kind = Some("shell_command".into());
                    }
                    message.parts.push(Part::ToolCall(shell_command(&id, data)));
                }
                "sub_agent_report" => {
                    message.origin = Origin::Notification;
                    message.kind = Some("sub_agent_report".into());
                    message.author = take_str(&mut data, "label");
                    let text = take_str(&mut data, "output").unwrap_or_default();
                    message.parts.push(Part::Text { text });
                }
                other => message.parts.push(Part::Other {
                    kind: other.to_string(),
                    data: stripped(Value::Object(data)),
                }),
            }
        }
        if message.origin == Origin::Human && hidden > 0 {
            message.origin = Origin::Context;
            message.kind = Some("hidden".into());
        }
        row.retain(|_, v| !v.is_null());
        let kind = if summary {
            EntryKind::Compaction(Compaction {
                summary: Some(message.text()),
                ..Default::default()
            })
        } else {
            EntryKind::Message(message)
        };
        self.entries.push(Entry {
            id: Some(id),
            ts,
            extra: as_extra(row),
            ..Entry::new(kind)
        });
        if let Some(e) = error {
            self.entries.push(Entry {
                ts,
                ..Entry::new(EntryKind::Error(e))
            });
        }
    }

    /// A `tool` message: each result folds into its call, or stays as an orphan result.
    fn tool_results(&mut self, id: String, ts: Option<i64>, parts: Vec<Obj>) {
        let mut orphans = Vec::new();
        for mut part in parts {
            if part.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let data = match part.remove("data") {
                Some(Value::Object(d)) => d,
                _ => continue,
            };
            let call_id = str_field(&Value::Object(data.clone()), &["tool_call_id"]);
            let call_id = call_id.unwrap_or_default();
            match Entry::find_call(&mut self.entries, &call_id) {
                Some(call) => result_into(call, data),
                None => {
                    let mut probe =
                        ToolCall::new(call_id.clone(), String::new(), Value::Null, Tool::Other);
                    result_into(&mut probe, data);
                    orphans.push(Part::ToolResult(ToolResult {
                        call_id,
                        status: probe.status,
                        status_detail: probe.status_detail,
                        output: probe.output.unwrap_or_default(),
                    }));
                }
            }
        }
        if !orphans.is_empty() {
            self.entries.push(Entry {
                id: Some(id),
                ts,
                ..Entry::new(EntryKind::Message(Message::new(
                    Role::User,
                    Origin::Tool,
                    orphans,
                )))
            });
        }
    }
}

fn tool_call(mut data: Obj) -> ToolCall {
    let id = take_str(&mut data, "id").unwrap_or_default();
    let name = take_str(&mut data, "name").unwrap_or_default();
    // The input is JSON text; an object is taken as it is.
    let input = match data.remove("input") {
        Some(Value::String(raw)) => serde_json::from_str(&raw).unwrap_or(Value::String(raw)),
        Some(v) => v,
        None => Value::Null,
    };
    let tool = map_tool(&name, &input);
    let mut call = ToolCall::new(id, name, stripped(input), tool);
    call.started_at = take_i64(&mut data, "started_at_ms").filter(|t| *t > 0);
    call
}

/// A `!command` the user ran in bang mode, with its output and exit code.
fn shell_command(message_id: &str, mut data: Obj) -> ToolCall {
    let command = take_str(&mut data, "command").unwrap_or_default();
    let output = take_str(&mut data, "output").unwrap_or_default();
    let exit_code = take_i64(&mut data, "exit_code").and_then(|c| i32::try_from(c).ok());
    let input = serde_json::json!({ "command": command });
    let tool = Tool::Shell(Shell {
        command,
        ..Default::default()
    });
    let mut call = ToolCall::new(format!("{message_id}:shell"), "bash".into(), input, tool);
    let shell = ShellResult {
        exit_code,
        stdout: Some(output.clone()).filter(|o| !o.is_empty()),
        ..Default::default()
    };
    call.status = if shell.failed() {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    call.output = Some(ToolOutput {
        text: output,
        shell: Some(shell),
        ..Default::default()
    });
    call
}

/// Fill a call from its `tool_result` part.
fn result_into(call: &mut ToolCall, mut data: Obj) {
    data.remove("tool_call_id");
    data.remove("name");
    let text = take_str(&mut data, "content").unwrap_or_default();
    let is_error = take_bool(&mut data, "is_error");
    let outcome = take_str(&mut data, "outcome").filter(|o| !o.is_empty());
    call.ended_at = take_i64(&mut data, "finished_at_ms").filter(|t| *t > 0);
    let mut meta = match take_str(&mut data, "metadata").map(|m| serde_json::from_str(&m)) {
        Some(Ok(Value::Object(m))) => m,
        _ => Obj::new(),
    };
    call.status = match outcome.as_deref() {
        Some("denied") => ToolStatus::Rejected,
        Some("cancelled" | "interrupted") => ToolStatus::Interrupted,
        _ if is_error => ToolStatus::Error,
        _ => ToolStatus::Ok,
    };
    call.status_detail = outcome;
    let mut output = ToolOutput::default();
    match &call.tool {
        Tool::Shell(_) if !is_error && call.status == ToolStatus::Ok => {
            let shell = bash_result(&text, &mut meta);
            if shell.interrupted {
                call.status = ToolStatus::Interrupted;
            } else if shell.failed() {
                call.status = ToolStatus::Error;
            }
            output.shell = Some(shell);
        }
        Tool::Edit { path, .. } | Tool::Write { path, .. } if call.status == ToolStatus::Ok => {
            let n = |m: &Obj, k: &str| u64_field(&Value::Object(m.clone()), &[k]);
            let (mut additions, mut deletions) = (n(&meta, "additions"), n(&meta, "removals"));
            let diff = take_str(&mut meta, "diff").filter(|d| !d.is_empty());
            if let Some(d) = &diff {
                let (a, r) = diff_stat(d);
                additions = additions.or(Some(a));
                deletions = deletions.or(Some(r));
            }
            let created = matches!(call.tool, Tool::Write { .. })
                && meta
                    .get("old_content")
                    .is_none_or(|o| o.as_str() == Some(""));
            let op = if created { FileOp::Add } else { FileOp::Update };
            output.files.push(FileChange {
                diff,
                additions,
                deletions,
                ..FileChange::new(path.clone(), op)
            });
        }
        _ => {}
    }
    output.text = text;
    data.extend(meta);
    data.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
    output.data = as_extra(data);
    call.output = Some(output);
}

/// The shell result of a `bash` call: Crush appends `Exit code N` (or an abort line) and a
/// `<cwd>` tag to the combined output; the timing and directory are in the metadata.
fn bash_result(text: &str, meta: &mut Obj) -> ShellResult {
    let body = match text.rsplit_once("\n\n<cwd>") {
        Some((body, tail)) if tail.trim_end().ends_with("</cwd>") => body,
        _ => text,
    };
    let start = take_i64(meta, "start_time");
    let end = take_i64(meta, "end_time");
    meta.remove("output");
    let background = take_bool(meta, "background");
    let mut shell = ShellResult {
        duration_ms: start
            .zip(end)
            .and_then(|(s, e)| u64::try_from(e.checked_sub(s)?).ok()),
        background_id: take_str(meta, "shell_id").filter(|s| !s.is_empty()),
        ..Default::default()
    };
    let (out, last) = body.rsplit_once('\n').unwrap_or(("", body));
    let stdout = if let Some(code) = last
        .strip_prefix("Exit code ")
        .and_then(|c| c.trim().parse().ok())
    {
        shell.exit_code = Some(code);
        out
    } else if last == "Command was aborted before completion" {
        shell.interrupted = true;
        out
    } else if background && shell.background_id.is_some() {
        body
    } else {
        shell.exit_code = Some(0);
        body
    };
    let stdout = stdout.trim_end_matches('\n');
    shell.stdout = Some(stdout.to_string()).filter(|s| !s.is_empty() && s != "no output");
    shell
}

/// Typed view of a Crush tool call; a name it does not know stays `Other`.
fn map_tool(name: &str, args: &Value) -> Tool {
    typed(name, args)
        .or_else(|| mcp_tool(name))
        .unwrap_or(Tool::Other)
}

fn typed(name: &str, args: &Value) -> Option<Tool> {
    let text = |keys: &[&str]| str_field(args, keys);
    let file = || text(&["file_path"]);
    let edit = |e: &Value| {
        Some(TextEdit {
            old: str_field(e, &["old_string"])?,
            new: str_field(e, &["new_string"])?,
            replace_all: crate::util::bool_field(e, &["replace_all"]),
        })
    };
    Some(match name {
        "bash" => Tool::Shell(Shell {
            command: text(&["command"])?,
            cwd: text(&["working_dir"]).filter(|d| !d.is_empty()),
            background: crate::util::bool_field(args, &["run_in_background"]),
            description: text(&["description"]).filter(|d| !d.is_empty()),
            ..Default::default()
        }),
        "job_output" => Tool::Process {
            id: text(&["shell_id"]),
            action: ProcessAction::Read,
            input: None,
        },
        "job_kill" => Tool::Process {
            id: text(&["shell_id"]),
            action: ProcessAction::Kill,
            input: None,
        },
        "view" => Tool::Read {
            path: file()?,
            offset: u64_field(args, &["offset"]),
            limit: u64_field(args, &["limit"]),
        },
        "write" => Tool::Write {
            path: file()?,
            content: text(&["content"]),
        },
        "edit" => Tool::Edit {
            path: file()?,
            edits: vec![edit(args)?],
        },
        "multiedit" => Tool::Edit {
            path: file()?,
            edits: args
                .get("edits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(edit)
                .collect(),
        },
        "grep" => Tool::Search {
            pattern: text(&["pattern"])?,
            path: text(&["path"]),
            glob: text(&["include"]),
        },
        "glob" => Tool::Glob {
            pattern: text(&["pattern"])?,
            path: text(&["path"]),
        },
        "ls" => Tool::List {
            path: text(&["path"]),
        },
        "fetch" | "web_fetch" | "agentic_fetch" | "download" => Tool::WebFetch {
            url: text(&["url"]),
            prompt: text(&["prompt"]),
        },
        "web_search" => Tool::WebSearch {
            query: text(&["query"]),
        },
        "todos" => Tool::Todo {
            items: args
                .get("todos")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    Some(TodoItem {
                        content: str_field(t, &["content"])?,
                        status: str_field(t, &["status"]),
                        priority: None,
                    })
                })
                .collect(),
        },
        "agent" | "agent_dispatch" => Tool::Task {
            description: None,
            prompt: text(&["prompt"]),
            agent_type: None,
            name: None,
        },
        "question" => Tool::Question {
            questions: Asked::from_input(args),
            declined: false,
        },
        _ => return None,
    })
}
