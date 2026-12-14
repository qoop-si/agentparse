//! Grok Build 2.x sessions: `<GROK_HOME>/agent-host/sessions/<id>/session.sqlite`, with
//! `meta.json` and `usage.json` beside it.
//!
//! The database is a content-addressed blob store (`cursorDiskKV`, keys `agentKv:blob:<sha256 hex>`).
//! `ItemTable` row `agentHost:sessionManifest` names the latest root blob, a protobuf message whose
//! field 1 lists the conversation's message blobs in order. Each message blob is JSON:
//! `{role: system|user|assistant|tool, content}`. Assistant content holds `reasoning`, `text` and
//! `tool-call` parts; a `tool` message holds `tool-result` parts, and its
//! `providerOptions.cursor.highLevelToolCallResult` carries the typed outcome (a shell's
//! `outputDigest.success` or `failure` with `exitCode`, `stdout`, `stderr`, `executionTime`).
//! Messages carry no time: the session's times come from `meta.json`, and `usage.json` gives
//! usage per turn, keyed by the user message's `requestId`.

use super::{map_tool, prompt_usage};
use crate::util::{Obj, as_extra, str_field, stripped, take_str, u64_field};
use crate::{
    Agent, Entry, EntryKind, Error, Message, Origin, Part, Result, Role, Session, ShellResult,
    Source, Tool, ToolCall, ToolOutput, ToolStatus, Warning,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) const FILE: &str = "session.sqlite";

/// The store a 2.x hook's `transcriptPath` belongs to:
/// `<agent-host>/projects/<slug>/agent-transcripts/<id>/<id>.jsonl` maps to
/// `<agent-host>/sessions/<id>/session.sqlite`.
pub(crate) fn store_of_transcript(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?;
    let id = dir.file_name()?.to_str()?;
    let transcripts = dir.parent()?;
    if transcripts.file_name()? != "agent-transcripts" || path.file_stem()?.to_str()? != id {
        return None;
    }
    let agent_host = transcripts.parent()?.parent()?.parent()?;
    Some(agent_host.join("sessions").join(id).join(FILE))
}

pub(crate) fn parse(db: &Path) -> Result<Session> {
    let conn = crate::sqlite::open(db)?;
    let dir = db.parent().unwrap_or(Path::new(""));
    let mut meta = read_obj(&dir.join("meta.json"));
    let item = |key: &str| -> Result<Option<Value>> {
        // A value that is not text or bytes, is too large or is bad JSON is no value.
        let bytes = capped(&conn, "ItemTable", key)?.and_then(|b| b.ok());
        Ok(bytes.and_then(|b| serde_json::from_slice(&b).ok()))
    };
    let root = item("agentHost:sessionManifest")?
        .and_then(|m| str_field(&m, &["latestRootBlobIdHex"]))
        .or_else(|| str_field(&Value::Object(meta.clone()), &["latestRootBlobIdHex"]))
        .ok_or_else(|| Error::NotASession(format!("{}: no grok root blob", db.display())))?;
    let root = match blob(&conn, &root)? {
        Some(Ok(b)) => b,
        Some(Err(why)) => {
            return Err(Error::NotASession(format!(
                "{}: grok root blob {why}",
                db.display()
            )));
        }
        None => {
            return Err(Error::NotASession(format!(
                "{}: grok root blob is missing",
                db.display()
            )));
        }
    };
    let model = item("agentHost:turnModel")?.and_then(|m| str_field(&m, &["modelId"]));

    let mut build = Build {
        model,
        ..Build::default()
    };
    for (n, hash) in message_ids(&root).into_iter().enumerate() {
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        match blob(&conn, &hex)? {
            Some(Ok(b)) => match serde_json::from_slice::<Value>(&b) {
                Ok(Value::Object(m)) => build.message(m),
                _ => build.warn(format!("message {n} ({hex}) is not a JSON object")),
            },
            Some(Err(why)) => build.warn(format!("message {n} ({hex}) {why}")),
            None => build.warn(format!("message {n} ({hex}) is missing")),
        }
    }

    let id = take_str(&mut meta, "sessionId")
        .or_else(|| {
            let name = dir.file_name()?.to_str()?;
            Some(name.to_string())
        })
        .ok_or_else(|| Error::NotASession("no grok session id".into()))?;
    let source = Source::File {
        path: db.to_path_buf(),
    };
    let mut session = Session::new(Agent::Grok, id, source, "grok-agent-host");
    session.title = take_str(&mut meta, "title").filter(|t| !t.is_empty());
    session.started_at = meta.remove("createdAtMs").and_then(|v| v.as_i64());
    session.updated_at = meta.remove("updatedAtMs").and_then(|v| v.as_i64());
    session.cwd = meta
        .get("workspacePaths")
        .and_then(|w| w.as_array()?.first()?.as_str())
        .map(str::to_string);
    build.add_usage(&read_obj(&dir.join("usage.json")));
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
    session.extra = as_extra(meta);
    session.entries = build.entries;
    session.warnings = build.warnings;
    Ok(session.finish())
}

