use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use bs_tui_common::query::{self, FieldValue, Filter, Pattern, Record};
use regex::{Regex, RegexBuilder};
use rusqlite::{Row, params, params_from_iter};

use super::{FileRow, Hit, ItemRow, Node, Store};
use crate::core::event::{ItemKind, Source, Tokens};
use crate::util::query_terms;

/// Node columns in the order `node_from` reads them
const NODE_COLUMNS: &str = "id, session, parent, kind, provider, project, cwd, title, first_prompt, model, effort,
    state, start, last, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, tools, edited";

/// The order of the root sessions of a page: larger first for numbers, A-Z for text
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// The start of the root node
    #[default]
    Start,
    /// The newest time of any node of the session
    Last,
    /// The tokens of every node of the session, summed
    Tokens,
    /// The tool calls of the root node
    Tools,
    /// The time from the start to the last time of the root node
    Duration,
    /// The provider name
    Provider,
    /// The folder name of the working folder, else of the project
    Project,
    /// The model of the root node
    Model,
}

impl Order {
    /// The SQL expression of the sort key of a root node `nodes`
    fn sql(self) -> &'static str {
        match self {
            Order::Start => "start",
            Order::Last => "(SELECT MAX(MAX(n.last, n.start)) FROM nodes n WHERE n.session = nodes.session)",
            Order::Tokens => {
                "(SELECT SUM(n.tokens_input + n.tokens_output + n.tokens_cache_read + n.tokens_cache_write)
                    FROM nodes n WHERE n.session = nodes.session)"
            }
            Order::Tools => "tools",
            Order::Duration => "(MAX(last, start) - start)",
            Order::Provider => "lower(provider)",
            Order::Project => {
                "replace(rtrim(lower(CASE WHEN cwd = '' THEN project ELSE cwd END), '/'),
                    rtrim(rtrim(lower(CASE WHEN cwd = '' THEN project ELSE cwd END), '/'),
                        replace(rtrim(lower(CASE WHEN cwd = '' THEN project ELSE cwd END), '/'), '/', '')), '')"
            }
            Order::Model => "lower(model)",
        }
    }

    /// Does the order sort A-Z, else larger first
    fn ascending(self) -> bool {
        matches!(self, Order::Provider | Order::Project | Order::Model)
    }

    /// The text sort key of a session from its root node, the same value as `sql`
    fn text(self, nodes: &[Node]) -> String {
        let Some(root) = nodes.iter().find(|n| n.parent.is_none()) else {
            return String::new();
        };
        match self {
            Order::Provider => root.provider.to_ascii_lowercase(),
            Order::Model => root.model.to_ascii_lowercase(),
            _ => {
                let path = if root.cwd.is_empty() { &root.project } else { &root.cwd };
                path.to_ascii_lowercase()
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            }
        }
    }

    /// Which of two sessions comes first in the order, `Less` for the first; ties are `Equal`
    pub fn compare(self, a: &[Node], b: &[Node]) -> std::cmp::Ordering {
        if self.ascending() {
            self.text(a).cmp(&self.text(b))
        } else {
            self.key(b).cmp(&self.key(a))
        }
    }

    /// The numeric sort key of a session from its nodes, the same value as `sql`
    pub fn key(self, nodes: &[Node]) -> i64 {
        match self {
            Order::Start => nodes.iter().find(|n| n.parent.is_none()).map_or(0, |n| n.start),
            Order::Last => nodes.iter().map(|n| n.last.max(n.start)).max().unwrap_or(0),
            Order::Tokens => nodes
                .iter()
                .map(|n| n.tokens.input + n.tokens.output + n.tokens.cache_read + n.tokens.cache_write)
                .sum::<u64>() as i64,
            Order::Tools => nodes.iter().find(|n| n.parent.is_none()).map_or(0, |n| n.tools as i64),
            Order::Duration => nodes
                .iter()
                .find(|n| n.parent.is_none())
                .map_or(0, |n| n.last.max(n.start) - n.start),
            Order::Provider | Order::Project | Order::Model => 0,
        }
    }
}

