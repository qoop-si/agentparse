//! Read-only SQLite access shared by the database products (OpenCode, Crush).
//!
//! A database is opened read-only and read through SQLite, so rows still in the WAL of a
//! running agent are seen and nothing is ever written.

use crate::util::Obj;
use crate::{Error, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(crate) fn sql_err(e: rusqlite::Error) -> Error {
    Error::Sqlite(e.to_string())
}

/// An open database. A copy made to read it is removed with the connection.
pub(crate) struct Db {
    conn: Connection,
    _copy: Option<TempCopy>,
}

impl std::ops::Deref for Db {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

/// Open a database to read, without ever creating a file beside it. Any SQLite reader of a
/// WAL database makes `-wal` and `-shm` files when it can, and fails in a read-only folder
/// when they are missing, so the way in depends on what is already there:
/// - `-wal` and `-shm` both exist (a running agent): read through them, newest commits included,
///   or from a copy when that `-shm` cannot be used (another user's, or stale on a read-only mount);
/// - no `-wal`: every commit is in the main file, read it as `immutable` (no locks, no files);
/// - a `-wal` without `-shm`: no live shared index to join, so read a copy of both.
pub(crate) fn open(db: &Path) -> Result<Db> {
    std::fs::metadata(db)?; // a missing file is an I/O error, not an empty database
    let wal = beside(db, "-wal");
    let (conn, copy) = match (wal.exists(), beside(db, "-shm").exists()) {
        (true, true) => match connect(db, false).and_then(|c| touch(&c).map(|()| c)) {
            Ok(c) => (c, None),
            Err(_) => copied(db, &wal)?,
        },
        // ponytail: an agent that starts writing and checkpoints into the main file during this
        // read could change it under the immutable reader; that window is one parse, in ms.
        (false, _) => (connect(db, true)?, None),
        // ponytail: copies the whole database on every open; a -wal left without its -shm is a
        // crashed or exclusive-mode writer, rare enough. Cache the copy if it shows up in profiles.
        (true, false) => copied(db, &wal)?,
    };
    Ok(Db { conn, _copy: copy })
}

fn copied(db: &Path, wal: &Path) -> Result<(Connection, Option<TempCopy>)> {
    let copy = TempCopy::new(db, wal)?;
    Ok((connect(&copy.db, false)?, Some(copy)))
}

/// SQLite opens the WAL index on the first read, so a `-shm` it cannot use fails only there.
fn touch(conn: &Connection) -> Result<()> {
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(sql_err)
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn connect(db: &Path, immutable: bool) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if immutable {
        let uri = uri(&db.to_string_lossy(), cfg!(windows)) + "?immutable=1";
        Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)
    } else {
        Connection::open_with_flags(db, flags)
    }
    .map_err(sql_err)?;
    conn.busy_timeout(Duration::from_secs(2)).map_err(sql_err)?;
    Ok(conn)
}

/// `file:` URI of a path (sqlite.org/uri.html): `%`, `?` and `#` escaped. An absolute path gets an
/// empty authority (`file:///..`). On Windows the verbatim prefix (`\\?\`, `\\?\UNC\`) is
/// dropped, `\` becomes `/`, and an absolute drive path is written `file:///C:/..`.
fn uri(path: &str, windows: bool) -> String {
    let mut path = path.to_string();
    if windows {
        if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            path = format!(r"\\{rest}");
        } else if let Some(rest) = path.strip_prefix(r"\\?\") {
            path = rest.to_string();
        }
        path = path.replace('\\', "/");
    }
    let b = path.as_bytes();
    let drive =
        windows && b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/';
    let mut out = String::from(match (drive, path.starts_with('/')) {
        (true, _) => "file:///",
        (false, true) => "file://",
        (false, false) => "file:",
    });
    for c in path.chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// A database and its `-wal` copied into a fresh temporary folder, removed on drop.
struct TempCopy {
    dir: PathBuf,
    db: PathBuf,
}

impl TempCopy {
    fn new(db: &Path, wal: &Path) -> Result<TempCopy> {
        let dir = private_dir()?;
        let copy = TempCopy {
            db: dir.join("db"),
            dir,
        };
        std::fs::copy(db, &copy.db)?;
        std::fs::copy(wal, beside(&copy.db, "-wal"))?;
        Ok(copy)
    }
}

/// A new folder only this user can open, under the temp dir. Its name is hard to guess and it
/// must not exist yet, so a folder planted by someone else or left by a killed run is never used.
fn private_dir() -> Result<PathBuf> {
    static N: AtomicU64 = AtomicU64::new(0);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let mut last = None;
    for _ in 0..8 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("agentparse-{}-{nanos:x}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.expect("eight attempts").into())
}

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(sql_err)
}

pub(crate) fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .map_err(sql_err)?;
    let names = stmt
        .query_map([table], |r| r.get::<_, String>(0))
        .map_err(sql_err)?;
    names
        .collect::<std::result::Result<_, _>>()
        .map_err(sql_err)
}

fn cell(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(b) | ValueRef::Blob(b) => {
            Value::String(String::from_utf8_lossy(b).into_owned())
        }
    }
}