fn read_obj(path: &Path) -> Obj {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The largest blob read: a message bigger than this is a warning, not memory spent.
const MAX_BLOB: i64 = 64 * 1024 * 1024;

/// A blob by its hash: `None` when absent, `Err` (the reason) when it is not text or bytes or is
/// larger than [`MAX_BLOB`].
fn blob(conn: &Connection, hex: &str) -> Result<Option<std::result::Result<Vec<u8>, String>>> {
    capped(conn, "cursorDiskKV", &format!("agentKv:blob:{hex}"))
}

/// The `value` of `key` in `table`, read only when it is text or bytes of at most [`MAX_BLOB`]
/// bytes (`length` of a text counts characters and stops at a NUL, so it is measured as bytes).
fn capped(
    conn: &Connection,
    table: &str,
    key: &str,
) -> Result<Option<std::result::Result<Vec<u8>, String>>> {
    let sql = format!(
        "SELECT typeof(value), length(CAST(value AS BLOB)),
                CASE WHEN length(CAST(value AS BLOB)) <= ?2 THEN value END
         FROM {table} WHERE key = ?1"
    );
    conn.query_row(&sql, rusqlite::params![key, MAX_BLOB], |r| {
        let kind: String = r.get(0)?;
        let len: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
        Ok(match r.get_ref(2)? {
            _ if kind != "blob" && kind != "text" => Err(format!("is {kind}, not text or bytes")),
            ValueRef::Text(b) | ValueRef::Blob(b) => Ok(b.to_vec()),
            _ => Err(format!("is {len} bytes, over the {MAX_BLOB} byte limit")),
        })
    })
    .optional()
    .map_err(crate::sqlite::sql_err)
}

/// Field 1 of the root blob, each a 32 byte message hash, in conversation order. Protobuf wire
/// format, read just far enough to skip the other fields.
fn message_ids(root: &[u8]) -> Vec<&[u8]> {
    fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
        let mut out = 0u64;
        for shift in (0..64).step_by(7) {
            let c = *b.get(*i)?;
            *i += 1;
            out |= u64::from(c & 0x7f) << shift;
            if c & 0x80 == 0 {
                return Some(out);
            }
        }
        None
    }
    let (mut i, mut out) = (0, Vec::new());
    while i < root.len() {
        let Some(key) = varint(root, &mut i) else {
            break;
        };
        let skip = match key & 7 {
            0 => varint(root, &mut i).map(|_| 0),
            1 => Some(8),
            2 => varint(root, &mut i).and_then(|n| usize::try_from(n).ok()),
            5 => Some(4),
            _ => None,
        };
        let Some(end) = skip
            .and_then(|n| i.checked_add(n))
            .filter(|&e| e <= root.len())
        else {
            break;
        };
        if key == (1 << 3 | 2) && end - i == 32 {
            out.push(&root[i..end]);
        }
        i = end;
    }
    out
}

#[derive(Default)]
struct Build {
    entries: Vec<Entry>,
    warnings: Vec<Warning>,
    model: Option<String>,
    /// `requestId` of the turn the next messages belong to.
    turn: Option<String>,
}

impl Build {
    fn warn(&mut self, message: String) {
        self.warnings.push(Warning {
            line: None,
            message,
        });
    }

    fn push(&mut self, id: Option<String>, message: Message, extra: Obj) {
        let mut entry = Entry::new(EntryKind::Message(message));
        entry.id = id;
        entry.turn_id = self.turn.clone();
        entry.extra = as_extra(extra);
        self.entries.push(entry);
    }

