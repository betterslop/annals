use std::borrow::Cow;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use bs_tui_common::query::{Filter, Node, Pattern};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use crate::config::Config;
use crate::models::{Provider, SessionRecord};

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(input)
}

pub fn normalize_path(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

pub fn find_repo_root(cwd: &str) -> Option<String> {
    let mut current = PathBuf::from(cwd);
    loop {
        let git_path = current.join(".git");
        if git_path.exists() {
            // .git is a file in git worktrees (and submodules) — try to resolve to the real root
            if git_path.is_file()
                && let Ok(content) = fs::read_to_string(&git_path)
                && let Some(gitdir) = content.trim().strip_prefix("gitdir: ")
            {
                // Resolve relative gitdir against the directory containing the .git file
                let gitdir_path = {
                    let p = PathBuf::from(gitdir);
                    if p.is_absolute() { p } else { current.join(p) }
                };
                // Worktree gitdir is <repo>/.git/worktrees/<name>; go up 3 levels.
                // Validate the result actually contains a .git dir so submodule gitdirs
                // (which land on .git itself) fall through to the regular path.
                let resolved = gitdir_path
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .filter(|p| p.join(".git").exists());
                if let Some(resolved) = resolved {
                    return Some(resolved.to_string_lossy().to_string());
                }
            }
            return Some(current.to_string_lossy().to_string());
        }
        if !current.pop() {
            return None;
        }
    }
}

pub fn truncate_for_display(value: &str, max_len: usize) -> String {
    let compact = compact_whitespace(value);
    if compact.len() <= max_len {
        compact
    } else {
        let truncate_at = max_len.saturating_sub(3);
        let end = compact
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i <= truncate_at)
            .last()
            .unwrap_or(0);
        format!("{}...", &compact[..end])
    }
}

pub fn compact_whitespace(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for (i, word) in value.split_whitespace().enumerate() {
        if i > 0 {
            result.push(' ');
        }
        result.push_str(word);
    }
    result
}

pub fn relative_age(value: Option<DateTime<Utc>>) -> String {
    let Some(value) = value else {
        return "-".to_string();
    };
    let delta = Utc::now().signed_duration_since(value);
    if delta < Duration::minutes(1) {
        "just now".to_string()
    } else if delta < Duration::hours(1) {
        format!("{}m ago", delta.num_minutes())
    } else if delta < Duration::days(1) {
        format!("{}h ago", delta.num_hours())
    } else if delta < Duration::days(30) {
        format!("{}d ago", delta.num_days())
    } else {
        value.format("%Y-%m-%d").to_string()
    }
}

pub fn prompt_confirm(prompt: &str) -> anyhow::Result<bool> {
    eprint!("{prompt} [y/N]: ");
    io::stderr().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

pub fn render_command(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| {
            if part.contains(' ') {
                format!("{part:?}")
            } else {
                part.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_datetime(value: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|naive| naive.and_utc())
        })
}

pub fn preview_from_text(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "(no preview available)".to_string()
    } else {
        truncate_for_display(trimmed, 140)
    }
}

pub fn extract_text(value: &Value) -> String {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                if !text.trim().is_empty() {
                    out.push(text.trim().to_string());
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                if let Some(text) = map.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    out.push(text.trim().to_string());
                }
                if let Some(content) = map.get("content") {
                    walk(content, out);
                }
                if let Some(message) = map.get("message") {
                    walk(message, out);
                }
                if let Some(input) = map.get("input") {
                    walk(input, out);
                }
                if let Some(output) = map.get("output") {
                    walk(output, out);
                }
            }
            _ => {}
        }
    }

    let mut parts = Vec::new();
    walk(value, &mut parts);
    parts.join("\n")
}

pub fn substantive_text(value: &str) -> bool {
    let normalized = value.trim();
    if normalized.is_empty() {
        return false;
    }

    if normalized.contains("<local-command-") || normalized.contains("<command-name>/") {
        return false;
    }

    let ignored = [
        "/exit",
        "/clear",
        "/compact",
        "resume cancelled",
        "i'll start by studying",
    ];

    !ignored.iter().any(|needle| normalized.eq_ignore_ascii_case(needle))
}

/// True when `text` is nothing but complete `<tag>...</tag>` blocks for the
/// given tag names, with only whitespace between them. Agents wrap injected
/// context and command output this way; text that merely starts with such a
/// tag, or has anything around the blocks, was written by a person.
pub fn consists_of_tag_blocks(text: &str, tags: &[&str]) -> bool {
    let mut rest = text.trim();
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let Some(tag) = tags.iter().find(|tag| rest.starts_with(&format!("<{tag}>"))) else {
            return false;
        };
        let close = format!("</{tag}>");
        let Some(end) = rest.find(&close) else {
            return false;
        };
        rest = rest[end + close.len()..].trim_start();
    }
    true
}

