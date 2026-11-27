use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::core::adapters::Adapter;
use crate::core::adapters::claude::{Claude, short};
use crate::core::event::{Event, Item, ItemKind, Role, Source};
use crate::core::model::{Activity, FileOp, Tokens, Turn};
use brush_parser::ast::{
    AndOr, Command, CommandPrefixOrSuffixItem, IoFileRedirectKind, IoFileRedirectTarget, IoRedirect, SimpleCommand,
};
use brush_parser::unquote_str;

/// Files a Bash command creates, edits or deletes. A loose check: it reads redirects, `tee`, `touch`, `cp`, `mv`,
/// `rm`, and `sed -i` or `perl -i`, in simple commands of the parsed command line. It misses writes made inside
/// scripts, compound commands, or by other programs. A command line that does not parse gives nothing
fn bash_files(cmd: &str) -> Vec<(FileOp, String)> {
    let mut out = Vec::new();
    let Ok(tokens) = brush_parser::tokenize_str(cmd) else {
        return out;
    };
    let Ok(program) = brush_parser::parse_tokens(&tokens, &brush_parser::ParserOptions::default()) else {
        return out;
    };
    for complete in &program.complete_commands {
        for item in &complete.0 {
            let and_or = &item.0;
            let pipelines = std::iter::once(&and_or.first).chain(and_or.additional.iter().map(|a| match a {
                AndOr::And(p) | AndOr::Or(p) => p,
            }));
            for pipeline in pipelines {
                for command in &pipeline.seq {
                    if let Command::Simple(simple) = command {
                        simple_files(simple, &mut out);
                    }
                }
            }
        }
    }
    out
}

/// Adds a path unless it is empty, a shell variable or a device
fn add(out: &mut Vec<(FileOp, String)>, op: FileOp, path: &str) {
    if !path.is_empty() && !path.starts_with('$') && !path.starts_with("/dev/") {
        out.push((op, path.to_string()));
    }
}

/// The files one simple command writes: its name and words, and its `>` and `>>` redirects
fn simple_files(simple: &SimpleCommand, out: &mut Vec<(FileOp, String)>) {
    let mut words: Vec<String> = Vec::new();
    if let Some(name) = &simple.word_or_name {
        words.push(unquote_str(&name.value));
    }
    for item in simple.suffix.iter().flat_map(|s| s.0.iter()) {
        match item {
            CommandPrefixOrSuffixItem::Word(w) => words.push(unquote_str(&w.value)),
            CommandPrefixOrSuffixItem::IoRedirect(IoRedirect::File(_, kind, IoFileRedirectTarget::Filename(w))) => {
                let op = match kind {
                    IoFileRedirectKind::Write => FileOp::Create,
                    IoFileRedirectKind::Append => FileOp::Edit,
                    _ => continue,
                };
                add(out, op, &unquote_str(&w.value));
            }
            _ => {}
        }
    }
    command_files(&words, out);
}

/// The files one command writes, from its words: the command name, then its arguments
fn command_files(words: &[String], out: &mut Vec<(FileOp, String)>) {
    let Some((cmd, args)) = words.split_first() else {
        return;
    };
    let files: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-'))
        .collect();
    match cmd.as_str() {
        "rm" => files.iter().for_each(|f| add(out, FileOp::Delete, f)),
        "mv" => {
            if let Some((last, src)) = files.split_last() {
                src.iter().for_each(|f| add(out, FileOp::Delete, f));
                add(out, FileOp::Create, last);
            }
        }
        "cp" => {
            if let Some(dst) = files.last() {
                add(out, FileOp::Create, dst);
            }
        }
        "tee" | "touch" => files.iter().for_each(|f| add(out, FileOp::Create, f)),
        // The first file-like word is the script, the rest are the files
        "sed" | "perl" if args.iter().any(|a| a.starts_with("-i") || a.starts_with("-pi")) => {
            files.iter().skip(1).for_each(|f| add(out, FileOp::Edit, f));
        }
        _ => {}
    }
}

/// How many items of the recent conversation a transcript keeps
const RECENT_MAX: usize = 50;