    fn message(&mut self, mut m: Obj) {
        let role = take_str(&mut m, "role").unwrap_or_default();
        let id = take_str(&mut m, "id");
        let content = m.remove("content").unwrap_or(Value::Null);
        match role.as_str() {
            // The system prompt is the product's own text, the same in every session.
            "system" => {}
            "user" => self.user(id, content, m),
            "assistant" => self.assistant(id, content, m),
            "tool" => self.results(content, m),
            _ => {
                m.insert("role".into(), Value::String(role));
                m.insert("content".into(), stripped(content));
                let part = Part::Other {
                    kind: "message".into(),
                    data: Value::Object(m),
                };
                self.push(
                    id,
                    Message::new(Role::User, Origin::Context, vec![part]),
                    Obj::new(),
                );
            }
        }
    }

    /// A prompt is `<timestamp>..</timestamp>\n<user_query>\n..\n</user_query>`; any other user
    /// message is context the product added (`<user_info>`, attached files, notices).
    fn user(&mut self, id: Option<String>, content: Value, mut m: Obj) {
        let text = match &content {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| str_field(p, &["text"]))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let request = m
            .get("providerOptions")
            .and_then(|o| str_field(o.get("cursor")?, &["requestId"]));
        let split = text.split_once("<user_query>").and_then(|(before, rest)| {
            let (query, after) = rest.rsplit_once("</user_query>")?;
            Some((
                query.trim().to_string(),
                format!("{}\n{}", before.trim(), after.trim()),
            ))
        });
        m.remove("providerOptions");
        let Some((query, around)) = split else {
            let message = Message::new(Role::User, Origin::Context, vec![Part::Text { text }]);
            return self.push(id, message, m);
        };
        self.turn = request;
        // What the product wrapped around the prompt (`<timestamp>`, attached context).
        let around = around.trim();
        if !around.is_empty() {
            let text = around.to_string();
            let message = Message::new(Role::User, Origin::Context, vec![Part::Text { text }]);
            self.push(None, message, Obj::new());
        }
        let message = Message::new(Role::User, Origin::Human, vec![Part::Text { text: query }]);
        self.push(id, message, m);
    }

    fn assistant(&mut self, id: Option<String>, content: Value, mut m: Obj) {
        let blocks = match content {
            Value::Array(blocks) => blocks,
            Value::String(text) => vec![serde_json::json!({"type": "text", "text": text})],
            other => {
                return self.warn(format!("assistant message content is {}", kind_of(&other)));
            }
        };
        let mut model = None;
        let parts = blocks
            .into_iter()
            .map(|b| {
                let Value::Object(mut b) = b else {
                    return Part::Other {
                        kind: "unknown".into(),
                        data: b,
                    };
                };
                // `providerOptions.cursor.modelName`: the model that wrote it, with its effort
                // (`grok-4.7-medium`).
                if let Some(name) = b
                    .remove("providerOptions")
                    .and_then(|o| str_field(o.get("cursor")?, &["modelName"]))
                {
                    model = Some(name);
                }
                match take_str(&mut b, "type").as_deref() {
                    Some("text") => Part::Text {
                        text: take_str(&mut b, "text").unwrap_or_default(),
                    },
                    Some("reasoning") => Part::Reasoning {
                        text: take_str(&mut b, "text").filter(|t| !t.is_empty()),
                        encrypted: take_str(&mut b, "signature").is_some_and(|s| !s.is_empty()),
                    },
                    Some("tool-call") => {
                        let id = take_str(&mut b, "toolCallId").unwrap_or_default();
                        let name = take_str(&mut b, "toolName").unwrap_or_default();
                        let args = b.remove("args").unwrap_or(Value::Null);
                        let tool = map_tool(&name, None, &args);
                        Part::ToolCall(ToolCall::new(id, name, stripped(args), tool))
                    }
                    other => {
                        let kind = other.unwrap_or("unknown").to_string();
                        Part::Other {
                            kind,
                            data: stripped(Value::Object(b)),
                        }
                    }
                }
            })
            .collect();
        let message = Message {
            model: model.or_else(|| self.model.clone()),
            ..Message::new(Role::Assistant, Origin::Model, parts)
        };
        m.remove("providerOptions");
        self.push(id, message, m);
    }

