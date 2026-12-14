//! Parse Claude Code, Codex, OpenCode, Gemini CLI, Antigravity CLI, Pi, Grok Build, Crush and
//! Kiro CLI session transcripts into one model.
//!
//! ```no_run
//! let session = agentparse::parse_file("rollout.jsonl".as_ref())?;
//! for call in session.tool_calls() {
//!     if let agentparse::Tool::Shell(shell) = &call.tool {
//!         let exit = call.output.as_ref().and_then(|o| o.shell.as_ref()).and_then(|s| s.exit_code);
//!         println!("$ {} -> {:?}", shell.command, exit);
//!     }
//! }
//! # Ok::<(), agentparse::Error>(())
//! ```

#![forbid(unsafe_code)]

mod antigravity;
mod claude;
mod codex;
pub mod crush;
mod discover;
mod gemini;
mod grok;
mod kiro;
mod model;
pub mod opencode;
mod patch;
mod pi;
mod sqlite;
mod util;

pub use discover::{Roots, SessionRef, discover};
pub use model::*;

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite: {0}")]
    Sqlite(String),
    #[error("not a session: {0}")]
    NotASession(String),
    #[error("session not found: {0}")]
    NotFound(String),
}

/// Parse one session file of any agent; the agent and format are detected from the path and
/// the first record. OpenCode and Crush databases hold many sessions: use
/// [`opencode::parse_db`] or [`crush::parse_db`].
pub fn parse_file(path: &Path) -> Result<Session> {
    let source = Source::File {
        path: path.to_path_buf(),
    };
    if is_zst(path) {
        return codex::parse_reader(zst_reader(path)?, source);
    }
    let agent = sniff(path)?.ok_or_else(|| Error::NotASession(path.display().to_string()))?;
    match agent {
        Agent::Opencode => opencode::parse_storage_file(path),
        Agent::Crush => Err(Error::NotASession(format!(
            "{}: a crush database holds many sessions, use crush::parse_db",
            path.display()
        ))),
        _ => parse_reader(agent, BufReader::new(std::fs::File::open(path)?), source),
    }
}

/// Parse only the last `max_bytes` of a JSONL transcript (Claude, Codex). The torn first line
/// is dropped; line numbers count from the start of the window. Other formats parse whole.
pub fn parse_file_tail(path: &Path, max_bytes: u64) -> Result<Session> {
    let agent = if is_zst(path) { None } else { sniff(path)? };
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let Some(agent @ (Agent::Claude | Agent::Codex)) = agent else {
        return parse_file(path);
    };
    if len <= max_bytes.saturating_add(1) {
        return parse_file(path);
    }
    // Read from one byte early: if that byte ends a line the window starts on a whole record.
    file.seek(SeekFrom::Start(len - max_bytes - 1))?;
    let mut reader = BufReader::new(file);
    reader.skip_until(b'\n')?;
    parse_reader(
        agent,
        reader,
        Source::File {
            path: path.to_path_buf(),
        },
    )
}

/// Parse a transcript of a known agent from any slice of its lines (Claude, Codex, Gemini,
/// Antigravity, Pi, Grok, Kiro). Grok and Kiro read the session header file beside the
/// `source` path when there is one.
pub fn parse_reader(agent: Agent, reader: impl BufRead, source: Source) -> Result<Session> {
    match agent {
        Agent::Claude => claude::parse_reader(reader, source),
        Agent::Codex => codex::parse_reader(reader, source),
        Agent::Gemini => gemini::parse_reader(reader, source),
        Agent::Antigravity => antigravity::parse_reader(reader, source),
        Agent::Pi => pi::parse_reader(reader, source),
        Agent::Grok => grok::parse_reader(reader, source),
        Agent::Kiro => kiro::parse_reader(reader, source),
        Agent::Opencode | Agent::Crush => Err(Error::NotASession(format!(
            "{} sessions live in a database, not a line stream",
            agent.as_str()
        ))),
    }
}

