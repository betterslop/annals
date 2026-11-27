//! The item pane: the full rows behind one conversation item, read from the transcript on demand

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bs_tui_common::filter::{FilterBox, Outcome};
use bs_tui_common::highlight;
use bs_tui_common::icons;
use bs_tui_common::notice::Notice;
use bs_tui_common::search;
use bs_tui_common::theme::palette;
use chrono::{DateTime, Local};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::cold;
use super::format::{Ctx, format};
use super::syntax;
use super::{App, Focus, draw};
use crate::live::model::Turn;
use crate::live::parse::{prompt_text, timestamp, value_text};

/// How many characters of a tool output are kept
const OUTPUT_MAX: usize = 200_000;

/// The result row of a tool call
pub(super) struct Output {
    pub text: String,
    pub error: bool,
    pub at: Option<SystemTime>,
}

/// The rows behind an item
pub(super) enum Source {
    /// A prompt or a reply
    Text {
        name: &'static str,
        text: String,
        at: Option<SystemTime>,
    },
    /// A tool call with its result, none while it runs
    Tool {
        name: String,
        input: Value,
        output: Option<Output>,
        at: Option<SystemTime>,
    },
}

/// The text of a `tool_result` content: a string, or its `text` items joined by lines
fn content_text(content: &Value) -> String {
    let mut text = match content {
        Value::Array(items) => items
            .iter()
            .map(|i| match i["text"].as_str() {
                Some(t) => t.to_string(),
                None => format!("[{}]", i["type"].as_str().unwrap_or("item")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => value_text(other),
    };
    if text.len() > OUTPUT_MAX {
        text.truncate(text.floor_char_boundary(OUTPUT_MAX));
        text.push_str("\n… output cut");
    }
    text
}

/// The rows of the file whose line holds `needle`, in file order
fn rows_with(path: &Path, needle: &str) -> Vec<Value> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let (mut reader, mut buf, mut rows) = (BufReader::new(file), Vec::new(), Vec::new());
    while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
        if let Ok(line) = std::str::from_utf8(&buf)
            && line.contains(needle)
            && let Ok(row) = serde_json::from_str::<Value>(line)
        {
            rows.push(row);
        }
        buf.clear();
    }
    rows
}

/// The item of `turn` as its source rows in the transcript `path`
///
/// A row that is not found leaves the text the ring kept. A cold item is read at its stored offset
pub(super) fn load(path: &Path, turn: &Turn) -> Source {
    if let Some(source) = cold::load(path, turn) {
        return source;
    }
    match turn {
        Turn::Prompt { uuid, text, at } | Turn::Reply { uuid, text, at } => {
            let (name, kind) = if matches!(turn, Turn::Prompt { .. }) {
                ("prompt", "user")
            } else {
                ("reply", "assistant")
            };
            let full = if uuid.is_empty() {
                None
            } else {
                rows_with(path, uuid)
                    .into_iter()
                    .find(|r| r["uuid"].as_str() == Some(uuid) && r["type"].as_str() == Some(kind))
                    .and_then(|r| {
                        let content = &r["message"]["content"];
                        if kind == "user" {
                            prompt_text(content)
                        } else {
                            let texts: Vec<&str> = content
                                .as_array()?
                                .iter()
                                .filter(|i| i["type"].as_str() == Some("text"))
                                .filter_map(|i| i["text"].as_str())
                                .collect();
                            Some(texts.join("\n\n"))
                        }
                    })
            };
            Source::Text {
                name,
                text: full.unwrap_or_else(|| text.clone()),
                at: *at,
            }
        }
        Turn::Tool {
            id,
            name,
            arg,
            result,
            at,
            ..
        } => {
            let (mut input, mut output, mut called) = (None, None, *at);
            for row in if id.is_empty() { Vec::new() } else { rows_with(path, id) } {
                for item in row["message"]["content"].as_array().into_iter().flatten() {
                    if item["type"].as_str() == Some("tool_use") && item["id"].as_str() == Some(id) {
                        input = Some(item["input"].clone());
                        called = timestamp(&row).or(called);
                    } else if item["type"].as_str() == Some("tool_result") && item["tool_use_id"].as_str() == Some(id) {
                        output = Some(Output {
                            text: content_text(&item["content"]),
                            error: item["is_error"].as_bool() == Some(true),
                            at: timestamp(&row),
                        });
                    }
                }
            }
            match input {
                Some(input) => Source::Tool {
                    name: name.clone(),
                    input,
                    output,
                    at: called,
                },
                None => Source::Text {
                    name: "tool",
                    text: format!("{arg}\n\n{result}"),
                    at: *at,
                },
            }
        }
    }
}

/// A time as `HH:MM:SS` in local time
fn clock(at: SystemTime) -> String {
    DateTime::<Local>::from(at).format("%H:%M:%S").to_string()
}

/// A duration as `2.1s` under a minute, else as the summary shows it
fn took(d: Duration) -> String {
    if d.as_secs() < 60 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        draw::duration(d)
    }
}

