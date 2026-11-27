//! The detail screen: one agent as a pager with a `\` search (spec: `KEYS.md`)

use std::ops::Range;
use std::time::SystemTime;

use bs_tui_common::filter::{FilterBox, Outcome};
use bs_tui_common::frame::{Prompt, pane, pane_title, status_bar_fit, title_bar};
use bs_tui_common::highlight;
use bs_tui_common::keys::{Nav, is_reset, nav, scroll_line};
use bs_tui_common::layout::NARROW_WIDTH;
use bs_tui_common::list::WHEEL_STEP;
use bs_tui_common::notice::Notice;
use bs_tui_common::search;
use bs_tui_common::theme::palette;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::Value;

use super::App;
use super::draw::{clean, duration, run_time, total_time};
use crate::live::model::Agent;

/// Hints of the status bar, dropped from the front when the bar is narrow
const KEYS: &str = "esc back · \\ search · n N next · q back";

/// What a key in the detail screen asks the app to do
pub(super) enum Action {
    None,
    Close,
}

/// The pager state of one agent
pub(super) struct Detail {
    id: String,
    label: String,
    lines: Vec<(String, bool)>,
    pub(super) scroll: usize,
    pub(super) search: FilterBox,
    pub(super) hits: Vec<usize>,
    pub(super) cur: Option<usize>,
}

/// The area of the pager text for a screen of `size`
pub(super) fn body(size: (u16, u16)) -> Rect {
    pane("").inner(Rect::new(0, 1, size.0, size.1.saturating_sub(2)))
}

/// Formats a time as UTC, or `-` when it is not known
fn stamp(t: Option<SystemTime>) -> String {
    t.map_or_else(
        || "-".to_string(),
        |t| DateTime::<Utc>::from(t).format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    )
}

/// The result as text: JSON objects and arrays indented, anything else as it is
fn pretty(result: &str) -> String {
    match serde_json::from_str::<Value>(result) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => {
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| result.to_string())
        }
        _ => result.to_string(),
    }
}

/// The lines of the pager for `a`, each with a flag for a section heading
fn content(a: &Agent, now: SystemTime) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let head = |out: &mut Vec<(String, bool)>, title: String| {
        if !out.is_empty() {
            out.push((String::new(), false));
        }
        out.push((title, true));
    };
    head(&mut out, "agent".to_string());
    let mut field = |name: &str, value: String| out.push((clean(&format!("{name:<9}{value}")), false));
    field("id", a.id.clone());
    field("label", a.label.clone());
    field("type", a.kind.clone());
    field("model", a.model.clone());
    field("effort", a.effort.clone());
    field("phase", a.phase.clone());
    field("state", a.state.label().to_string());
    field("action", a.last_action.clone());
    field("start", stamp(a.start));
    field("last", stamp(a.last));
    field("runs", a.runs.to_string());
    field("run", run_time(a, now).map_or_else(|| "-".to_string(), duration));
    field("total", total_time(a).map_or_else(|| "-".to_string(), duration));
    field("path", a.path.display().to_string());
    head(&mut out, format!("edited files ({})", a.edited.len()));
    out.extend(
        a.edited
            .iter()
            .map(|(op, f)| (clean(&format!("  {} {f}", op.glyph())), false)),
    );
    head(&mut out, format!("commands ({})", a.commands.len()));
    out.extend(
        a.commands
            .iter()
            .enumerate()
            .map(|(i, c)| (clean(&format!("  {:>3}  {c}", i + 1)), false)),
    );
    head(&mut out, "tools".to_string());
    out.extend(a.tools.iter().map(|(n, c)| (clean(&format!("  {n:<20} {c}")), false)));
    head(&mut out, "tokens".to_string());
    out.push((format!("  {}", a.tokens.text()), false));
    head(&mut out, "result".to_string());
    out.extend(pretty(&a.result).lines().map(|l| (clean(&format!("  {l}")), false)));
    out
}

impl Detail {
    /// A pager of `a`, at the top
    pub(super) fn new(a: &Agent, now: SystemTime) -> Self {
        Self {
            id: a.id.clone(),
            label: a.label.clone(),
            lines: content(a, now),
            scroll: 0,
            search: FilterBox::closed(&[]),
            hits: Vec::new(),
            cur: None,
        }
    }

