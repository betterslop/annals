use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use chrono::DateTime;
use regex::Regex;
use serde_json::Value;

use crate::core::adapters::{Adapter, read_rows_at};
use crate::core::event::{Event, Role, Source, Tokens};

/// Title kinds from the one to show first to the one to show last
pub const TITLE_KINDS: [&str; 3] = ["custom", "ai", "prompt"];

const ACTION_MAX: usize = 80;

static TASK_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<task-id>([^<]+)</task-id>").unwrap());
static STATUS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<status>([^<]+)</status>").unwrap());

/// Reads the `timestamp` of a row
pub fn timestamp(row: &Value) -> Option<SystemTime> {
    let s = row["timestamp"].as_str()?;
    DateTime::parse_from_rfc3339(s).ok().map(SystemTime::from)
}

/// Cuts text to its first line and a fixed width
pub fn short(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    match line.char_indices().nth(ACTION_MAX) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

/// Turns a JSON value into text: strings as they are, the rest as compact JSON
pub fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Reads the text of a prompt: a string, or the first `text` item
pub fn prompt_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => items.iter().find_map(|i| i["text"].as_str()).map(str::to_string),
        _ => None,
    }
}

/// The task id and status of a task notification text
pub fn task_notice(text: &str) -> Option<(String, String)> {
    let id = TASK_ID_RE.captures(text)?;
    let status = STATUS_RE.captures(text)?;
    Some((id[1].to_string(), status[1].to_string()))
}

/// The text of a `tool_result` content: a string, or the first `text` item
fn result_text(content: &Value) -> String {
    match content {
        Value::Array(items) => items.iter().find_map(|i| i["text"].as_str()).unwrap_or("").to_string(),
        other => value_text(other),
    }
}

/// Reads Claude Code session and subagent `.jsonl` files
///
/// Titles: a `custom` and an `ai` title come from their rows. The `prompt`
/// title is the first line of the first human prompt, cut to a fixed width.
/// `TITLE_KINDS` gives the order to show them in.
#[derive(Default, Debug)]
pub struct Claude {
    cwd_seen: bool,
    prompt_seen: bool,
}

impl Adapter for Claude {
    /// Reads the new rows of a Claude file
    ///
    /// A file that shrank drops what was read before.
    fn read(&mut self, file: &Path, from: u64) -> io::Result<(Vec<Event>, u64)> {
        let mut offset = from;
        let (rows, reset) = read_rows_at(file, &mut offset)?;
        if reset {
            *self = Self::default();
        }
        let mut events = Vec::new();
        for (at, row) in &rows {
            let source = Source {
                file: file.to_path_buf(),
                offset: *at,
            };
            self.row(row, &source, &mut events);
        }
        Ok((events, offset))
    }
}

impl Claude {
    /// Appends the events of one row
    ///
    /// A `user` or `assistant` row starts with a `Row` event. An `api-request`
    /// row gives a `Request`. A `queue-operation` row with a task notice gives
    /// an `AgentEnd` when the status is `completed`, `killed` or `failed`, else
    /// a `TaskStatus`. An `ai-title` or `custom-title` row without a title
    /// gives a `Title` with empty text. Other rows give nothing.
    pub fn row(&mut self, row: &Value, source: &Source, out: &mut Vec<Event>) {
        let at = timestamp(row);
        let source = source.clone();
        match row["type"].as_str().unwrap_or("") {
            "api-request" => {
                let entries = row["cacheControl"].as_array().map_or(&[][..], Vec::as_slice);
                let hour = entries.iter().any(|e| e["value"]["ttl"].as_str() == Some("1h"));
                out.push(Event::Request {
                    at,
                    effort: row["params"]["output_config"]["effort"].as_str().map(str::to_string),
                    cache_ttl: (!entries.is_empty()).then(|| Duration::from_secs(if hour { 3600 } else { 300 })),
                    source,
                });
            }
            "ai-title" | "custom-title" => {
                let (kind, key) = match row["type"].as_str() {
                    Some("ai-title") => ("ai", "aiTitle"),
                    _ => ("custom", "customTitle"),
                };
                out.push(Event::Title {
                    kind: kind.to_string(),
                    text: row[key].as_str().unwrap_or("").to_string(),
                    source,
                });
            }
            "queue-operation" if row["operation"].as_str() == Some("enqueue") => {
                if let Some((id, status)) = task_notice(row["content"].as_str().unwrap_or("")) {
                    if matches!(status.as_str(), "completed" | "killed" | "failed") {
                        out.push(Event::AgentEnd {
                            id,
                            at,
                            error: status != "completed",
                            source,
                        });
                    } else {
                        out.push(Event::TaskStatus { id, status, at, source });
                    }
                }
            }
            "user" => self.user(row, at, source, out),
            "assistant" => self.assistant(row, at, source, out),
            _ => {}
        }
    }

