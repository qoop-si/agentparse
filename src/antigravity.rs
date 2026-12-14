//! Antigravity CLI (`agy`) conversations
//! (`~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`).
//!
//! One line per settled step: `{step_index, source, type, status, created_at, content?,
//! thinking?, tool_calls?, error?, input_tokens?, cache_read_tokens?, output_tokens?}`. A
//! `PLANNER_RESPONSE` step is a model turn; its calls carry no id, and the K steps after one with
//! K calls (source `MODEL`, any other type) are their results in order. A shell result's text
//! says `Command exited with code N.` and holds the output after `Command output:`.
//!
//! `transcript.jsonl` is the same stream with long strings cut and call arguments written as JSON
//! text; `transcript_full.jsonl` is preferred where both exist. A rewind makes `step_index` go
//! back; entries stay in file order.

use crate::util::{
    Obj, as_extra, json_lines, mcp_tool, rfc3339_ms, str_field, stripped, take_array, take_str,
    take_u64, take_with, ts_ms, u64_field,
};
use crate::{
    Agent, Entry, EntryKind, Error, ErrorInfo, Message, Origin, Other, Part, ProcessAction, Result,
    Role, Session, Shell, ShellResult, Source, TextEdit, Tool, ToolCall, ToolOutput, ToolResult,
    ToolStatus, Turn, Usage, Warning,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::BufRead;
use std::path::Path;

/// The file name of the untruncated transcript.
pub(crate) const FULL: &str = "transcript_full.jsonl";

/// Parse an Antigravity transcript.
pub(crate) fn parse_reader(reader: impl BufRead, source: Source) -> Result<Session> {
    let path = match &source {
        Source::File { path } => path.clone(),
        Source::Sqlite { path, .. } => path.clone(),
    };
    // A transcript copied out of its brain folder keeps its file stem as the id.
    let id = conversation_id(&path)
        .or_else(|| Some(path.file_stem()?.to_str()?.to_string()))
        .ok_or_else(|| Error::NotASession(path.display().to_string()))?;
    let full = path.file_name() == Some(FULL.as_ref());
    let mut build = Build {
        full,
        ..Default::default()
    };
    for item in json_lines(reader) {
        let (line, parsed) = item?;
        match parsed {
            Ok(Value::Object(step)) => build.step(line, step),
            Ok(_) => build.warn(line, "not a JSON object".into()),
            Err(e) => build.warn(line, e),
        }
    }
    let format = if full {
        "antigravity-full"
    } else {
        "antigravity"
    };
    let mut session = Session::new(Agent::Antigravity, id, source, format);
    session.cwd = workspace_of(&path, &session.id).or_else(|| first_shell_cwd(&build.entries));
    session.entries = build.entries;
    session.warnings = build.warnings;
    Ok(session.finish())
}

/// `<brain>/<id>/.system_generated/logs/<file>`: the conversation id.
pub(crate) fn conversation_id(path: &Path) -> Option<String> {
    let logs = path.parent()?;
    let generated = logs.parent()?;
    if logs.file_name()? != "logs" || generated.file_name()? != ".system_generated" {
        return None;
    }
    generated
        .parent()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

/// The workspace this conversation ran in: `cache/last_conversations.json` names the latest one per
/// workspace, and `history.jsonl` (interactive prompts) carries `workspace` with `conversationId`.
fn workspace_of(path: &Path, id: &str) -> Option<String> {
    let app = path.ancestors().nth(5)?;
    let latest = std::fs::read(app.join("cache/last_conversations.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Obj>(&b).ok())
        .and_then(|map| {
            map.into_iter()
                .find(|(_, v)| v.as_str() == Some(id))
                .map(|(k, _)| k)
        });
    latest.or_else(|| {
        let history = std::fs::read_to_string(app.join("history.jsonl")).ok()?;
        history.lines().find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            (v.get("conversationId")?.as_str()? == id)
                .then(|| v.get("workspace")?.as_str().map(str::to_string))?
        })
    })
}

fn first_shell_cwd(entries: &[Entry]) -> Option<String> {
    entries.iter().find_map(|e| match &e.kind {
        EntryKind::Message(m) => m.parts.iter().find_map(|p| match p {
            Part::ToolCall(ToolCall {
                tool: Tool::Shell(Shell { cwd: Some(c), .. }),
                ..
            }) => Some(c.clone()),
            _ => None,
        }),
        _ => None,
    })
}

#[derive(Default)]
struct Build {
    full: bool,
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
    /// Calls of the last model step still waiting for their result step.
    pending: VecDeque<String>,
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
        step: Option<u64>,
        ts: Option<i64>,
        line: usize,
        rest: Obj,
        kind: EntryKind,
    ) {
        self.entries.push(Entry {
            id: step.map(|s| s.to_string()),
            ts,
            line: Some(line),
            extra: as_extra(rest),
            ..Entry::new(kind)
        });
    }

    fn step(&mut self, line: usize, mut s: Obj) {
        let index = take_u64(&mut s, "step_index");
        let ts = take_with(&mut s, "created_at", ts_ms);
        let ty = take_str(&mut s, "type").unwrap_or_default();
        let source = take_str(&mut s, "source").unwrap_or_default();
        let has_calls = s
            .get("tool_calls")
            .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()));
        match ty.as_str() {
            "USER_INPUT" => {
                self.pending.clear();
                let origin = if source == "USER_EXPLICIT" {
                    Origin::Human
                } else {
                    Origin::Context
                };
                let parts = user_parts(&take_str(&mut s, "content").unwrap_or_default());
                s.remove("status");
                let message = Message::new(Role::User, origin, parts);
                self.push(index, ts, line, s, EntryKind::Message(message));
            }
            "PLANNER_RESPONSE" => self.model(index, ts, line, s),
            "SYSTEM_MESSAGE" | "EPHEMERAL_MESSAGE" => {
                let (origin, kind) = if ty == "SYSTEM_MESSAGE" {
                    (Origin::Notification, "system_message")
                } else {
                    (Origin::Context, "ephemeral_message")
                };
                let text = take_str(&mut s, "content").unwrap_or_default();
                let message = Message {
                    kind: Some(kind.into()),
                    ..Message::new(Role::User, origin, vec![Part::Text { text }])
                };
                self.push(index, ts, line, s, EntryKind::Message(message));
            }
            "ERROR_MESSAGE" => {
                let message = take_str(&mut s, "error")
                    .or_else(|| take_str(&mut s, "content"))
                    .unwrap_or_default();
                let kind = EntryKind::Error(ErrorInfo {
                    kind: take_str(&mut s, "status"),
                    message,
                    ..Default::default()
                });
                self.push(index, ts, line, s, kind);
            }
            "FINISH" => {
                let kind = EntryKind::Turn(Turn {
                    status: Some("completed".into()),
                    ..Default::default()
                });
                self.push(index, ts, line, s, kind);
            }
            _ if source == "MODEL" && !has_calls => self.result(index, ts, line, ty, s),
            _ => {
                s.insert("source".into(), Value::String(source));
                let kind = EntryKind::Other(Other {
                    kind: ty,
                    data: stripped(Value::Object(s)),
                });
                self.push(index, ts, line, Obj::new(), kind);
            }
        }
    }

    fn model(&mut self, index: Option<u64>, ts: Option<i64>, line: usize, mut s: Obj) {
        let mut parts = Vec::new();
        if let Some(text) = take_str(&mut s, "thinking").filter(|t| !t.is_empty()) {
            parts.push(Part::Reasoning {
                text: Some(text),
                encrypted: false,
            });
        }
        if let Some(text) = take_str(&mut s, "content").filter(|t| !t.is_empty()) {
            parts.push(Part::Text { text });
        }
        self.pending.clear();
        for (k, call) in take_array(&mut s, "tool_calls").into_iter().enumerate() {
            let name = str_field(&call, &["name"]).unwrap_or_default();
            let mut input = call.get("args").cloned().unwrap_or(Value::Null);
            if !self.full {
                decode_args(&mut input);
            }
            let tool = map_tool(&name, &input);
            let id = format!("step-{}-{k}", index.unwrap_or_default());
            let mut call = ToolCall::new(id.clone(), name, stripped(input), tool);
            call.started_at = ts;
            self.pending.push_back(id);
            parts.push(Part::ToolCall(call));
        }
        let n = |s: &mut Obj, k: &str| take_u64(s, k);
        let (input, cache_read, output) = (
            n(&mut s, "input_tokens"),
            n(&mut s, "cache_read_tokens"),
            n(&mut s, "output_tokens"),
        );
        let usage = (input.is_some() || output.is_some()).then(|| Usage {
            input: input.unwrap_or(0),
            output: output.unwrap_or(0),
            cache_read: cache_read.unwrap_or(0),
            ..Default::default()
        });
        let status = take_str(&mut s, "status").filter(|st| st != "DONE");
        if let Some(st) = &status {
            s.insert("status".into(), Value::String(st.clone()));
        }
        let message = Message {
            usage,
            ..Message::new(Role::Assistant, Origin::Model, parts)
        };
        self.push(index, ts, line, s, EntryKind::Message(message));
    }

    /// A step that answers the next waiting call, or an orphan result when none waits.
    fn result(&mut self, index: Option<u64>, ts: Option<i64>, line: usize, ty: String, mut s: Obj) {
        let text = take_str(&mut s, "content").unwrap_or_default();
        let error = take_str(&mut s, "error");
        let status_word = take_str(&mut s, "status").unwrap_or_default();
        let mut status = match status_word.as_str() {
            "DONE" => ToolStatus::Ok,
            "ERROR" | "INVALID" => ToolStatus::Error,
            "CANCELED" | "INTERRUPTED" | "HALTED" => ToolStatus::Interrupted,
            _ => ToolStatus::Pending,
        };
        let times = header_times(&text);
        let exit_field = take_with(&mut s, "exit_code", |v| v.as_i64());
        s.insert("type".into(), Value::String(ty));
        if let Some(e) = &error {
            s.insert("error".into(), Value::String(e.clone()));
        }
        let mut output = ToolOutput {
            text,
            ..Default::default()
        };
        let call_id = self.pending.pop_front();
        let call = call_id
            .as_deref()
            .and_then(|id| Entry::find_call(&mut self.entries, id));
        let Some(call) = call else {
            output.data = as_extra(s);
            let part = Part::ToolResult(ToolResult {
                call_id: format!("step-{}", index.unwrap_or_default()),
                status,
                status_detail: Some(status_word),
                output,
            });
            let message = Message::new(Role::User, Origin::Tool, vec![part]);
            return self.push(index, ts, line, Obj::new(), EntryKind::Message(message));
        };
        if let Tool::Shell(_) = call.tool {
            let mut shell = shell_result(&output.text, exit_field, &status_word);
            shell.duration_ms = times
                .0
                .zip(times.1)
                .and_then(|(a, b)| u64::try_from(b.checked_sub(a)?).ok());
            if shell.failed() {
                status = ToolStatus::Error;
            }
            output.shell = Some(shell);
        }
        call.status = status;
        call.status_detail = Some(status_word).filter(|w| w != "DONE");
        call.started_at = times.0.or(call.started_at);
        call.ended_at = times.1.or(ts);
        output.data = as_extra(s);
        call.output = Some(output);
    }
}