    /// Rebuilds the text from a new state of the agent and keeps the scroll position and the search
    fn refresh(&mut self, a: &Agent, now: SystemTime) {
        self.lines = content(a, now);
        self.label = a.label.clone();
        self.find();
        self.cur = self.cur.filter(|&c| c < self.hits.len());
    }

    /// The screen rows at `width`: the line each belongs to and its byte range
    fn rows(&self, width: usize) -> Vec<(usize, Range<usize>)> {
        let width = width.max(1);
        let mut rows = Vec::new();
        for (i, (text, _)) in self.lines.iter().enumerate() {
            let mut start = 0;
            let mut n = 0;
            for (b, _) in text.char_indices() {
                if n == width {
                    rows.push((i, start..b));
                    start = b;
                    n = 0;
                }
                n += 1;
            }
            rows.push((i, start..text.len()));
        }
        rows
    }

    /// The largest scroll position
    fn max_scroll(&self, width: usize, height: usize) -> usize {
        self.rows(width).len().saturating_sub(height)
    }

    /// Scrolls by `delta` rows within the text
    fn scroll_by(&mut self, delta: isize, width: usize, height: usize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.max_scroll(width, height));
    }

    /// Scrolls by the wheel
    pub(super) fn wheel(&mut self, down: bool, width: usize, height: usize) {
        let step = WHEEL_STEP as isize;
        self.scroll_by(if down { step } else { -step }, width, height);
    }

    /// Recomputes the lines that the search matches
    fn find(&mut self) {
        self.hits = match self.search.filter() {
            Some(f) => search::hits(self.lines.iter().map(|(t, _)| t.as_str()), f),
            None => Vec::new(),
        };
    }

    /// Jumps to the next or previous match and scrolls it to the top
    fn jump(&mut self, forward: bool, width: usize, height: usize) {
        let rows = self.rows(width);
        let top = rows.get(self.scroll).map_or(0, |(l, _)| *l);
        if let Some(c) = search::jump(&self.hits, self.cur, top, forward) {
            self.cur = Some(c);
            let row = rows.iter().position(|(l, _)| *l == self.hits[c]).unwrap_or(0);
            self.scroll = row.min(self.max_scroll(width, height));
        }
    }

    /// The match position and count, while a search is set
    fn search_status(&self) -> Option<(usize, usize)> {
        self.search
            .filter()
            .map(|_| (self.cur.map_or(0, |c| c + 1), self.hits.len()))
    }

    /// Handles one key press at a text area of `width` x `height`
    pub(super) fn key(&mut self, k: &KeyEvent, width: usize, height: usize) -> Action {
        if is_reset(k) {
            self.search.reset();
            self.find();
            self.cur = None;
            return Action::None;
        }
        if self.search.typing() {
            match self.search.key(k) {
                Outcome::Changed => {
                    self.find();
                    self.cur = None;
                }
                Outcome::Kept => {
                    if !self.search.typing() {
                        self.jump(true, width, height);
                    }
                }
                Outcome::Ignored => {
                    if k.code == KeyCode::Enter {
                        self.search.stop();
                        self.jump(true, width, height);
                    } else if matches!(
                        k.code,
                        KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down
                    ) {
                        self.scroll_key(k, width, height);
                    }
                }
            }
            return Action::None;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            self.scroll_key(k, width, height);
            return Action::None;
        }
        match k.code {
            KeyCode::Esc => {
                if self.search.clear() {
                    self.find();
                    self.cur = None;
                } else {
                    return Action::Close;
                }
            }
            KeyCode::Char('q') => return Action::Close,
            KeyCode::Char('\\') => self.search.start(),
            KeyCode::Char('n') => self.jump(true, width, height),
            KeyCode::Char('N') => self.jump(false, width, height),
            KeyCode::Char(' ') => self.scroll_by(height as isize, width, height),
            _ => self.scroll_key(k, width, height),
        }
        Action::None
    }

    /// Scrolls by a movement key
    fn scroll_key(&mut self, k: &KeyEvent, width: usize, height: usize) {
        if let Some(d) = scroll_line(k) {
            self.scroll_by(d, width, height);
            return;
        }
        let h = height as isize;
        match nav(k) {
            Some(Nav::Up) => self.scroll_by(-1, width, height),
            Some(Nav::Down) => self.scroll_by(1, width, height),
            Some(Nav::Top) => self.scroll = 0,
            Some(Nav::Bottom) => self.scroll = self.max_scroll(width, height),
            Some(Nav::HalfUp) => self.scroll_by(-(h / 2), width, height),
            Some(Nav::HalfDown) => self.scroll_by(h / 2, width, height),
            Some(Nav::PageUp) => self.scroll_by(-h, width, height),
            Some(Nav::PageDown) => self.scroll_by(h, width, height),
            None => {}
        }
    }

    /// The visible rows at `width` x `height`, with the search matches marked
    fn render(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let pal = palette();
        let rows = self.rows(width);
        let scroll = self.scroll.min(rows.len().saturating_sub(height));
        rows.iter()
            .skip(scroll)
            .take(height)
            .map(|(i, r)| {
                let (text, head) = &self.lines[*i];
                let base = if *head { pal.accent.bold() } else { Default::default() };
                let ranges = self
                    .search
                    .highlights(text)
                    .into_iter()
                    .filter(|h| h.end > r.start && h.start < r.end)
                    .map(|h| h.start.max(r.start) - r.start..h.end.min(r.end) - r.start)
                    .collect();
                let spans = highlight::spans(&text[r.clone()], base, ranges)
                    .into_iter()
                    .map(|s| Span::styled(s.content.into_owned(), s.style));
                Line::from(spans.collect::<Vec<_>>())
            })
            .collect()
    }
}