/// A snippet of `value` around the first match of `filter` (the same match
/// that `Filter::highlights` gives), or its start when nothing matches.
pub fn snippet_from_match(value: &str, filter: &Filter, max_len: usize) -> String {
    let compact = compact_whitespace(value);
    if compact.is_empty() {
        return "(no snippet available)".to_string();
    }

    let Some(first) = filter.highlights(&compact).into_iter().next() else {
        return truncate_for_display(&compact, max_len);
    };
    let half = max_len / 2;
    let mut start = first.start.saturating_sub(half);
    let mut end = (first.end + half).min(compact.len());

    while start > 0 && !compact.is_char_boundary(start) {
        start -= 1;
    }
    while end < compact.len() && !compact.is_char_boundary(end) {
        end += 1;
    }

    let mut snippet = compact[start..end].to_string();
    if start > 0 {
        snippet = format!("...{snippet}");
    }
    if end < compact.len() {
        snippet.push_str("...");
    }
    snippet
}

/// Longest title the list and the CLI draw.
pub const TITLE_MAX: usize = 74;

/// The parent session id of a Claude subagent session
///
/// Parameters:
/// - `session`: the indexed session
///
/// Returns: `None` for a session that is not a subagent
pub fn subagent_parent(session: &SessionRecord) -> Option<String> {
    let meta: serde_json::Value = serde_json::from_str(session.raw_metadata_json.as_deref()?).ok()?;
    meta.get("parent_session_id")?.as_str().map(ToOwned::to_owned)
}

/// The Claude session id the live view follows for `session`: its parent when it is a subagent
pub fn watch_id(session: &SessionRecord) -> String {
    let id = subagent_parent(session).unwrap_or_else(|| session.provider_session_id.clone());
    id.strip_prefix("claude:").unwrap_or(&id).to_string()
}