/// `line` with the matches of `filter` in the `matched` role over the style of each span
fn marked(line: &Line<'static>, filter: &FilterBox) -> Line<'static> {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let ranges = filter.highlights(&text);
    if ranges.is_empty() {
        return line.clone();
    }
    let mut spans = Vec::new();
    let mut at = 0;
    for span in &line.spans {
        let end = at + span.content.len();
        let local = ranges
            .iter()
            .filter(|r| r.start < end && r.end > at)
            .map(|r| r.start.max(at) - at..r.end.min(end) - at)
            .collect();
        spans.extend(
            highlight::spans(&span.content, span.style, local)
                .into_iter()
                .map(|s| Span::styled(s.content.into_owned(), s.style)),
        );
        at = end;
    }
    Line::from(spans).style(line.style)
}

/// The open item pane: its item, the loaded source and the formatted lines
pub(super) struct ItemPane {
    pub(super) scroll: usize,
    agent: String,
    tag: String,
    turn: Turn,
    source: Source,
    lines: Vec<Line<'static>>,
    width: usize,
    light: bool,
    cwd: String,
    home: Option<PathBuf>,
}

impl ItemPane {
    /// Opens the item `item` and formats it in `width` columns
    ///
    /// It reads the transcript of the agent of the item once. The title shows the agent id of a subagent item
    pub(super) fn new(item: &draw::ConvItem, cwd: &str, home: Option<&Path>, width: usize) -> Self {
        let mut pane = ItemPane {
            scroll: 0,
            agent: item.agent.id.clone(),
            tag: if item.sub {
                draw::short_id(item.agent)
            } else {
                String::new()
            },
            source: load(&item.agent.path, item.turn),
            turn: item.turn.clone(),
            lines: Vec::new(),
            width: 0,
            light: syntax::light(),
            cwd: cwd.to_string(),
            home: home.map(Path::to_path_buf),
        };
        pane.set_width(width);
        pane
    }

    /// The item as the ring has it
    pub(super) fn turn(&self) -> &Turn {
        &self.turn
    }

    /// The id of the agent the item belongs to
    pub(super) fn agent(&self) -> &str {
        &self.agent
    }

    /// Takes the new state `turn` of the same item and reads the transcript `path` again
    pub(super) fn reload(&mut self, path: &Path, turn: Turn) {
        self.source = load(path, &turn);
        self.turn = turn;
        let width = std::mem::take(&mut self.width);
        self.set_width(width);
    }

    /// Formats the item again when `width` or the syntax theme changed
    pub(super) fn set_width(&mut self, width: usize) {
        let light = syntax::light();
        if width == self.width && light == self.light {
            return;
        }
        self.width = width;
        self.light = light;
        let ctx = Ctx {
            width,
            cwd: &self.cwd,
            home: self.home.as_deref(),
        };
        self.lines = format(&self.source, &ctx);
    }

    /// The pane title: the agent id of a subagent item, name, state, time and duration
    pub(super) fn title(&self) -> Line<'static> {
        let pal = palette();
        let sep = || Span::styled(" · ", pal.dim);
        let mut spans = vec![Span::raw(" ")];
        if !self.tag.is_empty() {
            spans.push(Span::styled(self.tag.clone(), pal.dim));
            spans.push(sep());
        }
        let at = match &self.source {
            Source::Text { name, at, .. } => {
                spans.push(Span::styled(*name, pal.accent));
                *at
            }
            Source::Tool { name, output, at, .. } => {
                spans.push(Span::styled(super::draw::clean(name), pal.accent));
                spans.push(sep());
                spans.push(match output {
                    None => Span::styled(format!("{} running", icons::spinner()), pal.warn),
                    Some(o) if o.error => {
                        let code = o.text.lines().next().and_then(|l| l.strip_prefix("Exit code "));
                        let what = code.map_or("error".to_string(), |c| format!("exit {}", c.trim()));
                        Span::styled(format!("{} {what}", icons::ERROR), pal.error)
                    }
                    Some(_) => Span::styled(format!("{} ok", icons::OK), pal.ok),
                });
                *at
            }
        };
        if let Some(t) = at {
            spans.push(sep());
            spans.push(Span::raw(clock(t)));
        }
        if let Source::Tool {
            output: Some(Output { at: Some(end), .. }),
            at: Some(start),
            ..
        } = &self.source
            && let Ok(d) = end.duration_since(*start)
        {
            spans.push(sep());
            spans.push(Span::raw(took(d)));
        }
        spans.push(Span::raw(" "));
        Line::from(spans)
    }

    /// How far the lines scroll for a pane of `height` rows
    fn max_scroll(&self, height: usize) -> usize {
        self.lines.len().saturating_sub(height)
    }

    /// Scrolls by `delta` lines for a pane of `height` rows
    pub(super) fn scroll_by(&mut self, delta: isize, height: usize) {
        self.scroll = self.scroll.saturating_add_signed(delta).min(self.max_scroll(height));
    }

    /// Scrolls to the first line the matches of `filter` mark, and leaves the scroll when none does
    pub(super) fn scroll_to_match(&mut self, filter: &FilterBox) {
        let first = self.lines.iter().position(|l| {
            let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            !filter.highlights(&text).is_empty()
        });
        self.scroll = first.unwrap_or(0);
    }

    /// The lines that show in a pane of `height` rows, with the matches of `filter` in the `matched` role
    pub(super) fn visible(&self, height: usize, filter: &FilterBox) -> Vec<Line<'static>> {
        let start = self.scroll.min(self.max_scroll(height));
        self.lines
            .iter()
            .skip(start)
            .take(height)
            .map(|l| marked(l, filter))
            .collect()
    }
}

