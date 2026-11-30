//! Drawing the list screen (spec: `LOOK.md`)

use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::Path;
use std::time::{Duration, SystemTime};

use bs_tui_common::complete::Popup;
use bs_tui_common::frame::{Prompt, command_bar, filter_popup, pane, pane_title, status_bar_fit, title_bar};
use bs_tui_common::help::Help;
use bs_tui_common::highlight;
use bs_tui_common::icons;
use bs_tui_common::layout::NARROW_WIDTH;
use bs_tui_common::menu::Menu;
use bs_tui_common::theme::{self, MARKER, palette};
use chrono::{DateTime, Local, TimeZone, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::detail;
use super::help::{DETAIL, LIST};
use super::keys::{CONFIRM, MENU};
use super::{App, Focus, NO_PHASE, Node};
use crate::live::model::{Agent, Cache, Session, State, Tokens, Turn, compact};
use ratatui::widgets::{Sparkline, SparklineBar};

/// Hints of the status bar, dropped from the front when the bar is narrow
const KEYS: &str = "enter open · / filter · ctrl-o menu · q quit";

/// The fewest conversation lines the summary keeps when the header must shrink
const CONVERSATION_MIN: usize = 5;

/// The least width of the name column of the conversation
const NAME_MIN: usize = 6;

/// The most characters the name column of the conversation takes
const NAME_MAX: usize = 10;

/// The most characters the title part of the session column takes in the overview conversation
const SESSION_MAX: usize = 16;

/// The most characters the result column of the conversation takes
const RESULT_MAX: usize = 29;

/// How many minutes the overview rate sparkline covers
const RATE_MINUTES: usize = 30;

/// How many working agents the overview lists
const WORKING_SHOWN: usize = 8;

/// How many done or failed agents the overview lists
const RECENT_SHOWN: usize = 3;

/// The title bar, the list, the summary, the item pane and the status bar
///
/// The item pane has no area while it is closed
struct Areas {
    title: Rect,
    list: Rect,
    summary: Rect,
    item: Rect,
    status: Rect,
}

/// Splits a screen of `size`: side by side when wide, stacked when narrow
///
/// With `open`, the right pane shares its height between the summary and the item pane
fn areas(size: (u16, u16), open: bool) -> Areas {
    let area = Rect::new(0, 0, size.0, size.1);
    let [title, body, status] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let split = [Constraint::Percentage(50), Constraint::Percentage(50)];
    let [list, right] = if size.0 < NARROW_WIDTH {
        Layout::vertical(split).areas(body)
    } else {
        Layout::horizontal(split).areas(body)
    };
    let (summary, item) = if open {
        let [top, bottom] = Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(right);
        (top, bottom)
    } else {
        (right, Rect::default())
    };
    Areas {
        title,
        list,
        summary,
        item,
        status,
    }
}

/// The summary pane with its borders
pub(super) fn summary_area(size: (u16, u16), open: bool) -> Rect {
    areas(size, open).summary
}

/// The item pane with its borders, empty while it is closed
pub(super) fn item_area(size: (u16, u16), open: bool) -> Rect {
    areas(size, open).item
}

/// The item pane area inside its borders
pub(super) fn item_inner(size: (u16, u16)) -> Rect {
    pane("").inner(areas(size, true).item)
}

/// The list area inside its borders
pub(super) fn list_inner(size: (u16, u16)) -> Rect {
    pane("").inner(areas(size, false).list)
}

/// Rows of the list that show at once
pub(super) fn list_height(size: (u16, u16)) -> usize {
    list_inner(size).height as usize
}

/// A pane with its border in `accent` while it has the focus
fn focus_pane<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let block = pane(title);
    if focused {
        block.border_style(palette().accent)
    } else {
        block
    }
}

/// Draws the summary pane, or the overview when no row is selected, in `area`
pub(super) fn draw_side(app: &App, f: &mut Frame, area: Rect) {
    let (head, conv) = side_split(app, area);
    let (conv, files) = files_split(app, conv);
    let title = summary_title(app, head.width as usize);
    let block = if conv.is_none() {
        focus_pane(title, app.focus == Focus::Conversation)
    } else {
        pane(title)
    };
    let inner = block.inner(head);
    f.render_widget(block, head);
    let total = pane("").inner(area).height as usize;
    let side = if app.sel.is_some() {
        let lines = summary_lines(app, inner, total);
        speed_spark(app, f, inner, &lines);
        Paragraph::new(lines).wrap(Wrap { trim: false })
    } else {
        let lines = overview_lines(app, inner.width as usize);
        overview_spark(app, f, inner, &lines);
        Paragraph::new(lines)
    };
    f.render_widget(side, inner);
    if let Some(conv) = conv {
        let block = focus_pane(
            pane_title("Conversation", 0, 0, false),
            app.focus == Focus::Conversation,
        );
        let inner = block.inner(conv);
        f.render_widget(block, conv);
        let (w, room) = (inner.width as usize, inner.height as usize);
        let lines = match app.sel.and_then(|i| app.rows.get(i)) {
            Some(row) => conversation_lines(app, row.node, w, room),
            None => overview_conversation(app, w, room),
        };
        f.render_widget(Paragraph::new(lines), inner);
    }
    if let (Some(area), Some((a, s))) = (files, files_agent(app)) {
        let n = a.edited.len();
        let shown = (area.height as usize).saturating_sub(2);
        let block = pane(pane_title("Files", shown, n, n > shown));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let home = app.home.as_deref();
        let start = app.files_scroll.min(n.saturating_sub(shown));
        let lines: Vec<Line> = a
            .edited
            .iter()
            .rev()
            .skip(start)
            .take(shown)
            .map(|(op, p)| {
                let short = clip_start(
                    &clean(&shorten_arg("", p, &s.cwd, home)),
                    (inner.width as usize).saturating_sub(2),
                );
                let mut spans = vec![Span::raw(format!("{} ", op.glyph()))];
                spans.extend(marked(app, &short, Style::new(), None));
                Line::from(spans)
            })
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
    }
}

/// The files pane inside its borders, for the selected agent
pub(super) fn files_box(app: &App) -> Option<Rect> {
    let area = areas(app.size, app.item.is_some()).summary;
    let row = app.sel.and_then(|i| app.rows.get(i))?;
    app.agent_at(row.node)?;
    let (_, conv) = side_split(app, area);
    let (_, files) = files_split(app, conv);
    files.map(|f| pane("").inner(f))
}

/// `s` cut at the start to at most `width` columns, with `…` first when anything was cut
pub(super) fn clip_start(s: &str, width: usize) -> String {
    if cols(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut kept: Vec<char> = s
        .chars()
        .rev()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used < width
        })
        .collect();
    kept.reverse();
    format!("…{}", kept.into_iter().collect::<String>())
}

/// The agent of the selected row and its session, when the agent edited a file
fn files_agent(app: &App) -> Option<(&Agent, &Session)> {
    let row = app.sel.and_then(|i| app.rows.get(i))?;
    let a = app.agent_at(row.node)?;
    (!a.edited.is_empty()).then(|| (a, &app.sessions[row.node.session()]))
}

/// Splits the files pane off the bottom of the conversation pane `conv`
///
/// Only for an agent with edited files, and only when the conversation keeps at least `CONVERSATION_MIN` lines.
/// The files pane takes at most 2/8 of the summary height. `conv` is 5/8 of it, so the budget is 2/5 of `conv`
fn files_split(app: &App, conv: Option<Rect>) -> (Option<Rect>, Option<Rect>) {
    let (Some(conv), Some((a, _))) = (conv, files_agent(app)) else {
        return (conv, None);
    };
    let rows = (conv.height as usize * 2 / 5).saturating_sub(2).min(a.edited.len());
    if rows == 0 || (conv.height as usize) < rows + 2 + CONVERSATION_MIN + 2 {
        return (Some(conv), None);
    }
    let h = rows + 2;
    let [top, bottom] = Layout::vertical([Constraint::Min(0), Constraint::Length(h as u16)]).areas(conv);
    (Some(top), Some(bottom))
}

