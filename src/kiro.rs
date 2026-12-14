//! Kiro CLI sessions (`~/.kiro/sessions/<bucket>/sess_<uuid>/messages.jsonl`, with the
//! session's `session.json` beside it). Subagent runs write the same line format to
//! `sess_<uuid>/sub-executions/<id>.jsonl`.
//!
//! Each line is `{id, timestamp, payload: {type, ...}}`. An `assistant` line is one text or
//! reasoning chunk; chunks and `tool_call` lines in a row are one assistant message. A
//! `tool_call` line can repeat for the same `toolCallId` as the call moves on (approval, then
//! execution): the latest state wins. A shell result's text is `Output:\n<output>\n\nExit Code: N`
//! (`-1` when the command never ran). Kiro records usage in credits only, kept in
//! `usage_summary` entries; no token counts.

use crate::util::{
    Obj, as_extra, base64_len, json_lines, mcp_tool, str_field, stripped, take_array, take_i64,
    take_obj, take_str, take_u64, take_with, ts_ms,
};
use crate::{
    Agent, Compaction, Entry, EntryKind, Error, ErrorInfo, Hook, Media, Message, Origin, Other,
    ParentLink, Part, Result, Role, Session, Shell, ShellResult, Source, TextEdit, Tool, ToolCall,
    ToolOutput, ToolResult, ToolStatus, Turn, Warning,
};
use serde_json::Value;
use std::io::BufRead;
use std::path::Path;

