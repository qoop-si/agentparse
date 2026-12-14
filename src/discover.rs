//! Finding sessions on disk without parsing them.

use crate::{Agent, Source, Warning, antigravity, codex, crush, opencode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::io::BufRead;
use std::path::{Path, PathBuf};

/// Where each product keeps its sessions. `None` skips that product.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roots {
    /// Claude config dir (`~/.claude`); sessions are under `projects/`.
    pub claude: Option<PathBuf>,
    /// Codex home (`~/.codex`); rollouts are under `sessions/` and `archived_sessions/`.
    pub codex: Option<PathBuf>,
    /// OpenCode data dir (`~/.local/share/opencode`) or one database file.
    pub opencode: Option<PathBuf>,
    /// Gemini dir (`~/.gemini`); chats are under `tmp/<project>/chats/`.
    pub gemini: Option<PathBuf>,
    /// Antigravity CLI data dir (`~/.gemini/antigravity-cli`); transcripts are under
    /// `brain/<id>/.system_generated/logs/`.
    pub antigravity: Option<PathBuf>,
    /// Pi sessions dir (`~/.pi/agent/sessions`): `--<cwd>--/<timestamp>_<id>.jsonl`, or the
    /// files directly in it when Pi was given a session dir.
    pub pi: Option<PathBuf>,
    /// Grok Build home (`~/.grok`); sessions are under `sessions/<cwd>/<id>/`.
    pub grok: Option<PathBuf>,
    /// Crush global data dir (`~/.local/share/crush`), whose `projects.json` names each
    /// project's data dir and its `crush.db`; or one database file.
    pub crush: Option<PathBuf>,
    /// Kiro home (`~/.kiro`); sessions are under `sessions/<bucket>/sess_<id>/`.
    pub kiro: Option<PathBuf>,
}

impl Roots {
    /// The products' default locations, honoring the overrides each product itself reads:
    /// `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_DB` / `XDG_DATA_HOME`, `GEMINI_CLI_HOME`,
    /// `PI_CODING_AGENT_SESSION_DIR` / `PI_CODING_AGENT_DIR`, `GROK_HOME`, `CRUSH_GLOBAL_DATA` /
    /// `XDG_DATA_HOME`, `KIRO_HOME`. Antigravity reads no override.
    pub fn from_env() -> Roots {
        Roots::from_vars(|k| std::env::var_os(k))
    }