    /// A `tool` message: its `tool-result` parts, each with its own outcome. The outcome sits in
    /// the part's `providerOptions`, or in the message's when the message holds one result.
    fn results(&mut self, content: Value, mut m: Obj) {
        let shared = m.remove("providerOptions");
        let parts = match content {
            Value::Array(parts) => parts,
            other => return self.warn(format!("tool message content is {}", kind_of(&other))),
        };
        let mut shared = shared.filter(|_| parts.len() == 1);
        for part in parts {
            let Value::Object(mut r) = part else {
                self.warn("tool result is not an object".into());
                continue;
            };
            let id = take_str(&mut r, "toolCallId").unwrap_or_default();
            let options = r.remove("providerOptions").or_else(|| shared.take());
            let mut outcome = options
                .and_then(|o| o.get("cursor")?.get("highLevelToolCallResult").cloned())
                .unwrap_or(Value::Null);
            let Some(call) = Entry::find_call(&mut self.entries, &id) else {
                self.warn(format!("result for unknown call {id}"));
                continue;
            };
            let text = match r.remove("result") {
                Some(Value::String(t)) => t,
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let error = outcome.get("isError").and_then(Value::as_bool) == Some(true)
                || r.get("isError").and_then(Value::as_bool) == Some(true);
            let digest = outcome
                .get_mut("outputDigest")
                .map(Value::take)
                .unwrap_or(Value::Null);
            let mut output = ToolOutput {
                text,
                ..ToolOutput::default()
            };
            // A shell's `failure` is any non-zero exit, judged by the code; for other tools a
            // `failure`, `error` or `spawnError` digest is the call failing.
            let failed = match call.tool {
                Tool::Shell(_) => {
                    let shell = shell_result(&digest, &output.text);
                    let failed = shell.failed() || digest.get("spawnError").is_some();
                    output.shell = Some(shell);
                    failed
                }
                _ => ["failure", "error", "spawnError"]
                    .iter()
                    .any(|k| digest.get(*k).is_some()),
            };
            output.data = as_extra(Obj::from_iter([("outputDigest".into(), stripped(digest))]));
            call.status = if error || failed {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            };
            call.output = Some(output);
        }
    }

    /// `usage.json` `turns[]`, each matched to the turn of its `turnId` and set on that turn's
    /// last assistant message.
    fn add_usage(&mut self, usage: &Obj) {
        let turns = usage.get("turns").and_then(Value::as_array);
        let by_turn: HashMap<&str, &Value> = turns
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t.get("turnId")?.as_str()?, t)))
            .collect();
        for (turn, value) in by_turn {
            let Value::Object(u) = value else {
                continue;
            };
            let last = self
                .entries
                .iter_mut()
                .rev()
                .find_map(|e| match &mut e.kind {
                    EntryKind::Message(m)
                        if m.role == Role::Assistant && e.turn_id.as_deref() == Some(turn) =>
                    {
                        Some(m)
                    }
                    _ => None,
                });
            if let Some(m) = last {
                m.usage = Some(prompt_usage(u.clone()));
            }
        }
    }
}

/// The shell outcome: `outputDigest.success` (exit 0) or `.failure`, both with `exitCode`,
/// `stdout`, `stderr` and `executionTime` (ms); `spawnError` when it never ran. Without a digest
/// the result text starts with `exit: N`.
fn shell_result(digest: &Value, text: &str) -> ShellResult {
    let (ran, success) = match (digest.get("success"), digest.get("failure")) {
        (Some(s), _) => (Some(s), true),
        (None, Some(f)) => (Some(f), false),
        _ => (None, false),
    };
    let s = |v: &Value, k: &str| str_field(v, &[k]).filter(|s| !s.is_empty());
    let from_text = text
        .strip_prefix("exit: ")
        .and_then(|rest| rest.lines().next()?.trim().parse::<i32>().ok());
    match ran {
        Some(r) => ShellResult {
            exit_code: r
                .get("exitCode")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok())
                .or(success.then_some(0))
                .or(from_text),
            stdout: s(r, "stdout"),
            stderr: s(r, "stderr"),
            duration_ms: u64_field(r, &["executionTime"]),
            signal: s(r, "signal"),
            ..ShellResult::default()
        },
        None => ShellResult {
            exit_code: from_text,
            ..ShellResult::default()
        },
    }
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