/// Splits the summary `area` into the header pane and the conversation pane below it
///
/// An agent row and the overview have a conversation pane, and the overview only when an item exists.
/// The header pane takes the height of its lines, and the conversation pane the rest, at least `CONVERSATION_MIN` lines. In an area too small for both, the conversation pane takes it all. Any other row has the header pane alone
fn side_split(app: &App, area: Rect) -> (Rect, Option<Rect>) {
    let inner = pane("").inner(area);
    let total = inner.height as usize;
    let lines = match app.sel.and_then(|i| app.rows.get(i)) {
        Some(row) => match app.agent_at(row.node) {
            Some(a) => agent_head(app, a, row.node, inner.width as usize, total).len(),
            None => return (area, None),
        },
        None if overview_has_items(app) => overview_lines(app, inner.width as usize).len(),
        None => return (area, None),
    };
    let min = CONVERSATION_MIN + 2;
    let height = area.height as usize;
    if height < min + 3 {
        return (Rect { height: 0, ..area }, Some(area));
    }
    // The header takes its lines, at most 3/8 of the height
    let head = (lines + 2).clamp(3, (height * 3 / 8).max(3).min(height - min));
    let [top, bottom] = Layout::vertical([Constraint::Length(head as u16), Constraint::Min(0)]).areas(area);
    (top, Some(bottom))
}

/// True when an agent has a conversation item the overview shows
fn overview_has_items(app: &App) -> bool {
    app.sessions
        .iter()
        .flat_map(|s| s.all_agents())
        .any(|a| a.recent.iter().any(|t| !t.hidden()))
}

/// Draws the whole screen
pub(super) fn draw(app: &App, f: &mut Frame) {
    let area = f.area();
    let pal = palette();
    let a = areas((area.width, area.height), app.item.is_some());
    if let Some(d) = &app.detail {
        f.render_widget(Paragraph::new(detail::title_line(d)).style(pal.bar), a.title);
        detail::render(d, f, Rect::new(0, 1, area.width, area.height.saturating_sub(2)));
    } else {
        let title = title_line(app);
        let active = active_box(app).filter(|b| title.width() + b.width() <= a.title.width as usize);
        f.render_widget(Paragraph::new(title).style(pal.bar), a.title);
        if let Some(b) = active {
            f.render_widget(Paragraph::new(b.right_aligned()), a.title);
        }

        let total: usize = app.sessions.iter().map(|s| s.all_agents().count()).sum();
        let shown = app.rows.iter().filter(|r| app.agent_at(r.node).is_some()).count();
        let block = focus_pane(
            pane_title("Agents", shown, total, app.filter.active()),
            app.focus == Focus::List,
        );
        let inner = block.inner(a.list);
        f.render_widget(block, a.list);
        f.render_widget(Paragraph::new(list_lines(app, inner)), inner);

        draw_side(app, f, a.summary);

        if let Some(item) = &app.item {
            let block = pane(item.title());
            let inner = block.inner(a.item);
            f.render_widget(block, a.item);
            f.render_widget(Paragraph::new(item.visible(inner.height as usize, &app.filter)), inner);
        }
    }

    if app.cmdline.is_open() {
        let (line, col) = command_bar(&app.cmdline);
        f.render_widget(Paragraph::new(line).style(pal.bar), a.status);
        if let Some(c) = app.cmdline.completion() {
            f.render_widget(Popup::new(c, Position::new(a.status.x + col, a.status.y), true), area);
        }
    } else {
        f.render_widget(Paragraph::new(status_line(app)).style(pal.bar), a.status);
        if app.detail.is_none()
            && let Some(p) = filter_popup(a.status, app.notice.as_ref(), &app.filter)
        {
            f.render_widget(p, area);
        }
    }
    if let Some(selected) = app.menu {
        f.render_widget(Menu::new("Agent", MENU, selected), area);
    }
    if let Some((picker, _)) = &app.sort_picker {
        f.render_widget(picker, area);
    }
    if let Some((picker, _)) = &app.provider_picker {
        f.render_widget(picker, area);
    }
    if let Some(d) = &app.delete {
        let title = format!("Delete {}? {} files", fit(&clean(&d.title), TITLE_MAX), d.files);
        f.render_widget(Menu::new(&title, CONFIRM, d.selected), area);
    }
    if let Some(scroll) = app.help {
        let sections = if app.detail.is_some() { DETAIL } else { LIST };
        f.render_widget(Help::new("annals", sections).scroll(scroll), area);
    }
}

/// The title of the summary pane
///
/// `Overview` with no selection and `Summary` for a row with no agent. For a subagent `#N · type · label`, for another agent `type · label`, for a main agent `main · title`, cut with
/// `…` to fit `width` columns
fn summary_title(app: &App, width: usize) -> String {
    let Some(row) = app.sel.and_then(|i| app.rows.get(i)) else {
        return pane_title("Overview", 0, 0, false);
    };
    let Some(a) = app.agent_at(row.node) else {
        return pane_title("Summary", 0, 0, false);
    };
    let name = match row.node {
        Node::Session(si) => app.sessions[si].title.as_str(),
        _ => a.label.as_str(),
    };
    let text = [short_id(a).as_str(), a.kind.as_str(), name]
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| clean(p))
        .collect::<Vec<_>>()
        .join(" · ");
    pane_title(&fit(&text, width.saturating_sub(4)), 0, 0, false)
}

/// How many agents are working now
fn working(app: &App) -> usize {
    app.sessions
        .iter()
        .flat_map(|s| s.all_agents())
        .filter(|a| a.state == State::Working)
        .count()
}

/// The title bar: the tool name and the session count
fn title_line(app: &App) -> Line<'static> {
    let n = app.sessions.len();
    let noun = if n == 1 { "session" } else { "sessions" };
    title_bar("annals", [Span::raw(format!("{n} {noun}"))])
}

/// The inverted box at the right of the title bar while agents work
///
/// None when no agent works.
fn active_box(app: &App) -> Option<Line<'static>> {
    let working = working(app);
    (working > 0).then(|| {
        let style = palette().warn.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        Line::from(Span::styled(format!(" {} {working} ACTIVE ", icons::spinner()), style))
    })
}

/// The status bar: notice, filter, state and hints
fn status_line(app: &App) -> Line<'static> {
    if let Some(d) = &app.detail {
        return detail::status_line(app, d);
    }
    let mut prompts = Vec::new();
    if app.filter.typing() || !app.filter.editor().is_empty() {
        prompts.push(Prompt {
            sigil: '/',
            editor: app.filter.editor(),
            typing: app.filter.typing(),
            error: app.filter.error(),
        });
    }
    let mut state = vec![vec![Span::raw(format!("sort {}", app.sort.label()))]];
    let pane = app.focus == Focus::Conversation && (app.pane_search.typing() || !app.pane_search.editor().is_empty());
    if pane {
        prompts.push(Prompt {
            sigil: '\\',
            editor: app.pane_search.editor(),
            typing: app.pane_search.typing(),
            error: app.pane_search.error(),
        });
        let hits = app.pane_hits();
        let at = hits.iter().position(|&h| h == app.cursor).map_or(0, |p| p + 1);
        state.push(vec![Span::raw(format!("{at}/{}", hits.len()))]);
    }
    let hints = if app.size.0 < NARROW_WIDTH {
        Vec::new()
    } else {
        vec![KEYS]
    };
    let typing = app.filter.typing() || (pane && app.pane_search.typing());
    let help = if typing { "F1 help" } else { "? help" };
    status_bar_fit(app.size.0, app.notice.as_ref(), &prompts, state, &hints, help)
}

/// Removes ANSI CSI sequences such as color codes whole, and any other escape character
pub(super) fn strip_csi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Replaces control characters, which would act on the terminal, with spaces
///
/// ANSI CSI sequences such as color codes are removed whole
pub(super) fn clean(s: &str) -> String {
    strip_csi(s)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// `text` in `base`, with the matches of the filter in `matched`
///
/// `field` also highlights the matches of that `name:value` term.
fn marked(app: &App, text: &str, base: Style, field: Option<&str>) -> Vec<Span<'static>> {
    let mut ranges = app.filter.highlights(text);
    if let Some(name) = field {
        ranges.extend(app.filter.field_highlights(name, text));
    }
    highlight::spans(text, base, ranges)
        .into_iter()
        .map(|s| Span::styled(s.content.into_owned(), s.style))
        .collect()
}

/// The icon of a state in its role: the spinner frame of the moment while working
fn icon(state: State) -> Span<'static> {
    let pal = palette();
    match state {
        State::Working => Span::styled(icons::spinner(), pal.warn),
        State::Waiting => Span::styled(icons::QUEUED, pal.accent),
        State::Stalled => Span::styled(icons::QUEUED, pal.dim),
        State::Done => Span::styled(icons::OK, pal.ok),
        State::Error => Span::styled(icons::ERROR, pal.error),
    }
}

/// Formats a duration as `12s`, `3m05s` or `1h02m`
pub(super) fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// How long the current or last run took: up to now while working, else up to its last row
pub(super) fn run_time(a: &Agent, now: SystemTime) -> Option<Duration> {
    let end = if a.state == State::Working { now } else { a.last? };
    end.duration_since(a.run_start.or(a.start)?).ok()
}