impl Store {
    /// The stored read position of a file
    pub fn file(&self, path: &str) -> Result<Option<FileRow>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path, provider, size, mtime, offset, parser_version FROM files WHERE path = ?1")?;
        let mut rows = stmt.query_map([path], |row| {
            Ok(FileRow {
                path: row.get(0)?,
                provider: row.get(1)?,
                size: row.get::<_, i64>(2)? as u64,
                mtime: row.get(3)?,
                offset: row.get::<_, i64>(4)? as u64,
                parser_version: row.get(5)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// The sequence number after the last item of a node, 0 for a node without items
    pub fn next_seq(&self, node: &str) -> Result<u64> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq) + 1, 0) FROM items WHERE node = ?1",
            [node],
            |row| row.get(0),
        )?;
        Ok(seq as u64)
    }

    /// A page of root nodes in `order`, ties newest start first
    pub fn sessions_page(&self, limit: usize, offset: usize, order: Order) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE parent IS NULL ORDER BY {} {}, start DESC, id LIMIT ?1 OFFSET ?2",
            order.sql(),
            if order.ascending() { "ASC" } else { "DESC" }
        ))?;
        let rows = stmt.query_map(params![limit as i64, offset as i64], node_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The providers that have a root node, A-Z
    pub fn providers(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT provider FROM nodes WHERE parent IS NULL ORDER BY provider")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many sessions (root nodes) each provider has
    pub fn session_counts(&self) -> Result<HashMap<String, usize>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT provider, COUNT(*) FROM nodes WHERE parent IS NULL GROUP BY provider")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as usize)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every node of a session, oldest start first
    pub fn session_nodes(&self, session: &str) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE session = ?1 ORDER BY start, id"
        ))?;
        let rows = stmt.query_map([session], node_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The items of a node in sequence order
    pub fn node_items(&self, node: &str) -> Result<Vec<ItemRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT node, seq, at, kind, name, line, source_file, source_offset FROM items WHERE node = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([node], |row| {
            Ok(ItemRow {
                node: row.get(0)?,
                seq: row.get::<_, i64>(1)? as u64,
                at: row.get(2)?,
                kind: match row.get::<_, i64>(3)? {
                    0 => ItemKind::Prompt,
                    1 => ItemKind::Reply,
                    _ => ItemKind::Tool,
                },
                name: row.get(4)?,
                line: row.get(5)?,
                source: Source {
                    file: PathBuf::from(row.get::<_, String>(6)?),
                    offset: row.get::<_, i64>(7)? as u64,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Root nodes of a provider whose folder starts with `path`, active since `since`, newest activity first
    ///
    /// `path` matches the working folder or the project, ignoring case. `since` is unix milliseconds
    pub fn list_sessions(
        &self,
        provider: Option<&str>,
        path: Option<&str>,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE parent IS NULL
               AND (?1 IS NULL OR provider = ?1)
               AND (?2 IS NULL OR lower(cwd) LIKE ?2 ESCAPE '\\' OR lower(project) LIKE ?2 ESCAPE '\\')
               AND (?3 IS NULL OR MAX(last, start) >= ?3)
             ORDER BY MAX(last, start) DESC, id LIMIT ?4"
        ))?;
        let pattern = path.map(|p| format!("{}%", like_escape(&p.to_lowercase())));
        let rows = stmt.query_map(params![provider, pattern, since, limit as i64], node_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The nodes whose id is `value` or starts with it, or whose id after the provider prefix does
    ///
    /// A Claude id has no provider prefix, so `claude:` in `value` is dropped
    pub fn find(&self, value: &str) -> Result<Vec<Node>> {
        let bare = value.strip_prefix("claude:").unwrap_or(value);
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes
             WHERE id = ?1 OR id LIKE ?2 ESCAPE '\\' OR id LIKE ?3 ESCAPE '\\' ORDER BY start DESC, id"
        ))?;
        let rows = stmt.query_map(
            params![
                bare,
                format!("{}%", like_escape(bare)),
                format!("%:{}%", like_escape(value))
            ],
            node_from,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The source file of the first item of a node, none for a node without items
    pub fn node_source(&self, node: &str) -> Result<Option<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT source_file FROM items WHERE node = ?1 ORDER BY seq LIMIT 1")?;
        let mut rows = stmt.query_map([node], |row| row.get::<_, String>(0))?;
        Ok(rows.next().transpose()?.map(PathBuf::from))
    }

    /// Every node, newest start first
    pub fn nodes(&self) -> Result<Vec<Node>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("SELECT {NODE_COLUMNS} FROM nodes ORDER BY start DESC, id"))?;
        let rows = stmt.query_map([], node_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first item of each node whose text matches `term`, earliest node item first, with the text it matched
    ///
    /// Stops after `limit` nodes
    pub fn search_nodes(&self, term: &Pattern, limit: usize) -> Result<Vec<(Hit, String)>> {
        let re = term_regex(term)?;
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        self.scan(std::slice::from_ref(term), None, |node, seq, text| {
            if !seen.contains(node)
                && let Some(m) = re.find(text)
            {
                seen.insert(node.to_string());
                found.push((
                    Hit {
                        node: node.to_string(),
                        seq,
                    },
                    m.as_str().to_string(),
                ));
            }
            found.len() < limit
        })?;
        Ok(found)
    }

    /// The full-text score of each session for the text `terms`, higher is better
    ///
    /// A term scores a session by the best bm25 of its items, and a session scores the sum over the terms. A term with
    /// fewer than 3 literal characters has no index entry and scores nothing
    pub fn session_scores(&self, terms: &[Pattern]) -> Result<HashMap<String, f64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT n.session, -bm25(items_fts) FROM items_fts
             JOIN items i ON i.id = items_fts.rowid JOIN nodes n ON n.id = i.node
             WHERE items_fts MATCH ?1",
        )?;
        let mut scores = HashMap::new();
        for term in terms {
            let run = literal(&term.regex());
            if run.chars().count() < 3 {
                continue;
            }
            let rows = stmt.query_map([format!("\"{}\"", run.replace('"', "\"\""))], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?;
            let mut best: HashMap<String, f64> = HashMap::new();
            for row in rows {
                let (session, score) = row?;
                let top = best.entry(session).or_insert(score);
                *top = top.max(score);
            }
            for (session, score) in best {
                *scores.entry(session).or_default() += score;
            }
        }
        Ok(scores)
    }

    /// Items whose text matches the filter `text`, optionally limited to some node ids
    ///
    /// `fields` are the field names the filter knows. A field term matches every item, since fields describe nodes.
    pub fn search(&self, text: &str, fields: &[&str], nodes: Option<&[String]>, limit: usize) -> Result<Vec<Hit>> {
        let Some(filter) = Filter::new(text, fields, true).map_err(|e| anyhow!(e))? else {
            return Ok(Vec::new());
        };
        let mut terms = Vec::new();
        query_terms(&query::parse(text, fields, true).map_err(|e| anyhow!(e))?, &mut terms);
        let mut hits = Vec::new();
        if terms.is_empty() {
            return Ok(hits);
        }
        self.scan(&terms, nodes, |node, seq, text| {
            if filter.is_match(&ItemText(text)) {
                hits.push(Hit {
                    node: node.to_string(),
                    seq,
                });
            }
            hits.len() < limit
        })?;
        Ok(hits)
    }

    /// Call `each` with the node, seq and text of the items that can match one of `terms`, until it returns false
    ///
    /// The store narrows the items by a literal of each term. The caller confirms the match on the text
    fn scan(
        &self,
        terms: &[Pattern],
        nodes: Option<&[String]>,
        mut each: impl FnMut(&str, u64, &str) -> bool,
    ) -> Result<()> {
        let mut sql = String::from("SELECT i.node, i.seq, i.text FROM items i WHERE 1");
        let mut args = Vec::new();
        if let Some(filters) = terms.iter().map(prefilter).collect::<Option<Vec<_>>>() {
            let conds: Vec<&str> = filters.iter().map(|(cond, _)| *cond).collect();
            sql.push_str(&format!(" AND ({})", conds.join(" OR ")));
            args.extend(filters.into_iter().map(|(_, arg)| arg));
        }
        if let Some(nodes) = nodes {
            sql.push_str(&format!(" AND i.node IN ({})", vec!["?"; nodes.len()].join(",")));
            args.extend(nodes.iter().cloned());
        }
        sql.push_str(" ORDER BY i.id");
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(args))?;
        while let Some(row) = rows.next()? {
            if !each(
                &row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as u64,
                &row.get::<_, String>(2)?,
            ) {
                break;
            }
        }
        Ok(())
    }
}

/// An item text as a filter record: one cell, and every field term matches
struct ItemText<'a>(&'a str);

impl Record for ItemText<'_> {
    /// The item text
    fn text(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.0)
    }

    /// A field describes the node, which the caller already matched
    fn field(&self, _name: &str, _value: &FieldValue) -> bool {
        true
    }
}

