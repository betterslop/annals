//! Read access to OpenCode's SQLite database, shared by the store adapter and `collect`
//!
//! OpenCode keeps every session in one SQLite file. A session's source path is `<db path>#<session id>`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

/// One `session_message` row.
pub struct OpenCodeMessage {
    pub seq: i64,
    pub kind: String,
    pub time_ms: i64,
    pub data: Value,
}

/// Split `<db path>#<session id>` into its parts.
pub fn split_source(source_path: &str) -> Option<(PathBuf, String)> {
    let (db, id) = source_path.rsplit_once('#')?;
    Some((PathBuf::from(db), id.to_string()))
}

/// Open the database read-only. A WAL-mode database without live `-wal`/`-shm`
/// files is opened immutable so SQLite creates no side files. While OpenCode
/// holds the database open (both side files exist), a plain read-only
/// connection shares them and sees writes that are not checkpointed yet.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let wal_in_use = ["-wal", "-shm"].iter().all(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name).exists()
    });
    if wal_in_use {
        return Ok(Connection::open_with_flags(path, read_only)?);
    }
    let uri = immutable_uri(&path.to_string_lossy(), cfg!(windows));
    Ok(Connection::open_with_flags(
        uri,
        read_only | OpenFlags::SQLITE_OPEN_URI,
    )?)
}

/// SQLite URI opening `path` immutably. Absolute paths get an empty authority
/// (`file:///...`) so a path starting with `//` isn't read as a host name, and
/// Windows paths use forward slashes with a leading `/` before the drive.
fn immutable_uri(path: &str, windows: bool) -> String {
    let mut escaped = String::new();
    for ch in path.chars() {
        match ch {
            '%' => escaped.push_str("%25"),
            '?' => escaped.push_str("%3f"),
            '#' => escaped.push_str("%23"),
            '\\' if windows => escaped.push('/'),
            _ => escaped.push(ch),
        }
    }
    if windows && escaped.as_bytes().get(1) == Some(&b':') {
        escaped.insert(0, '/');
    }
    let authority = if escaped.starts_with('/') { "//" } else { "" };
    format!("file:{authority}{escaped}?immutable=1")
}

/// Messages of one session in order.
pub fn read_messages_v2(conn: &Connection, session_id: &str) -> Result<Vec<OpenCodeMessage>> {
    let mut stmt = conn.prepare(
        "select seq, type, time_created, data from session_message
         where session_id = ?1 order by seq, time_created",
    )?;
    let rows = stmt.query_map([session_id], |row| {
        Ok(OpenCodeMessage {
            seq: row.get(0)?,
            kind: row.get(1)?,
            time_ms: row.get(2)?,
            data: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or(Value::Null),
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Model name of an assistant message (`data.model.id`).
pub fn message_model(data: &Value) -> Option<String> {
    data.pointer("/model/id").and_then(Value::as_str).map(str::to_string)
}

/// Token counts of an assistant message, in the shape `collect` emits.
pub fn message_usage(data: &Value) -> Option<Value> {
    let tokens = data.get("tokens")?;
    let count = |pointer: &str| tokens.pointer(pointer).and_then(Value::as_i64).unwrap_or(0);
    Some(json!({
        "input": count("/input"),
        "cache_write": count("/cache/write"),
        "cache_read": count("/cache/read"),
        "output": count("/output"),
        "reasoning": count("/reasoning"),
        "cost": data.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn model_and_usage_come_from_assistant_data() {
        let data = json!({"model":{"id":"qwen"},"cost":0.25,
            "tokens":{"input":10,"output":20,"reasoning":3,"cache":{"read":4,"write":5}}});
        assert_eq!(message_model(&data).as_deref(), Some("qwen"));
        let usage = message_usage(&data).unwrap();
        assert_eq!(usage["input"], 10);
        assert_eq!(usage["cache_read"], 4);
        assert_eq!(usage["reasoning"], 3);
        assert_eq!(usage["cost"], 0.25);
    }

    #[test]
    fn reading_creates_no_side_files() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("opencode.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "create table session_message (id text primary key, session_id text, type text,
                seq integer, time_created integer, data text);
             insert into session_message values ('m1','ses_1','user',1,1775839680000,'{\"text\":\"hi\"}');",
        )
        .unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        drop(conn);
        let _ = std::fs::remove_file(temp.path().join("opencode.db-wal"));
        let _ = std::fs::remove_file(temp.path().join("opencode.db-shm"));

        let messages = read_messages_v2(&open_read_only(&db).unwrap(), "ses_1").unwrap();

        assert_eq!(messages.len(), 1);
        assert!(!temp.path().join("opencode.db-wal").exists());
        assert!(!temp.path().join("opencode.db-shm").exists());
    }

    #[test]
    fn immutable_uris_handle_unix_and_windows_paths() {
        assert_eq!(
            immutable_uri("/home/me/state_5.sqlite", false),
            "file:///home/me/state_5.sqlite?immutable=1"
        );
        assert_eq!(
            immutable_uri("//odd/path#1?.sqlite", false),
            "file:////odd/path%231%3f.sqlite?immutable=1"
        );
        assert_eq!(
            immutable_uri(r"C:\Users\me\.codex\state_5.sqlite", true),
            "file:///C:/Users/me/.codex/state_5.sqlite?immutable=1"
        );
        // Backslashes are ordinary filename characters on Unix.
        assert_eq!(immutable_uri(r"rel\x.sqlite", false), r"file:rel\x.sqlite?immutable=1");
    }

    #[test]
    fn splits_source_path() {
        let (db, id) = split_source("/a/b#c/opencode.db#ses_1").unwrap();
        assert_eq!(db, PathBuf::from("/a/b#c/opencode.db"));
        assert_eq!(id, "ses_1");
    }
}