/// How many speed samples a transcript keeps
pub const SPEED_MAX: usize = 20;

/// Shortest response, in seconds, that gives a speed sample
const SPEED_MIN_SECS: f32 = 0.5;

/// Fewest output tokens that give a speed sample
const SPEED_MIN_TOKENS: u64 = 20;

/// How many characters a stored conversation text keeps
const TURN_TEXT_MAX: usize = 400;

/// Cuts text to a fixed width, keeping its lines
fn cut(s: &str) -> String {
    match s.trim().char_indices().nth(TURN_TEXT_MAX) {
        Some((i, _)) => format!("{}…", &s.trim()[..i]),
        None => s.trim().to_string(),
    }
}

/// The first non-empty line of a tool result, cut like an action
fn result_line(text: &str) -> String {
    short(text.lines().find(|l| !l.trim().is_empty()).unwrap_or(""))
}

/// Is the file shorter than the offset the reader stopped at
fn shrunk(path: &Path, offset: u64) -> io::Result<bool> {
    Ok(std::fs::metadata(path)?.len() < offset)
}

/// Everything read so far from one agent transcript
///
/// Folds the events of a transcript into counters, a bounded recent conversation and the state signals.
#[derive(Default, Debug)]
pub struct Transcript {
    offset: u64,
    seq: u64,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub start: Option<SystemTime>,
    pub last: Option<SystemTime>,
    pub runs: u32,
    pub run_start: Option<SystemTime>,
    pub tools: BTreeMap<String, u32>,
    pub edited: Vec<(FileOp, String)>,
    pub commands: Vec<String>,
    pub last_action: Option<String>,
    pub last_text: Option<String>,
    pub recent: VecDeque<Turn>,
    pub tokens: Tokens,
    pub last_call: Option<SystemTime>,
    pub cache_ttl: Option<Duration>,
    has_request: bool,
    ttl_from_request: bool,
    usage_by_id: HashMap<String, Tokens>,
    pub speed: VecDeque<f32>,
    pub speed_at: VecDeque<(SystemTime, u64)>,
    request_at: Option<SystemTime>,
    row_at: Option<SystemTime>,
    responses: HashMap<String, (Option<SystemTime>, SystemTime)>,
    speed_id: Option<String>,
    pub stop_reason: Option<String>,
    pub ends_turn: bool,
    pub activity: Option<Activity>,
    pending: HashSet<String>,
}

impl Transcript {
    /// Reads the new rows of the file and folds them in
    ///
    /// A file that shrank drops what was read before.
    pub fn update(&mut self, path: &Path) -> io::Result<()> {
        self.read("", path).map(drop)
    }

    /// Reads the new rows of the file, folds them in and returns the items they add for `node`
    ///
    /// A file that shrank drops what was read before.
    pub fn read(&mut self, node: &str, path: &Path) -> io::Result<Vec<Item>> {
        if shrunk(path, self.offset)? {
            *self = Self::default();
        }
        let (events, offset) = Claude::default().read(path, self.offset)?;
        self.offset = offset;
        Ok(self.fold(node, &events))
    }

    /// Folds one row in
    pub fn apply(&mut self, row: &Value) {
        let source = Source {
            file: Default::default(),
            offset: 0,
        };
        let mut events = Vec::new();
        Claude::default().row(row, &source, &mut events);
        self.fold("", &events);
    }

    /// Folds events in and returns the items they add for `node`
    ///
    /// An `api-request` sets `last_call` and, when it has cache entries, `cache_ttl`. Without such rows an assistant row sets `last_call`,
    /// and `cache_ttl` when it wrote a cache entry. A conversation row resets `ends_turn` and `stop_reason`
    /// unless it sets them. An assistant row with a message id and a time also updates the speed samples. The first conversation row after a
    /// `toolEndsTurn` row starts a new run. Tokens count once per message id, from its last row.
    pub fn fold(&mut self, node: &str, events: &[Event]) -> Vec<Item> {
        let mut items = Vec::new();
        for event in events {
            self.event(node, event, &mut items);
        }
        items
    }