    fn from_vars(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Roots {
        let var = |k: &str| get(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("HOME").or_else(|| var("USERPROFILE"));
        let in_home = |rel: &str| home.as_ref().map(|h| h.join(rel));
        let opencode_dir = var("XDG_DATA_HOME")
            .map(|d| d.join("opencode"))
            .or_else(|| in_home(".local/share/opencode"));
        let opencode = match var("OPENCODE_DB") {
            Some(db) if db.is_absolute() => Some(db),
            Some(name) => opencode_dir.map(|d| d.join(name)),
            None => opencode_dir,
        };
        // Pi expands a leading `~` in its own variables.
        let tilde = |p: PathBuf| match p.strip_prefix("~") {
            Ok(rest) => home.as_ref().map_or(p.clone(), |h| h.join(rest)),
            Err(_) => p,
        };
        // Pi's order (main.ts:746-749): the variable, then `sessionDir` in the global settings.json
        // (settings-manager.ts:729), then `<agent dir>/sessions`.
        let pi_dir = var("PI_CODING_AGENT_DIR")
            .map(tilde)
            .or_else(|| in_home(".pi/agent"));
        let pi = var("PI_CODING_AGENT_SESSION_DIR")
            .map(tilde)
            .or_else(|| {
                let settings = pi_dir.as_ref()?.join("settings.json");
                let dir = json_str(&settings, "sessionDir").filter(|d| !d.is_empty())?;
                Some(tilde(PathBuf::from(dir)))
            })
            .or_else(|| pi_dir.map(|d| d.join("sessions")));
        let crush = var("CRUSH_GLOBAL_DATA")
            .or_else(|| var("XDG_DATA_HOME").map(|d| d.join("crush")))
            .or_else(|| in_home(".local/share/crush"));
        Roots {
            claude: var("CLAUDE_CONFIG_DIR").or_else(|| in_home(".claude")),
            codex: var("CODEX_HOME").or_else(|| in_home(".codex")),
            opencode,
            gemini: var("GEMINI_CLI_HOME")
                .map(|h| h.join(".gemini"))
                .or_else(|| in_home(".gemini")),
            antigravity: in_home(".gemini/antigravity-cli"),
            pi,
            grok: var("GROK_HOME").or_else(|| in_home(".grok")),
            crush,
            kiro: var("KIRO_HOME").or_else(|| in_home(".kiro")),
        }
    }
}

/// A session found on disk, not parsed yet. `(agent, source)` identifies it; `id` can repeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    pub agent: Agent,
    pub id: String,
    pub source: Source,
    /// Parent session when the file layout records it (Claude, Gemini, OpenCode). Codex child
    /// threads name their parent only inside the file: see `Session.parent` after parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Last write, epoch ms (file mtime, or the database's own update time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// List sessions under the roots. A missing or unreadable root becomes a warning, never a failure.
pub fn discover(roots: &Roots) -> (Vec<SessionRef>, Vec<Warning>) {
    let mut found = Found::default();
    if let Some(root) = &roots.claude {
        claude(&root.join("projects"), &mut found);
    }
    if let Some(root) = &roots.codex {
        for dir in ["sessions", "archived_sessions"] {
            for path in found.walk(&root.join(dir), 4) {
                if let Some(id) = codex::thread_id(&file_name(&path)) {
                    found.push(Agent::Codex, id.to_string(), &path, None);
                }
            }
        }
    }
    if let Some(root) = &roots.opencode {
        opencode_root(root, &mut found);
    }
    if let Some(root) = &roots.gemini {
        gemini(&root.join("tmp"), &mut found);
    }
    if let Some(root) = &roots.antigravity {
        antigravity_root(&root.join("brain"), &mut found);
    }
    if let Some(root) = &roots.pi {
        pi(root, &mut found);
    }
    if let Some(root) = &roots.grok {
        grok(&root.join("sessions"), &mut found);
        grok_store(&root.join("agent-host/sessions"), &mut found);
    }
    if let Some(root) = &roots.crush {
        crush_root(root, &mut found);
    }
    if let Some(root) = &roots.kiro {
        kiro(&root.join("sessions"), &mut found);
    }
    (found.refs, found.warnings)
}

#[derive(Default)]
struct Found {
    refs: Vec<SessionRef>,
    warnings: Vec<Warning>,
}

impl Found {
    fn push(&mut self, agent: Agent, id: String, path: &Path, parent_id: Option<String>) {
        let source = Source::File {
            path: path.to_path_buf(),
        };
        let updated_at = mtime_ms(path);
        self.refs.push(SessionRef {
            agent,
            id,
            source,
            parent_id,
            updated_at,
        });
    }

    fn warn(&mut self, message: String) {
        self.warnings.push(Warning {
            line: None,
            message,
        });
    }

    /// Sorted entries of a directory. A missing directory is empty; any other read error
    /// becomes a warning, so an unreadable history never looks like an empty one.
    fn entries(&mut self, dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = match std::fs::read_dir(dir) {
            Ok(rd) => {
                let mut paths = Vec::new();
                for entry in rd {
                    match entry {
                        Ok(entry) => paths.push(entry.path()),
                        Err(e) => self.warn(format!("{}: {e}", dir.display())),
                    }
                }
                paths
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                self.warn(format!("{}: {e}", dir.display()));
                Vec::new()
            }
        };
        out.sort();
        out
    }

    fn dirs(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.entries(dir)
            .into_iter()
            .filter(|p| p.is_dir())
            .collect()
    }

    fn files(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.entries(dir)
            .into_iter()
            .filter(|p| p.is_file())
            .collect()
    }

    /// Every file under `dir`, at most `depth` directories deep.
    fn walk(&mut self, dir: &Path, depth: usize) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for path in self.entries(dir) {
            if !path.is_dir() {
                out.push(path);
            } else if depth > 0 {
                out.extend(self.walk(&path, depth - 1));
            }
        }
        out
    }
}

/// `projects/<dir>/<id>.jsonl` and `projects/<dir>/<id>/subagents/**/agent-*.jsonl`.
fn claude(projects: &Path, found: &mut Found) {
    for project in found.dirs(projects) {
        let (sessions, files): (Vec<PathBuf>, Vec<PathBuf>) = found
            .entries(&project)
            .into_iter()
            .partition(|p| p.is_dir());
        for path in files {
            if let Some(id) = file_name(&path).strip_suffix(".jsonl") {
                found.push(Agent::Claude, id.to_string(), &path, None);
            }
        }
        for session in sessions {
            let parent = file_name(&session);
            for path in found.walk(&session.join("subagents"), 3) {
                let name = file_name(&path);
                let Some(agent_id) = name
                    .strip_suffix(".jsonl")
                    .and_then(|s| s.strip_prefix("agent-"))
                else {
                    continue;
                };
                let meta = std::fs::read(path.with_extension("meta.json")).ok();
                let nested = meta
                    .and_then(|m| serde_json::from_slice::<Value>(&m).ok())
                    .and_then(|m| m.get("parentAgentId")?.as_str().map(str::to_string));
                found.push(
                    Agent::Claude,
                    agent_id.to_string(),
                    &path,
                    Some(nested.unwrap_or(parent.clone())),
                );
            }
        }
    }
}

/// Every `opencode*.db` in the data dir (or the one database given), then legacy JSON storage
/// sessions that no database already holds.
fn opencode_root(root: &Path, found: &mut Found) {
    let dbs: Vec<PathBuf> = if root.is_file() {
        vec![root.to_path_buf()]
    } else {
        found
            .files(root)
            .into_iter()
            .filter(|p| {
                let name = file_name(p);
                name.starts_with("opencode") && name.ends_with(".db")
            })
            .collect()
    };
    let mut seen = HashSet::new();
    for db in dbs {
        match opencode::list(&db) {
            Ok(refs) => {
                seen.extend(refs.iter().map(|r| r.id.clone()));
                found.refs.extend(refs);
            }
            Err(e) => found.warn(format!("{}: {e}", db.display())),
        }
    }
    let storage = if root.is_file() {
        root.with_file_name("storage")
    } else {
        root.join("storage")
    };
    for project in found.dirs(&storage.join("session")) {
        for path in found.files(&project) {
            let name = file_name(&path);
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            if seen.insert(id.to_string()) {
                found.push(Agent::Opencode, id.to_string(), &path, None);
            }
        }
    }
}

/// `tmp/<project>/chats/session-*.json[l]` and subagents in `chats/<parent session id>/*.jsonl`.
/// A G1 `.json` resumed by a newer CLI leaves a `.jsonl` twin: the `.jsonl` wins.
fn gemini(tmp: &Path, found: &mut Found) {
    for project in found.dirs(tmp) {
        let chats = project.join("chats");
        let mut chat_files = found.files(&chats);
        chat_files.retain(|p| {
            let ext = p.extension().and_then(|e| e.to_str());
            ext == Some("jsonl")
                || ext == Some("json") && !chats.join(format!("{}l", file_name(p))).exists()
        });
        for path in chat_files {
            let id = gemini_id(&path);
            found.push(Agent::Gemini, id, &path, None);
        }
        for parent in found.dirs(&chats) {
            let parent_id = file_name(&parent);
            for path in found
                .files(&parent)
                .into_iter()
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            {
                let id = gemini_id(&path);
                found.push(Agent::Gemini, id, &path, Some(parent_id.clone()));
            }
        }
    }
}

/// `brain/<id>/.system_generated/logs/transcript_full.jsonl`, else `transcript.jsonl`.
fn antigravity_root(brain: &Path, found: &mut Found) {
    for conversation in found.dirs(brain) {
        let logs = conversation.join(".system_generated/logs");
        let full = logs.join(antigravity::FULL);
        let path = if full.is_file() {
            full
        } else {
            logs.join("transcript.jsonl")
        };
        if path.is_file() {
            found.push(Agent::Antigravity, file_name(&conversation), &path, None);
        }
    }
}

/// `--<cwd>--/<timestamp>_<id>.jsonl`, and `*.jsonl` directly in a session dir Pi was given.
fn pi(root: &Path, found: &mut Found) {
    for path in found.walk(root, 1) {
        if path.extension().is_some_and(|e| e == "jsonl") {
            let id = header_str(&path, "id").unwrap_or_else(|| {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                stem.split_once('_').map_or(stem, |(_, id)| id).to_string()
            });
            found.push(Agent::Pi, id, &path, None);
        }
    }
}

/// Grok 2.x: `agent-host/sessions/<id>/session.sqlite`, one store per session.
fn grok_store(sessions: &Path, found: &mut Found) {
    for session in found.dirs(sessions) {
        let path = session.join(crate::grok::STORE);
        if path.is_file() {
            let id = json_str(&session.join("meta.json"), "sessionId");
            found.push(
                Agent::Grok,
                id.unwrap_or_else(|| file_name(&session)),
                &path,
                None,
            );
        }
    }
}

/// `sessions/<url-encoded cwd>/<id>/updates.jsonl`; `summary.json` names a subagent's parent.
fn grok(sessions: &Path, found: &mut Found) {
    for bucket in found.dirs(sessions) {
        for session in found.dirs(&bucket) {
            let path = session.join("updates.jsonl");
            if path.is_file() {
                let parent = json_str(&session.join("summary.json"), "parent_session_id");
                found.push(Agent::Grok, file_name(&session), &path, parent);
            }
        }
    }
}

/// The `crush.db` of every project in `projects.json` (or the one database given). A project
/// whose database is gone is a warning.
fn crush_root(root: &Path, found: &mut Found) {
    let dbs = if root.is_file() {
        vec![root.to_path_buf()]
    } else {
        let registry = root.join("projects.json");
        let projects = match std::fs::read(&registry) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => v.get("projects").and_then(Value::as_array).cloned(),
                Err(e) => {
                    found.warn(format!("{}: {e}", registry.display()));
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                found.warn(format!("{}: {e}", registry.display()));
                None
            }
        };
        let mut dbs: Vec<PathBuf> = Vec::new();
        for p in projects.unwrap_or_default() {
            let field = |k: &str| p.get(k).and_then(Value::as_str).map(PathBuf::from);
            let Some(data) = field("data_dir") else {
                continue;
            };
            // A relative data dir is relative to its project.
            let data = match field("path") {
                Some(project) if data.is_relative() => project.join(data),
                _ => data,
            };
            let db = data.join("crush.db");
            if !dbs.contains(&db) {
                dbs.push(db);
            }
        }
        dbs
    };
    for db in dbs {
        if !db.is_file() {
            found.warn(format!(
                "{}: crush project database is missing",
                db.display()
            ));
            continue;
        }
        match crush::list(&db) {
            Ok(refs) => found.refs.extend(refs),
            Err(e) => found.warn(format!("{}: {e}", db.display())),
        }
    }
}

