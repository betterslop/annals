use std::io;
use std::path::Path;

use crate::core::adapters::claude::{short, timestamp, value_text};
use crate::core::adapters::{Adapter, read_rows_at};
use crate::core::event::{Event, Role, Source};
use crate::util::{extract_text, substantive_text};

/// Reads Pi session `.jsonl` files
///
/// The whole file is read every time. The `prompt` title is the first line of the first user message that has
/// substantive text, cut to a fixed width.
#[derive(Default, Debug)]
pub struct Pi;

impl Adapter for Pi {
    /// Reads the rows of a Pi file from its start
    ///
    /// `from` is ignored. Returns the offset after the last complete line.
    fn read(&mut self, file: &Path, _from: u64) -> io::Result<(Vec<Event>, u64)> {
        let mut offset = 0;
        let (rows, _) = read_rows_at(file, &mut offset)?;
        let mut events = Vec::new();
        let mut cwd_seen = false;
        let mut prompt_seen = false;
        for (at, row) in &rows {
            let source = Source {
                file: file.to_path_buf(),
                offset: *at,
            };
            let at = timestamp(row);
            match row["type"].as_str() {
                Some("session") => {
                    if !cwd_seen && let Some(cwd) = row["cwd"].as_str() {
                        cwd_seen = true;
                        events.push(Event::Meta {
                            cwd: Some(cwd.to_string()),
                            model: None,
                            effort: None,
                            source,
                        });
                    }
                }
                Some("model_change") => {
                    if let Some(model) = row["modelId"].as_str() {
                        events.push(Event::Meta {
                            cwd: None,
                            model: Some(model.to_string()),
                            effort: None,
                            source,
                        });
                    }
                }
                Some("message") => {
                    let message = &row["message"];
                    let role = match message["role"].as_str() {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => continue,
                    };
                    let text = extract_text(message).trim().to_string();
                    if !text.is_empty() {
                        if role == Role::User && !prompt_seen && substantive_text(&text) {
                            prompt_seen = true;
                            events.push(Event::Title {
                                kind: "prompt".to_string(),
                                text: short(&text),
                                source: source.clone(),
                            });
                        }
                        events.push(Event::Message {
                            role,
                            text,
                            at,
                            id: row["id"].as_str().unwrap_or("").to_string(),
                            source: source.clone(),
                        });
                    }
                    for block in message["content"].as_array().into_iter().flatten() {
                        if block["type"].as_str() == Some("toolCall") {
                            events.push(Event::ToolCall {
                                id: block["id"].as_str().unwrap_or("").to_string(),
                                name: block["name"].as_str().unwrap_or("tool").to_string(),
                                input: Some(&block["arguments"])
                                    .filter(|v| !v.is_null())
                                    .map(value_text)
                                    .unwrap_or_default(),
                                at,
                                source: source.clone(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok((events, offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: &str = r#"{"type":"session","id":"s1","timestamp":"2026-11-19T10:00:00.000Z","cwd":"/tmp/demo"}
{"type":"model_change","timestamp":"2026-11-19T10:00:01.000Z","modelId":"demo-model"}
{"type":"message","id":"m0","timestamp":"2026-11-19T10:00:02.000Z","message":{"role":"user","content":[{"type":"text","text":"/clear"}]}}
{"type":"message","id":"m1","timestamp":"2026-11-19T10:00:03.000Z","message":{"role":"user","content":[{"type":"text","text":"synthetic first prompt"}]}}
{"type":"message","id":"m2","timestamp":"2026-11-19T10:00:04.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"synthetic answer"},{"type":"toolCall","id":"t1","name":"ls","arguments":{"path":"/tmp"}}]}}
{"type":"message","id":"m3","timestamp":"2026-11-19T10:00:05.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"t2","name":"read"}]}}
{"type":"message","id":"m4","timestamp":"2026-11-19T10:00:06.000Z","message":{"role":"toolResult","toolCallId":"t1","content":[{"type":"text","text":"result"}]}}
"#;

    /// Messages, tool calls, title and meta come out with their row offsets
    #[test]
    fn reads_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, ROWS).unwrap();
        let (events, offset) = Pi.read(&path, 99).unwrap();
        assert_eq!(offset, ROWS.len() as u64);
        let kinds: Vec<_> = events
            .iter()
            .map(|e| match e {
                Event::Meta { cwd: Some(c), .. } => format!("cwd {c}"),
                Event::Meta { model: Some(m), .. } => format!("model {m}"),
                Event::Title { kind, text, .. } => format!("{kind} {text}"),
                Event::Message { role, text, id, .. } => format!("{id} {role:?} {text}"),
                Event::ToolCall { id, name, input, .. } => format!("{id} {name} {input}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "cwd /tmp/demo",
                "model demo-model",
                "m0 User /clear",
                "prompt synthetic first prompt",
                "m1 User synthetic first prompt",
                "m2 Assistant synthetic answer",
                "t1 ls {\"path\":\"/tmp\"}",
                "t2 read ",
            ]
        );
        let line = |n: usize| ROWS.lines().take(n).map(|l| l.len() as u64 + 1).sum::<u64>();
        assert_eq!(events[3].source().offset, line(3));
        assert_eq!(events[6].source().offset, line(4));
    }
}
