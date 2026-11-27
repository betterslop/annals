//! SQLite store of nodes and items with full-text search
//!
//! One writer, any number of readers; every thread opens its own `Store`

mod read;
mod schema;
mod write;

pub use read::Order;

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::core::event::{ItemKind, Source, Tokens};

/// One tracked session file
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub provider: String,
    pub size: u64,
    pub mtime: i64,
    pub offset: u64,
    pub parser_version: u32,
}

/// One node of the session tree; times are unix milliseconds
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub session: String,
    pub parent: Option<String>,
    pub kind: String,
    pub provider: String,
    pub project: String,
    pub cwd: String,
    pub title: String,
    pub first_prompt: String,
    pub model: String,
    pub effort: String,
    pub state: String,
    pub start: i64,
    pub last: i64,
    pub tokens: Tokens,
    pub tools: u64,
    pub edited: u64,
}

/// One stored item; the full text lives in the source file at `source`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemRow {
    pub node: String,
    pub seq: u64,
    pub at: Option<i64>,
    pub kind: ItemKind,
    pub name: String,
    pub line: String,
    pub source: Source,
}

/// One full-text match
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub node: String,
    pub seq: u64,
}

/// A connection to the store
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open the store at `path`, creating or recreating it when the schema version differs
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        schema::migrate(&conn)?;
        Ok(Self { conn })
    }
}