/// The regex of a term, with the case rule of its pattern
fn term_regex(term: &Pattern) -> Result<Regex> {
    Ok(RegexBuilder::new(&term.regex())
        .case_insensitive(term.ignore_case)
        .build()?)
}

/// The SQL condition on `items i` that keeps the items that can hold `term`, with its argument
///
/// A literal of 3 or more characters goes to the trigram index, a shorter one to `instr`. None for a term without a
/// literal. The index and `instr` ignore case, so the caller confirms with the regex of the term
fn prefilter(term: &Pattern) -> Option<(&'static str, String)> {
    let run = literal(&term.regex());
    if run.is_empty() {
        None
    } else if run.chars().count() >= 3 {
        Some((
            "i.id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)",
            format!("\"{}\"", run.replace('"', "\"\"")),
        ))
    } else {
        Some(("instr(lower(i.text), lower(?)) > 0", run))
    }
}

/// The longest run of plain characters that every match of the regex `source` holds, empty for none
///
/// A group or an alternation gives none, a character before `*`, `?` or `{` is dropped, a `+` ends the run
fn literal(source: &str) -> String {
    let (mut best, mut run) = (String::new(), String::new());
    let mut chars = source.chars();
    while let Some(c) = chars.next() {
        match c {
            '|' | '(' => return String::new(),
            '\\' => match chars.next() {
                Some(e) if !e.is_alphanumeric() => {
                    run.push(e);
                    continue;
                }
                _ => {}
            },
            '[' => {
                let mut escaped = false;
                for c in chars.by_ref() {
                    match c {
                        '\\' if !escaped => escaped = true,
                        ']' if !escaped => break,
                        _ => escaped = false,
                    }
                }
            }
            '*' | '?' | '{' => {
                run.pop();
                if c == '{' {
                    chars.by_ref().find(|c| *c == '}');
                }
            }
            '.' | '^' | '$' | ')' | '+' => {}
            _ => {
                run.push(c);
                continue;
            }
        }
        if run.chars().count() > best.chars().count() {
            best = std::mem::take(&mut run);
        }
        run.clear();
    }
    if run.chars().count() > best.chars().count() {
        best = run;
    }
    best
}