/// How long the agent took over all its runs: from its first row to its last row
pub(super) fn total_time(a: &Agent) -> Option<Duration> {
    a.last?.duration_since(a.start?).ok()
}

/// The dim `×N` mark of an agent that ran more than once, else nothing
fn runs_mark(a: &Agent) -> Vec<Span<'static>> {
    if a.runs > 1 {
        vec![Span::styled(format!(" ×{}", a.runs), palette().dim)]
    } else {
        Vec::new()
    }
}

/// Time since the last row of the agent, as `3s ago`, or empty when it is not known
fn ago(a: &Agent, now: SystemTime) -> String {
    a.last
        .and_then(|l| now.duration_since(l).ok())
        .map_or(String::new(), |d| format!("{} ago", duration(d)))
}

/// The visible rows of the list, from the scroll offset
fn list_lines(app: &App, inner: Rect) -> Vec<Line<'static>> {
    let pal = palette();
    app.rows
        .iter()
        .enumerate()
        .skip(app.offset)
        .take(inner.height as usize)
        .map(|(i, row)| {
            let selected = app.sel == Some(i);
            let mut spans = vec![if selected {
                Span::styled(MARKER, pal.marker)
            } else {
                Span::raw(" ")
            }];
            let nested = app.agent_at(row.node).map_or(0, |a| a.depth);
            spans.push(Span::raw("  ".repeat(row.node.depth() + nested)));
            spans.extend(row_spans(app, row.node));
            let line = Line::from(spans);
            if selected { line.style(pal.selected) } else { line }
        })
        .collect()
}

/// The short id `#N` of a subagent, empty for the main agent
pub(super) fn short_id(a: &Agent) -> String {
    if a.short == 0 {
        String::new()
    } else {
        format!("#{}", a.short)
    }
}

/// The tint of a session from `App::tints` (`theme::tint`): the style of its title and its `#N` tags. None for a
/// session without one
pub(super) fn session_tint(app: &App, s: &Session) -> Option<Style> {
    app.tints.get(&s.id).map(|&n| theme::tint(n))
}

/// The title of a session, else its id
pub(super) fn session_title(s: &Session) -> &str {
    if s.title.is_empty() { &s.id } else { &s.title }
}

/// Nerd Font glyph of a main agent (U+EAD3)
pub(super) const MAIN_GLYPH: &str = "\u{ead3}";
/// Nerd Font glyph of a plain subagent (U+EBBA)
pub(super) const SUB_GLYPH: &str = "\u{ebba}";
/// Nerd Font glyph of a workflow agent (U+F52E)
pub(super) const WKFL_GLYPH: &str = "\u{f52e}";

/// The kind tag: a Nerd Font glyph for a main agent, a workflow agent or a plain subagent
///
/// The glyph is one column wide, bold, in the `dim` role, and a space follows it
fn kind_tag(label: &str) -> Vec<Span<'static>> {
    vec![Span::styled(label.to_string(), palette().dim.bold()), Span::raw(" ")]
}

/// Nerd Font glyph of Claude Code (U+EC82)
pub(super) const CLAUDE_GLYPH: &str = "\u{ec82}";
/// Nerd Font glyph of Codex (U+EC81)
pub(super) const CODEX_GLYPH: &str = "\u{ec81}";
/// Nerd Font glyph of Pi (U+E22C)
pub(super) const PI_GLYPH: &str = "\u{e22c}";
/// Nerd Font glyph of OpenCode (U+F10D6)
pub(super) const OPENCODE_GLYPH: &str = "\u{f10d6}";
/// Nerd Font glyph of Cursor (U+F246)
pub(super) const CURSOR_GLYPH: &str = "\u{f246}";
/// Nerd Font glyph of Antigravity (U+F016B)
pub(super) const ANTIGRAVITY_GLYPH: &str = "\u{f016b}";

/// The provider tag of a session row, then a space, in the `dim` role
///
/// Every provider shows a Nerd Font glyph, then a space, two columns in all
///
/// `bs-tui-common` has no provider roles. The `provider:` filter highlights the tag
fn provider_tag(app: &App, provider: &str) -> Vec<Span<'static>> {
    let tag = match provider {
        "claude" => format!("{CLAUDE_GLYPH} "),
        "codex" => format!("{CODEX_GLYPH} "),
        "pi" => format!("{PI_GLYPH} "),
        "opencode" => format!("{OPENCODE_GLYPH} "),
        "cursor" => format!("{CURSOR_GLYPH} "),
        "antigravity" => format!("{ANTIGRAVITY_GLYPH} "),
        _ => "--".into(),
    };
    let mut spans = marked(app, &tag, palette().dim.bold(), Some("provider"));
    spans.push(Span::raw(" "));
    spans
}

/// The content of one row, after the marker and the indent
///
/// Run and agent rows, and a session row with a main agent, start with the kind tag (a session row adds its provider tag), and a subagent row has its `#N` next. An expander row is one dim line
fn row_spans(app: &App, node: Node) -> Vec<Span<'static>> {
    let pal = palette();
    match node {
        Node::Session(si) => {
            let s = &app.sessions[si];
            let title = session_title(s);
            let mut spans = Vec::new();
            if let Some(m) = &s.main {
                spans.extend(kind_tag(MAIN_GLYPH));
                spans.extend(provider_tag(app, &s.provider));
                let state = if s.working() { State::Working } else { m.state };
                spans.extend([icon(state), Span::raw(" ")]);
                spans.extend(cache_tag(app, m));
            }
            let style = session_tint(app, s).unwrap_or(pal.accent).bold();
            spans.extend(marked(app, &fit(&clean(title), TITLE_MAX), style, None));
            spans.push(Span::styled(format!("  {}", clean(&s.label)), pal.dim));
            if let Some(m) = &s.main {
                spans.extend(agent_stats(app, m));
            }
            spans
        }
        Node::Run(si, ri) => {
            let r = &app.sessions[si].runs[ri];
            let mut spans = kind_tag(WKFL_GLYPH);
            spans.extend([icon(r.state()), Span::raw(" ")]);
            spans.extend(marked(app, &clean(&r.name), pal.accent, Some("run")));
            spans.push(Span::styled(format!("  run {}", clean(&r.id)), pal.dim));
            if app.folded(r) {
                let phases = r.phases.len();
                let agents: usize = r.phases.iter().map(|p| p.agents.len()).sum();
                spans.push(Span::styled(
                    format!("  {phases} phases · {agents} agents  ┄ expand"),
                    pal.dim,
                ));
            } else if app.foldable(r) {
                spans.push(Span::styled("  ┄ fold", pal.dim));
            }
            spans
        }
        Node::More(si) => {
            let s = &app.sessions[si];
            let hidden: Vec<State> = (0..s.agents.len())
                .filter(|&ai| app.cut(s, ai))
                .map(|ai| s.agents[ai].state)
                .collect();
            let text = if hidden.is_empty() {
                "┄┄┄┄  show less  ┄┄┄┄".to_string()
            } else {
                let mut counts: Vec<(usize, State)> = [
                    State::Working,
                    State::Waiting,
                    State::Stalled,
                    State::Done,
                    State::Error,
                ]
                .into_iter()
                .map(|st| (hidden.iter().filter(|h| **h == st).count(), st))
                .filter(|(n, _)| *n > 0)
                .collect();
                counts.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
                let states: Vec<String> = counts.iter().map(|(n, st)| format!("{n} {}", st.label())).collect();
                format!("┄┄┄┄  {} more  ·  {}  ┄┄┄┄", hidden.len(), states.join(" · "))
            };
            vec![Span::styled(text, pal.dim)]
        }
        Node::Phase(si, ri, pi) => {
            let p = &app.sessions[si].runs[ri].phases[pi];
            let title = if p.title.is_empty() { NO_PHASE } else { p.title.as_str() };
            let mut spans = marked(app, &clean(title), pal.dim.bold(), Some("phase"));
            spans.push(Span::styled(format!("  {} agents", p.agents.len()), pal.dim));
            spans
        }
        Node::Plain(..) | Node::Member(..) => app.agent_at(node).map_or_else(Vec::new, |a| {
            let mut spans = kind_tag(if matches!(node, Node::Member(..)) {
                WKFL_GLYPH
            } else {
                SUB_GLYPH
            });
            let tint = session_tint(app, &app.sessions[node.session()]).unwrap_or(pal.dim);
            spans.push(Span::styled(format!("{:<4} ", short_id(a)), tint));
            spans.extend(agent_spans(app, a));
            spans
        }),
    }
}

/// The agent row
///
/// Longest session title on a list row, in characters; the summary pane has the whole title
const TITLE_MAX: usize = 36;

/// Longest agent label on a list row, in characters
const LABEL_MAX: usize = 30;

