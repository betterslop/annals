//! Sessions as the commands read them: store nodes as records, lookup by id, listing, search and transcripts

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use bs_tui_common::query::{self, FieldValue, Filter, Kind, Record};
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::core::adapters::adapter;
use crate::core::event::{Event, ItemKind, Role};
use crate::models::{Provider, SearchFilters, SearchHit, SessionRecord, SessionWithTranscript};
use crate::store::{Node, Store};
use crate::util::{
    FIELDS, find_repo_root, format_transcript_line, normalize_path, preview_from_text, query_terms, session_cells,
    snippet_from_match, truncate_for_display,
};

/// How many nodes the full-text search of one word returns
const HITS_MAX: usize = 5000;

/// The record id and the provider's own id of a node
fn ids(node: &Node) -> (String, String) {
    match node
        .id
        .split_once(':')
        .filter(|(provider, _)| *provider == node.provider)
    {
        Some((_, own)) => (node.id.clone(), own.to_string()),
        None => (format!("{}:{}", node.provider, node.id), node.id.clone()),
    }
}

/// The id of the node of a record
fn node_id(session: &SessionRecord) -> &str {
    match session.provider {
        Provider::Claude => &session.provider_session_id,
        _ => &session.id,
    }
}

/// A record from the fields of a node alone, without its source path and repo root
///
/// The title is the node title, else the first prompt, as the tree shows it. A node with a parent is a subagent row.
fn base(node: &Node) -> SessionRecord {
    let (id, provider_session_id) = ids(node);
    let text = |s: &str| (!s.trim().is_empty()).then(|| s.to_string());
    let at = |ms: i64| (ms > 0).then(|| DateTime::from_timestamp_millis(ms)).flatten();
    let updated = at(node.last).or_else(|| at(node.start));
    SessionRecord {
        id,
        provider: node.provider.parse().unwrap_or(Provider::Claude),
        provider_session_id,
        title: text(&node.title).or_else(|| text(&node.first_prompt)),
        summary: text(&node.first_prompt),
        cwd: text(&node.cwd),
        repo_root: None,
        created_at: at(node.start),
        updated_at: updated,
        last_message_at: updated,
        preview_text: preview_from_text(&node.first_prompt),
        source_path: String::new(),
        message_count: None,
        raw_metadata_json: node
            .parent
            .as_ref()
            .map(|parent| json!({ "parent_session_id": parent }).to_string()),
    }
}

/// The record of a node, with the source of its first item and the repo root of its working folder
pub fn record(store: &Store, node: &Node) -> Result<SessionRecord> {
    let mut record = base(node);
    record.repo_root = record.cwd.as_deref().and_then(find_repo_root);
    if let Some(source) = store.node_source(&node.id)? {
        record.source_path = normalize_path(&source);
    }
    Ok(record)
}

/// The record of the node that `value` names
///
/// `value` is a record id, a provider's own id or the start of either. An exact id wins over longer ids it starts.
pub fn resolve(store: &Store, value: &str) -> Result<SessionRecord> {
    let found = store.find(value)?;
    if let Some(node) = found.iter().find(|n| {
        let (id, own) = ids(n);
        id == value || own == value
    }) {
        return record(store, node);
    }
    match found.as_slice() {
        [] => Err(anyhow!("no session matches '{value}'")),
        [node] => record(store, node),
        nodes => {
            let examples = nodes
                .iter()
                .take(5)
                .map(|n| {
                    let r = base(n);
                    let title = r.title.as_deref().unwrap_or("(untitled)");
                    format!("  {}  {}", r.id, truncate_for_display(title, 60))
                })
                .collect::<Vec<_>>()
                .join("\n");
            Err(anyhow!(
                "session prefix '{value}' is ambiguous ({} matches); use more characters:\n{examples}",
                nodes.len()
            ))
        }
    }
}