/// `sessions/<bucket>/sess_<id>/messages.jsonl` and subagent runs in `sub-executions/*.jsonl`.
fn kiro(sessions: &Path, found: &mut Found) {
    for bucket in found.dirs(sessions) {
        for session in found.dirs(&bucket) {
            let id = file_name(&session);
            if !id.starts_with("sess_") {
                continue;
            }
            let path = session.join("messages.jsonl");
            if path.is_file() {
                let parent = json_str(&session.join("session.json"), "parentSessionId");
                found.push(Agent::Kiro, id.clone(), &path, parent);
            }
            for sub in found.files(&session.join("sub-executions")) {
                if sub.extension().is_some_and(|e| e == "jsonl") {
                    let sub_id = sub.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
                    found.push(Agent::Kiro, sub_id.to_string(), &sub, Some(id.clone()));
                }
            }
        }
    }
}

/// A string field of a small JSON file, `None` when the file or field is missing.
fn json_str(path: &Path, key: &str) -> Option<String> {
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    v.get(key)?.as_str().map(str::to_string)
}

/// A string field of a JSONL file's first line.
fn header_str(path: &Path, key: &str) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(f).read_line(&mut line).ok()?;
    let v: Value = serde_json::from_str(&line).ok()?;
    v.get(key)?.as_str().map(str::to_string)
}