    /// Folds one event in
    fn event(&mut self, node: &str, event: &Event, items: &mut Vec<Item>) {
        match event {
            Event::Row {
                role,
                at,
                ends_turn,
                stop_reason,
                cache_ttl,
                text,
                tool_use,
                ..
            } => {
                if self.runs == 0 || self.ends_turn {
                    self.runs += 1;
                    self.run_start = *at;
                }
                if let Some(t) = at {
                    self.start = Some(self.start.map_or(*t, |s| s.min(*t)));
                    self.last = Some(self.last.map_or(*t, |l| l.max(*t)));
                }
                self.row_at = *at;
                match role {
                    Role::User => {
                        self.ends_turn = *ends_turn;
                        self.stop_reason = None;
                        self.user_activity();
                    }
                    Role::Assistant => {
                        self.ends_turn = false;
                        self.stop_reason = stop_reason.clone();
                        if let (Some(t), false) = (at, self.has_request) {
                            self.last_call = Some(self.last_call.map_or(*t, |l| l.max(*t)));
                        }
                        if let (Some(ttl), false) = (cache_ttl, self.ttl_from_request) {
                            self.cache_ttl = Some(*ttl);
                        }
                        self.activity = Some(if *tool_use {
                            Activity::Tool
                        } else if *text || self.stop_reason.as_deref() == Some("end_turn") {
                            Activity::Waiting
                        } else {
                            Activity::Thinking
                        });
                    }
                }
            }
            Event::Request {
                at, effort, cache_ttl, ..
            } => {
                self.effort = effort.clone();
                if let Some(t) = at {
                    self.request_at = Some(*t);
                    if !self.has_request {
                        self.last_call = None;
                    }
                    self.has_request = true;
                    self.last_call = Some(self.last_call.map_or(*t, |l| l.max(*t)));
                }
                if let Some(ttl) = cache_ttl {
                    self.ttl_from_request = true;
                    self.cache_ttl = Some(*ttl);
                }
            }
            Event::Meta { model: Some(m), .. } => self.model = Some(m.clone()),
            Event::Usage { message_id, tokens, .. } => {
                let prev = if message_id.is_empty() {
                    Tokens::default()
                } else {
                    self.usage_by_id.insert(message_id.clone(), *tokens).unwrap_or_default()
                };
                self.tokens.replace(prev, *tokens);
                if let (false, Some(t)) = (message_id.is_empty(), self.row_at) {
                    self.apply_speed(message_id, t, tokens.output);
                }
            }
            Event::Message {
                role,
                text,
                at,
                id,
                source,
            } => {
                let shown = cut(text);
                let (turn, kind, name) = match role {
                    Role::User => (
                        Turn::Prompt {
                            uuid: id.clone(),
                            text: shown.clone(),
                            at: *at,
                        },
                        ItemKind::Prompt,
                        "prompt",
                    ),
                    Role::Assistant => {
                        self.last_text = Some(text.clone());
                        self.last_action = Some(short(text));
                        (
                            Turn::Reply {
                                uuid: id.clone(),
                                text: shown.clone(),
                                at: *at,
                            },
                            ItemKind::Reply,
                            "reply",
                        )
                    }
                };
                self.push_turn(turn);
                items.push(Item {
                    node: node.to_string(),
                    seq: self.next_seq(),
                    at: *at,
                    kind,
                    name: name.to_string(),
                    line: shown,
                    text: text.clone(),
                    source: source.clone(),
                });
            }
            Event::ToolCall {
                id,
                name,
                input,
                at,
                source,
            } => {
                let arg = self.apply_tool(id, name, input, *at);
                items.push(Item {
                    node: node.to_string(),
                    seq: self.next_seq(),
                    at: *at,
                    kind: ItemKind::Tool,
                    name: name.clone(),
                    line: arg,
                    text: input.clone(),
                    source: source.clone(),
                });
            }
            Event::ToolResult { id, text, ok, .. } => {
                self.pending.remove(id);
                self.finish_tool(id, !ok, text);
                self.user_activity();
            }
            _ => {}
        }
    }