/// Unix milliseconds of a time, 0 before the epoch
pub fn millis(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::event::Item;
    use crate::util::query_terms;
    use bs_tui_common::query::{self, Pattern};
    use std::path::PathBuf;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sub/store.db")).unwrap();
        (dir, store)
    }

    fn node(id: &str, session: &str, parent: Option<&str>, provider: &str, start: i64) -> Node {
        Node {
            id: id.into(),
            session: session.into(),
            parent: parent.map(String::from),
            kind: "session".into(),
            provider: provider.into(),
            title: format!("title {id}"),
            start,
            last: start + 1,
            tokens: Tokens {
                input: 1,
                output: 2,
                cache_read: 3,
                cache_write: 4,
            },
            tools: 5,
            edited: 6,
            ..Node::default()
        }
    }

    fn item(node: &str, seq: u64, text: &str) -> Item {
        Item {
            node: node.into(),
            seq,
            at: Some(UNIX_EPOCH + Duration::from_millis(1500)),
            kind: ItemKind::Prompt,
            name: String::new(),
            line: format!("line {seq}"),
            text: text.into(),
            source: Source {
                file: PathBuf::from("a.jsonl"),
                offset: seq * 10,
            },
        }
    }

    #[test]
    fn nodes_upsert_and_page_newest_first() {
        let (_dir, mut store) = store();
        let mut a = node("a", "a", None, "claude", 100);
        store
            .upsert_nodes(&[
                a.clone(),
                node("b", "b", None, "claude", 300),
                node("a1", "a", Some("a"), "claude", 150),
            ])
            .unwrap();
        a.title = "changed".into();
        store.upsert_nodes(std::slice::from_ref(&a)).unwrap();
        let page = store.sessions_page(1, 1, Order::Start).unwrap();
        assert_eq!(page, vec![a.clone()]);
        let ids: Vec<_> = store
            .sessions_page(10, 0, Order::Start)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(ids, ["b", "a"]);
        let ids: Vec<_> = store.session_nodes("a").unwrap().into_iter().map(|n| n.id).collect();
        assert_eq!(ids, ["a", "a1"]);
    }

    #[test]
    fn pages_follow_the_order() {
        let (_dir, mut store) = store();
        let mut nodes = vec![
            node("a", "a", None, "claude", 100),
            node("b", "b", None, "claude", 300),
            node("c", "c", None, "claude", 200),
            node("a1", "a", Some("a"), "claude", 150),
        ];
        nodes[0].last = 900;
        nodes[1].last = 301;
        nodes[2].last = 201;
        nodes[3].last = 150;
        nodes[1].tokens.output = 5;
        nodes[2].tokens.input = 5;
        nodes[0].tokens.input = 1;
        nodes[3].tokens.cache_read = 7;
        store.upsert_nodes(&nodes).unwrap();
        let ids = |order, limit, offset| -> Vec<String> {
            store
                .sessions_page(limit, offset, order)
                .unwrap()
                .into_iter()
                .map(|n| n.id)
                .collect()
        };
        assert_eq!(ids(Order::Start, 10, 0), ["b", "c", "a"]);
        assert_eq!(ids(Order::Last, 10, 0), ["a", "b", "c"]);
        assert_eq!(ids(Order::Tokens, 10, 0), ["a", "c", "b"]);
        assert_eq!(ids(Order::Tokens, 1, 1), ["c"]);
        for order in [Order::Start, Order::Last, Order::Tokens] {
            let mut by_key: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|s| (order.key(&store.session_nodes(s).unwrap()), s.to_string()))
                .collect();
            by_key.sort_by(|x, y| y.cmp(x));
            let sorted: Vec<String> = by_key.into_iter().map(|(_, s)| s).collect();
            assert_eq!(ids(order, 10, 0), sorted, "{order:?}");
        }
    }

    #[test]
    fn scores_rank_sessions_by_the_best_item() {
        let (_dir, mut store) = store();
        store
            .upsert_nodes(&[
                node("a", "a", None, "claude", 1),
                node("b", "b", None, "claude", 2),
                node("b1", "b", Some("b"), "claude", 3),
            ])
            .unwrap();
        store
            .append_items(&[
                item("a", 0, "needle needle needle"),
                item("a", 1, "filler words around"),
                item("b1", 0, "one needle in a long line of other filler words"),
                item("b", 0, "unrelated"),
            ])
            .unwrap();
        let mut terms = Vec::new();
        query_terms(&query::parse("needle", &[], true).unwrap(), &mut terms);
        let scores = store.session_scores(&terms).unwrap();
        assert!(scores["a"] > scores["b"] && scores["b"] > 0.0, "{scores:?}");
        assert_eq!(scores.len(), 2);
    }

    #[test]
    fn items_append_idempotently_and_search() {
        let (_dir, mut store) = store();
        store
            .append_items(&[
                item("a", 0, "alpha needle"),
                item("a", 1, "beta"),
                item("b", 0, "needle too"),
            ])
            .unwrap();
        store.append_items(&[item("a", 0, "alpha needle")]).unwrap();
        let rows = store.node_items("a").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].at, Some(1500));
        assert_eq!(rows[1].source.offset, 10);
        let hits = store.search("needle", &[], None, 10).unwrap();
        assert_eq!(hits.len(), 2);
        let only = store.search("needle", &[], Some(&["b".to_string()]), 10).unwrap();
        assert_eq!(
            only,
            vec![Hit {
                node: "b".into(),
                seq: 0
            }]
        );
        store.append_items(&[item("a", 0, "replaced")]).unwrap();
        assert_eq!(store.search("needle", &[], None, 10).unwrap().len(), 1);
        assert_eq!(store.search("replaced", &[], None, 10).unwrap().len(), 1);
    }

    /// The pattern of a text term, smart case on
    fn term(text: &str) -> Pattern {
        let mut terms = Vec::new();
        query_terms(&query::parse(text, &[], true).unwrap(), &mut terms);
        terms.remove(0)
    }

    /// The `(node, seq)` of the items that match the filter `text`
    fn found(store: &Store, text: &str) -> Vec<(String, u64)> {
        let hits = store.search(text, &[], None, 10).unwrap();
        hits.into_iter().map(|h| (h.node, h.seq)).collect()
    }

    #[test]
    fn search_nodes_gives_the_first_item_per_node_and_survives_odd_text() {
        let (_dir, mut store) = store();
        store
            .append_items(&[
                item("a", 0, "alpha"),
                item("a", 1, "needle needle"),
                item("a", 2, "needle"),
                item("b", 0, "needles"),
            ])
            .unwrap();
        let hits = store.search_nodes(&term("need"), 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            (hits[0].0.node.as_str(), hits[0].0.seq, hits[0].1.as_str()),
            ("a", 1, "need")
        );
        for text in ["\"", "a\"b", "NEAR(", "-", "x AND", "*", "(", "", "col:x"] {
            assert!(store.search(text, &[], None, 10).is_ok(), "{text}");
        }
    }

    #[test]
    fn search_matches_substrings_phrases_and_short_terms() {
        let (_dir, mut store) = store();
        store
            .append_items(&[
                item("a", 0, "take a snapshot now"),
                item("a", 1, "x foo bar y"),
                item("a", 2, "bar foo"),
                item("a", 3, "grab ab here"),
                item("a", 4, "100% sure_thing"),
                item("a", 5, "foo alone"),
            ])
            .unwrap();
        assert_eq!(found(&store, "napshot"), [("a".into(), 0)]);
        assert_eq!(found(&store, "SNAP"), []);
        assert_eq!(found(&store, "\"foo bar\""), [("a".into(), 1)]);
        assert_eq!(found(&store, "ab"), [("a".into(), 3)]);
        assert_eq!(found(&store, "%"), [("a".into(), 4)]);
        assert_eq!(found(&store, "e_t"), [("a".into(), 4)]);
        assert_eq!(found(&store, "foo -bar"), [("a".into(), 5)]);
        assert_eq!(found(&store, "foo NOT bar"), [("a".into(), 5)]);
        assert_eq!(found(&store, "foo !bar"), [("a".into(), 5)]);
    }

    #[test]
    fn search_applies_regexes_and_anchors_to_the_whole_text() {
        let (_dir, mut store) = store();
        store
            .append_items(&[
                item("a", 0, "take a snapshot now"),
                item("a", 1, "first line\nfoo starts here"),
                item("a", 2, "foo starts here"),
                item("a", 3, "ends with bar"),
                item("a", 4, "one two"),
            ])
            .unwrap();
        assert_eq!(found(&store, "/sn.p/"), [("a".into(), 0)]);
        assert_eq!(found(&store, "/sn.p/ now"), [("a".into(), 0)]);
        assert_eq!(found(&store, "^foo"), [("a".into(), 2)]);
        assert_eq!(found(&store, "bar$"), [("a".into(), 3)]);
        assert_eq!(found(&store, "/(one|snap)/"), [("a".into(), 0), ("a".into(), 4)]);
        assert_eq!(found(&store, "/^$/"), []);
        assert_eq!(found(&store, "one OR bar$"), [("a".into(), 3), ("a".into(), 4)]);
        assert!(store.search("/[/", &[], None, 10).is_err());
    }

    #[test]
    fn file_offsets_round_trip_and_provider_reset_clears_data() {
        let (_dir, mut store) = store();
        let file = FileRow {
            path: "a.jsonl".into(),
            provider: "claude".into(),
            size: 9,
            mtime: 8,
            offset: 7,
            parser_version: 1,
        };
        store.set_file(&file).unwrap();
        assert_eq!(store.file("a.jsonl").unwrap(), Some(file.clone()));
        let other = FileRow {
            path: "b".into(),
            provider: "codex".into(),
            ..file.clone()
        };
        store.set_file(&other).unwrap();
        store
            .upsert_nodes(&[node("a", "a", None, "claude", 1), node("c", "c", None, "codex", 2)])
            .unwrap();
        store
            .append_items(&[item("a", 0, "needle"), item("c", 0, "needle")])
            .unwrap();
        store.delete_provider("claude").unwrap();
        assert_eq!(store.file("a.jsonl").unwrap(), None);
        assert_eq!(store.file("b").unwrap(), Some(other));
        assert!(store.node_items("a").unwrap().is_empty());
        assert_eq!(store.search("needle", &[], None, 10).unwrap().len(), 1);
        assert_eq!(store.sessions_page(10, 0, Order::Start).unwrap().len(), 1);
    }

    #[test]
    fn reader_connection_sees_writes_and_version_mismatch_recreates() {
        let (dir, mut store) = store();
        let path = dir.path().join("sub/store.db");
        store.upsert_nodes(&[node("a", "a", None, "claude", 1)]).unwrap();
        let reader = Store::open(&path).unwrap();
        assert_eq!(reader.sessions_page(10, 0, Order::Start).unwrap().len(), 1);
        store.conn.pragma_update(None, "user_version", 0).unwrap();
        let fresh = Store::open(&path).unwrap();
        assert!(fresh.sessions_page(10, 0, Order::Start).unwrap().is_empty());
    }
}