/// Icon, cache tag, label, the run mark and the stats
fn agent_spans(app: &App, a: &Agent) -> Vec<Span<'static>> {
    let mut spans = vec![icon(a.state), Span::raw(" ")];
    spans.extend(cache_tag(app, a));
    spans.extend(marked(app, &fit(&clean(&a.label), LABEL_MAX), Style::new(), None));
    spans.extend(runs_mark(a));
    spans.extend(agent_stats(app, a));
    spans
}

/// The short model name of a row
///
/// The family (`opus`, `sonnet`, `haiku` or `fable`), else the id cut to 12 characters. Empty with no model
pub(super) fn short_model(id: &str) -> String {
    ["opus", "sonnet", "haiku", "fable"]
        .iter()
        .find(|f| id.contains(**f))
        .map_or_else(|| id.chars().take(12).collect(), |f| (*f).to_string())
}

/// The short effort of a row
///
/// `medium` is `med`, any other value is cut to 6 characters
fn short_effort(effort: &str) -> String {
    if effort == "medium" {
        return "med".to_string();
    }
    effort.chars().take(6).collect()
}

/// The stats of an agent row
///
/// Model and its effort when known, duration, tool and edited file counts, the last speed while working and the action of the state, after the label
fn agent_stats(app: &App, a: &Agent) -> Vec<Span<'static>> {
    let pal = palette();
    let mut spans = Vec::new();
    if !a.model.is_empty() {
        spans.push(Span::styled(format!("  {}", clean(&short_model(&a.model))), pal.info));
        if !a.effort.is_empty() {
            spans.push(Span::styled(format!("/{}", clean(&short_effort(&a.effort))), pal.dim));
        }
    }
    let time = run_time(a, app.now).map_or(String::new(), duration);
    spans.push(Span::styled(
        format!("  {time}  {}t {}f", a.tool_count(), a.edit_count()),
        pal.dim,
    ));
    if a.state == State::Working
        && let Some(v) = a.speed.last()
    {
        spans.push(Span::styled(format!("  {v:.0}t/s"), pal.dim));
    }
    spans.extend(action_spans(app, a));
    spans
}

/// The role of a cache state: `ok` warm, `warn` expiring, `dim` cold
fn cache_style(c: Cache) -> Style {
    let pal = palette();
    match c {
        Cache::Warm => pal.ok,
        Cache::Expiring => pal.warn,
        Cache::Cold => pal.error,
    }
}

/// The mean of speed samples, 0 for none
fn mean(speed: &[f32]) -> f32 {
    speed.iter().sum::<f32>() / speed.len().max(1) as f32
}

/// Output tokens per second of all `agents` in each of the last `RATE_MINUTES` minutes before `now`, oldest first
fn rate_buckets(agents: &[&Agent], now: SystemTime) -> Vec<f32> {
    let mut tokens = [0u64; RATE_MINUTES];
    for (at, n) in agents.iter().flat_map(|a| a.speed_at.iter()) {
        if let Ok(age) = now.duration_since(*at)
            && let Some(slot) = tokens.len().checked_sub(1 + (age.as_secs() / 60) as usize)
        {
            tokens[slot] += n;
        }
    }
    tokens.iter().map(|n| *n as f32 / 60.0).collect()
}

/// The rate values of the overview sparkline: the newest minutes of `rate_buckets` that fit `room` columns after a two-column gap
///
/// Empty when none fit or no tokens came in the period
fn rate_values(agents: &[&Agent], now: SystemTime, room: usize) -> Vec<f32> {
    let buckets = rate_buckets(agents, now);
    let room = room.saturating_sub(2).min(buckets.len());
    if room == 0 || buckets.iter().all(|v| *v == 0.0) {
        return Vec::new();
    }
    buckets[buckets.len() - room..].to_vec()
}

/// Draws a ratatui `Sparkline` of `values` at the end of the `speed` line of `lines`
///
/// A bar at or above the mean is `info`, a lower bar is a pale gray on a light background and `dim` on a dark one, so the mean shows as the break in color.
/// Each bar is one more than its value in eighths of the largest minus one, so a zero value keeps a one-eighth bar
fn spark_on_speed_line(f: &mut Frame, inner: Rect, lines: &[Line<'static>], values: &[f32]) {
    let Some(y) = lines
        .iter()
        .position(|l| l.spans.first().is_some_and(|s| s.content.starts_with("speed")))
    else {
        return;
    };
    let used = lines[y].width() + 2;
    let room = (inner.width as usize).saturating_sub(used).min(values.len());
    if room == 0 || y >= inner.height as usize {
        return;
    }
    let pal = palette();
    let below = if super::syntax::light() {
        Style::new().fg(Color::Rgb(208, 212, 222))
    } else {
        pal.dim
    };
    let avg = mean(values);
    let top = values.iter().fold(0.0_f32, |m, v| m.max(*v));
    let data: Vec<SparklineBar> = values[values.len() - room..]
        .iter()
        .map(|v| {
            let pct = if top > 0.0 { (v / top * 7.0).round() as u64 } else { 0 };
            SparklineBar::from(pct + 1).style(if *v >= avg { pal.info } else { below })
        })
        .collect();
    let area = Rect::new(inner.x + used as u16, inner.y + y as u16, room as u16, 1);
    f.render_widget(Sparkline::default().data(data).max(8), area);
}

/// The sparkline of the speed of the selected agent
///
/// A session, run or phase row with no main agent shows the output rate of its agents, like the overview
fn speed_spark(app: &App, f: &mut Frame, inner: Rect, lines: &[Line<'static>]) {
    let Some(row) = app.sel.and_then(|i| app.rows.get(i)) else {
        return;
    };
    if let Some(a) = app.agent_at(row.node) {
        spark_on_speed_line(f, inner, lines, &a.speed);
    } else if let Some(group) = group_agents(app, row.node) {
        spark_on_speed_line(f, inner, lines, &rate_buckets(&group, app.now));
    }
}

/// The sparkline of the output rate of all agents, on the overview
fn overview_spark(app: &App, f: &mut Frame, inner: Rect, lines: &[Line<'static>]) {
    let agents: Vec<&Agent> = app.sessions.iter().flat_map(|s| s.all_agents()).collect();
    let values = rate_buckets(&agents, app.now);
    spark_on_speed_line(f, inner, lines, &values);
}

/// The value of the `speed` line: the mean and the last sample, before the sparkline
///
/// Empty with no samples
fn speed_summary(a: &Agent) -> Vec<Span<'static>> {
    let Some(last) = a.speed.last() else {
        return Vec::new();
    };
    let pal = palette();
    vec![
        Span::raw(format!("avg {:.0}", mean(&a.speed))),
        Span::styled(" t/s", pal.dim),
        Span::raw(format!(" · last {last:.0}")),
    ]
}

/// The cache tag column of an agent row
///
/// The time left until the cache expires as `m:ss`, right-aligned to 5 characters, in the role of its state
/// A red `⏲` and one space, with no padding, once it expired. Nothing for a done or failed agent and when no call is known
fn cache_tag(app: &App, a: &Agent) -> Vec<Span<'static>> {
    let Some((c, age)) = a.cache(app.now) else {
        return Vec::new();
    };
    let left = a.ttl().saturating_sub(age).as_secs();
    let text = match c {
        Cache::Cold => "⏲ ".to_string(),
        _ => format!("{:>5} ", format!("{}:{:02}", left / 60, left % 60)),
    };
    vec![Span::styled(text, cache_style(c))]
}

/// The action column of an agent row
///
/// The last action in `warn` while working, `waiting` while waiting, `stalled · ` and the last action while stalled
/// Nothing when done or failed
fn action_spans(app: &App, a: &Agent) -> Vec<Span<'static>> {
    let pal = palette();
    let mut spans = vec![Span::styled("  ", pal.dim)];
    let style = match a.state {
        State::Working => pal.warn,
        State::Waiting => return vec![Span::styled("  waiting", pal.dim)],
        State::Stalled => {
            spans.push(Span::styled("stalled · ", pal.dim));
            pal.dim
        }
        State::Done | State::Error => return Vec::new(),
    };
    spans.extend(marked(app, &clean(&a.last_action), style, None));
    spans
}

/// A span as `90m`, `24h` or `7d`
///
/// Days from two days up when whole, else hours or minutes when whole, else seconds
fn scope_text(d: Duration) -> String {
    let s = d.as_secs();
    match (s % 86_400, s % 3600, s % 60) {
        (0, _, _) if s >= 172_800 => format!("{}d", s / 86_400),
        (_, 0, _) => format!("{}h", s / 3600),
        (_, _, 0) => format!("{}m", s / 60),
        _ => format!("{s}s"),
    }
}