/// Parse a discovered session.
pub fn parse(r: &SessionRef) -> Result<Session> {
    match &r.source {
        Source::Sqlite { path, session_id } if r.agent == Agent::Crush => {
            crush::parse_db(path, session_id)
        }
        Source::Sqlite { path, session_id } => opencode::parse_db(path, session_id),
        Source::File { path } if r.agent == Agent::Opencode => opencode::parse_storage_file(path),
        Source::File { path } if is_zst(path) => parse_file(path),
        Source::File { path } => parse_reader(
            r.agent,
            BufReader::new(std::fs::File::open(path)?),
            r.source.clone(),
        ),
    }
}

/// Which product wrote this file: the path first (Antigravity, Pi, Grok Build, Crush and Kiro
/// keep their sessions in fixed layouts), then the first JSON record. `None` when nothing
/// matches or the file cannot be read.
pub fn detect(path: &Path) -> Option<Agent> {
    if is_zst(path) {
        return path.is_file().then_some(Agent::Codex);
    }
    sniff(path).ok().flatten()
}

fn is_zst(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "zst")
}

fn zst_reader(path: &Path) -> Result<impl BufRead> {
    let decoder = ruzstd::decoding::StreamingDecoder::new(std::fs::File::open(path)?)
        .map_err(|e| Error::NotASession(format!("{}: zstd: {e}", path.display())))?;
    Ok(BufReader::new(decoder))
}

/// The product a path's layout names, before any byte is read.
fn by_path(path: &Path) -> Option<Agent> {
    fn name(p: Option<&Path>) -> Option<&str> {
        p.and_then(Path::file_name).and_then(|n| n.to_str())
    }
    let file = name(Some(path))?;
    let parent = path.parent();
    let dir = name(parent).unwrap_or_default();
    let up = |n: usize| name(path.ancestors().nth(n));
    if file == "crush.db" {
        return Some(Agent::Crush);
    }
    // Grok 2.x: `agent-host/sessions/<id>/session.sqlite` (`meta.json` beside it), and a hook's
    // `agent-host/projects/<slug>/agent-transcripts/<id>/<id>.jsonl`, read through that store.
    if file == grok::STORE
        && (up(3) == Some("agent-host") || parent.is_some_and(|p| p.join("meta.json").is_file()))
        || up(2) == Some("agent-transcripts") && file.strip_suffix(".jsonl") == Some(dir)
    {
        return Some(Agent::Grok);
    }
    if !file.ends_with(".jsonl") {
        return None;
    }
    if (file == "transcript.jsonl" || file == antigravity::FULL)
        && antigravity::conversation_id(path).is_some()
    {
        return Some(Agent::Antigravity);
    }
    // `sessions/<url-encoded cwd>/<id>/updates.jsonl`, `summary.json` beside it.
    if file == "updates.jsonl"
        && (up(3) == Some("sessions") || parent.is_some_and(|p| p.join("summary.json").is_file()))
    {
        return Some(Agent::Grok);
    }
    // `sessions/<bucket>/sess_<uuid>/messages.jsonl` and `.../sub-executions/<id>.jsonl`.
    if file == "messages.jsonl" && dir.starts_with("sess_")
        || dir == "sub-executions" && up(2).is_some_and(|s| s.starts_with("sess_"))
    {
        return Some(Agent::Kiro);
    }
    // Pi's `--<cwd>--` folder alone proves nothing: its header record decides (`by_record`).
    None
}

/// How much of a line-based file [`detect`] reads to find its first record.
const SNIFF_BYTES: u64 = 4 * 1024 * 1024;

