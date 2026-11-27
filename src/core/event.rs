use std::path::PathBuf;
use std::time::{Duration, SystemTime};

pub use crate::core::model::Tokens;

/// Where an event or an item sits in its source file
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub file: PathBuf,
    pub offset: u64,
}

/// Author of a message
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One fact read from a session file, the same for every provider
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Message {
        role: Role,
        text: String,
        at: Option<SystemTime>,
        id: String,
        source: Source,
    },
    ToolCall {
        id: String,
        name: String,
        input: String,
        at: Option<SystemTime>,
        source: Source,
    },
    ToolResult {
        id: String,
        text: String,
        ok: bool,
        at: Option<SystemTime>,
        source: Source,
    },
    Row {
        role: Role,
        at: Option<SystemTime>,
        ends_turn: bool,
        stop_reason: Option<String>,
        cache_ttl: Option<Duration>,
        text: bool,
        tool_use: bool,
        source: Source,
    },
    Request {
        at: Option<SystemTime>,
        effort: Option<String>,
        cache_ttl: Option<Duration>,
        source: Source,
    },
    Usage {
        message_id: String,
        tokens: Tokens,
        source: Source,
    },
    Title {
        kind: String,
        text: String,
        source: Source,
    },
    Meta {
        cwd: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        source: Source,
    },
    AgentStart {
        id: String,
        parent: Option<String>,
        kind: String,
        label: String,
        at: Option<SystemTime>,
        source: Source,
    },
    AgentEnd {
        id: String,
        at: Option<SystemTime>,
        error: bool,
        source: Source,
    },
    TaskStatus {
        id: String,
        status: String,
        at: Option<SystemTime>,
        source: Source,
    },
    Link {
        parent: String,
        child: String,
        source: Source,
    },
}

impl Event {
    /// The file and byte offset the event was read from
    pub fn source(&self) -> &Source {
        match self {
            Event::Message { source, .. }
            | Event::ToolCall { source, .. }
            | Event::ToolResult { source, .. }
            | Event::Row { source, .. }
            | Event::Request { source, .. }
            | Event::Usage { source, .. }
            | Event::Title { source, .. }
            | Event::Meta { source, .. }
            | Event::AgentStart { source, .. }
            | Event::AgentEnd { source, .. }
            | Event::TaskStatus { source, .. }
            | Event::Link { source, .. } => source,
        }
    }
}

/// What an item row shows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Prompt,
    Reply,
    Tool,
}

/// One row of a node's conversation
///
/// `line` is the row as drawn, `text` the full text
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub node: String,
    pub seq: u64,
    pub at: Option<SystemTime>,
    pub kind: ItemKind,
    pub name: String,
    pub line: String,
    pub text: String,
    pub source: Source,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(offset: u64) -> Source {
        Source {
            file: PathBuf::from("a.jsonl"),
            offset,
        }
    }

    #[test]
    fn event_keeps_its_source() {
        let events = [
            Event::Message {
                role: Role::User,
                text: "hi".into(),
                at: None,
                id: "m1".into(),
                source: source(1),
            },
            Event::ToolCall {
                id: "t1".into(),
                name: "Bash".into(),
                input: "ls".into(),
                at: None,
                source: source(2),
            },
            Event::ToolResult {
                id: "t1".into(),
                text: "ok".into(),
                ok: true,
                at: None,
                source: source(3),
            },
            Event::Usage {
                message_id: "m1".into(),
                tokens: Tokens::default(),
                source: source(4),
            },
            Event::Row {
                role: Role::Assistant,
                at: None,
                ends_turn: false,
                stop_reason: None,
                cache_ttl: None,
                text: false,
                tool_use: false,
                source: source(10),
            },
            Event::Request {
                at: None,
                effort: None,
                cache_ttl: None,
                source: source(11),
            },
            Event::Title {
                kind: "custom".into(),
                text: "t".into(),
                source: source(5),
            },
            Event::Meta {
                cwd: Some("/x".into()),
                model: None,
                effort: None,
                source: source(6),
            },
            Event::AgentStart {
                id: "a1".into(),
                parent: None,
                kind: "task".into(),
                label: "l".into(),
                at: None,
                source: source(7),
            },
            Event::AgentEnd {
                id: "a1".into(),
                at: None,
                error: false,
                source: source(8),
            },
            Event::Link {
                parent: "a1".into(),
                child: "a2".into(),
                source: source(9),
            },
        ];
        let offsets: Vec<u64> = events.iter().map(|e| e.source().offset).collect();
        assert_eq!(offsets, [1, 2, 3, 4, 10, 11, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn item_holds_line_and_text() {
        let item = Item {
            node: "n1".into(),
            seq: 0,
            at: None,
            kind: ItemKind::Tool,
            name: "Bash".into(),
            line: "Bash ls".into(),
            text: "ls -la".into(),
            source: source(0),
        };
        assert_eq!(item.clone(), item);
        assert_ne!(item.line, item.text);
    }
}