/// The width of the label column of overview and summary lines
const STAT_W: usize = 9;

/// One overview line: the dim name padded to `STAT_W` characters, then `spans`
fn stat(name: &str, mut spans: Vec<Span<'static>>) -> Line<'static> {
    spans.insert(0, Span::styled(format!("{name:<STAT_W$}"), palette().dim));
    Line::from(spans)
}

/// The width of a share bar
const SHARE_W: usize = 20;

/// `counts` as one bar of `SHARE_W` cells split by share, then the dim total and a legend of a swatch in the color of the segment, the name and the percent (or the amount with `amounts`) in the normal color
///
/// The 4 largest entries get blue, green, orange and purple, the rest are summed as `other` in gray. On a light background the colors are pale; on a dark one they are saturated. Cells are split by cumulative rounding, so they add up to `SHARE_W`
fn share_bar(counts: BTreeMap<String, usize>, amounts: bool) -> Vec<Span<'static>> {
    let total: usize = counts.values().sum();
    if total == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<_> = counts.into_iter().collect();
    ranked.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let light = super::syntax::light();
    let pick = |lt: (u8, u8, u8), dk: (u8, u8, u8)| {
        let rgb = if light { lt } else { dk };
        Style::new().fg(Color::Rgb(rgb.0, rgb.1, rgb.2))
    };
    let styles = [
        pick((120, 170, 235), (64, 156, 255)),
        pick((130, 200, 140), (60, 214, 110)),
        pick((245, 180, 100), (255, 159, 28)),
        pick((190, 150, 230), (176, 124, 255)),
    ];
    let mut parts: Vec<(String, usize, Style)> = Vec::new();
    for (i, (name, n)) in ranked.into_iter().enumerate() {
        match styles.get(i) {
            Some(style) => parts.push((clean(&name), n, *style)),
            None => match parts.get_mut(styles.len()) {
                Some(other) => other.1 += n,
                None => parts.push(("other".to_string(), n, pick((205, 208, 218), (110, 118, 135)))),
            },
        }
    }
    let mut bar = Vec::new();
    let mut legend = Vec::new();
    let (mut sum, mut done) = (0, 0);
    for (name, n, style) in parts {
        sum += n;
        let upto = (sum * SHARE_W + total / 2) / total;
        bar.push(Span::styled("█".repeat(upto - done), style));
        done = upto;
        legend.push(Span::raw("  "));
        legend.push(Span::styled("■ ", style));
        let value = if amounts {
            compact(n as u64)
        } else {
            format!("{}%", (n * 100 + total / 2) / total)
        };
        legend.push(Span::raw(format!("{name} {value}")));
    }
    bar.push(Span::styled(format!(" {:>6}", compact(total as u64)), palette().dim));
    bar.extend(legend);
    bar
}

/// The overview of every loaded agent, in a pane `width` columns wide
///
/// The stats of all agents (`group_stats`) with the kinds, the working agents, a projects bar and the last finished agents.
/// With no agents, one dim line names the scope.
fn overview_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let pal = palette();
    let agents: Vec<&Agent> = app.sessions.iter().flat_map(|s| s.all_agents()).collect();
    if agents.is_empty() {
        let scope = app
            .scope
            .map_or(String::new(), |d| format!(" in the last {}", scope_text(d)));
        return vec![Line::styled(format!("no agents{scope}"), pal.dim)];
    }
    let (top, mut bars) = group_stats(app, &agents, width);
    let sessions: Vec<&Session> = app.sessions.iter().collect();
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (label, line) in top {
        lines.push(line);
        if label == "done" {
            lines.push(stat("kinds", vec![Span::raw(kinds_text(&sessions))]));
        }
    }

    let mut working: Vec<&Agent> = agents.iter().copied().filter(|a| a.state == State::Working).collect();
    working.sort_by_key(|a| std::cmp::Reverse(a.last));
    if !working.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled("working", pal.dim));
    }
    for a in working.iter().take(WORKING_SHOWN) {
        let mut spans = vec![
            Span::raw("  "),
            icon(a.state),
            Span::raw(format!(" {}", clean(&a.label))),
        ];
        spans.extend(runs_mark(a));
        if !a.model.is_empty() {
            spans.push(Span::styled(format!("  {}", clean(&short_model(&a.model))), pal.info));
        }
        spans.push(Span::styled(
            format!("  {}  {}", clean(&a.last_action), ago(a, app.now)),
            pal.dim,
        ));
        lines.push(Line::from(spans));
    }

    let mut projects = BTreeMap::new();
    for s in &app.sessions {
        *projects.entry(s.label.clone()).or_insert(0) += s.all_agents().count();
    }
    let at = bars.iter().position(|(l, _)| *l == "tokens").unwrap_or(bars.len());
    bars.insert(at, ("projects", stat("projects", share_bar(projects, false))));
    lines.push(Line::default());
    lines.extend(bars.into_iter().map(|(_, l)| l));

    let mut recent: Vec<&Agent> = agents
        .iter()
        .copied()
        .filter(|a| matches!(a.state, State::Done | State::Error))
        .collect();
    recent.sort_by_key(|a| std::cmp::Reverse(a.last));
    if !recent.is_empty() {
        lines.push(Line::default());
    }
    for (i, a) in recent.iter().take(RECENT_SHOWN).enumerate() {
        let time = run_time(a, app.now).map_or(String::new(), duration);
        let mut spans = vec![icon(a.state), Span::raw(format!(" {}", clean(&a.label)))];
        spans.extend(runs_mark(a));
        spans.push(Span::styled(format!("  {time}  {}", ago(a, app.now)), pal.dim));
        lines.push(stat(if i == 0 { "recent" } else { "" }, spans));
    }
    lines
}

/// One turn of the overview conversation: time, order, session, agent, turn, and is the agent a subagent
type Entry<'a> = (Option<SystemTime>, usize, &'a Session, &'a Agent, &'a Turn, bool);

/// The turns of every session, newest first, for the overview conversation
pub(super) fn overview_entries(app: &App) -> Vec<Entry<'_>> {
    let mut all: Vec<Entry> = Vec::new();
    for s in &app.sessions {
        for (n, agent) in s.all_agents().enumerate() {
            let mut last = None;
            for turn in agent.recent.iter().filter(|t| !t.hidden()) {
                let at = match turn {
                    Turn::Prompt { at, .. } | Turn::Reply { at, .. } | Turn::Tool { at, .. } => at.or(last),
                };
                last = at;
                all.push((at, all.len(), s, agent, turn, n > 0));
            }
        }
    }
    all.sort_by_key(|(at, seq, ..)| std::cmp::Reverse((*at, *seq)));
    all
}

/// The live conversation of every session, newest first, as `room` lines
///
/// The column after the time holds the session title in its `session_tint`, then `#N` for a subagent.
/// Returns nothing when no item exists.
fn overview_conversation(app: &App, width: usize, room: usize) -> Vec<Line<'static>> {
    let items: Vec<Item> = overview_entries(app)
        .into_iter()
        .take(room)
        .map(|(_, _, s, a, turn, sub)| {
            let mut who = fit(&clean(session_title(s)), SESSION_MAX);
            if sub {
                who = format!("{who} {}", short_id(a));
            }
            let style = session_tint(app, s).unwrap_or(palette().dim);
            make_item(app, s, a, turn, Span::styled(who, style))
        })
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    item_lines(app, items, width, None)
}

/// The summary of the selected row in `inner`
///
/// An agent row shows its header. A session, run or phase row shows its header and the stats of its agents, like the overview.
/// `total` is the height of the summary area inside its borders.
fn summary_lines(app: &App, inner: Rect, total: usize) -> Vec<Line<'static>> {
    let pal = palette();
    let Some(row) = app.sel.and_then(|i| app.rows.get(i)) else {
        return vec![Line::styled("nothing to show", pal.dim)];
    };
    let width = inner.width as usize;
    if let Some(a) = app.agent_at(row.node) {
        return agent_head(app, a, row.node, width, total);
    }
    let Some(group) = group_agents(app, row.node) else {
        return Vec::new();
    };
    let text = |t: &str| marked(app, &clean(t), Style::new(), None);
    let mut fields = Vec::new();
    let mut add = |label: &'static str, value: Vec<Span<'static>>| {
        if !value.iter().all(|v| v.content.is_empty()) {
            fields.push(kv(label, value));
        }
    };
    match row.node {
        Node::Session(si) | Node::More(si) => session_fields(app, &app.sessions[si], &mut add),
        Node::Run(si, ri) => {
            let r = &app.sessions[si].runs[ri];
            add("run", text(&r.name));
            add("id", text(&r.id));
            add("phases", text(&r.phases.len().to_string()));
        }
        Node::Phase(si, ri, pi) => {
            let p = &app.sessions[si].runs[ri].phases[pi];
            add(
                "phase",
                text(if p.title.is_empty() { NO_PHASE } else { p.title.as_str() }),
            );
        }
        _ => {}
    }
    add("time", text(&group_time(&group, app.now)));
    let mut lines = head_lines(&fields, width);
    let (top, bars) = group_stats(app, &group, width);
    let fit = |(_, l): Keyed| Line::from(clip(l.spans, width));
    lines.extend(top.into_iter().map(fit));
    lines.push(Line::default());
    lines.extend(bars.into_iter().map(fit));
    lines
}