    /// Appends the events of a `user` row: its tool results, prompt, cwd and first prompt title
    fn user(&mut self, row: &Value, at: Option<SystemTime>, source: Source, out: &mut Vec<Event>) {
        out.push(Event::Row {
            role: Role::User,
            at,
            ends_turn: row["toolEndsTurn"].as_bool() == Some(true),
            stop_reason: None,
            cache_ttl: None,
            text: false,
            tool_use: false,
            source: source.clone(),
        });
        let content = &row["message"]["content"];
        for item in content.as_array().into_iter().flatten() {
            if let Some(id) = item["tool_use_id"].as_str() {
                out.push(Event::ToolResult {
                    id: id.to_string(),
                    text: result_text(&item["content"]),
                    ok: item["is_error"].as_bool() != Some(true),
                    at,
                    source: source.clone(),
                });
            }
        }
        let prompt = prompt_text(content);
        if let Some(text) = prompt.as_ref().filter(|t| !t.trim().is_empty()) {
            out.push(Event::Message {
                role: Role::User,
                text: text.clone(),
                at,
                id: row["uuid"].as_str().unwrap_or("").to_string(),
                source: source.clone(),
            });
        }
        if !self.cwd_seen
            && let Some(cwd) = row["cwd"].as_str()
        {
            self.cwd_seen = true;
            out.push(Event::Meta {
                cwd: Some(cwd.to_string()),
                model: None,
                effort: None,
                source: source.clone(),
            });
        }
        if !self.prompt_seen
            && row["origin"]["kind"].as_str() == Some("human")
            && let Some(text) = prompt
        {
            self.prompt_seen = true;
            out.push(Event::Title {
                kind: "prompt".to_string(),
                text: short(&text),
                source,
            });
        }
    }

