//! Formatting of one conversation item for the item pane: tool calls per tool, and markdown text

use std::collections::VecDeque;
use std::path::Path;
use std::sync::LazyLock;

use bs_tui_common::theme::palette;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use super::draw::{clean, clip, cols, fit, pad, shorten_arg, strip_csi};
use super::item::{Output, Source};
use super::syntax::{highlight, highlight_token};

/// How many lines the formatted item keeps
const LINES_MAX: usize = 2000;

/// How many lines of a written file show
const WRITE_LINES: usize = 200;

/// The most columns a key of the input table takes
const KEY_MAX: usize = 16;

static GREP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S+?:\d+(?::\d+)?:)(.*)$").unwrap());
static NUMBERED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+)(?:→|\t)(.*)$").unwrap());

/// Where the item is formatted: the width, the session folder and the home folder
pub(super) struct Ctx<'a> {
    pub width: usize,
    pub cwd: &'a str,
    pub home: Option<&'a Path>,
}

/// How the output of a tool is shown
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Shell,
    Paths,
    Read,
    Markdown,
}

/// Formats an item as lines of `ctx.width` columns, at most `LINES_MAX`
pub(super) fn format(src: &Source, ctx: &Ctx) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    match src {
        Source::Text { text, .. } => markdown(&mut out, ctx, text),
        Source::Tool {
            name, input, output, ..
        } => match name.as_str() {
            "Bash" => bash(&mut out, ctx, input, output),
            "Edit" | "MultiEdit" => edit(&mut out, ctx, name, input, output),
            "Write" => write(&mut out, ctx, input, output),
            "Read" => read(&mut out, ctx, input, output),
            "Grep" | "Glob" => generic(&mut out, ctx, input, output, &["pattern", "path"], Mode::Paths),
            _ => generic(&mut out, ctx, input, output, &[], Mode::Markdown),
        },
    }
    if out.len() > LINES_MAX {
        let more = out.len() - LINES_MAX;
        out.truncate(LINES_MAX);
        out.push(Line::styled(format!("… {more} more lines"), palette().dim));
    }
    out
}

/// Replaces tabs with spaces and removes control characters
fn txt(s: &str) -> String {
    clean(&s.replace('\t', "    "))
}

/// Appends a section rule such as `── command ──`, after a blank line unless it starts the item
fn rule(out: &mut Vec<Line<'static>>, name: &str) {
    if !out.is_empty() {
        out.push(Line::default());
    }
    out.push(Line::styled(format!("── {name} ──"), palette().dim));
}

/// The columns the spans take
fn width_of(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|s| cols(&s.content)).sum()
}

/// Splits `spans` into rows, the first of `first` columns and the others of `next`
///
/// A row breaks at the last space that fits, else inside a word. A `\n` ends a row
fn wrap(spans: &[Span<'static>], first: usize, next: usize) -> Vec<Vec<Span<'static>>> {
    let mut queue: VecDeque<(char, Style)> = spans
        .iter()
        .flat_map(|s| s.content.chars().map(move |c| (c, s.style)))
        .collect();
    let mut rows: Vec<Vec<(char, Style)>> = Vec::new();
    let mut row: Vec<(char, Style)> = Vec::new();
    let (mut used, mut limit, mut space) = (0, first.max(1), None);
    while let Some((c, style)) = queue.pop_front() {
        let w = c.width().unwrap_or(0);
        if c == '\n' || (used + w > limit && used > 0 && c == ' ') {
            rows.push(std::mem::take(&mut row));
            (used, limit, space) = (0, next.max(1), None);
        } else if used + w > limit && used > 0 {
            let mut rest = Vec::new();
            if let Some(i) = space {
                rest = row.split_off(i);
                rest.remove(0);
            }
            rows.push(std::mem::take(&mut row));
            (used, limit, space) = (0, next.max(1), None);
            queue.push_front((c, style));
            for x in rest.into_iter().rev() {
                queue.push_front(x);
            }
        } else {
            if c == ' ' && row.iter().any(|(x, _)| *x != ' ') {
                space = Some(row.len());
            }
            row.push((c, style));
            used += w;
        }
    }
    rows.push(row);
    rows.into_iter().map(group).collect()
}

/// Joins neighbor characters of one style into spans
fn group(row: Vec<(char, Style)>) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut text = String::new();
    let mut style = Style::new();
    for (c, st) in row {
        if !text.is_empty() && st != style {
            out.push(Span::styled(std::mem::take(&mut text), style));
        }
        style = st;
        text.push(c);
    }
    if !text.is_empty() {
        out.push(Span::styled(text, style));
    }
    out
}

/// Wraps `spans` to `width` columns with a prefix on the first row and another on the others
fn flow(spans: &[Span<'static>], first: &[Span<'static>], next: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    let (fw, nw) = (
        width.saturating_sub(width_of(first)),
        width.saturating_sub(width_of(next)),
    );
    wrap(spans, fw, nw)
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut spans = if i == 0 { first.to_vec() } else { next.to_vec() };
            spans.extend(row);
            Line::from(spans)
        })
        .collect()
}