/// The agents a session, run or phase row covers, or `None` for any other row
pub(super) fn group_agents(app: &App, node: Node) -> Option<Vec<&Agent>> {
    Some(match node {
        Node::Session(si) | Node::More(si) => app.sessions[si].all_agents().collect(),
        Node::Run(si, ri) => app.sessions[si].runs[ri]
            .phases
            .iter()
            .flat_map(|p| p.agents.iter())
            .collect(),
        Node::Phase(si, ri, pi) => app.sessions[si].runs[ri].phases[pi].agents.iter().collect(),
        _ => return None,
    })
}

/// Adds the `session`, `project`, `folder`, `title` and `kinds` fields of a session
fn session_fields(app: &App, s: &Session, add: &mut impl FnMut(&'static str, Vec<Span<'static>>)) {
    let text = |t: &str| marked(app, &clean(t), Style::new(), None);
    add("session", text(&s.id));
    add("project", text(&s.label));
    add("folder", text(&shorten_arg("", &s.cwd, "", app.home.as_deref())));
    add("title", text(&s.title));
    add("kinds", vec![Span::raw(kinds_text(&[s]))]);
}

/// The kinds of the agents of `sessions` as `⌂ 1  ↳ 2  ⚙ 2 (1 runs)`
fn kinds_text(sessions: &[&Session]) -> String {
    let main = sessions.iter().filter(|s| s.main.is_some()).count();
    let sub: usize = sessions.iter().map(|s| s.agents.len()).sum();
    let runs: usize = sessions.iter().map(|s| s.runs.len()).sum();
    let all: usize = sessions.iter().map(|s| s.all_agents().count()).sum();
    format!(
        "{MAIN_GLYPH} {main}  {SUB_GLYPH} {sub}  {WKFL_GLYPH} {} ({runs} runs)",
        all - main - sub
    )
}

/// The time line of a set of agents: from the first start to the last row, as `12m04s · 10:05 → 10:17 (3m ago)`
///
/// While one of them works the span runs to now. Empty when no start is known
fn group_time(agents: &[&Agent], now: SystemTime) -> String {
    let Some(start) = agents.iter().filter_map(|a| a.start).min() else {
        return String::new();
    };
    let last = agents.iter().filter_map(|a| a.last).max();
    let working = agents.iter().any(|a| a.state == State::Working);
    let end = if working { Some(now) } else { last };
    let span = end.and_then(|e| e.duration_since(start).ok());
    time_text(span, None, Some(start), last, now)
}

/// A time line as `4m00s (total 6m) · 10:05 → 10:09 (3m ago)`
///
/// `total` shows only when it differs from `run`, and the end only when it differs from the start
fn time_text(
    run: Option<Duration>,
    total: Option<Duration>,
    start: Option<SystemTime>,
    last: Option<SystemTime>,
    now: SystemTime,
) -> String {
    let tz = Local;
    let run = run.map_or(String::new(), duration);
    let total = total.map_or(String::new(), duration);
    let mut time = run.clone();
    if !total.is_empty() && total != run {
        time += &format!(" (total {total})");
    }
    let Some(start) = start else {
        return time;
    };
    let from = stamp(start, now, &tz);
    time += &format!("{}{from}", if time.is_empty() { "" } else { " · " });
    if let Some(last) = last {
        let to = stamp(last, now, &tz);
        if to != from {
            let ago = now
                .duration_since(last)
                .map_or(String::new(), |d| format!(" ({} ago)", duration(d)));
            time += &format!(" → {to}{ago}");
        }
    }
    time
}

/// A summary line with its label
type Keyed = (&'static str, Line<'static>);

/// The stats of a set of agents, as keyed lines in the overview look
///
/// The first list has `now`, `done`, `cache` and `speed` (when a speed or rate is known). The second has the `models`,
/// `tools` and `tokens` bars, each only when it has a value
fn group_stats(app: &App, agents: &[&Agent], width: usize) -> (Vec<Keyed>, Vec<Keyed>) {
    let pal = palette();
    let count = |state| agents.iter().filter(|a| a.state == state).count();
    let mut top = vec![
        (
            "now",
            stat(
                "now",
                vec![
                    icon(State::Working),
                    Span::raw(format!(
                        " {} working  {} waiting  {} stalled",
                        count(State::Working),
                        count(State::Waiting),
                        count(State::Stalled)
                    )),
                ],
            ),
        ),
        (
            "done",
            stat(
                "done",
                vec![Span::raw(format!(
                    "{} done  {} error",
                    count(State::Done),
                    count(State::Error)
                ))],
            ),
        ),
    ];

    let mut caches = [Cache::Warm, Cache::Expiring, Cache::Cold].map(|c| (c, 0));
    for (c, _) in agents.iter().filter_map(|a| a.cache(app.now)) {
        caches.iter_mut().filter(|(k, _)| *k == c).for_each(|(_, n)| *n += 1);
    }
    let mut spans = Vec::new();
    for (c, n) in caches {
        spans.push(Span::styled(
            format!("{}{n} {}", if spans.is_empty() { "" } else { "  " }, c.label()),
            cache_style(c),
        ));
    }
    top.push(("cache", stat("cache", spans)));

    let speeds: Vec<f32> = agents
        .iter()
        .filter(|a| a.state == State::Working)
        .flat_map(|a| a.speed.iter().copied())
        .collect();
    let spans = if speeds.is_empty() {
        vec![Span::styled(format!("last {RATE_MINUTES}m"), pal.dim)]
    } else {
        vec![
            Span::raw(format!("avg {:.0}", mean(&speeds))),
            Span::styled(" t/s", pal.dim),
            Span::raw(format!(" · {} requests", speeds.len())),
        ]
    };
    let used = STAT_W + spans.iter().map(Span::width).sum::<usize>();
    let spark = rate_values(agents, app.now, width.saturating_sub(used));
    if !speeds.is_empty() || !spark.is_empty() {
        top.push(("speed", stat("speed", spans)));
    }

    let mut models = BTreeMap::new();
    let mut tokens = Tokens::default();
    for a in agents {
        if !a.model.is_empty() {
            *models.entry(short_model(&a.model)).or_insert(0) += 1;
        }
        tokens.input += a.tokens.input;
        tokens.output += a.tokens.output;
        tokens.cache_read += a.tokens.cache_read;
        tokens.cache_write += a.tokens.cache_write;
    }
    let mut bars = Vec::new();
    for (label, spans) in [
        ("models", share_bar(models, false)),
        ("tools", share_bar(tool_counts(agents), false)),
        ("tokens", token_bar(&tokens)),
    ] {
        if !spans.is_empty() {
            bars.push((label, stat(label, spans)));
        }
    }
    (top, bars)
}

/// The tool calls of `agents` by tool name, without the hidden tools
fn tool_counts(agents: &[&Agent]) -> BTreeMap<String, usize> {
    let mut tools = BTreeMap::new();
    for (name, n) in agents.iter().flat_map(|a| a.tools.iter()) {
        if !crate::live::model::hidden_tool(name) {
            *tools.entry(name.clone()).or_insert(0) += *n as usize;
        }
    }
    tools
}

/// The token bar: cache read, cache write, output and input, with counts in the legend
fn token_bar(t: &Tokens) -> Vec<Span<'static>> {
    let split = BTreeMap::from([
        ("read".to_string(), t.cache_read as usize),
        ("write".to_string(), t.cache_write as usize),
        ("out".to_string(), t.output as usize),
        ("in".to_string(), t.input as usize),
    ]);
    share_bar(split.into_iter().filter(|(_, n)| *n > 0).collect(), true)
}

/// One `label value` field of a summary header, the label dim and padded like an overview line
fn kv(label: &'static str, mut value: Vec<Span<'static>>) -> (&'static str, Vec<Span<'static>>) {
    value.insert(0, Span::styled(format!("{label:<STAT_W$}"), palette().dim));
    (label, value)
}