    /// Appends the events of an `assistant` row: its model, usage, text and tool calls
    fn assistant(&mut self, row: &Value, at: Option<SystemTime>, source: Source, out: &mut Vec<Event>) {
        let msg = &row["message"];
        let written = |key: &str| msg["usage"]["cache_creation"][key].as_u64().unwrap_or(0) > 0;
        let cache_ttl = if written("ephemeral_1h_input_tokens") {
            Some(Duration::from_secs(3600))
        } else if written("ephemeral_5m_input_tokens") {
            Some(Duration::from_secs(300))
        } else {
            None
        };
        let has = |kind: &str| {
            msg["content"]
                .as_array()
                .is_some_and(|items| items.iter().any(|i| i["type"].as_str() == Some(kind)))
        };
        out.push(Event::Row {
            role: Role::Assistant,
            at,
            ends_turn: false,
            stop_reason: msg["stop_reason"].as_str().map(str::to_string),
            cache_ttl,
            text: has("text"),
            tool_use: has("tool_use"),
            source: source.clone(),
        });
        if let Some(model) = msg["model"].as_str() {
            out.push(Event::Meta {
                cwd: None,
                model: Some(model.to_string()),
                effort: None,
                source: source.clone(),
            });
        }
        let count = |key: &str| msg["usage"][key].as_u64().unwrap_or(0);
        out.push(Event::Usage {
            message_id: msg["id"].as_str().unwrap_or("").to_string(),
            tokens: Tokens {
                input: count("input_tokens"),
                output: count("output_tokens"),
                cache_read: count("cache_read_input_tokens"),
                cache_write: count("cache_creation_input_tokens"),
            },
            source: source.clone(),
        });
        for item in msg["content"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("text") => {
                    if let Some(text) = item["text"].as_str().filter(|t| !t.trim().is_empty()) {
                        out.push(Event::Message {
                            role: Role::Assistant,
                            text: text.to_string(),
                            at,
                            id: row["uuid"].as_str().unwrap_or("").to_string(),
                            source: source.clone(),
                        });
                    }
                }
                Some("tool_use") => {
                    if let Some(name) = item["name"].as_str() {
                        out.push(Event::ToolCall {
                            id: item["id"].as_str().unwrap_or("").to_string(),
                            name: name.to_string(),
                            input: item["input"].to_string(),
                            at,
                            source: source.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use super::*;

    /// Path of the main session file in the fixtures
    fn main_file() -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push("testdata/projects/-tmp-demo/aaaaaaaa-0000-4000-8000-000000000001.jsonl");
        p
    }

    /// A temp file path unique to the test
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("annals-claude-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("s.jsonl")
    }

    /// The fixture session gives rows, titles, cwd and one start per row offset
    #[test]
    fn fixture_events() {
        let file = main_file();
        let (events, offset) = Claude::default().read(&file, 0).unwrap();
        assert_eq!(offset, std::fs::metadata(&file).unwrap().len());
        let title = |kind: &str| {
            events.iter().find_map(|e| match e {
                Event::Title { kind: k, text, .. } if k == kind => Some(text.as_str()),
                _ => None,
            })
        };
        assert_eq!(title("ai"), Some("Synthetic demo session"));
        assert_eq!(title("prompt"), Some("synthetic first prompt"));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Meta { cwd: Some(c), .. } if c == "/tmp/demo"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::ToolCall { name, .. } if name == "Agent"))
        );
        assert!(events.iter().all(|e| e.source().file == file));
        assert_eq!(events[0].source().offset, 0);
    }

    /// Reading from the returned offset gives only the rows appended since
    #[test]
    fn resumes_from_offset() {
        let file = temp("resume");
        let row = |text: &str| {
            format!(r#"{{"type":"user","uuid":"u","message":{{"content":"{text}"}},"origin":{{"kind":"human"}}}}"#)
        };
        std::fs::write(&file, format!("{}\n{}", row("one"), row("two"))).unwrap();
        let mut adapter = Claude::default();
        let (first, offset) = adapter.read(&file, 0).unwrap();
        let texts = |events: &[Event]| -> Vec<String> {
            events
                .iter()
                .filter_map(|e| match e {
                    Event::Message { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(texts(&first), ["one"]);
        assert_eq!(offset, row("one").len() as u64 + 1);
        let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f).unwrap();
        writeln!(f, "{}", row("three")).unwrap();
        let (second, end) = adapter.read(&file, offset).unwrap();
        assert_eq!(texts(&second), ["two", "three"]);
        assert_eq!(second[0].source().offset, offset);
        assert_eq!(end, std::fs::metadata(&file).unwrap().len());
        assert!(!second.iter().any(|e| matches!(e, Event::Title { .. })));
    }

    /// A file that shrank is read again from the start with fresh state
    #[test]
    fn shrunk_file_resets() {
        let file = temp("reset");
        let row = r#"{"type":"user","uuid":"u","cwd":"/x","message":{"content":"hi"},"origin":{"kind":"human"}}"#;
        std::fs::write(&file, format!("{row}\n{row}\n")).unwrap();
        let mut adapter = Claude::default();
        let (_, offset) = adapter.read(&file, 0).unwrap();
        std::fs::write(&file, format!("{row}\n")).unwrap();
        let (events, end) = adapter.read(&file, offset).unwrap();
        assert_eq!(events[0].source().offset, 0);
        assert!(events.iter().any(|e| matches!(e, Event::Title { .. })));
        assert_eq!(end, row.len() as u64 + 1);
    }

    /// Usage, cache writes, request rows and notices map to their events
    #[test]
    fn row_kinds() {
        let file = temp("kinds");
        let rows = [
            r#"{"type":"api-request","timestamp":"2026-11-19T10:00:00Z","params":{"output_config":{"effort":"high"}},"cacheControl":[{"value":{"ttl":"1h"}}]}"#,
            r#"{"type":"assistant","message":{"id":"m1","model":"m","stop_reason":"end_turn","usage":{"output_tokens":7,"cache_creation":{"ephemeral_5m_input_tokens":3}},"content":[{"type":"text","text":"  "},{"type":"tool_use","id":"t","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"queue-operation","operation":"enqueue","content":"<task-id>a1</task-id><status>failed</status>"}"#,
            r#"{"type":"queue-operation","operation":"enqueue","content":"<task-id>a2</task-id><status>running</status>"}"#,
        ];
        std::fs::write(&file, rows.join("\n") + "\n").unwrap();
        let (events, _) = Claude::default().read(&file, 0).unwrap();
        assert!(matches!(
            &events[0],
            Event::Request { effort: Some(e), cache_ttl: Some(t), .. } if e == "high" && *t == Duration::from_secs(3600)
        ));
        assert!(matches!(
            &events[1],
            Event::Row { role: Role::Assistant, stop_reason: Some(s), cache_ttl: Some(t), .. }
                if s == "end_turn" && *t == Duration::from_secs(300)
        ));
        assert!(
            matches!(&events[3], Event::Usage { message_id, tokens, .. } if message_id == "m1" && tokens.output == 7)
        );
        assert!(
            matches!(&events[4], Event::ToolCall { name, input, .. } if name == "Bash" && input == r#"{"command":"ls"}"#)
        );
        assert!(matches!(&events[5], Event::AgentEnd { id, error: true, .. } if id == "a1"));
        assert!(matches!(&events[6], Event::TaskStatus { id, status, .. } if id == "a2" && status == "running"));
        assert_eq!(events.len(), 7);
    }
}