/// Parse a Kiro `messages.jsonl` (or a sub-execution file); `session.json` beside a session's
/// file adds the header.
pub(crate) fn parse_reader(reader: impl BufRead, source: Source) -> Result<Session> {
    let mut build = Build::default();
    for item in json_lines(reader) {
        let (line, parsed) = item?;
        match parsed {
            Ok(Value::Object(record)) => build.record(line, record),
            Ok(_) => build.warn(line, "not a JSON object".into()),
            Err(e) => build.warn(line, e),
        }
    }
    let path = match &source {
        Source::File { path } => path.clone(),
        Source::Sqlite { path, .. } => path.clone(),
    };
    let sub_execution = path.parent().and_then(Path::file_name) == Some("sub-executions".as_ref());
    let header = (!sub_execution)
        .then(|| std::fs::read(path.with_file_name("session.json")).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<Obj>(&b).ok());
    let mut header = header.unwrap_or_default();
    let fallback = if sub_execution {
        path.file_stem()
    } else {
        path.parent().and_then(Path::file_name)
    };
    let id = take_str(&mut header, "id")
        .or_else(|| fallback?.to_str().map(str::to_string))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::NotASession("no kiro session id".into()))?;
    let mut session = Session::new(Agent::Kiro, id, source, "kiro-v3");
    session.title = take_str(&mut header, "title").filter(|t| !t.is_empty());
    session.started_at = take_with(&mut header, "createdAt", ts_ms);
    session.updated_at = take_with(&mut header, "lastModifiedAt", ts_ms);
    let workspaces = header.get("workspacePaths").and_then(Value::as_array);
    session.cwd = workspaces
        .and_then(|w| w.first()?.as_str())
        .map(str::to_string);
    session.parent = if sub_execution {
        // `sess_<uuid>/sub-executions/<id>.jsonl`: the session folder is the parent.
        let parent = path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name);
        parent.and_then(|p| p.to_str()).map(|p| ParentLink {
            session_id: p.to_string(),
            call_id: None,
            agent_type: None,
        })
    } else {
        take_str(&mut header, "parentSessionId").map(|p| ParentLink {
            session_id: p,
            call_id: None,
            agent_type: header
                .get("createdReason")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    };
    let model = header
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::to_string);
    session.extra = as_extra(header);
    for entry in &mut build.entries {
        if let EntryKind::Message(m) = &mut entry.kind {
            if m.role == Role::Assistant && m.model.is_none() {
                m.model = model.clone();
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
    }
    // A subagent run's first prompt comes from the agent; a rewind or tangent session's is the person's.
    let mut first_prompt = sub_execution
        || session
            .parent
            .as_ref()
            .is_some_and(|p| p.agent_type.as_deref() == Some("subagent"));
    for entry in &mut build.entries {
        if let EntryKind::Message(m) = &mut entry.kind {
            if first_prompt && m.is_human() {
                m.origin = Origin::Agent;
                first_prompt = false;
            }
        }
    }
    session.entries = build.entries;
    session.warnings = build.warnings;
    Ok(session.finish())
}

#[derive(Default)]
struct Build {
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
    /// The assistant message that chunks and calls of the current run append to.
    open: Option<usize>,
    /// A `usage_summary` waiting for its turn's `turn_end` (it is written first).
    turn_usage: Option<(Option<String>, Obj)>,
}

impl Build {
    fn warn(&mut self, line: usize, message: String) {
        self.warnings.push(Warning {
            line: Some(line),
            message,
        });
    }

    fn push(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        rest: Obj,
        kind: EntryKind,
    ) {
        self.entries.push(Entry {
            id,
            ts,
            line: Some(line),
            turn_id: turn,
            extra: as_extra(rest),
            ..Entry::new(kind)
        });
    }

    fn record(&mut self, line: usize, mut r: Obj) {
        let id = take_str(&mut r, "id");
        let ts = take_with(&mut r, "timestamp", ts_ms);
        let Some(mut p) = take_obj(&mut r, "payload") else {
            return self.warn(line, "no payload".into());
        };
        let ty = take_str(&mut p, "type").unwrap_or_default();
        let turn = take_str(&mut p, "turnId").filter(|t| !t.is_empty());
        p.remove("executionId");
        match ty.as_str() {
            "assistant" => return self.chunk(id, ts, line, turn, p),
            "tool_call" => return self.call(id, ts, line, turn, p),
            "tool_result" => return self.result(id, ts, line, turn, p),
            // Bookkeeping with nothing for a reader: a turn's start (its end is the Turn entry),
            // the pause after a turn, each model call's running credit split (the turn's total is
            // in `usage_summary`) and context gauge. They must not split the assistant message
            // around them either.
            "turn_start" => return self.turn_start(turn, &p),
            "session_event"
                if p.get("category").and_then(Value::as_str) == Some("session_pause") =>
            {
                return;
            }
            "session_metadata"
                if matches!(
                    p.get("key").and_then(Value::as_str),
                    Some("creditSplit" | "contextUsage")
                ) =>
            {
                return;
            }
            "usage_summary" => return self.turn_usage(turn, p),
            "ContextualHookInvoked" => {
                let hook = Hook {
                    name: take_str(&mut p, "name"),
                    command: take_str(&mut p, "command"),
                    exit_code: take_i64(&mut p, "exitCode").and_then(|c| i32::try_from(c).ok()),
                    ..Hook::default()
                };
                return self.push(id, ts, line, turn, p, EntryKind::Hook(hook));
            }
            _ => {}
        }
        self.open = None;
        let kind = match ty.as_str() {
            "user" => {
                let source = take_str(&mut p, "source");
                let mut parts = vec![Part::Text {
                    text: self.content(line, &mut p),
                }];
                for key in ["images", "documents"] {
                    for mut item in take_array(&mut p, key).into_iter().filter_map(obj) {
                        parts.push(Part::Attachment(Media {
                            mime: take_str(&mut item, "mimeType"),
                            name: take_str(&mut item, "name"),
                            bytes: take_str(&mut item, "data").map(|d| base64_len(&d)),
                            url: None,
                        }));
                    }
                }
                let origin = match source.as_deref() {
                    Some("hook") => Origin::Context,
                    _ => Origin::Human,
                };
                if let Some(s) = source {
                    p.insert("source".into(), Value::String(s));
                }
                EntryKind::Message(Message {
                    kind: take_str(&mut p, "kind"),
                    ..Message::new(Role::User, origin, parts)
                })
            }
            // Context Kiro adds for the model: `<session_context>` snapshots, and the rest of its
            // system prompt at a session's start.
            "agent_note" | "session_start" => {
                let text = self.content(line, &mut p);
                let role = if ty == "agent_note" {
                    Role::User
                } else {
                    Role::System
                };
                EntryKind::Message(Message {
                    kind: Some(ty.clone()),
                    ..Message::new(role, Origin::Context, vec![Part::Text { text }])
                })
            }
            "turn_end" => {
                let stop = take_str(&mut p, "stopReason");
                let status = match stop.as_deref() {
                    Some("cancelled") => "interrupted",
                    Some("error" | "refusal") => "failed",
                    _ => "completed",
                };
                if let Some(s) = &stop {
                    p.insert("stopReason".into(), Value::String(s.clone()));
                }
                let mut duration_ms = None;
                if let Some((t, mut usage)) = self.turn_usage.take() {
                    if t == turn {
                        duration_ms = take_u64(&mut usage, "elapsedTime");
                        p.extend(usage);
                    }
                }
                EntryKind::Turn(Turn {
                    status: Some(status.into()),
                    error: stop.filter(|_| status == "failed"),
                    duration_ms,
                    ..Default::default()
                })
            }
            "error" => EntryKind::Error(ErrorInfo {
                message: str_field(&Value::Object(p.clone()), &["message", "error"])
                    .unwrap_or_default(),
                ..Default::default()
            }),
            "sub_agent_start" => {
                let child = take_str(&mut p, "subSessionId");
                let link = str_field(&Value::Object(p.clone()), &["modelToolUseId", "toolCallId"]);
                let call = match &link {
                    Some(l) => Entry::find_call(&mut self.entries, l),
                    None => None,
                };
                if let (Some(call), Some(child)) = (call, &child) {
                    call.child_session = Some(child.clone());
                }
                if let Some(c) = child {
                    p.insert("subSessionId".into(), Value::String(c));
                }
                other(ty, &mut p)
            }
            _ => other(ty, &mut p),
        };
        self.push(id, ts, line, turn, p, kind);
    }

    /// The open assistant message, or a new one.
    fn assistant(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
    ) -> &mut Message {
        let open = self.open.filter(|i| {
            matches!(&self.entries[*i].kind, EntryKind::Message(m) if m.role == Role::Assistant)
                && self.entries[*i].turn_id == turn
        });
        let i = match open {
            Some(i) => i,
            None => {
                let message = Message::new(Role::Assistant, Origin::Model, Vec::new());
                self.push(id, ts, line, turn, Obj::new(), EntryKind::Message(message));
                self.entries.len() - 1
            }
        };
        self.open = Some(i);
        match &mut self.entries[i].kind {
            EntryKind::Message(m) => m,
            _ => unreachable!("an open run is always a message"),
        }
    }

    /// `turn_start` names the prompt that opened the turn by its `userMessageTag`: the prompt
    /// gets the turn id (Kiro writes none on user rows).
    fn turn_start(&mut self, turn: Option<String>, p: &Obj) {
        let Some(tag) = p.get("userMessageTag").and_then(Value::as_str) else {
            return;
        };
        let prompt = self.entries.iter_mut().rev().find(|e| {
            let extra = e.extra.as_ref();
            extra.and_then(|x| x.pointer("/_meta/kiro/userMessageTag")?.as_str()) == Some(tag)
        });
        if let Some(e) = prompt {
            e.turn_id = turn;
        }
    }

    /// `content` as text: a string, or the text of an array of parts. Anything else is a warning.
    fn content(&mut self, line: usize, p: &mut Obj) -> String {
        match p.remove("content") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s,
            Some(Value::Array(parts)) => {
                let texts: Vec<String> = parts
                    .iter()
                    .filter_map(|part| match part {
                        Value::String(s) => Some(s.clone()),
                        other => str_field(other, &["text"]),
                    })
                    .collect();
                if texts.len() < parts.len() {
                    self.warn(line, "content parts without text were left out".into());
                }
                texts.join("\n")
            }
            Some(other) => {
                self.warn(line, format!("content is not text: {other}"));
                String::new()
            }
        }
    }

    /// `usage_summary`: credits and elapsed time of a turn, kept on its `Turn` entry. Kiro
    /// records no token counts.
    fn turn_usage(&mut self, turn: Option<String>, mut p: Obj) {
        p.remove("status");
        let ended =
            self.entries.iter_mut().rev().find(|e| {
                matches!(e.kind, EntryKind::Turn(_)) && e.turn_id == turn && turn.is_some()
            });
        match ended {
            Some(e) => {
                if let EntryKind::Turn(t) = &mut e.kind {
                    t.duration_ms = take_u64(&mut p, "elapsedTime");
                }
                let mut extra = match e.extra.take() {
                    Some(Value::Object(x)) => x,
                    _ => Obj::new(),
                };
                extra.extend(p);
                e.extra = as_extra(extra);
            }
            None => self.turn_usage = Some((turn, p)),
        }
    }

    fn chunk(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        mut p: Obj,
    ) {
        let op = take_str(&mut p, "operationType").unwrap_or_default();
        let text = self.content(line, &mut p);
        if op == "Summary" {
            self.open = None;
            let kind = EntryKind::Compaction(Compaction {
                summary: Some(text),
                ..Default::default()
            });
            return self.push(id, ts, line, turn, p, kind);
        }
        let signed = ["reasoningSignature", "reasoningRedactedContent"]
            .iter()
            .any(|k| {
                p.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            });
        // Reasoning the provider keeps to itself is written as `...` with its signature.
        let redacted = op == "Reasoning" && signed && text == "...";
        let message = self.assistant(id, ts, line, turn);
        if redacted {
            message.parts.push(Part::Reasoning {
                text: None,
                encrypted: true,
            });
            return;
        }
        match (op.as_str(), message.parts.last_mut()) {
            (
                "Reasoning",
                Some(Part::Reasoning {
                    text: Some(t),
                    encrypted,
                }),
            ) => {
                t.push_str(&text);
                *encrypted |= signed;
            }
            ("Reasoning", _) => message.parts.push(Part::Reasoning {
                text: Some(text),
                encrypted: signed,
            }),
            (_, Some(Part::Text { text: t })) => t.push_str(&text),
            _ => message.parts.push(Part::Text { text }),
        }
    }

    fn call(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        mut p: Obj,
    ) {
        let call_id = take_str(&mut p, "toolCallId").unwrap_or_default();
        let state = take_str(&mut p, "status");
        if Entry::find_call(&mut self.entries, &call_id).is_none() {
            let name = take_str(&mut p, "toolName")
                .or_else(|| take_str(&mut p, "actionType"))
                .unwrap_or_default();
            let input = p.remove("args").unwrap_or(Value::Null);
            let tool = map_tool(&name, &input);
            let mut call = ToolCall::new(call_id.clone(), name, stripped(input), tool);
            call.started_at = ts;
            self.assistant(id, ts, line, turn)
                .parts
                .push(Part::ToolCall(call));
        }
        let Some(call) = Entry::find_call(&mut self.entries, &call_id) else {
            return;
        };
        match state.as_deref() {
            Some("denied") => call.status = ToolStatus::Rejected,
            Some("failed") if call.status == ToolStatus::Pending => call.status = ToolStatus::Error,
            _ => {}
        }
        call.status_detail = state;
    }

    fn result(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        mut p: Obj,
    ) {
        let call_id = take_str(&mut p, "toolCallId").unwrap_or_default();
        let text = self.content(line, &mut p);
        let success = p.remove("success").and_then(|s| s.as_bool());
        let duration_ms = take_u64(&mut p, "durationMs");
        let mut output = ToolOutput {
            text,
            ..Default::default()
        };
        for mut image in take_array(&mut p, "images").into_iter().filter_map(obj) {
            output.attachments.push(Media {
                mime: take_str(&mut image, "mimeType"),
                bytes: take_str(&mut image, "data").map(|d| base64_len(&d)),
                ..Default::default()
            });
        }
        // No `success` is no verdict: Ok, unless a shell's exit code says otherwise below.
        let mut status = match success {
            Some(false) => ToolStatus::Error,
            _ => ToolStatus::Ok,
        };
        let Some(call) = Entry::find_call(&mut self.entries, &call_id) else {
            output.data = as_extra(p);
            let part = Part::ToolResult(ToolResult {
                call_id,
                status,
                status_detail: None,
                output,
            });
            self.open = None;
            let message = Message::new(Role::User, Origin::Tool, vec![part]);
            return self.push(id, ts, line, turn, Obj::new(), EntryKind::Message(message));
        };
        if call.status == ToolStatus::Rejected {
            status = ToolStatus::Rejected;
        } else {
            // A running state (`executing`) is not the outcome; the result is.
            call.status_detail = None;
        }
        if let Tool::Shell(_) = call.tool {
            let mut shell = shell_result(&output.text);
            shell.duration_ms = duration_ms;
            if success.is_none() && shell.failed() && status == ToolStatus::Ok {
                status = ToolStatus::Error;
            }
            output.shell = Some(shell);
        } else if let Some(d) = duration_ms {
            p.insert("durationMs".into(), d.into());
        }
        output.data = as_extra(p);
        call.status = status;
        call.ended_at = ts;
        call.output = Some(output);
    }
}

fn obj(v: Value) -> Option<Obj> {
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A record this crate does not model; its keys move into the entry, leaving `p` empty.
fn other(kind: String, p: &mut Obj) -> EntryKind {
    EntryKind::Other(Other {
        kind,
        data: stripped(Value::Object(std::mem::take(p))),
    })
}

/// `Output:\n<combined output>\n\nExit Code: N`; `-1` means the command never ran.
fn shell_result(text: &str) -> ShellResult {
    let parsed = text.strip_prefix("Output:\n").and_then(|rest| {
        let (out, code) = rest.rsplit_once("\n\nExit Code: ")?;
        Some((out, code.trim().parse::<i32>().ok()?))
    });
    match parsed {
        Some((out, code)) => ShellResult {
            exit_code: Some(code).filter(|c| *c != -1),
            stdout: Some(out.to_string()).filter(|o| !o.is_empty()),
            ..Default::default()
        },
        None => ShellResult {
            stdout: Some(text.to_string()).filter(|o| !o.is_empty()),
            ..Default::default()
        },
    }
}

/// Typed view of a Kiro tool call; a name it does not know stays `Other`.
fn map_tool(name: &str, args: &Value) -> Tool {
    typed(name, args)
        .or_else(|| mcp_tool(name))
        .unwrap_or(Tool::Other)
}

fn typed(name: &str, args: &Value) -> Option<Tool> {
    let text = |keys: &[&str]| str_field(args, keys);
    let path = || text(&["path", "filePath", "file_path"]);
    Some(match name {
        "execute_bash" | "execute_pwsh" => Tool::Shell(Shell {
            command: text(&["command"])?,
            background: crate::util::bool_field(args, &["run_in_background"]),
            description: text(&["description"]),
            ..Default::default()
        }),
        "read_file" => Tool::Read {
            path: path()?,
            offset: crate::util::u64_field(args, &["start_line", "startLine", "offset"]),
            limit: crate::util::u64_field(args, &["limit"]),
        },
        "fs_write" | "fs_append" => Tool::Write {
            path: path()?,
            content: text(&["text", "content"]),
        },
        "str_replace" => Tool::Edit {
            path: path()?,
            edits: vec![TextEdit {
                old: text(&["oldStr"])?,
                new: text(&["newStr"]).unwrap_or_default(),
                replace_all: crate::util::bool_field(args, &["replace_all"]),
            }],
        },
        "grep_search" => Tool::Search {
            pattern: text(&["query", "pattern"])?,
            path: text(&["path"]),
            glob: text(&["includePattern"]),
        },
        "file_search" => Tool::Glob {
            pattern: text(&["query", "pattern"])?,
            path: text(&["path"]),
        },
        "list_directory" => Tool::List { path: path() },
        "web_fetch" => Tool::WebFetch {
            url: text(&["url"]),
            prompt: None,
        },
        "web_search" => Tool::WebSearch {
            query: text(&["query"]),
        },
        "invoke_sub_agent" => Tool::Task {
            description: text(&["explanation", "description"]),
            prompt: text(&["prompt"]),
            agent_type: text(&["subAgentName", "agentName", "name"]),
            name: None,
        },
        _ => return None,
    })
}