/// The rows of a summary header: the labels of each row, in order
///
/// A row with no value left is dropped. `speed` is alone because the sparkline fills the rest of its row
const HEAD_ROWS: &[&[&str]] = &[
    &["run", "id"],
    &["session"],
    &["project"],
    &["folder"],
    &["title"],
    &["phase", "runs"],
    &["phases"],
    &["model", "state"],
    &["kinds"],
    &["time"],
    &["cache"],
    &["speed"],
    &["tools"],
    &["tokens"],
];

/// The column where the second field of a summary row starts
const HEAD_COL: usize = 44;

/// The fields as lines in `HEAD_ROWS` order, a pair on one line with the second field at `HEAD_COL`
fn head_lines(fields: &[(&'static str, Vec<Span<'static>>)], width: usize) -> Vec<Line<'static>> {
    HEAD_ROWS
        .iter()
        .filter_map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (_, value) in row.iter().filter_map(|l| fields.iter().find(|(k, _)| k == l)) {
                if !spans.is_empty() {
                    let used: usize = spans.iter().map(|s| s.content.width()).sum();
                    spans.push(Span::raw(" ".repeat(HEAD_COL.saturating_sub(used).max(2))));
                }
                spans.extend(value.iter().cloned());
            }
            (!spans.is_empty()).then(|| Line::from(clip(spans, width)))
        })
        .collect()
}

/// The key and value lines of an agent summary
///
/// A session row (`main`) starts with the session fields and shows the stats of the whole session for `kinds`,
/// `tools` and `tokens`. The type is in the pane title, not here. A field with no value is left out
fn agent_fields(app: &App, a: &Agent, s: &Session, main: bool) -> Vec<(&'static str, Vec<Span<'static>>)> {
    let text = |t: &str| marked(app, &clean(t), Style::new(), None);
    let mut out = Vec::new();
    let mut add = |label: &'static str, value: Vec<Span<'static>>| {
        if !value.iter().all(|v| v.content.is_empty()) {
            out.push(kv(label, value));
        }
    };
    if main {
        session_fields(app, s, &mut add);
    } else {
        add("id", text(&a.id));
    }
    let model = match (a.model.is_empty(), a.effort.is_empty()) {
        (false, false) => format!("{}/{}", a.model, a.effort),
        _ => a.model.clone(),
    };
    add("model", text(&model));
    add("phase", text(&a.phase));
    let mut state = vec![icon(a.state), Span::raw(format!(" {}", a.state.label()))];
    if a.state == State::Working && !a.last_action.is_empty() {
        state.push(Span::raw(clean(&format!(" · {}", a.last_action))));
    }
    add("state", state);
    if a.runs > 1 {
        add("runs", text(&a.runs.to_string()));
    }
    add(
        "time",
        text(&time_text(
            run_time(a, app.now),
            total_time(a),
            a.start,
            a.last,
            app.now,
        )),
    );
    add("cache", cache_summary(app, a));
    add("speed", speed_summary(a));
    let agents: Vec<&Agent> = if main { s.all_agents().collect() } else { vec![a] };
    add("tools", share_bar(tool_counts(&agents), false));
    let mut tokens = Tokens::default();
    for x in &agents {
        tokens.input += x.tokens.input;
        tokens.output += x.tokens.output;
        tokens.cache_read += x.tokens.cache_read;
        tokens.cache_write += x.tokens.cache_write;
    }
    add("tokens", token_bar(&tokens));
    out
}

/// The value of the `cache` line: the cache state with its time in the color of the state, then the TTL
///
/// Empty for a done or failed agent and when no call is known
fn cache_summary(app: &App, a: &Agent) -> Vec<Span<'static>> {
    let Some((c, age)) = a.cache(app.now) else {
        return Vec::new();
    };
    let ttl = a.ttl();
    let left = match c {
        Cache::Cold => format!("cold for {}", duration(age - ttl)),
        _ => format!("{} · {} left", c.label(), duration(ttl - age)),
    };
    vec![
        Span::styled(left, cache_style(c)),
        Span::styled(format!(" · {} ttl", scope_text(ttl)), palette().dim),
    ]
}

/// The header of an agent summary
///
/// When `height`, the summary area inside its borders, leaves fewer than `CONVERSATION_MIN` lines for the conversation, the lowest priority fields go first
fn agent_head(app: &App, a: &Agent, node: Node, width: usize, height: usize) -> Vec<Line<'static>> {
    let mut fields = agent_fields(app, a, &app.sessions[node.session()], matches!(node, Node::Session(_)));
    let limit = height.saturating_sub(CONVERSATION_MIN + 2);
    let mut lines = head_lines(&fields, width);
    for drop in ["session", "id", "folder", "kinds", "cache", "tokens"] {
        if lines.len() > limit {
            fields.retain(|(label, _)| *label != drop);
            lines = head_lines(&fields, width);
        }
    }
    lines.truncate(limit);
    lines
}

/// The items of the recent conversation of an agent the summary shows, newest first
pub(super) fn shown(a: &Agent) -> impl Iterator<Item = &Turn> {
    a.recent.iter().rev().filter(|t| !t.hidden())
}

/// How many items the merged conversation of a main session keeps
const MERGED_MAX: usize = 50;

/// One item of the shown conversation with the agent it comes from
///
/// `sub` is set for an item of a subagent in the merged conversation of a main session row
pub(super) struct ConvItem<'a> {
    pub agent: &'a Agent,
    pub turn: &'a Turn,
    pub sub: bool,
}

impl ConvItem<'_> {
    /// The agent id and a copy of the item, for tracking it across snapshots
    pub fn key(&self) -> (String, Turn) {
        (self.agent.id.clone(), self.turn.clone())
    }
}

/// The conversation the summary shows for the selected row, newest first
///
/// An agent row shows its own items. A main session row merges the items of the main agent and of every other agent
/// of the session by item time and keeps the newest `MERGED_MAX`. An item with no time takes the time of the item
/// before it in its agent, and sorts last when none before it has a time
pub(super) fn conversation(app: &App) -> Vec<ConvItem<'_>> {
    let Some(row) = app.sel.and_then(|i| app.rows.get(i)) else {
        return Vec::new();
    };
    let Some(main) = app.agent_at(row.node) else {
        return Vec::new();
    };
    let Node::Session(si) = row.node else {
        return shown(main)
            .map(|turn| ConvItem {
                agent: main,
                turn,
                sub: false,
            })
            .collect();
    };
    let mut all: Vec<(Option<SystemTime>, ConvItem)> = Vec::new();
    for (n, agent) in app.sessions[si].all_agents().enumerate() {
        let mut last = None;
        for turn in agent.recent.iter().filter(|t| !t.hidden()) {
            let at = match turn {
                Turn::Prompt { at, .. } | Turn::Reply { at, .. } | Turn::Tool { at, .. } => at.or(last),
            };
            last = at;
            all.push((
                at,
                ConvItem {
                    agent,
                    turn,
                    sub: n > 0,
                },
            ));
        }
    }
    let mut keyed: Vec<_> = all.into_iter().enumerate().collect();
    keyed.sort_by_key(|(seq, (at, _))| std::cmp::Reverse((*at, *seq)));
    keyed.into_iter().take(MERGED_MAX).map(|(_, (_, item))| item).collect()
}

/// Clock time of `at` in `tz`: `HH:MM` within 24 hours of `now`, else `MM-DD HH:MM`
pub(super) fn stamp<Tz: TimeZone>(at: SystemTime, now: SystemTime, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let time = DateTime::<Utc>::from(at).with_timezone(tz);
    let recent = now.duration_since(at).is_ok_and(|d| d < Duration::from_secs(24 * 3600)) || at > now;
    time.format(if recent { "%H:%M" } else { "%m-%d %H:%M" }).to_string()
}

/// The display width of `s` in terminal columns
pub(super) fn cols(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// `s` cut to at most `width` columns, never inside a wide character
fn take_cols(s: &str, width: usize) -> String {
    let mut used = 0;
    s.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

/// `s` padded with spaces to `width` columns
pub(super) fn pad(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(cols(s))))
}

/// `s` cut to `width` columns, ending in `…` when it was longer
pub(super) fn fit(s: &str, width: usize) -> String {
    if cols(s) <= width {
        return s.to_string();
    }
    let mut out = take_cols(s, width.saturating_sub(1));
    if width > 0 {
        out.push('…');
    }
    out
}

/// `spans` cut to `width` columns, the last kept span ending in `…` when anything was cut
pub(super) fn clip(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|s| cols(&s.content)).sum();
    if total <= width {
        return spans;
    }
    let mut left = width.saturating_sub(1);
    let mut out = Vec::new();
    for s in spans {
        let n = cols(&s.content);
        if n >= left {
            out.push(Span::styled(take_cols(&s.content, left), s.style));
            break;
        }
        left -= n;
        out.push(s);
    }
    if width > 0 {
        out.push(Span::raw("…"));
    }
    out
}