/// `SELECT *` rows as column-name maps, so older schemas with fewer columns need no special case.
pub(crate) fn rows_as_maps(conn: &Connection, query: &str, session_id: &str) -> Result<Vec<Obj>> {
    let mut stmt = conn.prepare(query).map_err(sql_err)?;
    let names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let rows = stmt
        .query_map(params![session_id], |r| {
            names
                .iter()
                .enumerate()
                .map(|(i, n)| Ok((n.clone(), cell(r.get_ref(i)?))))
                .collect::<rusqlite::Result<Obj>>()
        })
        .map_err(sql_err)?;
    rows.collect::<std::result::Result<_, _>>().map_err(sql_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// A WAL database with `n` rows, its writer kept open with checkpoints off.
    fn writer(path: &Path, n: i64) -> Connection {
        let w = Connection::open(path).unwrap();
        w.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; CREATE TABLE t (x);",
        )
        .unwrap();
        for i in 0..n {
            w.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
        }
        w
    }

    fn rows(db: &Path) -> i64 {
        open(db)
            .unwrap()
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    fn read_only(dir: &Path, on: bool) {
        let mode = if on { 0o555 } else { 0o755 };
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_live_writers_newest_rows_are_read() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("a.db");
        let w = writer(&db, 3);
        assert_eq!(rows(&db), 3);
        w.execute("INSERT INTO t VALUES (9)", []).unwrap();
        assert_eq!(rows(&db), 4);
        assert_eq!(names(t.path()), ["a.db", "a.db-shm", "a.db-wal"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_wal_database_gets_no_side_files() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("a.db");
        drop(writer(&db, 2));
        assert_eq!(names(t.path()), ["a.db"]);
        assert_eq!(rows(&db), 2);
        assert_eq!(
            names(t.path()),
            ["a.db"],
            "nothing created beside the database"
        );
        read_only(t.path(), true);
        let in_read_only_folder =
            open(&db).map(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)));
        read_only(t.path(), false);
        assert_eq!(in_read_only_folder.unwrap().unwrap(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_wal_without_its_index_is_read_from_a_copy() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("a.db");
        let _w = writer(&db, 5);
        // The database and its WAL as a backup or a crashed writer leaves them, with no -shm.
        let dir = t.path().join("copy");
        std::fs::create_dir(&dir).unwrap();
        std::fs::copy(&db, dir.join("a.db")).unwrap();
        std::fs::copy(beside(&db, "-wal"), dir.join("a.db-wal")).unwrap();
        read_only(&dir, true);
        let n = open(&dir.join("a.db"))
            .map(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)));
        let after = names(&dir);
        read_only(&dir, false);
        assert_eq!(n.unwrap().unwrap(), 5, "rows only in the WAL are read");
        assert_eq!(after, ["a.db", "a.db-wal"]);
    }

    #[test]
    fn uri_of_unix_and_windows_paths() {
        assert_eq!(uri("/a/b?#%.db", false), "file:///a/b%3f%23%25.db");
        assert_eq!(uri("rel/x.db", false), "file:rel/x.db");
        assert_eq!(uri("c:/x.db", false), "file:c:/x.db", "no drives on unix");
        assert_eq!(uri(r"C:\Users\a\x.db", true), "file:///C:/Users/a/x.db");
        assert_eq!(uri(r"\\?\C:\Users\a\x.db", true), "file:///C:/Users/a/x.db");
        assert_eq!(
            uri(r"\\?\UNC\srv\share\x.db", true),
            "file:////srv/share/x.db"
        );
        assert_eq!(
            uri(r"C:x.db", true),
            "file:C:x.db",
            "drive-relative is not absolute"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unusable_shm_falls_back_to_a_copy() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("a.db");
        let _w = writer(&db, 4);
        // A read-only folder holding the database, its WAL and an index this user cannot read
        // (another user's): no writer in this process, so SQLite cannot share a live index.
        let dir = t.path().join("ro");
        std::fs::create_dir(&dir).unwrap();
        std::fs::copy(&db, dir.join("a.db")).unwrap();
        std::fs::copy(beside(&db, "-wal"), dir.join("a.db-wal")).unwrap();
        std::fs::write(dir.join("a.db-shm"), vec![0u8; 32768]).unwrap();
        std::fs::set_permissions(dir.join("a.db-shm"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        read_only(&dir, true);
        let n = open(&dir.join("a.db"))
            .map(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)));
        read_only(&dir, false);
        assert_eq!(n.unwrap().unwrap(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn copies_go_to_a_new_private_folder() {
        let a = private_dir().unwrap();
        let b = private_dir().unwrap();
        assert_ne!(a, b);
        let mode = std::fs::metadata(&a).unwrap().permissions().mode() & 0o777;
        std::fs::remove_dir(&a).unwrap();
        std::fs::remove_dir(&b).unwrap();
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn uri_escapes_query_characters() {
        let t = tempfile::tempdir().unwrap();
        // Windows refuses `?` in a file name, so it is tested on unix only.
        let name = if cfg!(windows) { "a#c%d" } else { "a?b#c%d" };
        let dir = t.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("a.db");
        drop(writer(&db, 1));
        assert_eq!(rows(&db), 1);
    }
}
