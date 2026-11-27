use std::io;
use std::path::Path;

use serde_json::Value;

use crate::core::adapters::claude::{short, timestamp, value_text};
use crate::core::adapters::{Adapter, read_rows_at};
use crate::core::event::{Event, Role, Source};
use crate::util::{consists_of_tag_blocks, extract_text};

/// Tags of context Codex injects into the conversation as user-role messages
const INJECTED_TAGS: &[&str] = &[
    "environment_context",
    "user_instructions",
    "permissions instructions",
    "recommended_plugins",
    "turn_aborted",
];

/// Whether text is injected context rather than text the user typed
///
/// Injected context is nothing but complete injected tag blocks, or an AGENTS.md block.
fn is_injected(text: &str) -> bool {
    let agents_md = text.starts_with("# AGENTS.md instructions for ") && text.trim_end().ends_with("</INSTRUCTIONS>");
    agents_md || consists_of_tag_blocks(text, INJECTED_TAGS)
}

/// The text of a Codex message item, without injected context blocks
fn message_text(payload: &Value) -> String {
    let Some(items) = payload["content"].as_array() else {
        return extract_text(payload);
    };
    items
        .iter()
        .filter_map(|item| item["text"].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty() && !is_injected(text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reads Codex rollout `.jsonl` files
///
/// The whole file is read every time. A rollout of a sub-agent gives no events, since it replays its parent's
/// history. The `prompt` title is the first line of the first user message, cut to a fixed width.
#[derive(Default, Debug)]
pub struct Codex;

impl Adapter for Codex {
    /// Reads the rows of a Codex file from its start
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
            let payload = &row["payload"];
            match row["type"].as_str() {
                Some("session_meta") => {
                    if !payload["parent_thread_id"].is_null() || payload.pointer("/source/subagent").is_some() {
                        return Ok((Vec::new(), offset));
                    }
                    if !cwd_seen && let Some(cwd) = payload["cwd"].as_str() {
                        cwd_seen = true;
                        events.push(Event::Meta {
                            cwd: Some(cwd.to_string()),
                            model: None,
                            effort: None,
                            source,
                        });
                    }
                }
                Some("turn_context") => {
                    if let Some(model) = payload["model"].as_str() {
                        events.push(Event::Meta {
                            cwd: None,
                            model: Some(model.to_string()),
                            effort: None,
                            source,
                        });
                    }
                }
                Some("response_item") => match payload["type"].as_str() {
                    Some("message") => {
                        let role = match payload["role"].as_str() {
                            Some("user") => Role::User,
                            Some("assistant") => Role::Assistant,
                            _ => continue,
                        };
                        let text = message_text(payload);
                        if text.trim().is_empty() {
                            continue;
                        }
                        if role == Role::User && !prompt_seen {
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
                            id: String::new(),
                            source,
                        });
                    }
                    Some("function_call" | "custom_tool_call") => {
                        let input = [&payload["arguments"], &payload["input"]]
                            .into_iter()
                            .find(|v| !v.is_null())
                            .map(value_text)
                            .unwrap_or_default();
                        events.push(Event::ToolCall {
                            id: payload["call_id"].as_str().unwrap_or("").to_string(),
                            name: payload["name"].as_str().unwrap_or("tool").to_string(),
                            input,
                            at,
                            source,
                        });
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok((events, offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: &str = r#"{"type":"session_meta","timestamp":"2026-11-19T10:00:00Z","payload":{"id":"s1","cwd":"/tmp/demo"}}
{"type":"turn_context","timestamp":"2026-11-19T10:00:01Z","payload":{"model":"demo-model"}}
{"type":"response_item","timestamp":"2026-11-19T10:00:02Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}
{"type":"response_item","timestamp":"2026-11-19T10:00:03Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic first prompt\nsecond line"}]}}
{"type":"response_item","timestamp":"2026-11-19T10:00:04Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"synthetic answer"}]}}
{"type":"response_item","timestamp":"2026-11-19T10:00:05Z","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"c1"}}
{"type":"response_item","timestamp":"2026-11-19T10:00:06Z","payload":{"type":"custom_tool_call","name":"apply_patch","input":"patch text","call_id":"c2"}}
{"type":"response_item","timestamp":"2026-11-19T10:00:07Z","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}
"#;

    /// Writes a file in a temp dir and reads it
    fn read(text: &str) -> (Vec<Event>, u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        std::fs::write(&path, text).unwrap();
        Codex.read(&path, 99).unwrap()
    }

    /// Messages, tool calls, title and meta come out with their row offsets
    #[test]
    fn reads_a_rollout() {
        let (events, offset) = read(ROWS);
        assert_eq!(offset, ROWS.len() as u64);
        let kinds: Vec<_> = events
            .iter()
            .map(|e| match e {
                Event::Meta { cwd: Some(c), .. } => format!("cwd {c}"),
                Event::Meta { model: Some(m), .. } => format!("model {m}"),
                Event::Title { kind, text, .. } => format!("{kind} {text}"),
                Event::Message { role, text, .. } => format!("{role:?} {text}"),
                Event::ToolCall { id, name, input, .. } => format!("{id} {name} {input}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "cwd /tmp/demo",
                "model demo-model",
                "prompt synthetic first prompt",
                "User synthetic first prompt\nsecond line",
                "Assistant synthetic answer",
                "c1 shell {\"command\":[\"ls\"]}",
                "c2 apply_patch patch text",
            ]
        );
        let first_line = ROWS.lines().next().unwrap().len() as u64 + 1;
        assert_eq!(events[0].source().offset, 0);
        assert_eq!(events[1].source().offset, first_line);
    }

    /// A sub-agent rollout gives no events
    #[test]
    fn skips_subagent_rollouts() {
        let rows = r#"{"type":"session_meta","payload":{"id":"s2","parent_thread_id":"s1","cwd":"/tmp/demo"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"replayed"}]}}
"#;
        assert!(read(rows).0.is_empty());
    }
}