/// `text` with the characters that `LIKE` treats as wildcards escaped by a backslash
fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// A node from a row of `NODE_COLUMNS`
fn node_from(row: &Row) -> rusqlite::Result<Node> {
    Ok(Node {
        id: row.get(0)?,
        session: row.get(1)?,
        parent: row.get(2)?,
        kind: row.get(3)?,
        provider: row.get(4)?,
        project: row.get(5)?,
        cwd: row.get(6)?,
        title: row.get(7)?,
        first_prompt: row.get(8)?,
        model: row.get(9)?,
        effort: row.get(10)?,
        state: row.get(11)?,
        start: row.get(12)?,
        last: row.get(13)?,
        tokens: Tokens {
            input: row.get::<_, i64>(14)? as u64,
            output: row.get::<_, i64>(15)? as u64,
            cache_read: row.get::<_, i64>(16)? as u64,
            cache_write: row.get::<_, i64>(17)? as u64,
        },
        tools: row.get::<_, i64>(18)? as u64,
        edited: row.get::<_, i64>(19)? as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_of_a_regex_is_a_run_every_match_holds() {
        assert_eq!(literal("snapshot"), "snapshot");
        assert_eq!(literal("sn.pshot"), "pshot");
        assert_eq!(literal("ab+c"), "ab");
        assert_eq!(literal("abc?d"), "ab");
        assert_eq!(literal("ab{2}cdef"), "cdef");
        assert_eq!(literal("foo\\(bar"), "foo(bar");
        assert_eq!(literal("[a-z]xyz\\d"), "xyz");
        assert_eq!(literal("(ab)c"), "");
        assert_eq!(literal("a|b"), "");
        assert_eq!(literal("^$"), "");
    }
}