/// Which product wrote this file, from its path, its extension and its first JSON record.
fn sniff(path: &Path) -> Result<Option<Agent>> {
    if let Some(agent) = by_path(path) {
        // Still a read: a path that does not exist is an I/O error, as for every other file.
        std::fs::metadata(path)?;
        return Ok(Some(agent));
    }
    let file = std::fs::File::open(path)?;
    if path.extension().is_some_and(|e| e == "json") {
        // Gemini G1 chats and OpenCode storage records are whole JSON documents, read whole as
        // `parse_file` reads them next: a document has no head that parses alone.
        let mut text = String::new();
        BufReader::new(file).read_to_string(&mut text)?;
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let has = |k: &str| v.get(k).is_some();
        return Ok(if has("sessionId") && has("messages") {
            Some(Agent::Gemini)
        } else if has("id") && (has("projectID") || has("sessionID")) {
            Some(Agent::Opencode)
        } else {
            None
        });
    }
    // Only the head is read: a first line that is huge, or a file with no newline, costs at most
    // `SNIFF_BYTES`, and a record cut there is not one.
    let mut reader = BufReader::new(file.take(SNIFF_BYTES));
    // The first parseable JSON object among the first lines: a corrupt line must not hide the format.
    let mut v = serde_json::Value::Null;
    let mut line = Vec::new();
    for _ in 0..32 {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if let Ok(parsed @ serde_json::Value::Object(_)) = serde_json::from_slice(line.trim_ascii())
        {
            v = parsed;
            break;
        }
        // A first record longer than the head (a pasted image): its leading keys still name it.
        if !line.ends_with(b"\n") {
            v = head_keys(&line);
            break;
        }
    }
    Ok(by_record(&v))
}

/// The top-level keys of a JSON object cut short, as far as they go: strings, numbers and
/// literals keep their value, a nested object or array (or a value cut off) becomes `{}`.
fn head_keys(b: &[u8]) -> serde_json::Value {
    let ws = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    // The end (exclusive) of the string, object or array starting at `i`, if it is complete.
    let end_of = |i: usize| {
        let (mut depth, mut in_str, mut esc) = (0usize, false, false);
        for (j, &c) in b.iter().enumerate().skip(i) {
            match (in_str, esc, c) {
                (true, true, _) => esc = false,
                (true, false, b'\\') => esc = true,
                (true, false, b'"') => {
                    in_str = false;
                    if depth == 0 {
                        return Some(j + 1);
                    }
                }
                (true, ..) => {}
                (false, _, b'"') => in_str = true,
                (false, _, b'{' | b'[') => depth += 1,
                (false, _, b'}' | b']') => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(j + 1);
                    }
                }
                _ => {}
            }
        }
        None
    };
    let mut map = serde_json::Map::new();
    let mut i = ws(0);
    if b.get(i) != Some(&b'{') {
        return serde_json::Value::Null;
    }
    i += 1;
    loop {
        i = ws(i);
        let Some(key_end) = end_of(i).filter(|_| b.get(i) == Some(&b'"')) else {
            break;
        };
        let Ok(key) = serde_json::from_slice::<String>(&b[i..key_end]) else {
            break;
        };
        i = ws(key_end);
        if b.get(i) != Some(&b':') {
            break;
        }
        i = ws(i + 1);
        let end = match b.get(i) {
            Some(b'"' | b'{' | b'[') => end_of(i),
            Some(_) => b[i..]
                .iter()
                .position(|c| matches!(c, b',' | b'}'))
                .map(|n| i + n),
            None => None,
        };
        let value = end.and_then(|e| serde_json::from_slice(&b[i..e]).ok());
        let nested = value
            .as_ref()
            .is_none_or(|v: &serde_json::Value| v.is_object() || v.is_array());
        map.insert(
            key,
            match value {
                Some(v) if !nested => v,
                _ => serde_json::Value::Object(serde_json::Map::new()),
            },
        );
        let Some(e) = end else { break };
        i = ws(e);
        if b.get(i) != Some(&b',') {
            break;
        }
        i += 1;
    }
    serde_json::Value::Object(map)
}