/// The header's `sessionId` of a JSONL chat, else the file stem.
fn gemini_id(path: &Path) -> String {
    header_str(path, "sessionId").unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    })
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn roots_from_env_precedence_and_tilde() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let roots = |vars: &[(&str, &str)]| {
            let mut map: std::collections::HashMap<String, std::ffi::OsString> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.into()))
                .collect();
            map.insert("HOME".into(), home.clone().into());
            Roots::from_vars(|k| map.get(k).cloned())
        };
        let r = roots(&[]);
        assert_eq!(r.pi, Some(home.join(".pi/agent/sessions")));
        assert_eq!(r.grok, Some(home.join(".grok")));
        assert_eq!(r.kiro, Some(home.join(".kiro")));
        assert_eq!(r.crush, Some(home.join(".local/share/crush")));
        assert_eq!(r.antigravity, Some(home.join(".gemini/antigravity-cli")));

        // Pi: the agent dir with ~, then settings.json sessionDir, then the session variable.
        let r = roots(&[("PI_CODING_AGENT_DIR", "~/pi")]);
        assert_eq!(r.pi, Some(home.join("pi/sessions")));
        touch(
            &home.join("pi/settings.json"),
            r#"{"sessionDir": "~/kept"}"#,
        );
        let r = roots(&[("PI_CODING_AGENT_DIR", "~/pi")]);
        assert_eq!(r.pi, Some(home.join("kept")));
        let r = roots(&[
            ("PI_CODING_AGENT_DIR", "~/pi"),
            ("PI_CODING_AGENT_SESSION_DIR", "~/env"),
        ]);
        assert_eq!(r.pi, Some(home.join("env")));

        let r = roots(&[
            ("CRUSH_GLOBAL_DATA", "/g"),
            ("XDG_DATA_HOME", "/x"),
            ("GROK_HOME", "/gh"),
            ("KIRO_HOME", ""),
        ]);
        assert_eq!(r.crush, Some(PathBuf::from("/g")));
        assert_eq!(r.grok, Some(PathBuf::from("/gh")));
        assert_eq!(
            r.kiro,
            Some(home.join(".kiro")),
            "an empty variable is unset"
        );
        assert_eq!(
            roots(&[("XDG_DATA_HOME", "/x")]).crush,
            Some(PathBuf::from("/x/crush"))
        );
    }

    #[test]
    fn finds_every_layout() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        touch(&r.join("claude/projects/-work/s1.jsonl"), "{}");
        touch(
            &r.join("claude/projects/-work/s1/subagents/agent-a1.jsonl"),
            "{}",
        );
        touch(
            &r.join("claude/projects/-work/s1/subagents/agent-a2.jsonl"),
            "{}",
        );
        touch(
            &r.join("claude/projects/-work/s1/subagents/agent-a2.meta.json"),
            r#"{"parentAgentId":"a1"}"#,
        );
        touch(
            &r.join("claude/projects/-work/s1/subagents/workflows/w1/agent-x-1f.jsonl"),
            "{}",
        );
        touch(
            &r.join("claude/projects/-work/s1/subagents/workflows/w1/journal.jsonl"),
            "{}",
        );
        let uuid = "019a0000-0000-7000-8000-000000000001";
        touch(
            &r.join(format!(
                "codex/sessions/2026/10/11/rollout-2026-10-11T14-50-06-{uuid}.jsonl"
            )),
            "{}",
        );
        touch(
            &r.join(format!(
                "codex/archived_sessions/rollout-2026-01-01T00-00-00-{uuid}_r2.jsonl.zst"
            )),
            "",
        );
        touch(&r.join("gemini/tmp/p/chats/session-a.json"), "{}");
        touch(
            &r.join("gemini/tmp/p/chats/session-a.jsonl"),
            r#"{"sessionId":"g-1","projectHash":"h"}"#,
        );
        touch(&r.join("gemini/tmp/p/chats/session-b.json"), "{}");
        touch(
            &r.join("gemini/tmp/p/chats/g-1/agent-7.jsonl"),
            r#"{"sessionId":"g-2","projectHash":"h"}"#,
        );
        let roots = Roots {
            claude: Some(r.join("claude")),
            codex: Some(r.join("codex")),
            opencode: Some(r.join("missing-opencode")),
            gemini: Some(r.join("gemini")),
            ..Default::default()
        };
        let (refs, _) = discover(&roots);
        let got: Vec<(Agent, &str, Option<&str>)> = refs
            .iter()
            .map(|s| (s.agent, s.id.as_str(), s.parent_id.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                (Agent::Claude, "s1", None),
                (Agent::Claude, "a1", Some("s1")),
                (Agent::Claude, "a2", Some("a1")),
                (Agent::Claude, "x-1f", Some("s1")),
                (Agent::Codex, uuid, None),
                (Agent::Codex, uuid, None),
                (Agent::Gemini, "g-1", None),
                (Agent::Gemini, "session-b", None),
                (Agent::Gemini, "g-2", Some("g-1")),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_dir_is_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let locked = t.path().join("projects/-work");
        touch(&locked.join("s1.jsonl"), "{}");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (refs, warnings) = discover(&Roots {
            claude: Some(t.path().into()),
            ..Default::default()
        });
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(refs.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn missing_roots_are_empty_not_errors() {
        let roots = Roots {
            claude: Some("/nonexistent/x".into()),
            ..Default::default()
        };
        let (refs, warnings) = discover(&roots);
        assert!(refs.is_empty() && warnings.is_empty());
    }
}