impl App {
    /// Opens the pager for the selected agent
    pub(super) fn open_detail(&mut self) {
        let Some(a) = self.selected_agent() else {
            self.notice = Some(Notice::info("select an agent first"));
            return;
        };
        self.detail = Some(Detail::new(a, self.now));
    }

    /// Rebuilds the open pager from the current state of its agent
    pub(super) fn refresh_detail(&mut self) {
        let Some(d) = &mut self.detail else { return };
        if let Some(a) = self.sessions.iter().flat_map(|s| s.all_agents()).find(|a| a.id == d.id) {
            d.refresh(a, self.now);
        }
    }

    /// Handles a key in the detail screen
    pub(super) fn detail_key(&mut self, k: &KeyEvent) {
        let inner = body(self.size);
        let Some(d) = &mut self.detail else { return };
        if k.code == KeyCode::Char('?') && !d.search.typing() {
            self.help = Some(0);
            return;
        }
        if let Action::Close = d.key(k, inner.width as usize, inner.height as usize) {
            self.detail = None;
        }
    }
}

/// The title bar of the detail screen
pub(super) fn title_line(d: &Detail) -> Line<'static> {
    title_bar("annals", [Span::raw(clean(&d.label))])
}

/// Draws the pager text in its pane over `area`
pub(super) fn render(d: &Detail, f: &mut Frame, area: Rect) {
    let block = pane(pane_title("Detail", 0, 0, false));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(d.render(inner.width as usize, inner.height as usize)),
        inner,
    );
}

/// The status bar of the detail screen: search prompt, match position and hints
pub(super) fn status_line(app: &App, d: &Detail) -> Line<'static> {
    let mut prompts = Vec::new();
    if d.search.typing() || !d.search.editor().is_empty() {
        prompts.push(Prompt {
            sigil: '\\',
            editor: d.search.editor(),
            typing: d.search.typing(),
            error: d.search.error(),
        });
    }
    let mut state = Vec::new();
    if let Some((pos, n)) = d.search_status() {
        state.push(vec![Span::raw(format!("{pos}/{n}"))]);
    }
    let hints = if app.size.0 < NARROW_WIDTH {
        Vec::new()
    } else {
        vec![KEYS]
    };
    let help = if d.search.typing() { "F1 help" } else { "? help" };
    status_bar_fit(app.size.0, app.notice.as_ref(), &prompts, state, &hints, help)
}