    /// The activity after a user row: thinking, or a tool while a call has no result
    fn user_activity(&mut self) {
        self.activity = Some(if self.pending.is_empty() {
            Activity::Thinking
        } else {
            Activity::Tool
        });
    }

    /// The next item number of the transcript
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq - 1
    }

    /// Folds the usage of one assistant row into the speed samples
    ///
    /// A message pairs with the newest `api-request` row before its first row. Its sample is the final output tokens over the time from that
    /// request to its last row, in tokens per second. A pair under `SPEED_MIN_SECS` or `SPEED_MIN_TOKENS` gives no sample. Rows of the same message
    /// replace its sample, and the ring keeps `SPEED_MAX` samples. `speed_at` holds the end time and the output tokens of each sample
    fn apply_speed(&mut self, id: &str, at: SystemTime, output: u64) {
        let request_at = self.request_at.take();
        let (start, end) = self.responses.entry(id.to_string()).or_insert((request_at, at));
        *end = (*end).max(at);
        let sample = start
            .and_then(|s| end.duration_since(s).ok())
            .map(|d| d.as_secs_f32())
            .filter(|secs| *secs >= SPEED_MIN_SECS && output >= SPEED_MIN_TOKENS)
            .map(|secs| output as f32 / secs);
        if self.speed_id.as_deref() == Some(id) {
            self.speed.pop_back();
            self.speed_at.pop_back();
            self.speed_id = None;
        }
        if let Some(v) = sample {
            if self.speed.len() == SPEED_MAX {
                self.speed.pop_front();
                self.speed_at.pop_front();
            }
            self.speed.push_back(v);
            self.speed_at.push_back((*end, output));
            self.speed_id = Some(id.to_string());
        }
    }

    /// Appends an item to the recent conversation and drops the oldest past `RECENT_MAX`
    fn push_turn(&mut self, turn: Turn) {
        if self.recent.len() == RECENT_MAX {
            self.recent.pop_front();
        }
        self.recent.push_back(turn);
    }

    /// Marks the recent tool call `id` as done with the first line of its result `text`
    fn finish_tool(&mut self, id: &str, is_error: bool, text: &str) {
        let found = self.recent.iter_mut().rev().find_map(|t| match t {
            Turn::Tool {
                id: tid,
                done,
                error,
                result,
                ..
            } if tid == id => Some((done, error, result)),
            _ => None,
        });
        if let Some((done, error, result)) = found {
            *done = true;
            *error = is_error;
            *result = result_line(text);
        }
    }

    /// Folds one tool call at time `at` in and returns its shown argument
    fn apply_tool(&mut self, id: &str, name: &str, input: &str, at: Option<SystemTime>) -> String {
        let input: Value = serde_json::from_str(input).unwrap_or(Value::Null);
        if !id.is_empty() {
            self.pending.insert(id.to_string());
        }
        *self.tools.entry(name.to_string()).or_insert(0) += 1;
        let touched = match name {
            "Write" => input["file_path"]
                .as_str()
                .map(|p| vec![(FileOp::Create, p.to_string())]),
            "Edit" | "NotebookEdit" => input["file_path"]
                .as_str()
                .or_else(|| input["notebook_path"].as_str())
                .map(|p| vec![(FileOp::Edit, p.to_string())]),
            "Bash" => input["command"].as_str().map(bash_files),
            _ => None,
        };
        for (op, path) in touched.unwrap_or_default() {
            match self.edited.iter_mut().find(|(_, p)| *p == path) {
                Some(e) => e.0 = op,
                None => self.edited.push((op, path)),
            }
        }
        if name == "Bash"
            && let Some(c) = input["command"].as_str()
        {
            self.commands.push(c.to_string());
        }
        let raw = ["file_path", "command", "pattern", "path", "url", "description"]
            .iter()
            .find_map(|k| input[*k].as_str())
            .unwrap_or_default();
        let arg = short(raw);
        self.last_action = Some(if arg.is_empty() {
            name.to_string()
        } else {
            format!("{name} {arg}")
        });
        // The model's own summary of a Bash call reads better than the command; the item pane shows the command
        let shown = input["description"]
            .as_str()
            .filter(|d| name == "Bash" && !d.trim().is_empty())
            .unwrap_or(raw);
        let shown = cut(shown.lines().next().unwrap_or(""));
        self.push_turn(Turn::Tool {
            id: id.to_string(),
            name: name.to_string(),
            arg: shown.clone(),
            done: false,
            error: false,
            result: String::new(),
            at,
        });
        shown
    }
}

