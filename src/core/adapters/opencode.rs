use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use rusqlite::Connection;

use crate::core::adapters::Adapter;
use crate::core::adapters::claude::{short, value_text};
use crate::core::event::{Event, Role, Source, Tokens};
use crate::providers::opencode::{
    OpenCodeMessage, message_model, message_usage, open_read_only, read_messages_v2, split_source,
};
use crate::util::substantive_text;

/// Reads one session of an OpenCode database
///
/// A session's source path is `<db path>#<session id>`. The database is opened read-only. Each event's source
/// file is that path and its offset is the message's `seq`. The `ai` title is the session title unless it is
/// empty or a placeholder, and the `prompt` title is the first line of the first user message that has
/// substantive text, cut to a fixed width.
#[derive(Default, Debug)]
pub struct OpenCode;

impl Adapter for OpenCode {
    /// Reads every message of the session named by `file`
    ///
    /// `from` is ignored. Returns the number of messages read as the offset.
    fn read(&mut self, file: &Path, _from: u64) -> io::Result<(Vec<Event>, u64)> {
        let (db, id) =
            split_source(&file.to_string_lossy()).ok_or_else(|| io::Error::other("not an OpenCode source"))?;
        read_session(&db, &id, file).map_err(io::Error::other)
    }
}

/// The update time in milliseconds and the message count of one session
pub fn stamp(source: &Path) -> Result<(u64, i64)> {
    let (db, id) = split_source(&source.to_string_lossy()).ok_or_else(|| anyhow::anyhow!("not an OpenCode source"))?;
    let (time, count) = open_read_only(&db)?.query_row(
        "select s.time_updated, (select count(*) from session_message m where m.session_id = s.id)
         from session_v2 s where s.id = ?1",
        [&id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    Ok((count as u64, time))
}

/// Lists the sessions of a database as `(source path, message count, update time in milliseconds)`
///
/// A database without the session tables lists nothing.
pub fn sessions(db: &Path) -> Vec<(PathBuf, u64, i64)> {
    let list = |conn: Connection| -> Result<Vec<(PathBuf, u64, i64)>> {
        let mut stmt = conn.prepare(
            "select s.id, s.time_updated, (select count(*) from session_message m where m.session_id = s.id)
             from session_v2 s",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, time, count) = row?;
            found.push((PathBuf::from(format!("{}#{id}", db.display())), count as u64, time));
        }
        Ok(found)
    };
    open_read_only(db).and_then(list).unwrap_or_default()
}

/// The time of a millisecond count since the epoch
fn at(ms: i64) -> Option<SystemTime> {
    Some(SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).ok()?))
}

