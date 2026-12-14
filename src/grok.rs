//! Grok Build sessions. 2.x keeps a SQLite store per session (see `store`); 1.x writes
//! `~/.grok/sessions/<url-encoded cwd>/<id>/updates.jsonl` with the session's `summary.json` beside it.
//!
//! `updates.jsonl` is the Agent Client Protocol update stream the CLI replays on resume: each
//! line is `{timestamp, method, params: {sessionId, update: {sessionUpdate, ...}, _meta}}` (older
//! lines are the bare `params`). Message and thought chunks of one kind in a row are one message;
//! a `tool_call` opens a call and its `tool_call_update` lines fill it in. A shell result's exit
//! code is in `rawOutput.exit_code`; Grok marks a non-zero exit `completed`, so the status comes
//! from the code. `turn_completed` lines (xAI's own updates) end a turn and carry its usage.

use crate::util::{
    Obj, as_extra, json_lines, mcp_tool, str_field, stripped, take_bool, take_i64, take_obj,
    take_str, take_u64, take_with, ts_ms, u64_field,
};
use crate::{
    Agent, Compaction, Entry, EntryKind, Error, FileChange, FileOp, Git, Media, Message, Origin,
    Other, ParentLink, Part, Result, Rewind, Role, Session, Settings, Shell, ShellResult, Source,
    TextEdit, Tool, ToolCall, ToolOutput, ToolStatus, Turn, Usage, Warning,
};
use serde_json::Value;
use std::io::BufRead;
use std::path::Path;

mod store;

pub(crate) use store::FILE as STORE;