/// Fields of a session file that the tool uses
///
/// The same events also feed `main`, the transcript of the main session.
#[derive(Default, Debug)]
pub struct SessionFile {
    offset: u64,
    pub main: Transcript,
    pub ai_title: Option<String>,
    pub custom_title: Option<String>,
    pub first_prompt: Option<String>,
    pub cwd: Option<String>,
    pub notices: HashMap<String, TaskNotice>,
}

/// A parent task notification: its status and when it was enqueued
#[derive(Debug, PartialEq, Eq)]
pub struct TaskNotice {
    pub status: String,
    pub at: Option<SystemTime>,
}

impl SessionFile {
    /// Reads the new rows of the file and folds them in
    ///
    /// A file that shrank drops what was read before.
    pub fn update(&mut self, path: &Path) -> io::Result<()> {
        if shrunk(path, self.offset)? {
            *self = Self::default();
        }
        let (events, offset) = Claude::default().read(path, self.offset)?;
        self.offset = offset;
        self.fold(&events);
        Ok(())
    }

    /// Title to show: custom title, else AI title, else the first prompt
    pub fn title(&self) -> Option<&str> {
        [&self.custom_title, &self.ai_title, &self.first_prompt]
            .into_iter()
            .find_map(|t| t.as_deref())
    }

    /// Folds events in
    ///
    /// The events also go to `main`. A title event with empty text clears its title. The cwd and the first prompt keep their first value.
    pub fn fold(&mut self, events: &[Event]) {
        self.fold_node("", events);
    }

    /// Folds events in like `fold` and returns the items they add for `node`
    pub fn fold_node(&mut self, node: &str, events: &[Event]) -> Vec<Item> {
        let items = self.main.fold(node, events);
        for event in events {
            match event {
                Event::Title { kind, text, .. } => {
                    let title = (!text.is_empty()).then(|| text.clone());
                    match kind.as_str() {
                        "ai" => self.ai_title = title,
                        "custom" => self.custom_title = title,
                        _ if self.first_prompt.is_none() => self.first_prompt = Some(text.clone()),
                        _ => {}
                    }
                }
                Event::Meta { cwd: Some(c), .. } if self.cwd.is_none() => self.cwd = Some(c.clone()),
                Event::AgentEnd { id, at, error, .. } => {
                    let status = if *error { "failed" } else { "completed" };
                    self.notice(id, status, *at);
                }
                Event::TaskStatus { id, status, at, .. } => self.notice(id, status, *at),
                _ => {}
            }
        }
        items
    }