/// The text of a user or assistant message; reasoning and tool calls are left out
fn message_text(message: &OpenCodeMessage) -> String {
    match message.kind.as_str() {
        "user" => message.data["text"].as_str().unwrap_or_default().trim().to_string(),
        _ => message.data["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"].as_str() == Some("text"))
            .filter_map(|part| part["text"].as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Reads the events of session `id` in `db`; `file` is the source path
fn read_session(db: &Path, id: &str, file: &Path) -> Result<(Vec<Event>, u64)> {
    let conn = open_read_only(db)?;
    let (title, directory) = conn.query_row("select title, directory from session_v2 where id = ?1", [id], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let messages = read_messages_v2(&conn, id)?;
    let source = |offset: i64| Source {
        file: file.to_path_buf(),
        offset: offset as u64,
    };
    let mut events = Vec::new();
    let first = source(messages.first().map_or(0, |m| m.seq));
    if let Some(cwd) = directory {
        events.push(Event::Meta {
            cwd: Some(cwd),
            model: None,
            effort: None,
            source: first.clone(),
        });
    }
    if let Some(title) = title.filter(|t| !t.trim().is_empty() && !t.starts_with("New session - ")) {
        events.push(Event::Title {
            kind: "ai".to_string(),
            text: short(&title),
            source: first,
        });
    }
    let mut prompt_seen = false;
    for message in &messages {
        let role = match message.kind.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => continue,
        };
        let when = at(message.time_ms);
        let message_id = message.seq.to_string();
        let text = message_text(message);
        if role == Role::Assistant {
            if let Some(model) = message_model(&message.data) {
                events.push(Event::Meta {
                    cwd: None,
                    model: Some(model),
                    effort: None,
                    source: source(message.seq),
                });
            }
            if let Some(usage) = message_usage(&message.data) {
                let count = |key: &str| usage[key].as_u64().unwrap_or(0);
                events.push(Event::Usage {
                    message_id: message_id.clone(),
                    tokens: Tokens {
                        input: count("input"),
                        output: count("output"),
                        cache_read: count("cache_read"),
                        cache_write: count("cache_write"),
                    },
                    source: source(message.seq),
                });
            }
        }
        if !text.is_empty() {
            if role == Role::User && !prompt_seen && substantive_text(&text) {
                prompt_seen = true;
                events.push(Event::Title {
                    kind: "prompt".to_string(),
                    text: short(&text),
                    source: source(message.seq),
                });
            }
            events.push(Event::Message {
                role,
                text,
                at: when,
                id: message_id,
                source: source(message.seq),
            });
        }
        for part in message.data["content"].as_array().into_iter().flatten() {
            if part["type"].as_str() == Some("tool") {
                let input = part.pointer("/state/input").or_else(|| part.get("input"));
                events.push(Event::ToolCall {
                    id: part["id"].as_str().unwrap_or("").to_string(),
                    name: part["name"]
                        .as_str()
                        .or_else(|| part["tool"].as_str())
                        .unwrap_or("tool")
                        .to_string(),
                    input: input.filter(|v| !v.is_null()).map(value_text).unwrap_or_default(),
                    at: when,
                    source: source(message.seq),
                });
            }
        }
    }
    Ok((events, messages.len() as u64))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes a synthetic database with two sessions
    pub(crate) fn write_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            create table session_v2 (id text primary key, title text, directory text, time_updated integer);
            create table session_message (id text primary key, session_id text, type text,
                seq integer, time_created integer, data text);
            insert into session_v2 values ('ses_1','New session - x','/tmp/demo',1775839779464);
            insert into session_v2 values ('ses_2','Named session','/tmp/other',1775839000000);
            insert into session_message values
              ('m1','ses_1','user',1,1775839680000,'{"text":"synthetic oc prompt"}'),
              ('m2','ses_1','assistant',2,1775839690000,
               '{"model":{"id":"oc-demo"},"tokens":{"input":10,"output":20,"cache":{"read":4,"write":5}},"content":[{"type":"reasoning","text":"hidden"},{"type":"text","text":"synthetic oc reply"},{"type":"tool","id":"t1","name":"grep","state":{"input":{"q":"x"}}}]}'),
              ('m3','ses_1','idle',3,1775839700000,'{"text":"noise"}'),
              ('m4','ses_2','user',1,1775838000000,'{"text":"second session prompt"}');
            "#,
        )
        .unwrap();
    }

    /// Messages, tools, title, meta and usage come out with the message `seq` as offset
    #[test]
    fn reads_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        write_db(&db);
        let source = PathBuf::from(format!("{}#ses_1", db.display()));
        let (events, count) = OpenCode.read(&source, 7).unwrap();
        assert_eq!(count, 3);
        let kinds: Vec<_> = events
            .iter()
            .map(|e| match e {
                Event::Meta { cwd: Some(c), .. } => format!("cwd {c}"),
                Event::Meta { model: Some(m), .. } => format!("model {m}"),
                Event::Title { kind, text, .. } => format!("{kind} {text}"),
                Event::Message { role, text, id, .. } => format!("{id} {role:?} {text}"),
                Event::ToolCall { id, name, input, .. } => format!("{id} {name} {input}"),
                Event::Usage { tokens, .. } => format!("usage {} {}", tokens.input, tokens.cache_write),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "cwd /tmp/demo",
                "prompt synthetic oc prompt",
                "1 User synthetic oc prompt",
                "model oc-demo",
                "usage 10 5",
                "2 Assistant synthetic oc reply",
                "t1 grep {\"q\":\"x\"}",
            ]
        );
        assert_eq!(events[5].source().offset, 2);
        assert_eq!(events[5].source().file, source);
    }

    /// Listing gives one source per session, and reading creates no side files
    #[test]
    fn lists_sessions_without_side_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        write_db(&db);
        Connection::open(&db)
            .unwrap()
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        let _ = std::fs::remove_file(dir.path().join("opencode.db-wal"));
        let _ = std::fs::remove_file(dir.path().join("opencode.db-shm"));
        let mut found = sessions(&db);
        found.sort();
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].1, found[0].2), (3, 1775839779464));
        assert_eq!(stamp(&found[0].0).unwrap(), (3, 1775839779464));
        OpenCode.read(&found[0].0, 0).unwrap();
        assert!(!dir.path().join("opencode.db-wal").exists());
        assert!(!dir.path().join("opencode.db-shm").exists());
    }
}