impl App {
    /// The session folder of the selected row
    fn item_cwd(&self) -> Option<String> {
        let row = self.rows.get(self.sel?)?;
        Some(self.sessions[row.node.session()].cwd.clone())
    }

    /// Opens the item pane on item `index` of the conversation of the selected row
    pub(super) fn open_item(&mut self, index: usize) {
        let Some(cwd) = self.item_cwd() else {
            return;
        };
        let width = draw::item_inner(self.size).width as usize;
        let conv = draw::conversation(self);
        let Some(item) = conv.get(index) else {
            return;
        };
        let key = item.key();
        let pane = ItemPane::new(item, &cwd, self.home.as_deref(), width);
        self.cursor = index;
        self.cursor_turn = Some(key);
        self.item = Some(pane);
        self.follow_item();
    }

    /// Focuses the conversation of the selected row and opens the item pane on the newest item
    ///
    /// A pane that already shows an item keeps it, and the cursor stays on it
    pub(super) fn focus_conversation(&mut self) {
        if !draw::conversation(self).is_empty() {
            self.focus = Focus::Conversation;
            if self.item.is_some() {
                self.follow_item();
            } else {
                self.open_item(0);
            }
        }
    }

    /// Focuses the list, closes the item pane and drops the pane search
    pub(super) fn focus_list(&mut self) {
        self.focus = Focus::List;
        self.item = None;
        self.pane_search.clear();
        self.pane_search.stop();
        self.find_in_pane();
    }

    /// The indexes into the conversation of the items that match the pane search
    ///
    /// A cold session takes the hits of the store, a hot session is matched in memory
    pub(super) fn pane_hits(&self) -> Vec<usize> {
        let Some(f) = self.pane_search.filter() else {
            return Vec::new();
        };
        let cold = self
            .sel
            .and_then(|i| self.rows.get(i))
            .is_some_and(|r| r.node.session() >= self.hot);
        let conv = draw::conversation(self);
        if cold {
            let found: HashSet<(&str, &str)> = self.pane_found.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
            return (0..conv.len())
                .filter(|&i| found.contains(&(conv[i].agent.id.as_str(), cold::turn_id(conv[i].turn))))
                .collect();
        }
        let texts: Vec<String> = conv
            .iter()
            .map(|c| match c.turn {
                Turn::Prompt { text, .. } | Turn::Reply { text, .. } => text.clone(),
                Turn::Tool { name, arg, result, .. } => format!("{name} {arg} {result}"),
            })
            .collect();
        search::hits(texts.iter().map(String::as_str), f)
    }