/// `<USER_REQUEST>` holds what the user typed; the other blocks are harness context.
fn user_parts(content: &str) -> Vec<Part> {
    let (open, close) = ("<USER_REQUEST>", "</USER_REQUEST>");
    let Some((before, rest)) = content.split_once(open) else {
        return vec![Part::Text {
            text: content.to_string(),
        }];
    };
    let (request, after) = rest.split_once(close).unwrap_or((rest, ""));
    let mut parts = vec![Part::Text {
        text: request.trim().to_string(),
    }];
    let context = format!("{}{}", before.trim(), after.trim());
    if !context.is_empty() {
        parts.push(Part::Other {
            kind: "context".into(),
            data: Value::String(context),
        });
    }
    parts
}

/// `Created At:` and `Completed At:` lines at the top of a result.
fn header_times(text: &str) -> (Option<i64>, Option<i64>) {
    let at = |key: &str| {
        text.lines()
            .take(4)
            .find_map(|l| l.strip_prefix(key))
            .and_then(|t| rfc3339_ms(t.trim()))
    };
    (at("Created At: "), at("Completed At: "))
}

/// A `run_command` result: `Command exited with code N.` then `Command output:` and the output,
/// or a background task id while the command keeps running.
/// Two shapes seen: `Command exited with code N.\n\nCommand output:\n..` (agy 1.5) and a tab-indented
/// `The command failed with exit code: N\nOutput:\n..` or `The command completed successfully.`, with
/// `Stdout:`/`Stderr:` labels in place of `Output:` at times (agy 1.1, after the specstory format notes).
fn shell_result(text: &str, exit_field: Option<i64>, status: &str) -> ShellResult {
    let mut text = text.replace("\r\n", "\n");
    if text.contains("\tThe command ") {
        text = text
            .lines()
            .map(|l| l.trim_start_matches('\t'))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let number_after = |marker: &str| {
        let rest = text.split_once(marker)?.1;
        let end = rest
            .find(|c: char| c != '-' && !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse::<i64>().ok()
    };
    let code = number_after("Command exited with code ")
        .or_else(|| number_after("The command failed with exit code: "))
        .or_else(|| {
            text.contains("The command completed successfully.")
                .then_some(0)
        })
        .or(exit_field);
    let after = |marker: &str| {
        let i = text
            .find(marker)
            .filter(|&i| i == 0 || text[..i].ends_with('\n'))?;
        Some(&text[i + marker.len()..])
    };
    let (out, err) = match after("Stdout:\n") {
        Some(rest) => match rest.split_once("\nStderr:\n") {
            Some((out, err)) => (Some(out), Some(err)),
            None => (Some(rest), None),
        },
        None => (
            after("Command output:\n").or_else(|| after("Output:\n")),
            None,
        ),
    };
    let clean = |s: Option<&str>| {
        s.map(|s| s.trim_end_matches('\n').to_string())
            .filter(|s| !s.is_empty())
    };
    let background_id = text
        .split_once("background task with task id: ")
        .map(|(_, id)| id.split_whitespace().next().unwrap_or_default().to_string());
    ShellResult {
        exit_code: code.and_then(|c| i32::try_from(c).ok()),
        stdout: clean(out),
        stderr: clean(err),
        interrupted: matches!(status, "CANCELED" | "INTERRUPTED"),
        background_id,
        ..Default::default()
    }
}

/// `transcript.jsonl` writes each argument as JSON text (`"\"cargo test\""`): decode it back.
fn decode_args(args: &mut Value) {
    if let Value::Object(m) = args {
        for v in m.values_mut() {
            if let Some(decoded) = v.as_str().and_then(|s| serde_json::from_str(s).ok()) {
                *v = decoded;
            }
        }
    }
}

/// Typed view of an Antigravity tool call; a name it does not know stays `Other`.
fn map_tool(name: &str, args: &Value) -> Tool {
    typed(name, args)
        .or_else(|| mcp_tool(name))
        .unwrap_or(Tool::Other)
}

fn typed(name: &str, args: &Value) -> Option<Tool> {
    let text = |keys: &[&str]| str_field(args, keys);
    let file = || text(&["AbsolutePath", "TargetFile", "Path", "path"]);
    Some(match name {
        "run_command" => Tool::Shell(Shell {
            command: text(&["CommandLine", "command"])?,
            cwd: text(&["Cwd"]),
            description: text(&["toolSummary"]),
            ..Default::default()
        }),
        "command_status" => Tool::Process {
            id: text(&["CommandId"]),
            action: ProcessAction::Read,
            input: None,
        },
        "send_command_input" => Tool::Process {
            id: text(&["CommandId"]),
            action: if crate::util::bool_field(args, &["Terminate"]) {
                ProcessAction::Kill
            } else {
                ProcessAction::Write
            },
            input: text(&["Input"]),
        },
        "view_file" | "read_file" => {
            let start = u64_field(args, &["StartLine"]);
            let limit = u64_field(args, &["EndLine"])
                .map(|end| end.saturating_sub(start.unwrap_or(1)).saturating_add(1));
            Tool::Read {
                path: file()?,
                offset: start,
                limit,
            }
        }
        "write_to_file" | "write_file" => Tool::Write {
            path: file()?,
            content: text(&["CodeContent", "Content"]),
        },
        "replace_file_content" | "multi_replace_file_content" | "edit_file" => {
            let edit = |e: &Value| {
                Some(TextEdit {
                    old: str_field(e, &["TargetContent"])?,
                    new: str_field(e, &["ReplacementContent"])?,
                    replace_all: crate::util::bool_field(e, &["AllowMultiple"]),
                })
            };
            let edits = match args.get("ReplacementChunks").and_then(Value::as_array) {
                Some(chunks) => chunks.iter().filter_map(edit).collect(),
                None => edit(args).into_iter().collect(),
            };
            Tool::Edit {
                path: file()?,
                edits,
            }
        }
        "grep_search" => Tool::Search {
            pattern: text(&["Query"])?,
            path: text(&["SearchPath"]),
            glob: None,
        },
        "find_by_name" => Tool::Glob {
            pattern: text(&["Pattern"])?,
            path: text(&["SearchDirectory"]),
        },
        "list_dir" => Tool::List {
            path: text(&["DirectoryPath"]),
        },
        "read_url_content" => Tool::WebFetch {
            url: text(&["Url"]),
            prompt: None,
        },
        "search_web" => Tool::WebSearch {
            query: text(&["query", "Query"]),
        },
        "invoke_subagent" => Tool::Task {
            description: None,
            prompt: text(&["Prompt"]),
            agent_type: text(&["TypeName", "Role"]),
            name: None,
        },
        "ask_question" => Tool::Question {
            questions: Vec::new(),
            declined: false,
        },
        _ => return None,
    })
}