/// A message as role, time and text
type Message = (&'static str, Option<DateTime<Utc>>, String);

/// The messages of a session
///
/// The full text comes from the source file. When that cannot be read, the lines the store kept stand in.
fn messages(store: &Store, session: &SessionRecord) -> Result<Vec<Message>> {
    let events = adapter(session.provider.as_str())
        .read(Path::new(&session.source_path), 0)
        .map(|(events, _)| events)
        .unwrap_or_default();
    let read: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            Event::Message { role, text, at, .. } => {
                let role = if role == Role::User { "user" } else { "assistant" };
                Some((role, at.map(DateTime::<Utc>::from), text))
            }
            _ => None,
        })
        .collect();
    if !read.is_empty() {
        return Ok(read);
    }
    Ok(store
        .node_items(node_id(session))?
        .into_iter()
        .filter_map(|item| {
            let role = match item.kind {
                ItemKind::Prompt => "user",
                ItemKind::Reply => "assistant",
                ItemKind::Tool => return None,
            };
            Some((role, item.at.and_then(DateTime::from_timestamp_millis), item.line))
        })
        .collect())
}

/// Like [`resolve`], with the messages of the session as `[time] role` blocks and their count
pub fn resolve_with_transcript(store: &Store, value: &str) -> Result<SessionWithTranscript> {
    let mut session = resolve(store, value)?;
    let messages = messages(store, &session)?;
    session.message_count = Some(messages.len() as i64);
    let transcript_text = messages
        .into_iter()
        .map(|(role, at, text)| format_transcript_line(role, at, &text))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(SessionWithTranscript {
        session,
        transcript_text,
    })
}

/// The newest root sessions that pass `filters`
pub fn list(store: &Store, filters: &SearchFilters) -> Result<Vec<SessionRecord>> {
    store
        .list_sessions(
            filters.provider.map(Provider::as_str),
            filters.path_prefix.as_deref(),
            filters.since.map(|since| since.timestamp_millis()),
            filters.limit,
        )?
        .iter()
        .map(|node| record(store, node))
        .collect()
}

/// A node as a row the query filter can match
struct Row<'a> {
    node: &'a Node,
    title: &'a str,
    cells: Vec<(&'static str, Cow<'a, str>)>,
}

impl Record for Row<'_> {
    /// The cells joined
    fn text(&self) -> Cow<'_, str> {
        Cow::Owned(self.cells().join(" "))
    }

    /// The title, the first prompt, the working folder and the preview, then the words that the full-text search
    /// found in the items of the node
    fn cells(&self) -> Vec<Cow<'_, str>> {
        self.cells
            .iter()
            .map(|(_, text)| Cow::Borrowed(text.as_ref()))
            .collect()
    }

    /// The fields `provider`, `title`, `type`, `model`, `effort`, `state`, `project` and `session`
    ///
    /// `effort` never matches a node whose effort is unknown. `session` matches the start of the session id.
    /// `project` matches the folder name or the project. The other fields of the tree match nothing.
    fn field(&self, name: &str, value: &FieldValue) -> bool {
        let node = self.node;
        match name {
            "provider" => value.is_match(&node.provider),
            "title" => value.is_match(self.title),
            "type" => value.is_match(&node.kind),
            "model" => value.is_match(&node.model),
            "effort" => !node.effort.is_empty() && value.is_match(&node.effort),
            "state" => value.is_match(&node.state),
            "project" => {
                value.is_match(&node.project)
                    || Path::new(&node.project)
                        .file_name()
                        .is_some_and(|label| value.is_match(&label.to_string_lossy()))
            }
            "session" if value.pattern.kind == Kind::Regex => value.is_match(&node.session),
            "session" => {
                let (id, want) = (node.session.as_bytes(), value.pattern.text.as_bytes());
                id.len() >= want.len()
                    && if value.pattern.ignore_case {
                        id[..want.len()].eq_ignore_ascii_case(want)
                    } else {
                        &id[..want.len()] == want
                    }
            }
            _ => false,
        }
    }
}

/// A node that matched a search, with what is needed to rank and show it
struct Found {
    node: Node,
    score: i64,
    updated: Option<DateTime<Utc>>,
    source: &'static str,
    snippet: String,
    item: Option<u64>,
}