/// A prefix of one span
fn mark(s: &str, style: Style) -> Vec<Span<'static>> {
    vec![Span::styled(s.to_string(), style)]
}

/// Appends the lines of `text` in `style`, each wrapped
///
/// `first` starts the first line and `next` the rest, with `each` it starts every line
fn block(
    out: &mut Vec<Line<'static>>,
    ctx: &Ctx,
    text: &str,
    style: Style,
    first: &[Span<'static>],
    next: &[Span<'static>],
    each: bool,
) {
    for (n, l) in text.lines().enumerate() {
        let head = if n == 0 || each { first } else { next };
        out.extend(flow(&[Span::styled(txt(l), style)], head, next, ctx.width));
    }
}

/// Appends rows of a dim number column and text
///
/// The rows with a number are code of the file `path`, colored as one block
fn numbered(out: &mut Vec<Line<'static>>, ctx: &Ctx, rows: &[(String, String)], path: &str) {
    let dim = palette().dim;
    let w = rows.iter().map(|(n, _)| cols(n)).max().unwrap_or(0);
    let blank = mark(&" ".repeat(w + 2), dim);
    let text: Vec<String> = rows.iter().map(|(_, t)| txt(t)).collect();
    let code: Vec<&str> = rows
        .iter()
        .zip(&text)
        .filter(|((n, _), _)| !n.is_empty())
        .take(LINES_MAX)
        .map(|(_, t)| t.as_str())
        .collect();
    let mut colored = highlight(path, &code).into_iter();
    for ((n, _), t) in rows.iter().zip(&text) {
        let head = mark(&format!("{}{n}  ", " ".repeat(w.saturating_sub(cols(n)))), dim);
        let spans = if n.is_empty() { None } else { colored.next() };
        out.extend(flow(
            &spans.unwrap_or_else(|| vec![Span::raw(t.clone())]),
            &head,
            &blank,
            ctx.width,
        ));
    }
}

/// The text of an input value: a string as it is, the rest as compact JSON
fn input_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The `file_path` of a tool input, shortened
fn path_of(ctx: &Ctx, input: &Value) -> String {
    shorten_arg("", input["file_path"].as_str().unwrap_or(""), ctx.cwd, ctx.home)
}

/// Appends the input as a table of dim keys and values, the keys of `first` first
fn table(out: &mut Vec<Line<'static>>, ctx: &Ctx, input: &Value, first: &[&str]) {
    let Some(map) = input.as_object() else { return };
    let mut keys: Vec<&String> = first
        .iter()
        .filter_map(|k| map.get_key_value(*k).map(|(k, _)| k))
        .collect();
    keys.extend(map.keys().filter(|k| !first.contains(&k.as_str())));
    if keys.is_empty() {
        return;
    }
    rule(out, "input");
    let dim = palette().dim;
    let kw = keys.iter().map(|k| cols(k)).max().unwrap_or(0).min(KEY_MAX);
    let blank = mark(&" ".repeat(kw + 2), dim);
    for k in keys {
        let text = input_text(&map[k.as_str()]);
        let label = mark(&format!("{}  ", pad(&fit(&txt(k), kw), kw)), dim);
        if text.is_empty() {
            out.push(Line::from(label.clone()));
        }
        for (n, l) in text.lines().enumerate() {
            let head = if n == 0 { &label } else { &blank };
            out.extend(flow(&[Span::raw(txt(l))], head, &blank, ctx.width));
        }
    }
}

/// Appends the output section: the text in `error` for a failed call, else shaped by `mode`
///
/// `file` is the path whose syntax colors a `Read` result
fn output(out: &mut Vec<Line<'static>>, ctx: &Ctx, o: &Option<Output>, mode: Mode, file: &str) {
    let pal = palette();
    rule(out, "output");
    let Some(o) = o else {
        out.push(Line::styled("(no result yet)", pal.dim));
        return;
    };
    let text = o.text.trim_end();
    if text.is_empty() {
        out.push(Line::styled("(empty)", pal.dim));
    } else if o.error {
        block(out, ctx, text, pal.error, &[], &[], false);
    } else if let Some(v) = parse_json(text) {
        json(out, ctx, &v);
    } else {
        match mode {
            Mode::Read => read_rows(out, ctx, text, file),
            Mode::Markdown => markdown(out, ctx, text),
            Mode::Shell | Mode::Paths => lines_out(out, ctx, text, mode == Mode::Paths),
        }
    }
}

/// Appends the output of a failed call only
fn failure(out: &mut Vec<Line<'static>>, ctx: &Ctx, o: &Option<Output>) {
    if let Some(o) = o.as_ref().filter(|o| o.error) {
        rule(out, "error");
        block(out, ctx, o.text.trim_end(), palette().error, &[], &[], false);
    }
}

/// The text as JSON when it is an object or an array
fn parse_json(text: &str) -> Option<Value> {
    let t = text.trim();
    if t.starts_with('{') || t.starts_with('[') {
        serde_json::from_str(t).ok()
    } else {
        None
    }
}

/// Appends pretty JSON: keys in `accent`, numbers, booleans and null in `info`
fn json(out: &mut Vec<Line<'static>>, ctx: &Ctx, v: &Value) {
    let mut rows = Vec::new();
    json_value(v, 0, None, false, &mut rows);
    for (depth, spans) in rows {
        let first = mark(&"  ".repeat(depth), Style::new());
        let next = mark(&"  ".repeat(depth + 1), Style::new());
        out.extend(flow(&spans, &first, &next, ctx.width));
    }
}

/// Collects the logical lines of `v` as depth and spans
fn json_value(v: &Value, depth: usize, key: Option<&str>, comma: bool, rows: &mut Vec<(usize, Vec<Span<'static>>)>) {
    let pal = palette();
    let mut head = Vec::new();
    if let Some(k) = key {
        head.push(Span::styled(Value::from(txt(k)).to_string(), pal.accent));
        head.push(Span::raw(": "));
    }
    let tail = if comma { "," } else { "" };
    let (open, close, items): (&str, &str, Vec<(Option<&str>, &Value)>) = match v {
        Value::Object(m) if !m.is_empty() => ("{", "}", m.iter().map(|(k, x)| (Some(k.as_str()), x)).collect()),
        Value::Array(a) if !a.is_empty() => ("[", "]", a.iter().map(|x| (None, x)).collect()),
        _ => {
            let (text, style) = match v {
                Value::String(s) => (Value::from(txt(s)).to_string(), Style::new()),
                Value::Object(_) => ("{}".to_string(), Style::new()),
                Value::Array(_) => ("[]".to_string(), Style::new()),
                other => (other.to_string(), pal.info),
            };
            head.push(Span::styled(text, style));
            head.push(Span::raw(tail));
            rows.push((depth, head));
            return;
        }
    };
    head.push(Span::raw(open));
    rows.push((depth, head));
    let last = items.len() - 1;
    for (i, (k, x)) in items.into_iter().enumerate() {
        json_value(x, depth + 1, k, i < last, rows);
    }
    rows.push((depth, vec![Span::raw(format!("{close}{tail}"))]));
}

/// Appends output lines: `path:line:` in `dim`, and for `paths` a path line with its folder in `dim`
fn lines_out(out: &mut Vec<Line<'static>>, ctx: &Ctx, text: &str, paths: bool) {
    let dim = palette().dim;
    for l in text.lines() {
        let l = txt(l);
        let spans = if let Some(c) = GREP_RE.captures(&l) {
            vec![Span::styled(c[1].to_string(), dim), Span::raw(c[2].to_string())]
        } else if paths && l.contains('/') && !l.contains(char::is_whitespace) {
            let short = shorten_arg("", &l, ctx.cwd, ctx.home);
            let cut = short.rfind('/').map_or(0, |i| i + 1);
            vec![
                Span::styled(short[..cut].to_string(), dim),
                Span::raw(short[cut..].to_string()),
            ]
        } else {
            vec![Span::raw(l)]
        };
        out.extend(flow(&spans, &[], &[], ctx.width));
    }
}

/// Appends the lines of a `Read` result: the number column dim, the code in the syntax colors of `file`
fn read_rows(out: &mut Vec<Line<'static>>, ctx: &Ctx, text: &str, file: &str) {
    let rows: Vec<(String, String)> = text
        .lines()
        .map(|l| match NUMBERED_RE.captures(l) {
            Some(c) => (c[1].to_string(), c[2].to_string()),
            None => (String::new(), l.to_string()),
        })
        .collect();
    numbered(out, ctx, &rows, file);
}

/// The first word of `body` in `accent`, the rest default
fn command_spans(body: &str) -> Vec<Span<'static>> {
    let body = txt(body);
    let t = body.trim_start();
    let end = t.find(char::is_whitespace).unwrap_or(t.len());
    vec![
        Span::raw(" ".repeat(body.len() - t.len())),
        Span::styled(t[..end].to_string(), palette().accent),
        Span::raw(t[end..].to_string()),
    ]
}

/// Splits a one-line command at `&&`, `||`, `|` and `;` outside quotes
///
/// Each part is its operator (`&& `, `|| `, `| `, or empty) and its text. A `;` stays with the part before it
fn split_chain(cmd: &str) -> Vec<(String, String)> {
    fn cut(parts: &mut Vec<(String, String)>, lead: &mut String, body: &mut String, next: &str) {
        if !body.trim().is_empty() {
            parts.push((std::mem::take(lead), body.trim().to_string()));
        }
        body.clear();
        *lead = next.to_string();
    }
    let chars: Vec<char> = cmd.chars().collect();
    let (mut parts, mut lead, mut body) = (Vec::new(), String::new(), String::new());
    let (mut quote, mut escaped) = (None, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if escaped {
            escaped = false;
            body.push(c);
        } else {
            match (c, quote) {
                ('\\', None | Some('"')) => {
                    escaped = true;
                    body.push(c);
                }
                ('\'' | '"', None) => {
                    quote = Some(c);
                    body.push(c);
                }
                (q, Some(open)) if q == open => {
                    quote = None;
                    body.push(c);
                }
                ('&' | '|', None) if chars.get(i + 1) == Some(&c) => {
                    cut(&mut parts, &mut lead, &mut body, &format!("{c}{c} "));
                    i += 1;
                }
                ('|', None) => cut(&mut parts, &mut lead, &mut body, "| "),
                (';', None) => {
                    body.push(';');
                    cut(&mut parts, &mut lead, &mut body, "");
                }
                _ => body.push(c),
            }
        }
        i += 1;
    }
    cut(&mut parts, &mut lead, &mut body, "");
    parts
}

/// Appends a Bash call: the description, the command with a `$ ` prompt, the output
fn bash(out: &mut Vec<Line<'static>>, ctx: &Ctx, input: &Value, o: &Option<Output>) {
    let dim = palette().dim;
    if let Some(d) = input["description"].as_str().filter(|d| !d.trim().is_empty()) {
        block(out, ctx, d, dim, &[], &[], false);
    }
    rule(out, "command");
    let cmd = input["command"].as_str().unwrap_or("").trim();
    let (prompt, indent) = (mark("$ ", dim), mark("  ", dim));
    if cmd.contains('\n') {
        for (n, l) in cmd.lines().enumerate() {
            let spans = if n == 0 {
                command_spans(l)
            } else {
                vec![Span::raw(txt(l))]
            };
            out.extend(flow(&spans, if n == 0 { &prompt } else { &indent }, &indent, ctx.width));
        }
    } else {
        let parts = split_chain(cmd);
        let split = cols(cmd) + 2 > ctx.width && parts.len() > 1;
        let spans = |(lead, body): &(String, String)| {
            let mut s = vec![Span::styled(lead.clone(), dim)];
            s.extend(command_spans(body));
            s
        };
        if split {
            let deeper = mark("    ", dim);
            for (n, part) in parts.iter().enumerate() {
                let (head, rest) = if n == 0 { (&prompt, &indent) } else { (&indent, &deeper) };
                out.extend(flow(&spans(part), head, rest, ctx.width));
            }
        } else {
            let mut all = Vec::new();
            for (n, part) in parts.iter().enumerate() {
                if n > 0 {
                    all.push(Span::raw(" "));
                }
                all.extend(spans(part));
            }
            out.extend(flow(&all, &prompt, &indent, ctx.width));
        }
    }
    output(out, ctx, o, Mode::Shell, "");
}

/// Appends the lines of `text` with the `marker` of a diff side, the marker and plain text in its role style
///
/// The code is colored by the syntax of `file`
fn diff_block(out: &mut Vec<Line<'static>>, ctx: &Ctx, file: &str, text: &str, (marker, role): (&str, Style)) {
    let (first, next) = (mark(marker, role), mark("  ", role));
    let lines: Vec<String> = text.lines().map(txt).collect();
    let code: Vec<&str> = lines.iter().take(LINES_MAX).map(String::as_str).collect();
    let mut colored = highlight(file, &code).into_iter();
    for l in &lines {
        let spans: Vec<Span<'static>> = colored
            .next()
            .unwrap_or_else(|| vec![Span::raw(l.clone())])
            .into_iter()
            .map(|s| {
                if s.style.fg.is_none() {
                    Span::styled(s.content, role)
                } else {
                    s
                }
            })
            .collect();
        out.extend(flow(&spans, &first, &next, ctx.width));
    }
}

/// Appends an Edit or MultiEdit call: the file and the removed and added lines
fn edit(out: &mut Vec<Line<'static>>, ctx: &Ctx, name: &str, input: &Value, o: &Option<Output>) {
    let pal = palette();
    rule(out, "file");
    out.extend(flow(&[Span::raw(path_of(ctx, input))], &[], &[], ctx.width));
    let edits: Vec<&Value> = if name == "MultiEdit" {
        input["edits"].as_array().map_or_else(Vec::new, |a| a.iter().collect())
    } else {
        vec![input]
    };
    for (n, e) in edits.iter().enumerate() {
        if edits.len() > 1 {
            rule(out, &format!("edit {}/{}", n + 1, edits.len()));
        } else {
            out.push(Line::default());
        }
        let old = e["old_string"].as_str().unwrap_or("");
        let new = e["new_string"].as_str().unwrap_or("");
        let file = input["file_path"].as_str().unwrap_or("");
        diff_block(out, ctx, file, old, ("- ", pal.error));
        diff_block(out, ctx, file, new, ("+ ", pal.ok));
        if e["replace_all"].as_bool() == Some(true) {
            out.push(Line::styled("replace all occurrences", pal.dim));
        }
    }
    failure(out, ctx, o);
}

/// Appends a Write call: the file and its first lines with numbers
fn write(out: &mut Vec<Line<'static>>, ctx: &Ctx, input: &Value, o: &Option<Output>) {
    rule(out, "file");
    out.extend(flow(&[Span::raw(path_of(ctx, input))], &[], &[], ctx.width));
    rule(out, "content");
    let content = input["content"].as_str().unwrap_or("");
    let total = content.lines().count();
    let rows: Vec<(String, String)> = content
        .lines()
        .take(WRITE_LINES)
        .enumerate()
        .map(|(i, l)| ((i + 1).to_string(), l.to_string()))
        .collect();
    numbered(out, ctx, &rows, input["file_path"].as_str().unwrap_or(""));
    if total > WRITE_LINES {
        out.push(Line::styled(
            format!("… {} more lines", total - WRITE_LINES),
            palette().dim,
        ));
    }
    failure(out, ctx, o);
}

/// Appends a Read call: the file with its offset and limit, the numbered output
fn read(out: &mut Vec<Line<'static>>, ctx: &Ctx, input: &Value, o: &Option<Output>) {
    rule(out, "file");
    let mut spans = vec![Span::raw(path_of(ctx, input))];
    for key in ["offset", "limit"] {
        if let Some(n) = input[key].as_u64() {
            spans.push(Span::styled(format!("  {key} {n}"), palette().dim));
        }
    }
    out.extend(flow(&spans, &[], &[], ctx.width));
    output(out, ctx, o, Mode::Read, input["file_path"].as_str().unwrap_or(""));
}

/// Appends any other tool call: the input table and the output
fn generic(out: &mut Vec<Line<'static>>, ctx: &Ctx, input: &Value, o: &Option<Output>, first: &[&str], mode: Mode) {
    table(out, ctx, input, first);
    output(out, ctx, o, mode, "");
}

/// An open frame of a markdown block: a quote bar or a list item
enum Frame {
    Quote,
    Item { marker: Option<String>, pad: usize },
}

/// A markdown table being collected
#[derive(Default)]
struct Grid {
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
}

/// The state of the markdown renderer
struct Md<'a> {
    ctx: &'a Ctx<'a>,
    lines: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    frames: Vec<Frame>,
    lists: Vec<Option<u64>>,
    links: Vec<String>,
    code: Option<String>,
    lang: String,
    grid: Option<Grid>,
    bold: u32,
    italic: u32,
    strike: u32,
    heading: bool,
}

impl Md<'_> {
    /// The style of the text at this point
    fn style(&self) -> Style {
        let pal = palette();
        let mut st = if self.heading { pal.accent.bold() } else { Style::new() };
        if self.frames.iter().any(|f| matches!(f, Frame::Quote)) {
            st = pal.dim;
        }
        for (n, m) in [
            (self.bold, Modifier::BOLD),
            (self.italic, Modifier::ITALIC),
            (self.strike, Modifier::CROSSED_OUT),
        ] {
            if n > 0 {
                st = st.add_modifier(m);
            }
        }
        st
    }

    /// The prefixes of the first and the next rows of a block in the open frames
    ///
    /// A list marker shows once, on the first block of its item
    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let dim = palette().dim;
        let (mut first, mut next) = (Vec::new(), Vec::new());
        for f in &mut self.frames {
            match f {
                Frame::Quote => {
                    first.push(Span::styled("│ ", dim));
                    next.push(Span::styled("│ ", dim));
                }
                Frame::Item { marker, pad } => {
                    first.push(Span::raw(marker.take().unwrap_or_else(|| " ".repeat(*pad))));
                    next.push(Span::raw(" ".repeat(*pad)));
                }
            }
        }
        (first, next)
    }

    /// Ends the text block: wraps the collected spans into lines
    fn flush(&mut self) {
        if self.spans.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.spans);
        let (first, next) = self.prefixes();
        self.lines.extend(flow(&spans, &first, &next, self.ctx.width));
    }

    /// A blank line after a top-level block
    fn gap(&mut self) {
        if self.frames.is_empty() && !self.lines.is_empty() {
            self.lines.push(Line::default());
        }
    }

    /// The columns left for text in the open frames
    fn room(&mut self) -> usize {
        let (first, _) = self.prefixes();
        self.ctx.width.saturating_sub(width_of(&first))
    }

    /// Appends the lines of the code block
    fn code_block(&mut self, code: &str) {
        let dim = palette().dim;
        let (first, next) = self.prefixes();
        let bar = mark("│ ", dim);
        let next_bar = [next.clone(), bar.clone()].concat();
        let text: Vec<String> = code.trim_end_matches('\n').lines().map(txt).collect();
        let shown: Vec<&str> = text.iter().take(LINES_MAX).map(String::as_str).collect();
        let mut colored = highlight_token(&self.lang, &shown).into_iter();
        for (n, l) in text.iter().enumerate() {
            let head = [if n == 0 { first.clone() } else { next.clone() }, bar.clone()].concat();
            let spans = colored.next().unwrap_or_else(|| vec![Span::raw(l.clone())]);
            self.lines.extend(flow(&spans, &head, &next_bar, self.ctx.width));
        }
        self.gap();
    }

    /// Appends the collected table as aligned columns, the header bold and a dim rule under it
    fn table(&mut self, grid: Grid) {
        let dim = palette().dim;
        let n = grid.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths: Vec<usize> = (0..n)
            .map(|j| {
                grid.rows
                    .iter()
                    .filter_map(|r| r.get(j))
                    .map(|c| width_of(c))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let room = self.room();
        while widths.iter().sum::<usize>() + 2 * n.saturating_sub(1) > room {
            let Some(w) = widths.iter_mut().filter(|w| **w > 3).max() else {
                break;
            };
            *w -= 1;
        }
        let (first, next) = self.prefixes();
        for (r, row) in grid.rows.iter().enumerate() {
            let mut spans = Vec::new();
            for (j, w) in widths.iter().enumerate() {
                let cell = clip(row.get(j).cloned().unwrap_or_default(), *w);
                let used = width_of(&cell);
                spans.extend(cell.into_iter().map(|s| {
                    if r == 0 {
                        Span::styled(s.content, s.style.bold())
                    } else {
                        s
                    }
                }));
                if j + 1 < n {
                    spans.push(Span::raw(" ".repeat(w - used + 2)));
                }
            }
            let head = if self.lines.is_empty() || r > 0 { &next } else { &first };
            self.lines.extend(flow(&spans, head, &next, self.ctx.width));
            if r == 0 {
                let rule = widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("  ");
                self.lines
                    .extend(flow(&[Span::styled(rule, dim)], &next, &next, self.ctx.width));
            }
        }
        self.gap();
    }

    /// Handles the start of a tag
    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Heading { .. } => {
                self.flush();
                self.heading = true;
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.frames.push(Frame::Quote);
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "• ".to_string(),
                };
                self.frames.push(Frame::Item {
                    pad: cols(&marker),
                    marker: Some(marker),
                });
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => self.links.push(dest_url.to_string()),
            Tag::Table(_) => {
                self.flush();
                self.grid = Some(Grid::default());
            }
            _ => {}
        }
    }

    /// Handles the end of a tag
    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.gap();
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = false;
                self.gap();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.frames.pop();
                self.gap();
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.code_block(&code);
                }
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.gap();
            }
            TagEnd::Item => {
                self.flush();
                self.frames.pop();
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some(url) = self.links.pop() {
                    self.spans
                        .push(Span::styled(format!(" ({})", txt(&url)), palette().dim));
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.spans);
                if let Some(g) = &mut self.grid {
                    g.row.push(cell);
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(g) = &mut self.grid {
                    let row = std::mem::take(&mut g.row);
                    g.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(g) = self.grid.take() {
                    self.table(g);
                }
            }
            _ => {}
        }
    }

    /// Handles one parser event
    fn event(&mut self, ev: Event) {
        let pal = palette();
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => match &mut self.code {
                Some(code) => code.push_str(&t),
                None => self.spans.push(Span::styled(txt(&t), self.style())),
            },
            Event::Code(t) => self.spans.push(Span::styled(txt(&t), pal.info)),
            Event::SoftBreak => self.spans.push(Span::styled(" ", self.style())),
            Event::HardBreak => self.spans.push(Span::raw("\n")),
            Event::TaskListMarker(done) => self
                .spans
                .push(Span::styled(if done { "[x] " } else { "[ ] " }, pal.dim)),
            Event::Rule => {
                self.flush();
                let w = self.room().clamp(3, 60);
                self.lines.push(Line::styled("─".repeat(w), pal.dim));
                self.gap();
            }
            _ => {}
        }
    }
}

/// Appends `text` as markdown: headings, lists, code, quotes, tables, links and emphasis
fn markdown(out: &mut Vec<Line<'static>>, ctx: &Ctx, text: &str) {
    let mut md = Md {
        ctx,
        lines: Vec::new(),
        spans: Vec::new(),
        frames: Vec::new(),
        lists: Vec::new(),
        links: Vec::new(),
        code: None,
        lang: String::new(),
        grid: None,
        bold: 0,
        italic: 0,
        strike: 0,
        heading: false,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(&strip_csi(text), opts) {
        md.event(ev);
    }
    md.flush();
    while md.lines.last().is_some_and(|l| l.spans.is_empty()) {
        md.lines.pop();
    }
    if md.lines.is_empty() {
        md.lines.push(Line::styled("(empty)", palette().dim));
    }
    out.append(&mut md.lines);
}