/// The product whose first record has exactly this shape.
fn by_record(v: &serde_json::Value) -> Option<Agent> {
    let has = |k: &str| v.get(k).is_some();
    let typed = v.get("type").is_some_and(|t| t.is_string());
    let update = v.get("params").unwrap_or(v).get("update");
    let payload_type = v
        .get("payload")
        .and_then(|p| p.get("type"))
        .is_some_and(|t| t.is_string());
    Some(if v.as_object().is_some_and(pi::is_header) && has("cwd") {
        Agent::Pi
    } else if has("step_index") && has("source") && typed && has("created_at") {
        Agent::Antigravity
    } else if update.is_some_and(|u| u.get("sessionUpdate").is_some()) {
        Agent::Grok
    } else if has("id") && has("timestamp") && payload_type && !typed {
        Agent::Kiro
    } else if has("sessionId") && has("projectHash") {
        Agent::Gemini
    } else if has("payload") && typed
        || has("record_type")
        || has("id") && has("timestamp") && !has("uuid") && !has("sessionId")
    {
        Agent::Codex
    } else if v.is_object() && (typed || has("sessionId")) {
        Agent::Claude
    } else {
        return None;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_fixtures_keep_their_product() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let cases = [
            ("claude/main-session.jsonl", Agent::Claude),
            ("claude/old-format.jsonl", Agent::Claude),
            (
                "claude/main-session/subagents/agent-a1b2c3d4e5f607182.jsonl",
                Agent::Claude,
            ),
            ("codex/exit3.jsonl", Agent::Codex),
            ("codex/flat-era.jsonl", Agent::Codex),
            ("codex/paginated-code-mode.jsonl.zst", Agent::Codex),
            ("gemini/gemini-new-session.jsonl", Agent::Gemini),
            ("gemini/gemini-old-session.json", Agent::Gemini),
            ("gemini/gemini-snapshot-session.jsonl", Agent::Gemini),
            (
                "opencode/storage/session/e4d909c290d0fb1ca068ffaddf22cbd0cd8aaaaa/ses_79a8c3d52ffeLegacyDemoSess01.json",
                Agent::Opencode,
            ),
        ];
        for (file, agent) in cases {
            assert_eq!(detect(&root.join(file)), Some(agent), "{file}");
        }
    }

    /// Detection reads a bounded head. A first record longer than it (a pasted image) is not
    /// read whole: the keys before the cut name the product.
    #[test]
    fn detection_reads_only_the_head() {
        let t = tempfile::tempdir().unwrap();
        let image = "x".repeat(SNIFF_BYTES as usize);
        let claude = format!(
            r#"{{"parentUuid":null,"isSidechain":false,"cwd":"/w","sessionId":"s","type":"user","message":{{"role":"user","content":[{{"type":"image","data":"{image}"}}]}},"uuid":"u"}}"#
        );
        let codex = format!(
            r#"{{"timestamp":"2026-12-13T10:00:00Z","type":"response_item","payload":{{"type":"message","content":"{image}"}}}}"#
        );
        for (name, text, agent) in [
            ("claude", claude, Agent::Claude),
            ("codex", codex, Agent::Codex),
        ] {
            let file = t.path().join(format!("{name}.jsonl"));
            std::fs::write(&file, text + "\n").unwrap();
            assert_eq!(detect(&file), Some(agent), "{name}");
        }
        let small = t.path().join("small.jsonl");
        std::fs::write(&small, r#"{"type": "user", "sessionId": "s"}"#).unwrap();
        assert_eq!(detect(&small), Some(Agent::Claude));
        let not_json = t.path().join("blob.jsonl");
        std::fs::write(&not_json, "y".repeat(SNIFF_BYTES as usize + 10)).unwrap();
        assert_eq!(detect(&not_json), None);
    }

    #[test]
    fn a_missing_zst_file_is_not_detected() {
        assert_eq!(detect(Path::new("/nonexistent/rollout.jsonl.zst")), None);
    }

    /// A Pi-shaped `--<cwd>--` folder does not make a non-Pi file Pi.
    #[test]
    fn pi_folder_alone_is_not_pi() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("--work-demo--");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("s.jsonl");
        let claude =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/main-session.jsonl");
        std::fs::copy(claude, &file).unwrap();
        assert_eq!(detect(&file), Some(Agent::Claude));
    }
}