    /// Moves the item cursor to the next (`Some(true)`) or previous hit of the pane search, wrapping around
    ///
    /// With `None` it moves to the first hit at or after the cursor
    pub(super) fn jump_hit(&mut self, forward: Option<bool>) {
        let hits = self.pane_hits();
        let cursor = self.cursor;
        let at = match forward {
            Some(f) => search::jump(&hits, Some(cursor), cursor, f),
            None => search::jump(&hits, None, cursor, true),
        };
        match at {
            Some(c) => {
                let to = hits[c];
                self.move_cursor(|_, _| to);
            }
            None if self.pane_search.filter().is_some() => self.notice = Some(Notice::info("no match")),
            None => {}
        }
    }

    /// Handles a key while the pane search types
    ///
    /// `Esc` stops typing, `Enter` stops typing and jumps to the first hit
    pub(super) fn pane_key(&mut self, k: &KeyEvent) {
        match self.pane_search.key(k) {
            Outcome::Changed => self.find_in_pane(),
            Outcome::Kept => {
                if !self.pane_search.typing() {
                    self.jump_hit(None);
                }
            }
            Outcome::Ignored => {
                if k.code == KeyCode::Enter {
                    self.pane_search.stop();
                    self.jump_hit(None);
                }
            }
        }
    }

    /// Moves the item cursor to the item that `to` returns, given the cursor and the item count
    ///
    /// The open item pane follows the cursor
    pub(super) fn move_cursor(&mut self, to: impl FnOnce(usize, usize) -> usize) {
        let count = draw::conversation(self).len();
        if count == 0 {
            return;
        }
        let index = to(self.cursor, count);
        if index == self.cursor {
            return;
        }
        if self.item.is_some() {
            self.open_item(index);
        } else {
            self.cursor = index;
            self.cursor_turn = draw::conversation(self).get(index).map(draw::ConvItem::key);
            self.follow_item();
        }
    }

    /// Toggles the item pane on the item under the cursor
    pub(super) fn toggle_item(&mut self) {
        if self.item.is_some() {
            self.item = None;
            self.follow_item();
        } else {
            self.open_item(self.cursor);
        }
    }

    /// Keeps the cursor on its item after a new snapshot, and focuses the list when the conversation is empty
    ///
    /// When the item left the conversation, the cursor stays on the nearest index
    pub(super) fn fix_cursor(&mut self) {
        if self.focus != Focus::Conversation {
            return;
        }
        let conv = draw::conversation(self);
        if conv.is_empty() {
            self.focus_list();
            return;
        }
        let found = self
            .cursor_turn
            .as_ref()
            .and_then(|(id, t)| conv.iter().position(|c| c.agent.id == *id && c.turn.same(t)));
        let cursor = found.unwrap_or(self.cursor).min(conv.len() - 1);
        let key = conv[cursor].key();
        self.cursor = cursor;
        self.cursor_turn = Some(key);
        self.follow_item();
    }

    /// Scrolls the conversation so the item cursor shows while the conversation has the focus
    pub(super) fn follow_item(&mut self) {
        if self.focus == Focus::Conversation {
            self.reveal_cursor();
        }
    }

    /// Scrolls the conversation so the item cursor shows
    pub(super) fn reveal_cursor(&mut self) {
        let cursor = self.cursor;
        let room = draw::conversation_room(self).max(1);
        if cursor < self.scroll {
            self.scroll = cursor;
        } else if cursor >= self.scroll + room {
            self.scroll = cursor + 1 - room;
        }
    }

    /// Keeps the pane on its item after a new snapshot
    ///
    /// It closes when the item left the conversation, and reads the transcript again when the item changed
    pub(super) fn refresh_item(&mut self) {
        let Some(pane) = &self.item else { return };
        let found = draw::conversation(self)
            .iter()
            .enumerate()
            .find(|(_, c)| c.agent.id == pane.agent() && c.turn.same(pane.turn()))
            .map(|(i, c)| (i, c.turn.clone(), c.agent.path.clone()));
        match (found, self.item.as_mut()) {
            (Some((i, turn, path)), Some(pane)) => {
                self.cursor = i;
                if &turn != pane.turn() {
                    pane.reload(&path, turn);
                }
                self.follow_item();
            }
            _ => self.item = None,
        }
    }

    /// Formats the open item again for the new screen size and keeps the cursor in view
    pub(super) fn fit_item(&mut self) {
        let width = draw::item_inner(self.size).width as usize;
        if let Some(p) = &mut self.item {
            p.set_width(width);
        }
        self.follow_item();
    }
}