/// The nodes that match `query`, best first, as search hits
///
/// Subagent nodes are hits of their own. A text term matches the cells of a node (see [`session_cells`]) or the full
/// text of its items, which the store looks up by literal and confirms with the term. The snippet of an item match is the line the store drew for the best item.
pub fn search(
    store: &Store,
    query: &str,
    filters: &SearchFilters,
    current_repo: Option<&str>,
) -> Result<Vec<SearchHit>> {
    let filter = match Filter::new(query, FIELDS, true) {
        Ok(Some(filter)) => filter,
        Ok(None) => return Ok(Vec::new()),
        Err(error) => bail!(error),
    };
    let mut terms = Vec::new();
    query_terms(
        &query::parse(query, FIELDS, true).map_err(|error| anyhow!(error))?,
        &mut terms,
    );
    let owners: Vec<HashMap<String, (u64, String)>> = terms
        .iter()
        .map(|term| {
            Ok(store
                .search_nodes(term, HITS_MAX)?
                .into_iter()
                .map(|(hit, found)| (hit.node, (hit.seq, found)))
                .collect())
        })
        .collect::<Result<_>>()?;
    let since = filters.since.map(|since| since.timestamp_millis());
    let prefix = filters.path_prefix.as_deref().map(str::to_lowercase);
    let now = Utc::now();
    let mut found = Vec::new();
    for node in store.nodes()? {
        let under = |prefix: &str| {
            [&node.cwd, &node.project]
                .iter()
                .any(|p| p.to_lowercase().starts_with(prefix))
        };
        if filters.provider.is_some_and(|p| p.as_str() != node.provider)
            || since.is_some_and(|since| node.last.max(node.start) < since)
            || prefix.as_deref().is_some_and(|prefix| !under(prefix))
        {
            continue;
        }
        let rec = base(&node);
        let mut cells = session_cells(&rec, "");
        for owned in &owners {
            if let Some((_, found)) = owned.get(&node.id) {
                cells.push(("transcript", Cow::Borrowed(found.as_str())));
            }
        }
        let row = Row {
            node: &node,
            title: rec.title.as_deref().unwrap_or_default(),
            cells,
        };
        if !filter.is_match(&row) {
            continue;
        }
        let mut score = 0;
        let mut shown = None;
        for (source, text) in &row.cells {
            if filter.highlights(text).is_empty() {
                continue;
            }
            score += match *source {
                "title" => 600,
                "summary" => 450,
                "cwd" => 350,
                "preview" => 250,
                _ => 100,
            };
            if shown.is_none() {
                let item = (*source == "transcript")
                    .then(|| {
                        owners
                            .iter()
                            .find_map(|o| o.get(&node.id).filter(|(_, found)| found == text))
                    })
                    .flatten()
                    .map(|(seq, _)| *seq);
                shown = Some((*source, snippet_from_match(text, &filter, 160), item));
            }
        }
        if let Some(updated) = rec.updated_at {
            score += (90 - (now - updated).num_days().clamp(0, 90)) * 2;
        }
        if let (Some(current), Some(root)) = (current_repo, rec.cwd.as_deref().and_then(find_repo_root))
            && current == root
        {
            score += 200;
        }
        let (source, snippet, item) = shown.unwrap_or(("filter", truncate_for_display(&rec.preview_text, 160), None));
        found.push(Found {
            updated: rec.updated_at,
            node,
            score,
            source,
            snippet,
            item,
        });
    }
    found.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.updated.cmp(&a.updated)));
    found.truncate(filters.limit);
    found
        .into_iter()
        .map(|f| {
            let snippet = match f.item {
                Some(seq) => {
                    let line = store
                        .node_items(&f.node.id)?
                        .into_iter()
                        .find(|item| item.seq == seq)
                        .map(|item| item.line)
                        .unwrap_or_default();
                    snippet_from_match(&line, &filter, 160)
                }
                None => f.snippet,
            };
            Ok(SearchHit {
                session: record(store, &f.node)?,
                score: f.score,
                match_source: f.source.to_string(),
                match_snippet: snippet,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::{Roots, catch_up};

    const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

    /// A temp store filled from the fixture projects
    fn fixture() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("store.db")).unwrap();
        let roots = Roots {
            claude: Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects"),
            ..Roots::default()
        };
        assert!(catch_up(&mut store, &roots).unwrap() > 0);
        (dir, store)
    }

    /// Filters that pass everything, up to `limit` sessions
    fn filters(limit: usize) -> SearchFilters {
        SearchFilters {
            provider: None,
            path_prefix: None,
            since: None,
            limit,
        }
    }

    #[test]
    fn list_and_resolve_give_the_same_record() {
        let (_dir, store) = fixture();
        let listed = list(&store, &filters(10)).unwrap();
        assert_eq!(listed.len(), 1);
        let session = &listed[0];
        assert_eq!(session.id, format!("claude:{SESSION}"));
        assert_eq!(session.provider_session_id, SESSION);
        assert_eq!(session.title.as_deref(), Some("Synthetic demo session"));
        assert_eq!(session.preview_text, "synthetic first prompt");
        assert_eq!(session.cwd.as_deref(), Some("/tmp/demo"));
        assert!(session.source_path.ends_with(&format!("{SESSION}.jsonl")));
        for value in [
            format!("claude:{SESSION}"),
            SESSION.to_string(),
            "aaaaaaaa-0000".to_string(),
        ] {
            assert_eq!(resolve(&store, &value).unwrap().id, session.id, "{value}");
        }
        assert!(resolve(&store, "zzzz").is_err());
    }

    #[test]
    fn list_filters_by_provider_path_and_warnings() {
        let (_dir, store) = fixture();
        let mut by = filters(10);
        by.provider = Some(Provider::Codex);
        assert!(list(&store, &by).unwrap().is_empty());
        by.provider = Some(Provider::Claude);
        by.path_prefix = Some("/TMP/de".to_string());
        assert_eq!(list(&store, &by).unwrap().len(), 1);
        by.path_prefix = Some("/other".to_string());
        assert!(list(&store, &by).unwrap().is_empty());
    }

    #[test]
    fn subagent_rows_resolve_and_are_marked() {
        let (_dir, store) = fixture();
        let agent = resolve(&store, "a1111111111111111").unwrap();
        assert_eq!(crate::util::subagent_parent(&agent).as_deref(), Some(SESSION));
        assert!(crate::util::list_title(&agent).starts_with("[agent] "));
        assert!(
            crate::util::resume_plan(&agent)
                .unwrap_err()
                .to_string()
                .contains("subagent")
        );
    }

    #[test]
    fn transcript_reads_the_messages_from_the_source() {
        let (_dir, store) = fixture();
        let full = resolve_with_transcript(&store, SESSION).unwrap();
        assert!(full.transcript_text.contains("] user\nsynthetic first prompt"));
        assert_eq!(
            full.session.message_count,
            Some(full.transcript_text.matches("] ").count() as i64)
        );
    }

    #[test]
    fn search_matches_cells_fields_and_items() {
        let (_dir, store) = fixture();
        let hits = search(&store, "synthetic", &filters(10), None).unwrap();
        assert!(hits.iter().any(|h| h.session.id == format!("claude:{SESSION}")));
        let top = &hits[0];
        assert!(["title", "summary", "preview", "transcript"].contains(&top.match_source.as_str()));
        assert!(
            search(&store, "provider:claude title:demo", &filters(10), None)
                .unwrap()
                .len()
                == 1
        );
        assert!(search(&store, "provider:codex", &filters(10), None).unwrap().is_empty());
        assert!(
            search(&store, "nonexistentword", &filters(10), None)
                .unwrap()
                .is_empty()
        );
        assert!(search(&store, "-synthetic", &filters(10), None).unwrap().is_empty());
        assert!(search(&store, "/a(/", &filters(10), None).is_err());
        assert!(search(&store, "", &filters(10), None).unwrap().is_empty());
    }
}
