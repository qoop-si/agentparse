//! Pi sessions (`~/.pi/agent/sessions/--<cwd>--/<timestamp>_<id>.jsonl`).
//!
//! A file is a `session` header and entries that form a tree through `id`/`parentId`. The last
//! entry is the leaf Pi resumes from, so the timeline is the leaf and its ancestors, root first;
//! entries on abandoned branches are only counted (`Session.extra.off_branch_entries`). A
//! version 1 file has no ids and is read in file order. A `toolResult` message folds into the
//! call it answers; a shell call's exit code comes from the status line Pi appends to its
//! output (`Command exited with code 3`), the only place Pi records it.

use crate::util::{
    Obj, as_extra, base64_len, diff_stat, json_lines, mcp_tool, str_field, stripped, take_bool,
    take_i64, take_obj, take_str, take_u64, take_with, ts_ms, u64_field,
};
use crate::{
    Agent, Compaction, Entry, EntryKind, Error, ErrorInfo, FileChange, FileOp, Media, Message,
    Origin, Other, Part, Result, Role, Session, Settings, Shell, ShellResult, Source, TextEdit,
    Tool, ToolCall, ToolOutput, ToolResult, ToolStatus, Usage, Warning,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;

/// Parse a Pi session file.
pub(crate) fn parse_reader(reader: impl BufRead, source: Source) -> Result<Session> {
    let mut header: Option<Obj> = None;
    let mut records = Vec::new();
    let mut warnings = Vec::new();
    for item in json_lines(reader) {
        let (line, parsed) = item?;
        match parsed {
            Ok(Value::Object(m)) if header.is_none() && is_header(&m) => header = Some(m),
            Ok(Value::Object(m)) => records.push((line, m)),
            Ok(_) => warnings.push(warn(line, "not a JSON object".into())),
            Err(e) => warnings.push(warn(line, e)),
        }
    }
    let not_a_session = || Error::NotASession("no pi session header with an id".into());
    let mut header = header.ok_or_else(not_a_session)?;
    let id = take_str(&mut header, "id").ok_or_else(not_a_session)?;
    let version = take_u64(&mut header, "version").unwrap_or(1);
    header.remove("type");

    let total = records.len();
    let active = active_branch(records, &mut warnings);
    let mut build = Build::default();
    for (line, record) in active.iter().cloned() {
        build.record(line, record);
    }
    let mut session = Session::new(Agent::Pi, id, source, &format!("pi-v{version}"));
    session.cwd = take_str(&mut header, "cwd");
    session.started_at = take_with(&mut header, "timestamp", ts_ms);
    session.title = build.title.take();
    let off_branch = total - active.len();
    if off_branch > 0 {
        header.insert("off_branch_entries".into(), json!(off_branch));
    }
    // `parentSession` (the file a `/fork` or `/clone` started from) and anything newer.
    session.extra = as_extra(header);
    for entry in &mut build.entries {
        if let EntryKind::Message(m) = &mut entry.kind {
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
    session.warnings = warnings;
    session.warnings.extend(build.warnings);
    let mut session = session.finish();
    // Usage entries and tools' nested model work count toward Pi's own session totals.
    session.usage.add(&build.side_usage);
    Ok(session)
}

/// `{"type":"session","id":...}`: the first line of every Pi session file.
pub(crate) fn is_header(m: &Obj) -> bool {
    m.get("type").and_then(Value::as_str) == Some("session")
        && m.get("id").is_some_and(Value::is_string)
        && !m.contains_key("payload")
}

/// The leaf (last entry with an id) and its ancestors, root first. A file with no ids at all
/// (version 1) keeps file order; entries without an id in a tree file are off the branch. A chain
/// whose parent is missing ends there with a warning.
fn active_branch(records: Vec<(usize, Obj)>, warnings: &mut Vec<Warning>) -> Vec<(usize, Obj)> {
    let id = |m: &Obj| m.get("id").and_then(Value::as_str).map(str::to_string);
    if records.iter().all(|(_, m)| id(m).is_none()) {
        return records;
    }
    let index: HashMap<String, usize> = records
        .iter()
        .enumerate()
        .filter_map(|(i, (_, m))| Some((id(m)?, i)))
        .collect();
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut at = records.iter().rposition(|(_, m)| id(m).is_some());
    while let Some(i) = at.filter(|i| seen.insert(*i)) {
        chain.push(i);
        let (line, record) = &records[i];
        let parent = record.get("parentId").and_then(Value::as_str);
        at = parent.and_then(|p| index.get(p).copied());
        if let (Some(p), None) = (parent, at) {
            let message =
                format!("parent entry {p} is missing, earlier history is not on the branch");
            warnings.push(warn(*line, message));
        }
    }
    chain.reverse();
    let mut records: Vec<Option<(usize, Obj)>> = records.into_iter().map(Some).collect();
    chain
        .into_iter()
        .filter_map(|i| records[i].take())
        .collect()
}

fn warn(line: usize, message: String) -> Warning {
    Warning {
        line: Some(line),
        message,
    }
}

#[derive(Default)]
struct Build {
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
    title: Option<String>,
    /// Usage outside messages and compactions: `usage` entries, tools' nested model work.
    side_usage: Usage,
}

impl Build {
    fn push(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        rest: Obj,
        kind: EntryKind,
    ) {
        self.entries.push(Entry {
            id,
            ts,
            line: Some(line),
            extra: as_extra(rest),
            ..Entry::new(kind)
        });
    }

    fn record(&mut self, line: usize, mut r: Obj) {
        let ty = take_str(&mut r, "type").unwrap_or_default();
        let id = take_str(&mut r, "id");
        r.remove("parentId");
        let ts = take_with(&mut r, "timestamp", ts_ms);
        let kind = match ty.as_str() {
            "message" => {
                let Some(m) = take_obj(&mut r, "message") else {
                    self.warnings
                        .push(warn(line, "message entry without a message".into()));
                    return;
                };
                return self.message(id, ts, line, m, r);
            }
            "model_change" => EntryKind::Settings(Settings {
                model: take_str(&mut r, "modelId"),
                ..Default::default()
            }),
            "thinking_level_change" => EntryKind::Settings(Settings {
                effort: take_str(&mut r, "thinkingLevel"),
                ..Default::default()
            }),
            "compaction" => EntryKind::Compaction(Compaction {
                summary: take_str(&mut r, "summary"),
                tokens_before: take_u64(&mut r, "tokensBefore"),
                usage: take_with(&mut r, "usage", usage),
                ..Default::default()
            }),
            "branch_summary" => EntryKind::Message(Message {
                kind: Some("branch_summary".into()),
                usage: take_with(&mut r, "usage", usage),
                ..Message::new(
                    Role::User,
                    Origin::Summary,
                    text_part(take_str(&mut r, "summary")),
                )
            }),
            "custom_message" => EntryKind::Message(Message {
                kind: take_str(&mut r, "customType"),
                ..Message::new(Role::User, Origin::Context, content(r.remove("content")))
            }),
            _ => {
                if ty == "session_info" {
                    self.title = str_field(&Value::Object(r.clone()), &["name"]);
                }
                if ty == "usage" {
                    if let Some(u) = r.get("usage").and_then(usage) {
                        self.side_usage.add(&u);
                    }
                }
                let kind = EntryKind::Other(Other {
                    kind: ty,
                    data: stripped(Value::Object(r)),
                });
                return self.push(id, ts, line, Obj::new(), kind);
            }
        };
        self.push(id, ts, line, r, kind);
    }

    fn message(&mut self, id: Option<String>, ts: Option<i64>, line: usize, mut m: Obj, rest: Obj) {
        let role = take_str(&mut m, "role").unwrap_or_default();
        let message_ts = take_i64(&mut m, "timestamp");
        let ts = ts.or(message_ts);
        let message = match role.as_str() {
            "user" => Message::new(
                Role::User,
                Origin::Human,
                skill(content(m.remove("content"))),
            ),
            "system" => {
                let mut parts = content(m.remove("content"));
                parts.retain(|p| !matches!(p, Part::Text { text } if text.is_empty()));
                parts.extend(system_sections(m.remove("sections")));
                Message {
                    kind: Some("system".into()),
                    ..Message::new(Role::System, Origin::Context, parts)
                }
            }
            "custom" => Message {
                kind: take_str(&mut m, "customType"),
                ..Message::new(Role::User, Origin::Context, content(m.remove("content")))
            },
            "branchSummary" => Message {
                kind: Some("branch_summary".into()),
                ..Message::new(
                    Role::User,
                    Origin::Summary,
                    text_part(take_str(&mut m, "summary")),
                )
            },
            "assistant" => return self.assistant(id, ts, line, m, rest),
            "toolResult" => return self.tool_result(id, ts, line, m),
            "bashExecution" => return self.bash_execution(id, ts, line, m),
            "compactionSummary" => {
                let kind = EntryKind::Compaction(Compaction {
                    summary: take_str(&mut m, "summary"),
                    tokens_before: take_u64(&mut m, "tokensBefore"),
                    ..Default::default()
                });
                return self.push(id, ts, line, m, kind);
            }
            _ => {
                m.insert("role".into(), Value::String(role.clone()));
                let kind = EntryKind::Other(Other {
                    kind: format!("message:{role}"),
                    data: stripped(Value::Object(m)),
                });
                return self.push(id, ts, line, rest, kind);
            }
        };
        let mut extra = rest;
        extra.extend(m);
        self.push(id, ts, line, extra, EntryKind::Message(message));
    }

    fn assistant(
        &mut self,
        id: Option<String>,
        ts: Option<i64>,
        line: usize,
        mut m: Obj,
        rest: Obj,
    ) {
        let mut parts = content(m.remove("content"));
        for part in &mut parts {
            if let Part::ToolCall(call) = part {
                call.started_at = ts;
            }
        }
        let error = take_str(&mut m, "errorMessage");
        let message = Message {
            model: take_str(&mut m, "model"),
            usage: take_with(&mut m, "usage", usage),
            stop_reason: take_str(&mut m, "stopReason"),
            ..Message::new(Role::Assistant, Origin::Model, parts)
        };
        let stop = message.stop_reason.clone();
        let mut extra = rest;
        extra.extend(m);
        self.push(id, ts, line, extra, EntryKind::Message(message));
        if let Some(message) = error {
            let kind = EntryKind::Error(ErrorInfo {
                kind: stop,
                message,
                ..Default::default()
            });
            self.push(None, ts, line, Obj::new(), kind);
        }
    }

    fn tool_result(&mut self, id: Option<String>, ts: Option<i64>, line: usize, mut m: Obj) {
        let call_id = take_str(&mut m, "toolCallId").unwrap_or_default();
        let is_error = take_bool(&mut m, "isError");
        let duration_ms = take_u64(&mut m, "durationMs");
        if let Some(u) = take_with(&mut m, "usage", usage) {
            self.side_usage.add(&u);
        }
        let (text, attachments) = result_content(m.remove("content"));
        let details = take_obj(&mut m, "details").unwrap_or_default();
        let mut output = ToolOutput {
            text,
            attachments,
            ..Default::default()
        };
        let status = if is_error {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        let Some(call) = Entry::find_call(&mut self.entries, &call_id) else {
            let mut data = details;
            data.extend(m);
            output.data = as_extra(data);
            let part = Part::ToolResult(ToolResult {
                call_id,
                status,
                status_detail: None,
                output,
            });
            let message = Message::new(Role::User, Origin::Tool, vec![part]);
            return self.push(id, ts, line, Obj::new(), EntryKind::Message(message));
        };
        m.remove("toolName");
        let mut details = details;
        output.truncated = details
            .get("truncation")
            .and_then(|t| t.get("truncated"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        output.full_output_path = take_str(&mut details, "fullOutputPath");
        call.status = status;
        call.ended_at = ts;
        match &call.tool {
            Tool::Shell(_) => {
                let (shell, status) = shell_result(&output.text, is_error, duration_ms);
                call.status = status;
                output.shell = Some(shell);
            }
            Tool::Edit { path, .. } => {
                if let Some(patch) = take_str(&mut details, "patch") {
                    details.remove("diff");
                    let (additions, deletions) = diff_stat(&patch);
                    output.files.push(FileChange {
                        diff: Some(patch),
                        additions: Some(additions),
                        deletions: Some(deletions),
                        ..FileChange::new(path.clone(), FileOp::Update)
                    });
                }
            }
            _ => {}
        }
        if let (Some(d), None) = (duration_ms, output.shell.as_ref()) {
            details.insert("durationMs".into(), json!(d));
        }
        details.extend(m);
        output.data = as_extra(details);
        call.output = Some(output);
    }

    /// A `!command` the user ran: a command message holding the shell call and its result.
    fn bash_execution(&mut self, id: Option<String>, ts: Option<i64>, line: usize, mut m: Obj) {
        let command = take_str(&mut m, "command").unwrap_or_default();
        let output = take_str(&mut m, "output").unwrap_or_default();
        let exit_code = take_i64(&mut m, "exitCode").and_then(|c| i32::try_from(c).ok());
        let cancelled = take_bool(&mut m, "cancelled");
        let shell = ShellResult {
            exit_code,
            stdout: Some(output.clone()).filter(|o| !o.is_empty()),
            interrupted: cancelled,
            ..Default::default()
        };
        let status = if cancelled {
            ToolStatus::Interrupted
        } else if shell.failed() || exit_code.is_none() {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        let input = json!({ "command": command });
        let tool = Tool::Shell(Shell {
            command,
            ..Default::default()
        });
        let call_id = id.clone().unwrap_or_else(|| format!("line:{line}"));
        let mut call = ToolCall::new(call_id, "bash".into(), input, tool);
        call.status = status;
        call.started_at = ts;
        call.output = Some(ToolOutput {
            text: output,
            shell: Some(shell),
            truncated: take_bool(&mut m, "truncated"),
            full_output_path: take_str(&mut m, "fullOutputPath"),
            ..Default::default()
        });
        let message = Message {
            kind: Some("bash_execution".into()),
            ..Message::new(Role::User, Origin::Command, vec![Part::ToolCall(call)])
        };
        self.push(id, ts, line, m, EntryKind::Message(message));
    }
}

fn text_part(text: Option<String>) -> Vec<Part> {
    text.map(|text| Part::Text { text }).into_iter().collect()
}

/// A message's `content`: a string, or text, image, thinking and tool call blocks.
/// A skill invocation is `<skill name=.. location=..>\n..\n</skill>\n\n<args>` (agent-session.ts:193 and
/// 2399): the block becomes a `skill` part, the arguments stay the prompt text.
fn skill(mut parts: Vec<Part>) -> Vec<Part> {
    let Some(Part::Text { text }) = parts.first() else {
        return parts;
    };
    let Some(end) = text
        .find("\n</skill>")
        .filter(|_| text.starts_with("<skill name=\""))
    else {
        return parts;
    };
    let block = text[..end + "\n</skill>".len()].to_string();
    let args = text[block.len()..].trim_start_matches('\n').to_string();
    let attr = |key: &str| {
        let start = block.find(&format!("{key}=\""))? + key.len() + 2;
        Some(block[start..start + block[start..].find('"')?].to_string())
    };
    let data = json!({"name": attr("name"), "location": attr("location"), "text": block});
    parts[0] = Part::Other {
        kind: "skill".into(),
        data,
    };
    if !args.is_empty() {
        parts.insert(1, Part::Text { text: args });
    }
    parts
}

/// Pi 1.10 writes the system prompt as named `sections` beside an empty `content`
/// (pi-ai `getSystemMessageText`); a later system message patches sections, `null` removing one.
/// One text part per section, `preamble` first, the rest by name (the JSON order is not kept).
fn system_sections(v: Option<Value>) -> Vec<Part> {
    let Some(Value::Object(mut sections)) = v else {
        return Vec::new();
    };
    let preamble = sections
        .remove("preamble")
        .map(|v| ("preamble".to_string(), v));
    preamble
        .into_iter()
        .chain(sections)
        .map(|(name, v)| match v {
            Value::String(text) => Part::Text { text },
            Value::Null => Part::Text {
                text: format!("Removed system prompt section \"{name}\"."),
            },
            other => Part::Other {
                kind: "system_section".into(),
                data: json!({ "name": name, "value": other }),
            },
        })
        .collect()
}

fn content(v: Option<Value>) -> Vec<Part> {
    let blocks = match v {
        Some(Value::String(text)) => return vec![Part::Text { text }],
        Some(Value::Array(blocks)) => blocks,
        _ => return Vec::new(),
    };
    blocks
        .into_iter()
        .map(|b| {
            let Value::Object(mut b) = b else {
                return Part::Other {
                    kind: "unknown".into(),
                    data: b,
                };
            };
            match b.get("type").and_then(Value::as_str).unwrap_or_default() {
                "text" => Part::Text {
                    text: take_str(&mut b, "text").unwrap_or_default(),
                },
                "image" => Part::Attachment(image(&mut b)),
                "thinking" => {
                    let signed = b
                        .get("thinkingSignature")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    Part::Reasoning {
                        text: take_str(&mut b, "thinking").filter(|t| !t.is_empty()),
                        encrypted: signed || take_bool(&mut b, "redacted"),
                    }
                }
                "toolCall" => {
                    let input = b.remove("arguments").unwrap_or(Value::Null);
                    let name = take_str(&mut b, "name").unwrap_or_default();
                    let tool = map_tool(&name, &input);
                    let id = take_str(&mut b, "id").unwrap_or_default();
                    Part::ToolCall(ToolCall::new(id, name, stripped(input), tool))
                }
                other => Part::Other {
                    kind: other.to_string(),
                    data: stripped(Value::Object(b)),
                },
            }
        })
        .collect()
}

fn image(b: &mut Obj) -> Media {
    Media {
        mime: take_str(b, "mimeType"),
        bytes: take_str(b, "data").map(|d| base64_len(&d)),
        ..Default::default()
    }
}

/// A tool result's text blocks joined, and its images.
fn result_content(v: Option<Value>) -> (String, Vec<Media>) {
    let mut texts = Vec::new();
    let mut media = Vec::new();
    for part in content(v) {
        match part {
            Part::Text { text } => texts.push(text),
            Part::Attachment(m) => media.push(m),
            _ => {}
        }
    }
    (texts.join("\n"), media)
}

/// What a `bash` or `powershell` call did, read from the status line Pi appends to the output.
fn shell_result(text: &str, is_error: bool, duration_ms: Option<u64>) -> (ShellResult, ToolStatus) {
    let body = text.trim_end();
    let (out, status_line) = match body.rsplit_once("\n\n") {
        Some((out, last)) => (out, last),
        None => ("", body),
    };
    let mut shell = ShellResult {
        duration_ms,
        ..Default::default()
    };
    let mut status = if is_error {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    let stdout = if let Some(code) = status_line
        .strip_prefix("Command exited with code ")
        .and_then(|c| c.trim().parse().ok())
    {
        shell.exit_code = Some(code);
        status = if code == 0 { status } else { ToolStatus::Error };
        out
    } else if status_line == "Command aborted" {
        shell.interrupted = true;
        status = ToolStatus::Interrupted;
        out
    } else if status_line.starts_with("Command timed out after ") {
        shell.timed_out = true;
        status = ToolStatus::Error;
        out
    } else if status_line == "Command terminated without an exit code" {
        out
    } else if !is_error {
        shell.exit_code = Some(0);
        body
    } else {
        body
    };
    shell.stdout = Some(stdout.to_string()).filter(|s| !s.is_empty() && s != "(no output)");
    (shell, status)
}

fn usage(v: &Value) -> Option<Usage> {
    let n = |k: &str| u64_field(v, &[k]).unwrap_or(0);
    v.is_object().then(|| Usage {
        input: n("input"),
        output: n("output"),
        reasoning: n("reasoning"),
        cache_read: n("cacheRead"),
        cache_write: n("cacheWrite"),
        cost_usd: v
            .get("cost")
            .and_then(|c| c.get("total"))
            .and_then(Value::as_f64),
    })
}

/// Typed view of a Pi tool call; a name it does not know stays `Other`.
fn map_tool(name: &str, args: &Value) -> Tool {
    typed(name, args)
        .or_else(|| mcp_tool(name))
        .unwrap_or(Tool::Other)
}

fn typed(name: &str, args: &Value) -> Option<Tool> {
    let text = |keys: &[&str]| str_field(args, keys);
    let path = || text(&["path", "file_path"]);
    Some(match name {
        "bash" | "powershell" => Tool::Shell(Shell {
            command: text(&["command"])?,
            timeout_ms: u64_field(args, &["timeout"]).map(|s| s.saturating_mul(1000)),
            ..Default::default()
        }),
        "read" => Tool::Read {
            path: path()?,
            offset: u64_field(args, &["offset"]),
            limit: u64_field(args, &["limit"]),
        },
        "write" => Tool::Write {
            path: path()?,
            content: text(&["content"]),
        },
        "edit" => {
            let edit = |e: &Value| {
                Some(TextEdit {
                    old: str_field(e, &["oldText"])?,
                    new: str_field(e, &["newText"])?,
                    replace_all: false,
                })
            };
            // Older Pi took one `oldText`/`newText` pair at the top level.
            let edits = match args.get("edits").and_then(Value::as_array) {
                Some(list) => list.iter().filter_map(edit).collect(),
                None => edit(args).into_iter().collect(),
            };
            Tool::Edit {
                path: path()?,
                edits,
            }
        }
        "ls" => Tool::List { path: path() },
        "find" => Tool::Glob {
            pattern: text(&["pattern"])?,
            path: path(),
        },
        "grep" => Tool::Search {
            pattern: text(&["pattern"])?,
            path: path(),
            glob: text(&["glob"]),
        },
        _ => return None,
    })
}