/// Parse a Grok Build session: a 2.x `session.sqlite` store (or a 2.x hook transcript, read
/// through its store), else a 1.x `updates.jsonl` with `summary.json` beside it.
pub(crate) fn parse_reader(reader: impl BufRead, source: Source) -> Result<Session> {
    if let Source::File { path } = &source {
        if path.file_name().is_some_and(|n| n == STORE) {
            return store::parse(path);
        }
        if let Some(db) = store::store_of_transcript(path) {
            return store::parse(&db);
        }
    }
    let mut build = Build::default();
    for item in json_lines(reader) {
        let (line, parsed) = item?;
        match parsed {
            Ok(Value::Object(record)) => build.record(line, record),
            Ok(_) => build.warn(line, "not a JSON object".into()),
            Err(e) => build.warn(line, e),
        }
    }
    let dir = match &source {
        Source::File { path } => path.parent().map(Path::to_path_buf),
        Source::Sqlite { .. } => None,
    };
    let mut summary = dir
        .as_ref()
        .and_then(|d| std::fs::read(d.join("summary.json")).ok())
        .and_then(|b| serde_json::from_slice::<Obj>(&b).ok())
        .unwrap_or_default();
    let mut info = take_obj(&mut summary, "info").unwrap_or_default();
    let id = take_str(&mut info, "id")
        .or_else(|| build.session_id.clone())
        .or_else(|| {
            let name = dir.as_ref()?.file_name()?.to_str()?;
            Some(name.to_string())
        })
        .ok_or_else(|| Error::NotASession("no grok session id".into()))?;
    let mut session = Session::new(Agent::Grok, id, source, "grok-acp");
    session.cwd = take_str(&mut info, "cwd");
    session.title = take_str(&mut summary, "generated_title").filter(|t| !t.is_empty());
    session.started_at = take_with(&mut summary, "created_at", ts_ms);
    session.updated_at = take_with(&mut summary, "updated_at", ts_ms);
    session.parent = take_str(&mut summary, "parent_session_id").map(|p| ParentLink {
        session_id: p,
        call_id: None,
        agent_type: summary
            .get("session_kind")
            .and_then(Value::as_str)
            .map(str::to_string),
    });
    let git = Git {
        branch: take_str(&mut summary, "head_branch"),
        commit: take_str(&mut summary, "head_commit"),
        remote: summary
            .get("git_remotes")
            .and_then(|r| r.as_array()?.first()?.as_str().map(str::to_string)),
    };
    if git != Git::default() {
        session.git = Some(git);
    }
    if session.models.is_empty() {
        session
            .models
            .extend(take_str(&mut summary, "current_model_id"));
    }
    if !info.is_empty() {
        summary.insert("info".into(), Value::Object(info));
    }
    session.extra = as_extra(summary);
    // A subagent's first prompt comes from the agent that spawned it; a fork's is the person's.
    let mut first_prompt = session
        .parent
        .as_ref()
        .is_some_and(|p| p.agent_type.as_deref() == Some("subagent"));
    for entry in &mut build.entries {
        if let EntryKind::Message(m) = &mut entry.kind {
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
    }
    session.entries = build.entries;
    session.warnings = build.warnings;
    let models = std::mem::take(&mut session.models);
    let mut session = session.finish();
    for m in models {
        if !session.models.contains(&m) {
            session.models.push(m);
        }
    }
    Ok(session)
}

#[derive(Default)]
struct Build {
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
    session_id: Option<String>,
    /// The model the last prompt was sent to (`_meta.modelId` of a user chunk).
    model: Option<String>,
    /// Index of the message that chunks of the current run append to.
    open: Option<(usize, &'static str)>,
    /// `promptIndex` and hidden flag of the open user run: chunks of another prompt start a new message.
    user_key: (Option<u64>, bool),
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
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        extra: Obj,
        kind: EntryKind,
    ) {
        self.entries.push(Entry {
            ts,
            line: Some(line),
            turn_id: turn,
            extra: as_extra(extra),
            ..Entry::new(kind)
        });
    }

    fn record(&mut self, line: usize, mut r: Obj) {
        let seconds = take_i64(&mut r, "timestamp").map(|s| s.saturating_mul(1000));
        let micros = take_i64(&mut r, "timestamp_us").map(|u| u / 1000);
        let mut params = match r.remove("params") {
            Some(Value::Object(p)) => p,
            _ => r,
        };
        if let Some(id) = take_str(&mut params, "sessionId") {
            self.session_id.get_or_insert(id);
        }
        let Some(mut update) = take_obj(&mut params, "update") else {
            return self.warn(line, "no update".into());
        };
        let mut meta = take_obj(&mut params, "_meta").unwrap_or_default();
        let ts = micros
            .or_else(|| meta.get("agentTimestampMs").and_then(Value::as_i64))
            .or(seconds);
        let turn = take_str(&mut meta, "promptId");
        let kind = take_str(&mut update, "sessionUpdate").unwrap_or_default();
        match kind.as_str() {
            "user_message_chunk" => self.user_chunk(ts, line, update),
            "agent_message_chunk" | "agent_thought_chunk" => {
                self.agent_chunk(ts, line, turn, kind == "agent_thought_chunk", update)
            }
            "tool_call" | "tool_call_update" => self.tool(ts, line, turn, update),
            _ => {
                self.open = None;
                self.event(ts, line, turn, kind, update);
            }
        }
    }

    fn user_chunk(&mut self, ts: Option<i64>, line: usize, mut update: Obj) {
        let mut meta = take_obj(&mut update, "_meta").unwrap_or_default();
        if let Some(model) = take_str(&mut meta, "modelId") {
            self.model = Some(model);
        }
        let hidden = take_bool(&mut meta, "hideFromScrollback");
        let part = content_part(update.remove("content"));
        let index = take_u64(&mut meta, "promptIndex");
        let key = (index, hidden);
        let same_prompt = std::mem::replace(&mut self.user_key, key) == key;
        if let (Some((i, "user")), true) = (self.open, same_prompt) {
            if let EntryKind::Message(m) = &mut self.entries[i].kind {
                append(&mut m.parts, part);
                return;
            }
        }
        let (origin, kind) = if hidden {
            (Origin::Context, Some("hidden".to_string()))
        } else {
            (Origin::Human, None)
        };
        let message = Message {
            kind,
            ..Message::new(Role::User, origin, part.into_iter().collect())
        };
        if let Some(i) = index {
            meta.insert("promptIndex".into(), i.into());
        }
        update.extend(meta);
        self.push(ts, line, None, update, EntryKind::Message(message));
        self.open = Some((self.entries.len() - 1, "user"));
    }

    /// The assistant message of the current run, opened when the last record was not part of one.
    fn assistant(&mut self, ts: Option<i64>, line: usize, turn: Option<String>) -> &mut Message {
        if !matches!(self.open, Some((_, "assistant"))) {
            let message = Message {
                model: self.model.clone(),
                ..Message::new(Role::Assistant, Origin::Model, Vec::new())
            };
            self.push(ts, line, turn, Obj::new(), EntryKind::Message(message));
            self.open = Some((self.entries.len() - 1, "assistant"));
        }
        let i = self.open.map_or(0, |(i, _)| i);
        match &mut self.entries[i].kind {
            EntryKind::Message(m) => m,
            _ => unreachable!("an open run is always a message"),
        }
    }

    fn agent_chunk(
        &mut self,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        thought: bool,
        mut update: Obj,
    ) {
        let text = update
            .remove("content")
            .and_then(|c| str_field(&c, &["text"]))
            .unwrap_or_default();
        let message = self.assistant(ts, line, turn);
        match (thought, message.parts.last_mut()) {
            (true, Some(Part::Reasoning { text: Some(t), .. })) => t.push_str(&text),
            (false, Some(Part::Text { text: t })) => t.push_str(&text),
            (true, _) => message.parts.push(Part::Reasoning {
                text: Some(text),
                encrypted: false,
            }),
            (false, _) => message.parts.push(Part::Text { text }),
        }
    }

    fn tool(&mut self, ts: Option<i64>, line: usize, turn: Option<String>, mut u: Obj) {
        let id = take_str(&mut u, "toolCallId").unwrap_or_default();
        if Entry::find_call(&mut self.entries, &id).is_none() {
            let mut meta = take_obj(&mut u, "_meta").unwrap_or_default();
            let x = take_obj(&mut meta, "x.ai/tool").unwrap_or_default();
            let name = str_field(&Value::Object(x.clone()), &["name"])
                .or_else(|| u.get("title").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            let mut input = u.remove("rawInput").unwrap_or(Value::Null);
            if let Value::Object(m) = &mut input {
                m.remove("variant");
            }
            let kind = str_field(&Value::Object(x), &["kind"])
                .or_else(|| u.get("kind").and_then(Value::as_str).map(str::to_string));
            let tool = map_tool(&name, kind.as_deref(), &input);
            let mut call = ToolCall::new(id.clone(), name, stripped(input), tool);
            call.started_at = ts;
            self.assistant(ts, line, turn)
                .parts
                .push(Part::ToolCall(call));
        }
        u.remove("rawInput");
        u.remove("_meta");
        let Some(call) = Entry::find_call(&mut self.entries, &id) else {
            return;
        };
        let status = take_str(&mut u, "status");
        let output = call.output.get_or_insert_with(ToolOutput::default);
        let mut data = match output.data.take() {
            Some(Value::Object(d)) => d,
            _ => Obj::new(),
        };
        for block in crate::util::take_array(&mut u, "content") {
            match block.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    let path = str_field(&block, &["path"]).unwrap_or_default();
                    let created = block.get("oldText").is_none_or(Value::is_null);
                    let op = if created { FileOp::Add } else { FileOp::Update };
                    if !output.files.iter().any(|f| f.path == path) {
                        output.files.push(FileChange::new(path, op));
                    }
                }
                _ => {
                    let text = block
                        .get("content")
                        .and_then(|c| str_field(c, &["text"]))
                        .unwrap_or_default();
                    // The start update repeats the description; the final one is the result.
                    if status.is_some() {
                        output.text = text;
                    }
                }
            }
        }
        if let Some(Value::Object(mut raw)) = u.remove("rawOutput") {
            if let Tool::Shell(_) = call.tool {
                output.shell = Some(shell_result(&mut raw));
                if let Some(text) = take_str(&mut raw, "output_for_prompt") {
                    if output.text.is_empty() {
                        output.text = text;
                    }
                }
            }
            data.insert("rawOutput".into(), stripped(Value::Object(raw)));
        }
        data.extend(u);
        output.data = as_extra(data);
        if status.as_deref() == Some("failed") {
            // An update before the result carries the proposed diff; a failed call changed nothing.
            output.files.clear();
        }
        let failed = output.shell.as_ref().is_some_and(ShellResult::failed);
        let produced =
            !output.text.is_empty() || output.shell.is_some() || !output.files.is_empty();
        if !produced && output.data.is_none() {
            call.output = None;
        }
        call.status = match status.as_deref() {
            Some("completed") if failed => ToolStatus::Error,
            Some("completed") => ToolStatus::Ok,
            Some("failed") => ToolStatus::Error,
            _ => call.status,
        };
        if status
            .as_deref()
            .is_some_and(|s| s == "completed" || s == "failed")
        {
            call.ended_at = ts;
        }
    }

    /// xAI updates and the ACP kinds that are not messages.
    fn event(
        &mut self,
        ts: Option<i64>,
        line: usize,
        turn: Option<String>,
        kind: String,
        mut u: Obj,
    ) {
        let entry = match kind.as_str() {
            "turn_completed" => {
                let usage = take_obj(&mut u, "usage").map(prompt_usage);
                if let Some(usage) = usage {
                    let last = self
                        .entries
                        .iter_mut()
                        .rev()
                        .find_map(|e| match &mut e.kind {
                            EntryKind::Message(m) if m.role == Role::Assistant => Some(m),
                            _ => None,
                        });
                    match last {
                        Some(m) if m.usage.is_none() => m.usage = Some(usage),
                        _ => {
                            u.insert(
                                "usage".into(),
                                serde_json::to_value(usage).unwrap_or_default(),
                            );
                        }
                    }
                }
                let stop = take_str(&mut u, "stop_reason");
                let status = match stop.as_deref() {
                    Some("end_turn") | Some("max_tokens") | Some("max_turn_requests") => {
                        "completed"
                    }
                    Some("cancelled") => "interrupted",
                    Some(_) => "failed",
                    None => "completed",
                };
                EntryKind::Turn(Turn {
                    status: Some(status.into()),
                    duration_ms: take_u64(&mut u, "elapsed_ms"),
                    error: take_str(&mut u, "error_kind")
                        .or_else(|| stop.clone().filter(|_| status == "failed")),
                    ..Default::default()
                })
            }
            "model_changed" => {
                let model = str_field(&Value::Object(u.clone()), &["model_id", "modelId", "model"]);
                if let Some(m) = &model {
                    self.model = Some(m.clone());
                }
                EntryKind::Settings(Settings {
                    model,
                    ..Default::default()
                })
            }
            "compaction_checkpoint" => EntryKind::Compaction(Compaction {
                summary: take_str(&mut u, "summary"),
                ..Default::default()
            }),
            "rewind_marker" => EntryKind::Rewind(Rewind::default()),
            "subagent_spawned" => {
                let child = take_str(&mut u, "child_session_id");
                let spawner = self
                    .entries
                    .iter_mut()
                    .rev()
                    .find_map(|e| match &mut e.kind {
                        EntryKind::Message(m) => m.parts.iter_mut().rev().find_map(|p| match p {
                            Part::ToolCall(c)
                                if matches!(c.tool, Tool::Task { .. })
                                    && c.child_session.is_none() =>
                            {
                                Some(c)
                            }
                            _ => None,
                        }),
                        _ => None,
                    });
                if let (Some(call), Some(child)) = (spawner, &child) {
                    call.child_session = Some(child.clone());
                }
                if let Some(child) = child {
                    u.insert("child_session_id".into(), Value::String(child));
                }
                let data = stripped(Value::Object(std::mem::take(&mut u)));
                EntryKind::Other(Other { kind, data })
            }
            _ => {
                let data = stripped(Value::Object(std::mem::take(&mut u)));
                EntryKind::Other(Other { kind, data })
            }
        };
        self.push(ts, line, turn, u, entry);
    }
}