    /// Records the status of the task notification `id`
    fn notice(&mut self, id: &str, status: &str, at: Option<SystemTime>) {
        let status = status.to_string();
        self.notices.insert(id.to_string(), TaskNotice { status, at });
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// Bash writes: redirects, tee, touch, cp, mv, rm and sed -i; reads and /dev targets give nothing
    #[test]
    fn bash_file_writes() {
        let got = |c: &str| bash_files(c);
        assert_eq!(got("echo hi > a.txt"), [(FileOp::Create, "a.txt".to_string())]);
        assert_eq!(got("echo hi >> a.txt"), [(FileOp::Edit, "a.txt".to_string())]);
        assert_eq!(got("ls 2>/dev/null"), []);
        assert_eq!(
            got("make 2>&1 | tee log.txt"),
            [(FileOp::Create, "log.txt".to_string())]
        );
        assert_eq!(
            got("touch x y"),
            [(FileOp::Create, "x".into()), (FileOp::Create, "y".into())]
        );
        assert_eq!(got("cp src dst"), [(FileOp::Create, "dst".to_string())]);
        assert_eq!(
            got("mv old new"),
            [(FileOp::Delete, "old".into()), (FileOp::Create, "new".into())]
        );
        assert_eq!(
            got("rm -rf a 'c'"),
            [(FileOp::Delete, "a".into()), (FileOp::Delete, "c".into())]
        );
        assert_eq!(got("sed -i 's/a/b/' f.rs"), [(FileOp::Edit, "f.rs".to_string())]);
        assert_eq!(got("cat f.rs | grep x"), []);
        assert_eq!(got("sed -i 's/a b/c/' f.rs"), [(FileOp::Edit, "f.rs".to_string())]);
        assert_eq!(got("grep \"a > b\" x.txt"), []);
        assert_eq!(got("echo a && cp s d"), [(FileOp::Create, "d".to_string())]);
    }

    /// Reads the rows of a temp file into a transcript and returns it with its items
    fn read(rows: &[&str]) -> (Transcript, Vec<Item>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for r in rows {
            writeln!(f, "{r}").unwrap();
        }
        let mut t = Transcript::default();
        let items = t.read("n1", &path).unwrap();
        (t, items)
    }

    /// Rows of one message id count their tokens once
    #[test]
    fn tokens_once_per_message_id() {
        let a = r#"{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"output_tokens":1}}}"#;
        let b = r#"{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"output_tokens":5}}}"#;
        let (t, _) = read(&[a, b]);
        assert_eq!((t.tokens.input, t.tokens.output), (10, 5));
    }

    /// A prompt, a reply and a tool call give items with a line and the full text
    #[test]
    fn items_from_rows() {
        let long = "x".repeat(500);
        let user = format!(r#"{{"type":"user","uuid":"u1","message":{{"content":"{long}"}}}}"#);
        let call = r#"{"type":"assistant","uuid":"a1","message":{"content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/x"}}]}}"#;
        let (t, items) = read(&[&user, call]);
        let kinds: Vec<_> = items.iter().map(|i| (i.kind, i.name.as_str(), i.seq)).collect();
        assert_eq!(
            kinds,
            [
                (ItemKind::Prompt, "prompt", 0),
                (ItemKind::Reply, "reply", 1),
                (ItemKind::Tool, "Read", 2)
            ]
        );
        assert_eq!(items[0].text, long);
        assert_eq!(items[0].line.chars().count(), 401);
        assert_eq!(items[2].line, "/x");
        assert_eq!(items[0].node, "n1");
        assert_eq!(items[1].source.offset, items[0].source.offset + user.len() as u64 + 1);
        assert_eq!(t.activity, Some(Activity::Tool));
        assert_eq!(t.recent.len(), 3);
    }

    /// A result closes its call and the activity follows the pending calls
    #[test]
    fn result_closes_call() {
        let call = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#;
        let res = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"\nboom\nmore"}]}}"#;
        let (t, _) = read(&[call]);
        assert_eq!(t.activity, Some(Activity::Tool));
        let (t, _) = read(&[call, res]);
        assert_eq!(t.activity, Some(Activity::Thinking));
        assert!(matches!(&t.recent[0], Turn::Tool { done: true, error: true, result, .. } if result == "boom"));
    }

    /// A title event with empty text clears the title and a later notice replaces an earlier one
    #[test]
    fn session_titles_and_notices() {
        let source = Source {
            file: Default::default(),
            offset: 0,
        };
        let title = |kind: &str, text: &str| Event::Title {
            kind: kind.into(),
            text: text.into(),
            source: source.clone(),
        };
        let mut s = SessionFile::default();
        s.fold(&[title("ai", "one"), title("prompt", "first"), title("prompt", "second")]);
        assert_eq!(s.title(), Some("one"));
        s.fold(&[title("ai", "")]);
        assert_eq!(s.title(), Some("first"));
        let end = Event::AgentEnd {
            id: "a".into(),
            at: None,
            error: false,
            source: source.clone(),
        };
        let running = Event::TaskStatus {
            id: "a".into(),
            status: "running".into(),
            at: None,
            source,
        };
        s.fold(&[end]);
        assert_eq!(s.notices["a"].status, "completed");
        s.fold(&[running]);
        assert_eq!(s.notices["a"].status, "running");
    }
}
