//! Syntax colors for code in the item pane, from qf's themes

use std::path::Path;
use std::sync::OnceLock;

use bs_tui_common::theme;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, Theme, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

/// syntect's bundled grammars plus `assets/syntaxes`, compiled by `build.rs`
const SYNTAXES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/syntaxes.packdump"));

/// Embedded themes (MIT, see assets/themes/LICENSE-monokai-extended)
const DARK: &[u8] = include_bytes!("../../../assets/themes/Monokai Extended Bright.tmTheme");
const LIGHT: &[u8] = include_bytes!("../../../assets/themes/Monokai Extended Light.tmTheme");

/// Lines longer than this stay plain
const LINE_MAX: usize = 2000;

/// The grammars, loaded on first use
fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(|| syntect::dumps::from_binary(SYNTAXES))
}

/// True when the shared palette is the light one
pub(super) fn light() -> bool {
    theme::palette().accent == theme::LIGHT.accent
}

/// The theme for the current background, loaded on first use
fn theme_for(light: bool) -> &'static Theme {
    static THEMES: [OnceLock<Theme>; 2] = [OnceLock::new(), OnceLock::new()];
    THEMES[usize::from(light)].get_or_init(|| {
        let data = if light { LIGHT } else { DARK };
        ThemeSet::load_from_reader(&mut std::io::Cursor::new(data)).expect("embedded theme is valid")
    })
}

/// The grammar for a file path, by extension or file name, else by the first line
fn by_path(path: &str, first: Option<&str>) -> Option<&'static SyntaxReference> {
    let set = syntaxes();
    let p = Path::new(path);
    p.extension()
        .or_else(|| p.file_name())
        .and_then(|s| s.to_str())
        .and_then(|s| set.find_syntax_by_extension(s))
        .or_else(|| first.and_then(|l| set.find_syntax_by_first_line(l)))
}

/// Colors `lines` as the file `path` would be, one span list per line
///
/// The lines are one block, so a construct can span lines. An unknown file type or `NO_COLOR` gives unstyled spans
pub(super) fn highlight(path: &str, lines: &[&str]) -> Vec<Vec<Span<'static>>> {
    render(!theme::no_color(), by_path(path, lines.first().copied()), lines)
}

/// Colors `lines` by a markdown code fence tag such as `rust` or `ts`
///
/// An unknown tag or `NO_COLOR` gives unstyled spans
pub(super) fn highlight_token(token: &str, lines: &[&str]) -> Vec<Vec<Span<'static>>> {
    let syntax = (!token.is_empty())
        .then(|| syntaxes().find_syntax_by_token(token))
        .flatten();
    render(!theme::no_color(), syntax, lines)
}

/// Runs the grammar over `lines`: foreground color, bold and italic only
fn render(color: bool, syntax: Option<&SyntaxReference>, lines: &[&str]) -> Vec<Vec<Span<'static>>> {
    let plain = |l: &str| vec![Span::raw(l.to_string())];
    let Some(syntax) = syntax.filter(|_| color) else {
        return lines.iter().map(|l| plain(l)).collect();
    };
    let theme = theme_for(light());
    let highlighter = Highlighter::new(theme);
    let mut parse = ParseState::new(syntax);
    let mut state = HighlightState::new(&highlighter, ScopeStack::new());
    let mut broken = false;
    lines
        .iter()
        .map(|text| {
            if broken || text.len() > LINE_MAX {
                return plain(text);
            }
            let src = format!("{text}\n");
            match parse.parse_line(&src, syntaxes()) {
                Ok(ops) => HighlightIterator::new(&mut state, &ops, &src, &highlighter)
                    .filter_map(|(style, s)| {
                        let s = s.trim_end_matches('\n');
                        (!s.is_empty()).then(|| Span::styled(s.to_string(), to_style(style)))
                    })
                    .collect(),
                Err(_) => {
                    broken = true;
                    plain(text)
                }
            }
        })
        .collect()
}

/// A syntect style as a ratatui style: foreground, bold and italic
fn to_style(s: syntect::highlighting::Style) -> Style {
    let mut style = Style::new().fg(Color::Rgb(s.foreground.r, s.foreground.g, s.foreground.b));
    if s.font_style.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if s.font_style.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With color off a known grammar still gives unstyled spans
    #[test]
    fn no_color_gives_plain_spans() {
        let syntax = by_path("a.rs", None);
        assert!(syntax.is_some());
        let lines = render(false, syntax, &["fn a() {}"]);
        assert!(lines[0].iter().all(|s| s.style == Style::new()));
        assert!(
            render(true, syntax, &["fn a() {}"])[0]
                .iter()
                .any(|s| s.style.fg.is_some())
        );
    }

    /// The two themes give different colors for the same code
    #[test]
    fn themes_differ() {
        assert_ne!(
            theme_for(false).settings.foreground,
            theme_for(true).settings.foreground
        );
    }
}