/// A content block: text, or an image kept by its type and size.
fn content_part(v: Option<Value>) -> Option<Part> {
    let v = v?;
    match v.get("type").and_then(Value::as_str) {
        Some("text") => Some(Part::Text {
            text: str_field(&v, &["text"]).unwrap_or_default(),
        }),
        Some("image") => Some(Part::Attachment(Media {
            mime: str_field(&v, &["mimeType"]),
            bytes: str_field(&v, &["data"]).map(|d| crate::util::base64_len(&d)),
            url: str_field(&v, &["uri"]),
            name: None,
        })),
        Some(other) => Some(Part::Other {
            kind: other.to_string(),
            data: stripped(v),
        }),
        None => None,
    }
}

/// Add a chunk to a message: text continues the last text part.
fn append(parts: &mut Vec<Part>, part: Option<Part>) {
    match (parts.last_mut(), part) {
        (Some(Part::Text { text }), Some(Part::Text { text: more })) => text.push_str(&more),
        (_, Some(part)) => parts.push(part),
        (_, None) => {}
    }
}

/// `rawOutput` of a shell call: `{exit_code, output_for_prompt, signal, timed_out, ...}`. The
/// raw byte array `output` is dropped; `output_for_prompt` is the same text.
fn shell_result(raw: &mut Obj) -> ShellResult {
    raw.remove("output");
    ShellResult {
        exit_code: take_with(raw, "exit_code", Value::as_i64).and_then(|c| i32::try_from(c).ok()),
        stdout: raw
            .get("output_for_prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        timed_out: take_bool(raw, "timed_out"),
        signal: take_str(raw, "signal"),
        ..Default::default()
    }
}

/// `turn_completed.usage`: `inputTokens` is the whole prompt, cache reads and writes included.
fn prompt_usage(u: Obj) -> Usage {
    let v = Value::Object(u);
    let n = |k: &str| u64_field(&v, &[k]).unwrap_or(0);
    let (cache_read, cache_write) = (n("cachedReadTokens"), n("cacheCreationTokens"));
    let incomplete = v.get("usageIsIncomplete").and_then(Value::as_bool) == Some(true);
    Usage {
        input: n("inputTokens").saturating_sub(cache_read.saturating_add(cache_write)),
        output: n("outputTokens"),
        reasoning: n("reasoningTokens"),
        cache_read,
        cache_write,
        cost_usd: u64_field(&v, &["costUsdTicks"])
            .filter(|_| !incomplete)
            .map(|t| t as f64 / 1e10),
    }
}

/// Typed view of a Grok Build tool call, by its name and then by the ACP `kind`.
fn map_tool(name: &str, kind: Option<&str>, args: &Value) -> Tool {
    typed(name, kind, args)
        .or_else(|| mcp_tool(name))
        .unwrap_or(Tool::Other)
}

fn typed(name: &str, kind: Option<&str>, args: &Value) -> Option<Tool> {
    let text = |keys: &[&str]| str_field(args, keys);
    let path = || text(&["target_file", "file_path", "path"]);
    Some(match (name, kind) {
        // 2.x writes the Cursor tool names (`Shell`, `Read`, `StrReplace`, `Write`, `Grep`, `Glob`, ...).
        ("run_terminal_cmd" | "bash" | "Shell", _) | (_, Some("execute")) => Tool::Shell(Shell {
            command: text(&["command"])?,
            timeout_ms: u64_field(args, &["timeout"]),
            background: crate::util::bool_field(args, &["run_in_background"]),
            description: text(&["description"]),
            ..Default::default()
        }),
        ("read_file" | "Read", _) | (_, Some("read")) => Tool::Read {
            path: path()?,
            offset: u64_field(args, &["offset"]),
            limit: u64_field(args, &["limit"]),
        },
        ("search_replace" | "StrReplace", _) => Tool::Edit {
            path: path()?,
            edits: vec![TextEdit {
                old: text(&["old_string"])?,
                new: text(&["new_string"])?,
                replace_all: crate::util::bool_field(args, &["replace_all"]),
            }],
        },
        ("write" | "write_file" | "Write", _) => Tool::Write {
            path: path()?,
            content: text(&["content", "contents"]),
        },
        ("grep" | "Grep", _) => Tool::Search {
            pattern: text(&["pattern", "query"])?,
            path: text(&["path"]),
            glob: text(&["glob", "include"]),
        },
        ("list_dir" | "List" | "LS", _) => Tool::List {
            path: text(&["path", "target_directory"]),
        },
        ("web_search" | "WebSearch", _) => Tool::WebSearch {
            query: text(&["query"]),
        },
        ("web_fetch" | "Fetch" | "WebFetch", _) | (_, Some("fetch")) => Tool::WebFetch {
            url: text(&["url"]),
            prompt: text(&["prompt"]),
        },
        ("spawn_subagent" | "Task", _) => Tool::Task {
            description: text(&["description"]),
            prompt: text(&["prompt"]),
            agent_type: text(&["subagent_type"]),
            name: None,
        },
        ("Glob", _) => Tool::Glob {
            pattern: text(&["glob_pattern", "pattern"])?,
            path: text(&["target_directory", "path"]),
        },
        _ => return None,
    })
}