/// A tool argument as one short line
///
/// Whitespace collapses. A Bash command loses a leading `cd <dir> && `. A leading `cwd/` goes and a leading home folder becomes `~`
pub(super) fn shorten_arg(name: &str, arg: &str, cwd: &str, home: Option<&Path>) -> String {
    let mut text = clean(arg).split_whitespace().collect::<Vec<_>>().join(" ");
    if name == "Bash"
        && let Some(rest) = text.strip_prefix("cd ")
        && let Some(i) = [rest.find(" && "), rest.find("; ")].into_iter().flatten().min()
    {
        let skip = if rest[i..].starts_with(" && ") { 4 } else { 2 };
        text = rest[i + skip..].to_string();
    }
    let cwd = cwd.trim_end_matches('/');
    if !cwd.is_empty()
        && let Some(rest) = text.strip_prefix(cwd).and_then(|r| r.strip_prefix('/'))
    {
        return rest.to_string();
    }
    if let Some(home) = home.and_then(Path::to_str).map(|h| h.trim_end_matches('/'))
        && !home.is_empty()
        && let Some(rest) = text.strip_prefix(home).filter(|r| r.is_empty() || r.starts_with('/'))
    {
        return format!("~{rest}");
    }
    text
}

/// The result column of a tool call: `Exit code N` becomes `exit N`, file tools show none
fn result_text(name: &str, result: &str) -> String {
    if matches!(name, "Edit" | "Write" | "Read" | "NotebookEdit" | "Glob" | "Grep") {
        return String::new();
    }
    let text = clean(result).split_whitespace().collect::<Vec<_>>().join(" ");
    match text.strip_prefix("Exit code ") {
        Some(code) => format!("exit {code}"),
        None => text,
    }
}

/// One conversation item cut into its columns: time, agent id, icon, name, argument, result
struct Item {
    time: String,
    who: Span<'static>,
    icon: Option<Span<'static>>,
    name: Span<'static>,
    arg: String,
    result: Span<'static>,
}

/// The conversation of the selected row as one line per item, newest first
///
/// Skips `app.scroll` items and fills `room` lines at most. The session folder and the home folder shorten the arguments.
/// An item of a subagent has its `#N` in a dim column after the time, which the main items leave blank. A call of the
/// main agent that started a subagent shows `→#N` as its name
/// While the conversation has the focus or the item pane is open, a marker column shows and the item cursor line has
/// the `selected` background
fn conversation_lines(app: &App, node: Node, width: usize, room: usize) -> Vec<Line<'static>> {
    let session = &app.sessions[node.session()];
    let cursor = (app.focus == Focus::Conversation || app.item.is_some()).then_some(app.cursor);
    let items: Vec<Item> = conversation(app)
        .into_iter()
        .skip(app.scroll)
        .take(room)
        .map(|ConvItem { agent: a, turn, sub }| {
            let who = Span::styled(if sub { short_id(a) } else { String::new() }, palette().dim);
            make_item(app, session, a, turn, who)
        })
        .collect();
    item_lines(app, items, width, cursor.map(|c| c.checked_sub(app.scroll)))
}

/// One conversation item as its columns, with `who` in the column after the time
fn make_item(app: &App, session: &Session, a: &Agent, turn: &Turn, who: Span<'static>) -> Item {
    let pal = palette();
    let tz = Local;
    let when = |at: &Option<SystemTime>| at.map(|t| stamp(t, app.now, &tz)).unwrap_or_default();
    match turn {
        Turn::Prompt { text, at, .. } => Item {
            time: when(at),
            who,
            icon: None,
            name: Span::styled("prompt", pal.accent),
            arg: shorten_arg("", text, "", None),
            result: Span::raw(""),
        },
        Turn::Reply { text, at, .. } => Item {
            time: when(at),
            who,
            icon: None,
            name: Span::styled("reply", pal.dim),
            arg: shorten_arg("", text, "", None),
            result: Span::raw(""),
        },
        Turn::Tool {
            id,
            name,
            arg,
            done,
            error,
            result,
            at,
        } => {
            let state = match (done, error) {
                (false, _) if a.state == State::Working => State::Working,
                (false, _) => State::Stalled,
                (true, false) => State::Done,
                (true, true) => State::Error,
            };
            let style = if *error { pal.error } else { pal.dim };
            let spawned = matches!(name.as_str(), "Agent" | "Task")
                .then(|| session.all_agents().find(|x| !id.is_empty() && x.tool_use == *id))
                .flatten();
            Item {
                time: when(at),
                who,
                icon: Some(icon(state)),
                name: match spawned {
                    Some(x) => Span::raw(format!("→{}", short_id(x))),
                    None => Span::raw(clean(name)),
                },
                arg: shorten_arg(name, arg, &session.cwd, app.home.as_deref()),
                result: Span::styled(result_text(name, result), style),
            }
        }
    }
}

/// `items` as one line each, in columns
///
/// `cursor` is `None` for no marker column, `Some(None)` for a marker column with no cursor line in view, and
/// `Some(Some(n))` for the cursor on item `n`
fn item_lines(app: &App, items: Vec<Item>, width: usize, cursor: Option<Option<usize>>) -> Vec<Line<'static>> {
    let pal = palette();
    let width = width.saturating_sub(usize::from(cursor.is_some()));
    let count = |f: fn(&Item) -> usize| items.iter().map(f).max().unwrap_or(0);
    let time_w = count(|i| cols(&i.time));
    let who_w = count(|i| cols(&i.who.content));
    let who_room = if who_w > 0 { who_w + 1 } else { 0 };
    let name_w = count(|i| cols(&i.name.content)).clamp(NAME_MIN, NAME_MAX);
    let result_w = count(|i| cols(&i.result.content)).min(RESULT_MAX);
    let arg_room = width
        .saturating_sub(time_w + 2 + who_room + 2 + name_w + 2)
        .saturating_sub(if result_w > 0 { result_w + 2 } else { 0 });
    let arg_w = count(|i| cols(&i.arg)).min(arg_room);
    items
        .into_iter()
        .enumerate()
        .map(|(n, i)| {
            let mut spans = vec![Span::styled(format!("{:<time_w$}  ", i.time), pal.dim)];
            if who_room > 0 {
                spans.push(Span::styled(format!("{:<who_room$}", i.who.content), i.who.style));
            }
            spans.extend([i.icon.unwrap_or_else(|| Span::raw(" ")), Span::raw(" ")]);
            let name = fit(&i.name.content, name_w);
            let gap = name_w.saturating_sub(cols(&name));
            spans.extend(marked(app, &name, i.name.style, None));
            spans.push(Span::raw(" ".repeat(gap + 2)));
            if i.result.content.is_empty() {
                spans.extend(marked(app, &fit(&i.arg, arg_room), Style::new(), None));
            } else {
                spans.extend(marked(app, &pad(&fit(&i.arg, arg_w), arg_w), Style::new(), None));
                spans.push(Span::raw("  "));
                spans.extend(marked(app, &fit(&i.result.content, result_w), i.result.style, None));
            }
            let mut line = Line::from(clip(spans, width));
            if let Some(c) = cursor {
                let at = c == Some(n);
                line.spans.insert(
                    0,
                    if at {
                        Span::styled(MARKER, pal.marker)
                    } else {
                        Span::raw(" ")
                    },
                );
                if at {
                    line = line.style(pal.selected);
                }
            }
            line
        })
        .collect()
}

/// The conversation pane inside its borders, for the selected agent
fn conversation_box(app: &App) -> Option<Rect> {
    let area = areas(app.size, app.item.is_some()).summary;
    let row = app.sel.and_then(|i| app.rows.get(i))?;
    app.agent_at(row.node)?;
    let (_, conv) = side_split(app, area);
    let (conv, _) = files_split(app, conv);
    conv.map(|c| pane("").inner(c))
}

/// How many conversation lines the summary shows at once
pub(super) fn conversation_room(app: &App) -> usize {
    conversation_box(app).map_or(0, |inner| inner.height as usize)
}

/// How far the conversation of the selected agent scrolls from the newest item
pub(super) fn summary_scroll_max(app: &App) -> usize {
    conversation(app).len().saturating_sub(conversation_room(app))
}

/// The index into `conversation` of the conversation line at screen cell (`col`, `row`), if any
pub(super) fn conversation_at(app: &App, col: u16, row: u16) -> Option<usize> {
    let inner = conversation_box(app)?;
    let line = row.checked_sub(inner.y)? as usize;
    let index = app.scroll + line;
    (col >= inner.x && col < inner.right() && line < conversation_room(app) && index < conversation(app).len())
        .then_some(index)
}