/// The title of a session as the TUI list and the CLI draw it.
pub fn list_title(session: &SessionRecord) -> String {
    let title = session
        .title
        .as_deref()
        .map(|value| truncate_for_display(value, TITLE_MAX))
        .unwrap_or_else(|| session.preview_text.clone());
    if subagent_parent(session).is_some() {
        format!("[agent] {title}")
    } else {
        title
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
}

impl TurnRole {
    pub fn parse(line: &str) -> Option<Self> {
        let close = line.strip_prefix('[')?.find(']')?;
        // close is the index of ']' within the post-'[' slice; role text is after the ']'.
        let after = &line[close + 2..];
        match after.trim() {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }
}

/// What a text term matches in a session, each cell named by where the TUI
/// and the CLI draw it: the title, the first prompt, the working directory,
/// the preview text, then every line of the conversation (the turn headers
/// are not drawn as text). `QUERY.md`, "What a term matches".
pub fn session_cells<'a>(session: &'a SessionRecord, transcript: &'a str) -> Vec<(&'static str, Cow<'a, str>)> {
    let mut cells: Vec<(&'static str, Cow<'a, str>)> = vec![
        ("title", Cow::Owned(list_title(session))),
        (
            "summary",
            Cow::Owned(compact_whitespace(session.summary.as_deref().unwrap_or_default())),
        ),
        ("cwd", Cow::Borrowed(session.cwd.as_deref().unwrap_or_default())),
        ("preview", Cow::Borrowed(session.preview_text.as_str())),
    ];
    cells.retain(|(_, text)| !text.is_empty());
    cells.extend(
        transcript
            .lines()
            .filter(|line| !line.is_empty() && TurnRole::parse(line).is_none())
            .map(|line| ("transcript", Cow::Borrowed(line))),
    );
    cells
}

/// Field names of the `/` filter: the live fields and the node fields `provider` and `title`
///
/// `project` matches the project label or folder, which the old `repo` field did not
pub const FIELDS: &[&str] = &[
    "state", "phase", "type", "model", "project", "run", "session", "cache", "effort", "provider", "title",
];

/// A search query in the syntax shared by the betterslop TUIs
/// (bs-tui-common `QUERY.md`): `a b`, `a OR b`, `a b | c`, `-a`, `(…)`,
/// `"literal"`, `/regex/`, and fields.
#[derive(Debug, Default)]
pub struct ParsedQuery {
    /// Sessions must match this. `None` for an empty query.
    pub filter: Option<Filter>,
}

/// A search query with the fields of the store, see [`FIELDS`]
pub fn parse_store_query(query: &str) -> ParsedQuery {
    parse_fields(query, FIELDS)
}

/// The patterns of the text terms of a query, also those under a NOT
///
/// These are the terms the store searches for.
pub fn query_terms(node: &Node, out: &mut Vec<Pattern>) {
    match node {
        Node::And(xs) | Node::Or(xs) => xs.iter().for_each(|x| query_terms(x, out)),
        Node::Not(x) => query_terms(x, out),
        Node::Text(p) => out.push(p.clone()),
        _ => {}
    }
}

/// A search query with the given field names
fn parse_fields(query: &str, fields: &[&str]) -> ParsedQuery {
    ParsedQuery {
        filter: Filter::new(query, fields, true).ok().flatten(),
    }
}

/// `text` with the byte `ranges` in bold reverse when `color` is on, else
/// `text` unchanged. The ranges come from `Filter::highlights`.
pub fn mark_ranges(text: &str, ranges: &[std::ops::Range<usize>], color: bool) -> String {
    if !color {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 8 * ranges.len());
    let mut at = 0;
    for range in ranges {
        out.push_str(&text[at..range.start]);
        out.push_str("\x1b[1;7m");
        out.push_str(&text[range.clone()]);
        out.push_str("\x1b[0m");
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// `text` with the matches of `filter` marked (see [`mark_ranges`]).
pub fn mark_matches(text: &str, filter: Option<&Filter>, color: bool) -> String {
    match filter {
        Some(filter) => mark_ranges(text, &filter.highlights(text), color),
        None => text.to_string(),
    }
}

/// Whether the CLI marks matches: stdout is a terminal and `NO_COLOR` is not set.
pub fn use_color() -> bool {
    use std::io::IsTerminal;
    io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

pub fn format_transcript_line(role: &str, timestamp: Option<DateTime<Utc>>, text: &str) -> String {
    let stamp = timestamp
        .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "unknown-time".to_string());
    format!("[{stamp}] {role}\n{text}")
}

pub fn current_repo(config: &Config) -> Option<String> {
    if !config.search.prefer_current_repo {
        return None;
    }
    std::env::current_dir()
        .ok()
        .and_then(|path| path.to_str().map(ToOwned::to_owned))
        .as_deref()
        .and_then(find_repo_root)
}

pub fn resume_plan(session: &SessionRecord) -> Result<(Vec<String>, Option<String>)> {
    if let Some(parent) = subagent_parent(session) {
        return Err(anyhow!(
            "subagent sessions cannot be resumed; resume the parent claude:{parent}"
        ));
    }
    let binary = match session.provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Pi => "pi",
        Provider::OpenCode => "opencode",
    };
    // An OpenCode source is `<db>#<session id>`; the file is the database.
    let source = match session.provider {
        Provider::OpenCode => crate::providers::opencode::split_source(&session.source_path)
            .map(|(db, _)| db)
            .unwrap_or_default(),
        _ => PathBuf::from(&session.source_path),
    };
    if !source.exists() {
        return Err(anyhow!(
            "can't resume: the transcript file {} no longer exists (the index keeps a searchable copy, but {binary} needs the original)",
            session.source_path
        ));
    }
    if which(binary).is_none() {
        return Err(anyhow!("required binary '{binary}' is not on PATH"));
    }
    let cwd = session.cwd.clone().filter(|path| PathBuf::from(path).exists());
    let command = match session.provider {
        Provider::Claude => vec![
            "claude".to_string(),
            "--resume".to_string(),
            session.provider_session_id.clone(),
        ],
        Provider::Codex => vec![
            "codex".to_string(),
            "resume".to_string(),
            session.provider_session_id.clone(),
        ],
        Provider::Pi => vec![
            "pi".to_string(),
            "--session".to_string(),
            session.provider_session_id.clone(),
        ],
        Provider::OpenCode => vec![
            "opencode".to_string(),
            "--session".to_string(),
            session.provider_session_id.clone(),
        ],
    };
    Ok((command, cwd))
}

pub fn which(binary: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|path| path.join(binary))
            .find(|candidate| candidate.exists())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Claude session record with only its source path set
    fn record(path: &str) -> SessionRecord {
        let id = Path::new(path).file_stem().unwrap().to_str().unwrap().to_string();
        SessionRecord {
            id: format!("claude:{id}"),
            provider: Provider::Claude,
            provider_session_id: id,
            title: None,
            summary: None,
            cwd: None,
            repo_root: None,
            created_at: None,
            updated_at: None,
            last_message_at: None,
            preview_text: String::new(),
            source_path: path.to_string(),
            message_count: None,
            raw_metadata_json: None,
        }
    }

    #[test]
    fn resume_plan_explains_deleted_transcripts() {
        let session = record("/nonexistent/sessions/abc.jsonl");
        let err = resume_plan(&session).unwrap_err().to_string();
        assert!(err.contains("no longer exists"), "{err}");
    }

    #[test]
    fn subagent_rows_are_marked_and_not_resumable() {
        let session = SessionRecord {
            title: Some("Hunt the bug".into()),
            raw_metadata_json: Some(r#"{"parent_session_id":"p1"}"#.into()),
            ..record("/x/agent-a.jsonl")
        };
        assert_eq!(list_title(&session), "[agent] Hunt the bug");
        let err = resume_plan(&session).unwrap_err().to_string();
        assert_eq!(err, "subagent sessions cannot be resumed; resume the parent claude:p1");
    }

    #[test]
    fn extracts_nested_text() {
        let value = json!({
            "content": [
                {"text": "hello"},
                {"content": [{"text": "world"}]}
            ]
        });
        assert_eq!(extract_text(&value), "hello\nworld");
    }

    #[test]
    fn trims_preview() {
        let preview = preview_from_text("a ".repeat(100).as_str());
        assert!(preview.len() <= 140);
    }

    fn filter(query: &str) -> Filter {
        parse_store_query(query).filter.unwrap()
    }

    #[test]
    fn builds_match_snippet() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        let snippet = snippet_from_match(text, &filter("delta"), 20);
        assert!(snippet.contains("delta"));
    }

    #[test]
    fn snippet_follows_the_filter_not_the_query_text() {
        let text = "one two three alpha four five six seven eight nine ten eleven twelve";
        // A regex, smart case and an anchor find the real match.
        assert!(snippet_from_match(text, &filter("/al.ha/"), 20).contains("alpha"));
        let snippet = snippet_from_match("lower deploy and Deploy", &filter("Deploy"), 12);
        assert!(snippet.contains("Deploy") && !snippet.contains("lower"));
        // No match in the text: the start of the text, not a guess.
        assert_eq!(snippet_from_match("abc def", &filter("zzz"), 20), "abc def");
    }

    #[test]
    fn marks_matches_without_markers_in_the_text() {
        // Text that holds `[[ ]]` is not a match and is not changed.
        let text = "if [[ -f x ]]; then";
        assert_eq!(mark_matches(text, Some(&filter("then")), false), text);
        assert_eq!(
            mark_matches(text, Some(&filter("then")), true),
            "if [[ -f x ]]; \x1b[1;7mthen\x1b[0m"
        );
        assert_eq!(mark_matches(text, Some(&filter("zzz")), true), text);
        assert_eq!(mark_matches(text, None, true), text);
    }

    #[test]
    fn session_cells_are_the_drawn_strings() {
        let session = SessionRecord {
            title: Some("t ".repeat(60)),
            summary: Some("first   prompt".into()),
            cwd: Some("/w/app".into()),
            preview_text: "pre".into(),
            ..record("/x/a.jsonl")
        };
        let transcript = "[2026-05-08 12:00:00 UTC] user\nhello there\n\n[2026-05-08 12:00:01 UTC] assistant\nhi";
        let cells = session_cells(&session, transcript);
        let text: Vec<&str> = cells.iter().map(|(_, text)| text.as_ref()).collect();
        // The title is the shortened form that the list draws.
        assert!(text[0].ends_with("...") && text[0].len() <= TITLE_MAX);
        assert_eq!(text[1], "first prompt");
        assert_eq!(&text[2..], ["/w/app", "pre", "hello there", "hi"]);
    }

    #[test]
    fn find_repo_root_resolves_worktree_to_main_repo() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let main_repo = dir.path().join("myrepo");
        let worktree_gitdir = main_repo.join(".git").join("worktrees").join("wt");
        let wt_dir = dir.path().join("wt");
        fs::create_dir_all(&main_repo).unwrap();
        fs::create_dir_all(main_repo.join(".git")).unwrap();
        fs::create_dir_all(&worktree_gitdir).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join(".git"), format!("gitdir: {}", worktree_gitdir.display())).unwrap();
        let root = find_repo_root(wt_dir.to_str().unwrap());
        assert_eq!(root.as_deref(), Some(main_repo.to_str().unwrap()));
    }

    #[test]
    fn find_repo_root_does_not_resolve_submodule_as_worktree() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let super_repo = dir.path().join("superrepo");
        let submodule_dir = super_repo.join("packages").join("foo");
        let submodule_gitdir = super_repo.join(".git").join("modules").join("packages").join("foo");
        fs::create_dir_all(&super_repo).unwrap();
        fs::create_dir_all(super_repo.join(".git")).unwrap();
        fs::create_dir_all(&submodule_dir).unwrap();
        fs::create_dir_all(&submodule_gitdir).unwrap();
        // Submodule .git file points into <super>/.git/modules/...
        fs::write(
            submodule_dir.join(".git"),
            format!("gitdir: {}", submodule_gitdir.display()),
        )
        .unwrap();
        // Should resolve to the submodule's own directory (falls through worktree logic)
        // rather than some garbage path 3 levels above the modules entry
        let root = find_repo_root(submodule_dir.to_str().unwrap());
        assert_eq!(root.as_deref(), Some(submodule_dir.to_str().unwrap()));
    }
}
