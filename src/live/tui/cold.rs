//! Cold sessions: store pages below the hot sessions, the items of the selected cold session and the search
//!
//! A reader thread with its own `Store` answers every request. A newer request replaces an older one of the same
//! kind, and a response with an old generation is ignored

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use annals::core::adapters::adapter;
use annals::core::event::{Event, ItemKind};
use annals::store::{Hit, ItemRow, Node as StoreNode, Order, Store};
use annals::util::{FIELDS, query_terms};
use bs_tui_common::list;
use bs_tui_common::notice::Notice;
use bs_tui_common::picker::{Pick, Picker};
use bs_tui_common::query::{self, Filter};
use crossbeam_channel::{Receiver, Sender, unbounded};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::item::{Output, Source};
use super::{App, Node, Rec, draw};
use crate::app::AppEvent;
use crate::live::model::{Agent, Session, State, Turn, nest};

/// The start of a provider term of the filter
const PROVIDER_TERM: &str = "provider:";

/// How many sessions one store page holds
pub(super) const PAGE: usize = 100;

/// How many rows before the end of the list the next page is requested
const EDGE: usize = 3;

/// How many of the newest items of a cold session are loaded
const ITEMS_MAX: usize = 200;

/// How many items around a hit a cold session loads; at most the items the merged conversation keeps
const HIT_WINDOW: usize = 40;

/// How many sessions a search returns
const FOUND_MAX: usize = 500;

/// How many nodes the full-text search of one word returns
const HITS_MAX: usize = 5000;

/// How the sessions are ordered, within the hot sessions and within the stored ones
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Sort {
    /// Active sessions first, then the most recently touched session first. The default
    #[default]
    Active,
    /// Newest start first
    Start,
    /// Newest activity first
    Last,
    /// Most tokens first
    Tokens,
    /// Most tool calls first
    Tools,
    /// Longest run first
    Duration,
    /// Provider name A-Z
    Provider,
    /// Project folder name A-Z
    Project,
    /// Main model name A-Z
    Model,
    /// Best full-text score first, only while a text search is on
    Relevance,
}

impl Sort {
    /// The orders in the order the `Ctrl-S` picker lists them
    pub(super) const ALL: [Sort; 10] = [
        Sort::Active,
        Sort::Start,
        Sort::Last,
        Sort::Tokens,
        Sort::Tools,
        Sort::Duration,
        Sort::Provider,
        Sort::Project,
        Sort::Model,
        Sort::Relevance,
    ];

    /// The name of the order, as the status bar shows it
    pub(super) fn label(self) -> &'static str {
        match self {
            Sort::Active => "active",
            Sort::Start => "start",
            Sort::Last => "last",
            Sort::Tokens => "tokens",
            Sort::Tools => "tool calls",
            Sort::Duration => "duration",
            Sort::Provider => "provider",
            Sort::Project => "project",
            Sort::Model => "model",
            Sort::Relevance => "relevance",
        }
    }

    /// The order of the store pages; relevance has none and pages by start
    fn order(self) -> Order {
        match self {
            Sort::Last => Order::Last,
            Sort::Tokens => Order::Tokens,
            Sort::Tools => Order::Tools,
            Sort::Duration => Order::Duration,
            Sort::Provider => Order::Provider,
            Sort::Project => Order::Project,
            Sort::Model => Order::Model,
            Sort::Active | Sort::Start | Sort::Relevance => Order::Start,
        }
    }
}

/// What the app asks the reader thread for
pub(super) enum Request {
    /// The page of root sessions that starts at `offset`, in the order `sort`
    Page { req: u64, offset: usize, sort: Sort },
    /// The items of every node of `session`, around the item `hit` (node and item id) when it is set
    ///
    /// With `seek`, the filter text and the node a row selects, and no `hit`, the reader finds the first hit itself
    Items {
        req: u64,
        session: String,
        hit: Option<(String, String)>,
        seek: Option<(String, Option<String>)>,
    },
    /// The sessions that match the filter `text`, in the order `sort`
    Search { req: u64, text: String, sort: Sort },
    /// The items of `session`, with its subagents and workflows, that match the words of `text`
    Within { req: u64, session: String, text: String },
}

/// What a search found
struct Matches {
    sessions: Vec<Session>,
    nodes: Vec<String>,
    first: Option<(String, String)>,
}

/// The channel to the reader thread
pub(super) struct Reader {
    tx: Sender<Request>,
    path: PathBuf,
}

/// The newest time of any agent of the session
fn session_last(s: &Session) -> Option<SystemTime> {
    s.all_agents().filter_map(|a| a.last.or(a.start)).max()
}

/// The tokens of every agent of the session, summed
fn session_tokens(s: &Session) -> u64 {
    s.all_agents()
        .map(|a| a.tokens.input + a.tokens.output + a.tokens.cache_read + a.tokens.cache_write)
        .sum()
}

/// The sort key of the text orders of a hot session: provider, project folder name or main model, lowercase
fn session_text(sort: Sort, s: &Session) -> String {
    match sort {
        Sort::Provider => s.provider.to_ascii_lowercase(),
        Sort::Project => {
            let path = if s.cwd.is_empty() { &s.project } else { &s.cwd };
            path.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        }
        _ => s.main.as_ref().map_or(String::new(), |a| a.model.to_ascii_lowercase()),
    }
}

/// The start of the main agent of the session
fn session_start(s: &Session) -> Option<SystemTime> {
    s.main.as_ref().and_then(|a| a.start)
}

/// A time from unix milliseconds, none for 0
fn time(ms: i64) -> Option<SystemTime> {
    (ms > 0).then(|| UNIX_EPOCH + Duration::from_millis(ms as u64))
}

/// The last part of a path-like project, else the project
fn label(project: &str) -> String {
    Path::new(project)
        .file_name()
        .map_or_else(|| project.to_string(), |n| n.to_string_lossy().into_owned())
}

/// An agent of a cold node: done, or an error when the store says so
fn agent(n: &StoreNode, kind: &str, short: usize) -> Agent {
    Agent {
        id: n.id.clone(),
        label: if n.title.is_empty() {
            n.id.clone()
        } else {
            n.title.clone()
        },
        kind: kind.to_string(),
        model: n.model.clone(),
        effort: n.effort.clone(),
        phase: String::new(),
        state: if n.state == State::Error.label() {
            State::Error
        } else {
            State::Done
        },
        start: time(n.start),
        last: time(n.last),
        runs: 1,
        run_start: time(n.start),
        tools: BTreeMap::new(),
        edited: Vec::new(),
        commands: Vec::new(),
        last_action: String::new(),
        recent: Vec::new(),
        tokens: n.tokens,
        last_call: None,
        cache_ttl: None,
        speed: Vec::new(),
        speed_at: Vec::new(),
        result: String::new(),
        path: PathBuf::new(),
        tool_use: String::new(),
        short,
        stored: Some((n.tools as u32, n.edited as u32)),
        parent: n.parent.clone().unwrap_or_default(),
        depth: 0,
    }
}

/// A session from its root node and every node of the session
///
/// Subagents and workflow agents are plain agents, newest first within each level, a subagent after its parent.
/// The items load when the session is selected
fn session(root: &StoreNode, nodes: &[StoreNode]) -> Session {
    let mut agents: Vec<Agent> = nodes
        .iter()
        .filter(|n| n.parent.is_some())
        .enumerate()
        .map(|(i, n)| agent(n, &n.kind, i + 1))
        .collect();
    agents.reverse();
    let agents = nest(agents);
    Session {
        id: root.id.clone(),
        provider: root.provider.clone(),
        project: root.project.clone(),
        label: if root.cwd.is_empty() {
            label(&root.project)
        } else {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            crate::live::scan::project_label(&root.cwd, home.as_deref())
        },
        title: if root.title.is_empty() {
            root.first_prompt.clone()
        } else {
            root.title.clone()
        },
        cwd: root.cwd.clone(),
        main: Some(agent(root, "main", 0)),
        runs: Vec::new(),
        agents,
    }
}

/// The id a cold item carries in place of a row id: the provider, the source offset and the place among the
/// items of the same offset
fn cold_id(provider: &str, offset: u64, nth: usize) -> String {
    format!("cold:{provider}:{offset}:{nth}")
}

/// The provider, the offset and the place of a cold item id
fn parse_id(id: &str) -> Option<(&str, u64, usize)> {
    let mut parts = id.strip_prefix("cold:")?.splitn(3, ':');
    Some((parts.next()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The ids of the items of a node, in row order
fn ids(provider: &str, rows: &[ItemRow]) -> Vec<String> {
    let mut seen: HashMap<u64, usize> = HashMap::new();
    rows.iter()
        .map(|r| {
            let nth = seen.entry(r.source.offset).or_default();
            let id = cold_id(provider, r.source.offset, *nth);
            *nth += 1;
            id
        })
        .collect()
}

/// The id of an item
pub(super) fn turn_id(turn: &Turn) -> &str {
    match turn {
        Turn::Prompt { uuid, .. } | Turn::Reply { uuid, .. } => uuid,
        Turn::Tool { id, .. } => id,
    }
}

/// The newest `ITEMS_MAX` items of a node as conversation items, oldest first
///
/// With `around`, the id of an item, it is the `HIT_WINDOW` items centred on that item instead
fn turns(provider: &str, rows: &[ItemRow], around: Option<&str>) -> Vec<Turn> {
    let all: Vec<Turn> = rows
        .iter()
        .zip(ids(provider, rows))
        .map(|(r, id)| {
            let at = r.at.and_then(time);
            match r.kind {
                ItemKind::Prompt => Turn::Prompt {
                    uuid: id,
                    text: r.line.clone(),
                    at,
                },
                ItemKind::Reply => Turn::Reply {
                    uuid: id,
                    text: r.line.clone(),
                    at,
                },
                ItemKind::Tool => Turn::Tool {
                    id,
                    name: r.name.clone(),
                    arg: r.line.clone(),
                    done: true,
                    error: false,
                    result: String::new(),
                    at,
                },
            }
        })
        .collect();
    match around.and_then(|id| all.iter().position(|t| turn_id(t) == id)) {
        Some(at) => all
            .into_iter()
            .skip(at.saturating_sub(HIT_WINDOW / 2))
            .take(HIT_WINDOW)
            .collect(),
        None => {
            let skip = all.len().saturating_sub(ITEMS_MAX);
            all.into_iter().skip(skip).collect()
        }
    }
}

/// A page of cold sessions in the order `sort` and how many root rows it read
fn read_page(store: &Store, offset: usize, sort: Sort) -> (Vec<Session>, usize) {
    let roots = store.sessions_page(PAGE, offset, sort.order()).unwrap_or_default();
    let sessions = roots
        .iter()
        .map(|r| session(r, &store.session_nodes(&r.session).unwrap_or_default()))
        .collect();
    (sessions, roots.len())
}

/// The items of every node of a session: the node id, its source file and its items
///
/// With a `hit` (node and item id) in the session, the hit node has the items around the hit and the other nodes none,
/// so that the hit is among the newest items the merged conversation keeps
fn read_items(store: &Store, id: &str, hit: Option<&(String, String)>) -> Vec<(String, PathBuf, Vec<Turn>)> {
    let nodes = store.session_nodes(id).unwrap_or_default();
    let hit = hit.filter(|(node, _)| nodes.iter().any(|n| n.id == *node));
    nodes
        .iter()
        .map(|n| {
            let rows = store.node_items(&n.id).unwrap_or_default();
            let path = rows.first().map(|r| r.source.file.clone()).unwrap_or_default();
            let items = match hit {
                Some((node, turn)) if *node == n.id => turns(&n.provider, &rows, Some(turn)),
                Some(_) => Vec::new(),
                None => turns(&n.provider, &rows, None),
            };
            (n.id.clone(), path, items)
        })
        .collect()
}

/// The id of the item of a hit
fn hit_id(store: &Store, provider: &str, hit: &Hit) -> Option<String> {
    let rows = store.node_items(&hit.node).ok()?;
    let at = rows.iter().position(|r| r.seq == hit.seq)?;
    ids(provider, &rows).into_iter().nth(at)
}

/// The sessions of the whole store that match the filter `text`, in the order `sort`
///
/// Relevance is the summed bm25 of the best item of each text term, a session with no scored item last.
/// A text term matches the node fields or the full text of the node's items. A field term matches the node fields.
/// None for text that is not a valid query
fn read_found(store: &Store, text: &str, sort: Sort) -> Option<Matches> {
    let filter = Filter::new(text, FIELDS, true).ok()??;
    let mut terms = Vec::new();
    query_terms(&query::parse(text, FIELDS, true).ok()?, &mut terms);
    let hits: Vec<Vec<(Hit, String)>> = terms
        .iter()
        .map(|t| store.search_nodes(t, HITS_MAX).unwrap_or_default())
        .collect();
    let owners: Vec<HashMap<&str, &str>> = hits
        .iter()
        .map(|h| h.iter().map(|(h, found)| (h.node.as_str(), found.as_str())).collect())
        .collect();
    let mut groups: HashMap<String, Vec<StoreNode>> = HashMap::new();
    for n in store.nodes().unwrap_or_default() {
        groups.entry(n.session.clone()).or_default().push(n);
    }
    let mut groups: Vec<Vec<StoreNode>> = groups.into_values().collect();
    let scores = if sort == Sort::Relevance {
        store.session_scores(&terms).unwrap_or_default()
    } else {
        HashMap::new()
    };
    let score = |g: &[StoreNode]| g.first().and_then(|n| scores.get(&n.session)).copied().unwrap_or(0.0);
    groups.sort_by(|a, b| {
        score(b)
            .total_cmp(&score(a))
            .then_with(|| sort.order().compare(a, b))
            .then_with(|| Order::Start.key(b).cmp(&Order::Start.key(a)))
            .then_with(|| a[0].session.cmp(&b[0].session))
    });
    let now = SystemTime::now();
    let (mut sessions, mut nodes) = (Vec::new(), Vec::new());
    for group in &groups {
        let Some(root) = group.iter().find(|n| n.parent.is_none()) else {
            continue;
        };
        let s = session(root, group);
        let matched: Vec<String> = s
            .main
            .iter()
            .chain(&s.agents)
            .filter(|a| {
                let found: Vec<String> = owners
                    .iter()
                    .filter_map(|o| o.get(a.id.as_str()).map(|f| f.to_string()))
                    .collect();
                filter.is_match(&Rec {
                    session: &s,
                    run: None,
                    phase: "",
                    agent: a,
                    now,
                    hits: &found,
                })
            })
            .map(|a| a.id.clone())
            .collect();
        if !matched.is_empty() {
            nodes.extend(matched);
            sessions.push(s);
            if sessions.len() == FOUND_MAX {
                break;
            }
        }
    }
    let kept: HashSet<&str> = nodes.iter().map(String::as_str).collect();
    let first = hits
        .iter()
        .flatten()
        .map(|(h, _)| h)
        .find(|h| kept.contains(h.node.as_str()))
        .and_then(|h| {
            let provider = &sessions
                .iter()
                .find(|s| s.all_agents().any(|a| a.id == h.node))?
                .provider;
            Some((h.node.clone(), hit_id(store, provider, h)?))
        });
    let first = first.map(|f| {
        let owner = sessions.iter().find(|s| s.all_agents().any(|a| a.id == f.0));
        owner
            .and_then(|s| read_hits(store, &s.id, text, FIELDS).into_iter().next())
            .unwrap_or(f)
    });
    Some(Matches { sessions, nodes, first })
}

/// The node and item id of every item of `session` whose text matches the filter `text`
fn read_within(store: &Store, session: &str, text: &str) -> Vec<(String, String)> {
    read_hits(store, session, text, &[])
}

/// The node and item id of every item of `session` whose text matches the filter `text`, in time order
///
/// `fields` are the field names the filter knows
fn read_hits(store: &Store, session: &str, text: &str, fields: &[&str]) -> Vec<(String, String)> {
    let nodes = store.session_nodes(session).unwrap_or_default();
    let node_ids: Vec<String> = nodes.iter().map(|n| n.id.clone()).collect();
    let hits = store
        .search(text, fields, Some(&node_ids), HITS_MAX)
        .unwrap_or_default();
    let mut rows: HashMap<(&str, u64), (Option<i64>, String)> = HashMap::new();
    for n in &nodes {
        if hits.iter().any(|h| h.node == n.id) {
            let items = store.node_items(&n.id).unwrap_or_default();
            for (r, id) in items.iter().zip(ids(&n.provider, &items)) {
                rows.insert((n.id.as_str(), r.seq), (r.at, id));
            }
        }
    }
    let mut found: Vec<(Option<i64>, u64, String, String)> = hits
        .iter()
        .filter_map(|h| {
            let (at, id) = rows.get(&(h.node.as_str(), h.seq))?;
            Some((*at, h.seq, h.node.clone(), id.clone()))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, _, node, id)| (node, id)).collect()
}

/// The earliest hit of the filter `text` in `session`, in the node `node` when it is set
fn read_first(store: &Store, session: &str, text: &str, node: Option<&str>) -> Option<(String, String)> {
    read_hits(store, session, text, FIELDS)
        .into_iter()
        .find(|(n, _)| node.is_none_or(|x| n == x))
}

/// Answers requests until the app is gone
///
/// Of the requests that wait, only the newest of each kind runs
fn serve(path: &Path, rx: &Receiver<Request>, tx: &Sender<AppEvent>) {
    let store = Store::open(path).ok();
    for first in rx.iter() {
        let (mut page, mut items, mut search, mut within) = (None, None, None, None);
        for req in std::iter::once(first).chain(rx.try_iter()) {
            match req {
                Request::Page { req, offset, sort } => page = Some((req, offset, sort)),
                Request::Items {
                    req,
                    session,
                    hit,
                    seek,
                } => items = Some((req, session, hit, seek)),
                Request::Search { req, text, sort } => search = Some((req, text, sort)),
                Request::Within { req, session, text } => within = Some((req, session, text)),
            }
        }
        if let Some((req, session, text)) = within {
            let hits = store
                .as_ref()
                .map(|s| read_within(s, &session, &text))
                .unwrap_or_default();
            if tx.send(AppEvent::Within { req, session, hits }).is_err() {
                return;
            }
        }
        if let Some((req, text, sort)) = search
            && let Some(m) = store.as_ref().and_then(|s| read_found(s, &text, sort))
            && tx
                .send(AppEvent::Found {
                    req,
                    sessions: m.sessions,
                    nodes: m.nodes,
                    first: m.first,
                })
                .is_err()
        {
            return;
        }
        if let Some((req, session, hit, seek)) = items {
            let hit = hit.or_else(|| {
                let (text, node) = seek?;
                read_first(store.as_ref()?, &session, &text, node.as_deref())
            });
            let agents = store
                .as_ref()
                .map(|s| read_items(s, &session, hit.as_ref()))
                .unwrap_or_default();
            if tx
                .send(AppEvent::Items {
                    req,
                    session,
                    hit,
                    agents,
                })
                .is_err()
            {
                return;
            }
        }
        if let Some((req, offset, sort)) = page {
            let (sessions, count) = store.as_ref().map_or((Vec::new(), 0), |s| read_page(s, offset, sort));
            if tx.send(AppEvent::Page { req, count, sessions }).is_err() {
                return;
            }
        }
    }
}

/// The full item of a cold `turn`, read from the source file `path` at the stored offset
///
/// None for an item that is not cold. A row that cannot be read leaves the text the store kept
pub(super) fn load(path: &Path, turn: &Turn) -> Option<Source> {
    let (id, name, shown, at) = match turn {
        Turn::Prompt { uuid, text, at } => (uuid, "prompt", text.clone(), *at),
        Turn::Reply { uuid, text, at } => (uuid, "reply", text.clone(), *at),
        Turn::Tool { id, arg, at, .. } => (id, "tool", arg.clone(), *at),
    };
    let (provider, offset, nth) = parse_id(id)?;
    let events = adapter(provider).read(path, offset).map(|(e, _)| e).unwrap_or_default();
    let found = events
        .iter()
        .filter(|e| e.source().offset == offset && matches!(e, Event::Message { .. } | Event::ToolCall { .. }))
        .nth(nth);
    Some(match found {
        Some(Event::Message { text, at, .. }) => Source::Text {
            name,
            text: text.clone(),
            at: *at,
        },
        Some(Event::ToolCall {
            id, name, input, at, ..
        }) => {
            let output = events.iter().find_map(|e| match e {
                Event::ToolResult {
                    id: result,
                    text,
                    ok,
                    at,
                    ..
                } if result == id => Some(Output {
                    text: text.clone(),
                    error: !ok,
                    at: *at,
                }),
                _ => None,
            });
            Source::Tool {
                name: name.clone(),
                input: serde_json::from_str(input).unwrap_or_else(|_| Value::String(input.clone())),
                output: Some(output.unwrap_or(Output {
                    text: String::new(),
                    error: false,
                    at: None,
                })),
                at: *at,
            }
        }
        _ => Source::Text { name, text: shown, at },
    })
}

impl App {
    /// Starts the reader thread on the store at `path` and asks for the first page
    ///
    /// Responses arrive on `tx` as `AppEvent::Page` and `AppEvent::Items`
    pub(crate) fn attach_store(&mut self, path: PathBuf, tx: Sender<AppEvent>) {
        let (rtx, rx) = unbounded();
        let store = path.clone();
        thread::spawn(move || serve(&store, &rx, &tx));
        self.reader = Some(Reader { tx: rtx, path });
        self.request_page();
    }

    /// Asks for the next page of sessions; a response to an older request is ignored from now on
    fn request_page(&mut self) {
        let Some(reader) = &self.reader else { return };
        self.page_req += 1;
        self.paging = true;
        let _ = reader.tx.send(Request::Page {
            req: self.page_req,
            offset: self.store_offset,
            sort: self.sort,
        });
    }

    /// Appends a page of cold sessions that is the answer to the newest request
    ///
    /// A session that is already in the list is skipped. A page shorter than `PAGE` ends the paging until the next
    /// key or snapshot
    pub(super) fn page(&mut self, req: u64, count: usize, sessions: Vec<Session>) {
        if req != self.page_req {
            return;
        }
        self.paging = false;
        self.exhausted = count < PAGE;
        self.store_offset += count;
        let known: BTreeSet<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
        for s in &sessions {
            self.extra.remove(&s.id);
        }
        self.sessions
            .extend(sessions.into_iter().filter(|s| !known.contains(&s.id)));
        self.rebuild();
    }

    /// Asks the reader for the sessions that match the filter, or drops the store matches when the filter is off
    ///
    /// A response to an older request is ignored from now on
    pub(super) fn search(&mut self) {
        self.search_req += 1;
        self.hit = None;
        if self.filter.active() {
            if let Some(reader) = &self.reader {
                let _ = reader.tx.send(Request::Search {
                    req: self.search_req,
                    text: self.filter.text(),
                    sort: self.sort,
                });
            }
            return;
        }
        self.found.clear();
        self.answer.clear();
        self.drop_extra();
    }

    /// Asks the reader for the items of the selected cold session that match the pane search
    ///
    /// A response to an older request is ignored from now on. A hot session is matched in memory, so it asks nothing
    pub(super) fn find_in_pane(&mut self) {
        self.pane_req += 1;
        self.pane_found.clear();
        let Some(si) = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.node.session()) else {
            return;
        };
        if si < self.hot || !self.pane_search.active() {
            return;
        }
        if let Some(reader) = &self.reader {
            let _ = reader.tx.send(Request::Within {
                req: self.pane_req,
                session: self.sessions[si].id.clone(),
                text: self.pane_search.text(),
            });
        }
    }

    /// Takes the hits of the answer to the newest pane search and jumps to the first one unless the box still types
    pub(super) fn within(&mut self, req: u64, session: &str, hits: Vec<(String, String)>) {
        let selected = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.node.session());
        if req != self.pane_req || selected.is_none_or(|si| self.sessions[si].id != session) {
            return;
        }
        self.pane_found = hits;
        if !self.pane_search.typing() {
            self.jump_hit(None);
        }
    }

    /// Puts the cold sessions the search found in the order of the answer, ahead of those it did not find
    fn sort_cold(&mut self) {
        let at = |s: &Session| self.answer.iter().position(|id| *id == s.id).unwrap_or(usize::MAX);
        let mut cold = self.sessions.split_off(self.hot);
        cold.sort_by_key(at);
        self.sessions.extend(cold);
    }

    /// Puts the hot sessions in the order `sort` names: the scan order for start, else by the key, ties in scan order
    ///
    /// Relevance follows the answer of the last search
    pub(super) fn sort_hot(&mut self) {
        // Index the scan order and the answer once, so each comparison is a hash lookup
        let index = |ids: &[String]| -> HashMap<String, usize> {
            ids.iter().enumerate().map(|(i, id)| (id.clone(), i)).collect()
        };
        let scan = index(&self.base);
        let answer = index(&self.answer);
        let hot = &mut self.sessions[..self.hot];
        let base = |s: &Session| scan.get(&s.id).copied().unwrap_or(usize::MAX);
        match self.sort {
            Sort::Start => hot.sort_by_key(base),
            Sort::Active => hot.sort_by_key(|s| (!s.working(), Reverse(session_last(s)), base(s))),
            Sort::Last => hot.sort_by_key(|s| (Reverse(session_last(s)), base(s))),
            Sort::Tokens => hot.sort_by_key(|s| (Reverse(session_tokens(s)), base(s))),
            Sort::Tools => hot.sort_by_key(|s| (Reverse(s.main.as_ref().map_or(0, Agent::tool_count)), base(s))),
            Sort::Duration => hot.sort_by_key(|s| {
                let run = s.main.as_ref().and_then(|a| a.last?.duration_since(a.start?).ok());
                (Reverse(run), base(s))
            }),
            Sort::Provider | Sort::Project | Sort::Model => {
                hot.sort_by_key(|s| (session_text(self.sort, s), Reverse(session_start(s)), base(s)))
            }
            Sort::Relevance => hot.sort_by_key(|s| (answer.get(&s.id).copied().unwrap_or(usize::MAX), base(s))),
        }
    }

    /// Is a text term in the filter, so that a search can score sessions
    pub(super) fn searching(&self) -> bool {
        let mut terms = Vec::new();
        if let Ok(q) = query::parse(&self.filter.text(), FIELDS, true) {
            query_terms(&q, &mut terms);
        }
        self.filter.active() && !terms.is_empty()
    }

    /// Orders the sessions by `sort`: the hot ones now, the stored ones from a new first page and, with a filter, a new search
    ///
    /// The stored sessions load again, because their order changed. The selection stays on its row by key when the row stays
    pub(super) fn set_sort(&mut self, sort: Sort) {
        self.sort = sort;
        self.sort_hot();
        self.extra.clear();
        self.sessions.truncate(self.hot);
        self.items_for = None;
        self.store_offset = 0;
        self.exhausted = false;
        self.request_page();
        if self.filter.active() {
            self.search();
        }
        self.rebuild();
        list::clamp(&mut self.sel, self.rows.len());
        self.fix_offset();
    }

    /// Opens the sort picker on the current order; relevance is listed only while a text search is on
    pub(super) fn open_sort(&mut self) {
        let orders: Vec<Sort> = Sort::ALL
            .into_iter()
            .filter(|s| *s != Sort::Relevance || self.searching())
            .collect();
        let items = orders.iter().map(|s| s.label().to_string()).collect();
        let at = orders.iter().position(|s| *s == self.sort).unwrap_or(0);
        let mut picker = Picker::new("Sort", items, at);
        picker.key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        self.sort_picker = Some((picker, orders));
    }

    /// Passes a key to the open sort picker: `Enter` applies the order, `Esc` closes and keeps the old one
    pub(super) fn sort_key(&mut self, k: &KeyEvent) {
        let Some((picker, orders)) = &mut self.sort_picker else {
            return;
        };
        match picker.key(k) {
            Pick::Open => {}
            Pick::Closed | Pick::Picked(None) => self.sort_picker = None,
            Pick::Picked(Some(i)) => {
                let next = orders[i];
                self.sort_picker = None;
                self.set_sort(next);
                self.notice = Some(Notice::info(format!("sort: {}", next.label())));
            }
        }
    }

    /// Opens the provider picker: `all providers`, then each provider of the store and of the loaded sessions
    ///
    /// The `provider:` term of the filter text, when it names a listed provider, is preselected
    pub(super) fn open_provider(&mut self) {
        self.filter.close_completion();
        let mut names: Vec<String> = self.sessions.iter().map(|s| s.provider.clone()).collect();
        if let Some(reader) = &self.reader {
            names.extend(
                Store::open(&reader.path)
                    .and_then(|s| s.providers())
                    .unwrap_or_default(),
            );
        }
        names.sort();
        names.dedup();
        let current = self
            .filter
            .text()
            .split_whitespace()
            .find_map(|t| t.strip_prefix(PROVIDER_TERM).map(str::to_owned));
        let at = names
            .iter()
            .position(|n| Some(n) == current.as_ref())
            .map_or(0, |i| i + 1);
        let items = std::iter::once("all providers".to_string())
            .chain(names.iter().cloned())
            .collect();
        let mut picker = Picker::new("Provider", items, at);
        picker.key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        self.provider_picker = Some((picker, names));
    }

    /// Passes a key to the open provider picker: `Enter` sets the `provider:` term, `Esc` closes and changes nothing
    pub(super) fn provider_key(&mut self, k: &KeyEvent) {
        let Some((picker, names)) = &mut self.provider_picker else {
            return;
        };
        match picker.key(k) {
            Pick::Open => {}
            Pick::Closed | Pick::Picked(None) => self.provider_picker = None,
            Pick::Picked(Some(i)) => {
                let pick = i.checked_sub(1).map(|i| names[i].clone());
                self.provider_picker = None;
                self.set_provider(pick.as_deref());
            }
        }
    }

    /// Replaces the `provider:` terms of the filter text by `provider:<name>`, or by none for `None`, and keeps the rest
    fn set_provider(&mut self, name: Option<&str>) {
        let typing = self.filter.typing();
        let text = self.filter.text();
        let mut terms: Vec<String> = text
            .split_whitespace()
            .filter(|t| !t.trim_start_matches('-').starts_with(PROVIDER_TERM))
            .map(str::to_owned)
            .collect();
        terms.extend(name.map(|n| format!("{PROVIDER_TERM}{n}")));
        self.filter.clear();
        self.start_filter(&terms.join(" "));
        self.filter.close_completion();
        if typing {
            self.filter.start();
        }
    }

    /// Removes the cold sessions that only a search brought in
    fn drop_extra(&mut self) {
        let extra = std::mem::take(&mut self.extra);
        if self.items_for.as_ref().is_some_and(|id| extra.contains(id)) {
            self.items_for = None;
        }
        let cold = self.sessions.split_off(self.hot);
        self.sessions
            .extend(cold.into_iter().filter(|s| !extra.contains(&s.id)));
    }

    /// Takes the sessions of the answer to the newest search, selects the session of the best hit and opens the pane
    /// on its item
    ///
    /// A hot session has no stored item ids, so its pane opens on the first item the filter marks
    pub(super) fn found(
        &mut self,
        req: u64,
        sessions: Vec<Session>,
        nodes: Vec<String>,
        first: Option<(String, String)>,
    ) {
        if req != self.search_req || !self.filter.active() {
            return;
        }
        self.drop_extra();
        self.answer = sessions.iter().map(|s| s.id.clone()).collect();
        let known: BTreeSet<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
        for s in sessions.into_iter().filter(|s| !known.contains(&s.id)) {
            self.extra.insert(s.id.clone());
            self.sessions.push(s);
        }
        self.found = nodes.into_iter().collect();
        self.sort_cold();
        if self.sort == Sort::Relevance {
            self.sort_hot();
        }
        self.rebuild();
        let at = first
            .as_ref()
            .and_then(|(node, _)| self.sessions.iter().position(|s| s.all_agents().any(|a| a.id == *node)));
        let row = at.and_then(|si| self.rows.iter().position(|r| r.node == Node::Session(si)));
        if let Some(i) = row.or_else(|| (!self.rows.is_empty()).then_some(0)) {
            self.select(i);
            self.scroll = 0;
            self.focus_list();
        }
        self.hit = first.filter(|_| at.is_some_and(|si| si >= self.hot));
        if at.is_some_and(|si| si < self.hot)
            && let Some(i) = self.first_mark()
        {
            self.show_hit(i);
        }
        self.place_hit(false);
        let selected = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.node.session());
        if self.hit.is_some()
            && selected.is_some_and(|si| self.items_for.as_deref() == Some(self.sessions[si].id.as_str()))
        {
            self.items_for = None;
        }
    }

    /// The index into the conversation of the earliest item whose drawn text the filter marks
    fn first_mark(&self) -> Option<usize> {
        draw::conversation(self).iter().rposition(|c| {
            let text = match c.turn {
                Turn::Prompt { text, .. } | Turn::Reply { text, .. } => text.clone(),
                Turn::Tool { name, arg, result, .. } => format!("{name} {arg} {result}"),
            };
            !self.filter.highlights(&text).is_empty()
        })
    }

    /// Opens the item pane on the pending hit when the conversation of the selected row holds it
    ///
    /// The hit is dropped once it is placed, or when `loaded` and it is not there
    fn place_hit(&mut self, loaded: bool) {
        let Some((node, turn)) = self.hit.clone() else {
            return;
        };
        let at = draw::conversation(self)
            .iter()
            .position(|c| c.agent.id == node && turn_id(c.turn) == turn);
        if let Some(i) = at {
            self.show_hit(i);
        }
        if at.is_some() || loaded {
            self.hit = None;
        }
    }

    /// Sets the items of the cold session `id` that are the answer to the newest request
    pub(super) fn cold_items(
        &mut self,
        req: u64,
        id: &str,
        hit: Option<(String, String)>,
        agents: Vec<(String, PathBuf, Vec<Turn>)>,
    ) {
        if req != self.items_req || self.items_for.as_deref() != Some(id) {
            return;
        }
        if hit.is_some() {
            self.hit = hit;
        }
        let hot = self.hot;
        if let Some(s) = self.sessions[hot..].iter_mut().find(|s| s.id == id) {
            for (agent, path, turns) in agents {
                if let Some(a) = s.main.iter_mut().chain(s.agents.iter_mut()).find(|a| a.id == agent) {
                    a.path = path;
                    a.recent = turns;
                }
            }
        }
        self.refresh_item();
        self.fix_cursor();
        self.refresh_detail();
        self.place_hit(true);
    }

    /// Asks the reader for what the screen needs: the next page near the bottom, the items of a selected cold session
    pub(super) fn read_more(&mut self) {
        if self.reader.is_none() {
            return;
        }
        let near = self.sel.is_some_and(|s| s + EDGE >= self.rows.len());
        if near && !self.paging && !self.exhausted && !self.filter.active() {
            self.request_page();
        }
        let Some(si) = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.node.session()) else {
            return;
        };
        if si < self.hot || (self.items_for.as_deref() == Some(self.sessions[si].id.as_str()) && !self.seek) {
            return;
        }
        if let Some(old) = self.items_for.take()
            && let Some(s) = self.sessions[self.hot..].iter_mut().find(|s| s.id == old)
        {
            for a in s.main.iter_mut().chain(s.agents.iter_mut()) {
                a.recent = Vec::new();
            }
        }
        let id = self.sessions[si].id.clone();
        let seek = (self.seek && self.hit.is_none() && self.filter.active()).then(|| {
            let node = self.sel.and_then(|i| self.rows.get(i)).and_then(|r| match r.node {
                Node::Session(_) => None,
                node => self.agent_at(node).map(|a| a.id.clone()),
            });
            (self.filter.text(), node)
        });
        self.seek = false;
        self.items_req += 1;
        self.items_for = Some(id.clone());
        if let Some(reader) = &self.reader {
            let _ = reader.tx.send(Request::Items {
                req: self.items_req,
                session: id,
                hit: self.hit.clone(),
                seek,
            });
        }
    }

    /// Goes to the first hit of the search in the selected row
    ///
    /// A hot session opens its first marked item. A cold session reads its first hit from the store on the next
    /// `read_more`, unless the pending hit is still set. While the filter types, only a move that left the text as
    /// it was (`moved`) seeks
    pub(super) fn seek_hit(&mut self, moved: bool) {
        let Some(si) = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.node.session()) else {
            return;
        };
        if !self.filter.active() || (self.filter.typing() && !moved) {
            return;
        }
        if si >= self.hot {
            self.seek = true;
        } else if let Some(i) = self.first_mark() {
            self.show_hit(i);
        }
    }

    /// Previews the hit at conversation index `i`: the cursor on it, in view, the item pane scrolled to its match
    ///
    /// The focus stays where it is
    fn show_hit(&mut self, i: usize) {
        self.open_item(i);
        self.reveal_cursor();
        if let Some(pane) = &mut self.item {
            pane.scroll_to_match(&self.filter);
        }
    }

    /// Is the session at index `si` a cold one
    #[cfg(test)]
    pub(super) fn is_cold(&self, si: usize) -> bool {
        si >= self.hot
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use annals::core::adapters::Adapter;
    use annals::core::adapters::claude::Claude;
    use annals::core::event::Item;
    use annals::core::reduce::SessionFile;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::live::tui::Focus;

    /// The synthetic Claude session of the fixtures
    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/projects/-tmp-demo/aaaaaaaa-0000-4000-8000-000000000001.jsonl")
    }

    /// A root node
    fn root(id: &str, start: i64) -> StoreNode {
        StoreNode {
            id: id.into(),
            session: id.into(),
            kind: "main".into(),
            provider: "claude".into(),
            project: "-tmp-cold".into(),
            title: format!("cold {id}"),
            state: "working".into(),
            start,
            last: start + 1,
            ..StoreNode::default()
        }
    }

    /// A store at `dir` with `count` root sessions; session `s000` holds the items of the fixture file
    fn filled(dir: &Path, count: usize) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        let nodes: Vec<StoreNode> = (0..count)
            .map(|i| root(&format!("s{i:03}"), 1_000_000 - i as i64))
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        let (events, _) = Claude::default().read(&fixture(), 0).unwrap();
        let items: Vec<Item> = SessionFile::default().fold_node("s000", &events);
        store.append_items(&items).unwrap();
        let sub = StoreNode {
            id: "s000-sub".into(),
            parent: Some("s000".into()),
            kind: "agent".into(),
            title: "sub work".into(),
            ..root("s000", 1_000_001)
        };
        store.upsert_nodes(&[sub]).unwrap();
        path
    }

    /// An app with no hot session, a reader on `store` and its channel
    fn attached(store: PathBuf) -> (App, Receiver<AppEvent>) {
        let mut app = App::new(Vec::new(), SystemTime::now());
        app.resize(120, 30);
        let (tx, rx) = unbounded();
        app.attach_store(store, tx);
        (app, rx)
    }

    /// Feeds the next event from the reader to the app
    fn next(app: &mut App, rx: &Receiver<AppEvent>) {
        app.event(rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }

    /// The screen as one string
    fn screen(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
        t.draw(|f| super::super::draw::draw(app, f)).unwrap();
        let buf = t.backend().buffer();
        (0..30)
            .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Hot sessions come first, then the cold page; a cold session that is hot too shows once
    #[test]
    fn cold_rows_follow_hot_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(filled(dir.path(), 3));
        next(&mut app, &rx);
        assert_eq!(app.sessions.len(), 3);
        assert!(
            app.sessions
                .iter()
                .all(|s| s.main.as_ref().unwrap().state == State::Done)
        );
        let hot = app.sessions[1].clone();
        app.set_sessions(vec![hot]);
        let ids: Vec<&str> = app.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s001", "s000", "s002"]);
        assert!(!app.is_cold(0) && app.is_cold(1));
        let s = screen(&app);
        assert!(
            s.contains("cold s001") && s.contains("cold s002") && s.contains("sub work"),
            "{s}"
        );
    }

    /// A cold row shows the tool and edited file counts of the store
    #[test]
    fn cold_row_shows_stored_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        store
            .upsert_nodes(&[StoreNode {
                tools: 32,
                edited: 4,
                ..root("s000", 1_000_000)
            }])
            .unwrap();
        let (mut app, rx) = attached(path);
        next(&mut app, &rx);
        let s = screen(&app);
        assert!(s.contains("32t 4f") && !s.contains("0t 0f"), "{s}");
    }

    /// A cold subagent whose parent is another agent of the session shows indented under it
    #[test]
    fn cold_subagents_nest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        let sub = |id: &str, parent: &str, start: i64| StoreNode {
            id: id.into(),
            parent: Some(parent.into()),
            kind: "agent".into(),
            title: format!("title {id}"),
            start,
            ..root("s000", 0)
        };
        store
            .upsert_nodes(&[
                root("s000", 1_000_000),
                sub("a1", "s000", 1_000_001),
                sub("a2", "a1", 1_000_002),
                sub("a3", "s000", 1_000_003),
            ])
            .unwrap();
        let (mut app, rx) = attached(path);
        next(&mut app, &rx);
        let agents: Vec<_> = app.sessions[0]
            .agents
            .iter()
            .map(|a| (a.id.as_str(), a.depth))
            .collect();
        assert_eq!(agents, [("a3", 0), ("a1", 0), ("a2", 1)]);
        let s = screen(&app);
        let col = |id: &str| s.lines().find(|l| l.contains(id)).and_then(|l| l.find(id)).unwrap();
        assert_eq!(col("title a2"), col("title a1") + 2, "{s}");
    }

    /// At the bottom of a full page the next page loads and appends; a short page ends the paging
    #[test]
    fn paging_appends_the_next_page() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(filled(dir.path(), PAGE + 5));
        next(&mut app, &rx);
        assert_eq!(app.sessions.len(), PAGE);
        assert!(!app.exhausted && !app.paging);
        app.select(app.rows.len() - 1);
        app.event(AppEvent::Tick);
        assert!(app.paging);
        while app.paging {
            next(&mut app, &rx);
        }
        assert_eq!(app.sessions.len(), PAGE + 5);
        assert!(app.exhausted);
        assert_eq!(app.sessions[PAGE + 4].id, format!("s{:03}", PAGE + 4));
    }

    /// A page for an older request changes nothing
    #[test]
    fn stale_page_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(filled(dir.path(), 2));
        next(&mut app, &rx);
        let req = app.page_req;
        app.page(req - 1, PAGE, vec![session(&root("zzz", 1), &[root("zzz", 1)])]);
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.store_offset, 2);
    }

    /// A store file that does not exist yet gives an empty list and no failure
    #[test]
    fn missing_store_gives_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(dir.path().join("none/store.db"));
        next(&mut app, &rx);
        assert!(app.sessions.is_empty() && app.exhausted);
    }

    /// Selecting a cold session loads its items; the item pane shows the full text from the source file
    #[test]
    fn cold_pane_reads_items_from_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(filled(dir.path(), 2));
        next(&mut app, &rx);
        app.select(0);
        app.event(AppEvent::Tick);
        assert!(app.sessions[0].main.as_ref().unwrap().recent.is_empty());
        next(&mut app, &rx);
        let main = app.sessions[0].main.as_ref().unwrap();
        assert!(!main.recent.is_empty());
        assert_eq!(main.path, fixture());
        assert!(screen(&app).contains("┌ Conversation"));
        let prompt = main.recent.iter().find(|t| matches!(t, Turn::Prompt { .. })).unwrap();
        let Some(Source::Text { text: full, .. }) = load(&main.path, prompt) else {
            panic!("not a cold text item");
        };
        let Turn::Prompt { text: shown, .. } = prompt else {
            unreachable!()
        };
        assert!(!full.is_empty() && full.len() >= shown.len());
        app.focus_conversation();
        assert!(app.item.is_some());
        app.select(2);
        app.event(AppEvent::Tick);
        assert!(app.sessions[0].main.as_ref().unwrap().recent.is_empty());
    }

    /// A store for search: two Claude sessions, one with a subagent, and a Codex session
    fn searchable(dir: &Path) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        let sub = StoreNode {
            id: "s1-sub".into(),
            parent: Some("s1".into()),
            kind: "agent".into(),
            title: "helper".into(),
            ..root("s1", 2_000_001)
        };
        let codex = StoreNode {
            provider: "codex".into(),
            project: "-tmp-beta".into(),
            state: "done".into(),
            ..root("s2", 3_000_000)
        };
        store
            .upsert_nodes(&[root("s0", 1_000_000), root("s1", 2_000_000), sub, codex])
            .unwrap();
        let item = |node: &str, seq: u64, text: &str| Item {
            node: node.into(),
            seq,
            at: None,
            kind: annals::core::event::ItemKind::Prompt,
            name: String::new(),
            line: text.into(),
            text: text.into(),
            source: annals::core::event::Source {
                file: PathBuf::from("none.jsonl"),
                offset: seq * 10,
            },
        };
        store
            .append_items(&[
                item("s0", 0, "plain talk"),
                item("s1", 0, "nothing here"),
                item("s1-sub", 0, "first words"),
                item("s1-sub", 1, "the zebra word"),
                item("s2", 0, "zebra again"),
            ])
            .unwrap();
        path
    }

    /// Types `text` into the filter, waits for the answer and applies it
    fn search(app: &mut App, rx: &Receiver<AppEvent>, text: &str) {
        app.filter.clear();
        app.start_filter(text);
        loop {
            let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let found = matches!(ev, AppEvent::Found { .. });
            app.event(ev);
            if found {
                break;
            }
        }
    }

    /// The ids of the session rows
    fn shown(app: &App) -> Vec<String> {
        app.rows
            .iter()
            .filter_map(|r| match r.node {
                Node::Session(si) => Some(app.sessions[si].id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Free text finds cold sessions through the full text, and a hit in a subagent shows its session
    #[test]
    fn free_text_finds_sessions_with_their_parents() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "zebra");
        assert_eq!(shown(&app), ["s2", "s1"]);
        assert!(screen(&app).contains("helper"));
        search(&mut app, &rx, "zebra -again");
        assert_eq!(shown(&app), ["s1"]);
    }

    /// Field terms filter the node fields, and odd characters do not fail
    #[test]
    fn field_terms_filter_and_odd_text_is_safe() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "provider:codex");
        assert_eq!(shown(&app), ["s2"]);
        search(&mut app, &rx, "project:beta");
        assert_eq!(shown(&app), ["s2"]);
        search(&mut app, &rx, "state:done title:s2");
        assert_eq!(shown(&app), ["s2"]);
        search(&mut app, &rx, "\"a:b\" NEAR( ( * -");
        assert!(shown(&app).is_empty());
    }

    /// A cold session row shows its provider tag after the main glyph
    #[test]
    fn cold_row_shows_provider_tag() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "provider:codex");
        let text = screen(&app);
        let row = text.lines().find(|l| l.contains(super::draw::MAIN_GLYPH)).unwrap();
        assert!(
            row.contains(&format!("{} {} ", super::draw::MAIN_GLYPH, super::draw::CODEX_GLYPH)),
            "{row}"
        );
        search(&mut app, &rx, "-provider:codex");
        assert!(screen(&app).contains(&format!("{} {} ", super::draw::MAIN_GLYPH, super::draw::CLAUDE_GLYPH)));
    }

    /// A response to an older search is ignored, and clearing the filter drops the sessions only a search brought
    #[test]
    fn stale_search_is_ignored_and_clear_drops_extras() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        app.start_filter("zebra");
        let req = app.search_req;
        app.found(
            req - 1,
            vec![session(&root("zzz", 1), &[root("zzz", 1)])],
            vec!["zzz".into()],
            None,
        );
        assert!(app.found.is_empty() && app.sessions.iter().all(|s| s.id != "zzz"));
        app.filter.clear();
        app.refilter();
        assert!(app.found.is_empty() && app.extra.is_empty());
        assert_eq!(app.sessions.len(), 3);
    }

    /// The pane opens on the best hit: the session of the subagent that holds the word
    #[test]
    fn pane_cursor_lands_on_the_first_hit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "first");
        next(&mut app, &rx);
        assert_eq!(app.sessions[app.rows[app.sel.unwrap()].node.session()].id, "s1");
        assert_eq!(app.focus, Focus::List);
        let pane = app.item.as_ref().expect("pane open");
        assert_eq!(pane.agent(), "s1-sub");
        assert!(matches!(pane.turn(), Turn::Prompt { text, .. } if text == "first words"));
    }

    /// A store with one session of 120 prompts; `needle` is in prompt 7 only
    fn long(dir: &Path) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        store.upsert_nodes(&[root("L", 1_000_000)]).unwrap();
        let items: Vec<Item> = (0..120)
            .map(|i| Item {
                node: "L".into(),
                seq: i,
                at: None,
                kind: annals::core::event::ItemKind::Prompt,
                name: String::new(),
                line: if i == 7 {
                    "the needle here".into()
                } else {
                    format!("filler {i}")
                },
                text: if i == 7 {
                    "the needle here".into()
                } else {
                    format!("filler {i}")
                },
                source: annals::core::event::Source {
                    file: PathBuf::from("none.jsonl"),
                    offset: i * 10,
                },
            })
            .collect();
        store.append_items(&items).unwrap();
        path
    }

    /// A hit older than the newest items loads its window, takes the cursor and shows in the match style
    #[test]
    fn old_cold_hit_is_loaded_and_marked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(long(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "needle");
        next(&mut app, &rx);
        assert_eq!(app.focus, Focus::List);
        let pane = app.item.as_ref().expect("pane open");
        assert!(matches!(pane.turn(), Turn::Prompt { text, .. } if text == "the needle here"));
        let conv = draw::conversation(&app);
        assert!(matches!(conv[app.cursor].turn, Turn::Prompt { text, .. } if text == "the needle here"));
        let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
        t.draw(|f| draw::draw(&app, f)).unwrap();
        let matched = bs_tui_common::theme::palette().matched;
        let buf = t.backend().buffer();
        let marked: String = (0..30)
            .flat_map(|y| (0..120).map(move |x| (x, y)))
            .filter(|&(x, y)| buf[(x, y)].style().fg == matched.fg && buf[(x, y)].style().bg == matched.bg)
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect();
        assert!(marked.contains("needle"), "{marked}");
    }

    /// Two long sessions that each hold the word `needle` once, early in their items
    fn twins(dir: &Path) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        store
            .upsert_nodes(&[root("T1", 2_000_000), root("T2", 1_000_000)])
            .unwrap();
        let items: Vec<Item> = ["T1", "T2"]
            .iter()
            .flat_map(|node| {
                (0..120).map(move |i| {
                    let text = if i == 7 {
                        format!("needle of {node}")
                    } else {
                        format!("filler {i}")
                    };
                    Item {
                        node: (*node).into(),
                        seq: i,
                        at: None,
                        kind: annals::core::event::ItemKind::Prompt,
                        name: String::new(),
                        line: text.clone(),
                        text,
                        source: annals::core::event::Source {
                            file: PathBuf::from("none.jsonl"),
                            offset: i * 10,
                        },
                    }
                })
            })
            .collect();
        store.append_items(&items).unwrap();
        path
    }

    /// Selecting a matched session shows its first hit in the match style, every time, also when coming back
    #[test]
    fn selecting_a_matched_session_goes_to_its_hit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(twins(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "needle");
        next(&mut app, &rx);
        let shows = |app: &App, node: &str| {
            let pane = app.item.as_ref().expect("pane open");
            assert!(matches!(pane.turn(), Turn::Prompt { text, .. } if *text == format!("needle of {node}")));
            let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
            t.draw(|f| draw::draw(app, f)).unwrap();
            let matched = bs_tui_common::theme::palette().matched;
            let buf = t.backend().buffer();
            let marked: String = (0..30)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .filter(|&(x, y)| buf[(x, y)].style().fg == matched.fg && buf[(x, y)].style().bg == matched.bg)
                .map(|(x, y)| buf[(x, y)].symbol().to_string())
                .collect();
            assert!(marked.contains("needle"), "{marked}");
        };
        let first = shown(&app)[0].clone();
        let second = shown(&app)[1].clone();
        shows(&app, &first);
        for (key, want) in [('j', &second), ('k', &first)] {
            app.event(AppEvent::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)));
            app.event(AppEvent::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)));
            next(&mut app, &rx);
            shows(&app, want);
        }
    }

    /// Two sessions of 120 prompts that hold `needle` in prompt 7, after a long text, and in a short prompt 90
    fn deep(dir: &Path) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        store
            .upsert_nodes(&[root("D1", 2_000_000), root("D2", 1_000_000)])
            .unwrap();
        let items: Vec<Item> = ["D1", "D2"]
            .iter()
            .flat_map(|node| {
                (0..120).map(move |i| {
                    let (line, text) = match i {
                        7 => {
                            let text = format!("seven of {node}\n{}needle at the end", "filler line\n".repeat(80));
                            (text.clone(), text)
                        }
                        90 => (format!("ninety of {node}"), "needle".to_string()),
                        _ => (format!("filler {i}"), format!("filler {i}")),
                    };
                    Item {
                        node: (*node).into(),
                        seq: i,
                        at: Some(UNIX_EPOCH + Duration::from_secs(1_000 + i)),
                        kind: annals::core::event::ItemKind::Prompt,
                        name: String::new(),
                        line,
                        text,
                        source: annals::core::event::Source {
                            file: PathBuf::from("none.jsonl"),
                            offset: i * 10,
                        },
                    }
                })
            })
            .collect();
        store.append_items(&items).unwrap();
        path
    }

    /// Selecting a matched session keeps the list focus, shows its earliest hit in the list and the pane, and `l` takes it
    #[test]
    fn list_selection_previews_the_earliest_hit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(deep(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "needle");
        next(&mut app, &rx);
        let key =
            |app: &mut App, c: char| app.event(AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)));
        let shows = |app: &App, node: &str| {
            assert_eq!(app.focus, Focus::List);
            let pane = app.item.as_ref().expect("pane open");
            assert!(matches!(pane.turn(), Turn::Prompt { text, .. } if text.starts_with("seven of")));
            let sel = app.sel.and_then(|i| app.rows.get(i)).map(|r| r.node.session()).unwrap();
            assert_eq!(app.sessions[sel].id, node);
            assert!(screen(app).contains(&format!("seven of {node}")));
            let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
            t.draw(|f| draw::draw(app, f)).unwrap();
            let matched = bs_tui_common::theme::palette().matched;
            let buf = t.backend().buffer();
            let marked: String = (0..30)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .filter(|&(x, y)| buf[(x, y)].style().fg == matched.fg && buf[(x, y)].style().bg == matched.bg)
                .map(|(x, y)| buf[(x, y)].symbol().to_string())
                .collect();
            assert!(marked.contains("needle"), "{marked}");
        };
        let first = shown(&app)[0].clone();
        let second = shown(&app)[1].clone();
        shows(&app, &first);
        key(&mut app, 'h');
        key(&mut app, 'j');
        next(&mut app, &rx);
        shows(&app, &second);
        key(&mut app, 'k');
        next(&mut app, &rx);
        shows(&app, &first);
        key(&mut app, 'l');
        assert_eq!(app.focus, Focus::Conversation);
        let conv = draw::conversation(&app);
        assert!(matches!(conv[app.cursor].turn, Turn::Prompt { text, .. } if text.starts_with("seven of")));
    }

    /// A hot session puts the cursor on the first item the filter marks
    #[test]
    fn hot_session_cursor_lands_on_the_first_marked_item() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(long(dir.path()));
        next(&mut app, &rx);
        let mut hot = app.sessions[0].clone();
        hot.main.as_mut().unwrap().recent = ["one", "a needle", "two", "needle again"]
            .iter()
            .map(|t| Turn::Prompt {
                uuid: (*t).into(),
                text: (*t).into(),
                at: None,
            })
            .collect();
        app.set_sessions(vec![hot]);
        search(&mut app, &rx, "needle");
        assert_eq!(app.focus, Focus::List);
        let conv = draw::conversation(&app);
        assert!(matches!(conv[app.cursor].turn, Turn::Prompt { text, .. } if text == "a needle"));
    }

    /// A store like `searchable` with a second `zebra` item in the main node of `s1`
    fn scoped(dir: &Path) -> PathBuf {
        let path = searchable(dir);
        let mut store = Store::open(&path).unwrap();
        store
            .append_items(&[Item {
                node: "s1".into(),
                seq: 1,
                at: None,
                kind: annals::core::event::ItemKind::Reply,
                name: String::new(),
                line: "zebra in main".into(),
                text: "zebra in main".into(),
                source: annals::core::event::Source {
                    file: PathBuf::from("none.jsonl"),
                    offset: 100,
                },
            }])
            .unwrap();
        path
    }

    /// Types `text` into the pane search and applies the answer to the newest request
    fn pane_search(app: &mut App, rx: &Receiver<AppEvent>, text: &str) {
        app.key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
        for c in text.chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        loop {
            let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let done = matches!(&ev, AppEvent::Within { req, .. } if *req == app.pane_req);
            app.event(ev);
            if done {
                break;
            }
        }
    }

    /// Selects the cold session `id` and waits for its items
    fn open_cold(app: &mut App, rx: &Receiver<AppEvent>, id: &str) {
        let row = app
            .rows
            .iter()
            .position(|r| matches!(r.node, Node::Session(si) if app.sessions[si].id == id))
            .unwrap();
        app.filter.stop();
        app.select(row);
        app.event(AppEvent::Tick);
        next(app, rx);
        app.focus_conversation();
    }

    /// `\` in a cold session finds hits only in that session and its subagent; `n` `N` move between them
    #[test]
    fn pane_search_is_limited_to_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(scoped(dir.path()));
        next(&mut app, &rx);
        open_cold(&mut app, &rx, "s1");
        pane_search(&mut app, &rx, "zebra");
        let mut nodes: Vec<&str> = app.pane_found.iter().map(|(n, _)| n.as_str()).collect();
        nodes.sort();
        assert_eq!(nodes, ["s1", "s1-sub"]);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);
        assert_eq!(app.item.as_ref().map(|p| p.agent()), Some("s1-sub"));
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.cursor, 2);
        assert_eq!(app.item.as_ref().map(|p| p.agent()), Some("s1"));
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);
        app.key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE));
        assert_eq!(app.cursor, 2);
        assert!(screen(&app).contains("2/2"));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.pane_found.is_empty() && app.focus == Focus::Conversation);
    }

    /// A word that only another session holds finds nothing, and an answer to an older request is ignored
    #[test]
    fn pane_search_ignores_other_sessions_and_stale_answers() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(scoped(dir.path()));
        next(&mut app, &rx);
        open_cold(&mut app, &rx, "s1");
        pane_search(&mut app, &rx, "again");
        assert!(app.pane_found.is_empty());
        let req = app.pane_req;
        app.within(req - 1, "s1", vec![("s1".into(), "x".into())]);
        app.within(req, "s0", vec![("s1".into(), "x".into())]);
        assert!(app.pane_found.is_empty());
    }

    /// A response for a session that is no longer wanted is ignored
    #[test]
    fn stale_items_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(filled(dir.path(), 2));
        next(&mut app, &rx);
        app.select(0);
        app.event(AppEvent::Tick);
        let req = app.items_req;
        app.cold_items(req - 1, "s000", None, vec![("s000".into(), PathBuf::new(), vec![])]);
        app.cold_items(req, "s001", None, vec![]);
        assert!(app.sessions[0].main.as_ref().unwrap().recent.is_empty());
    }

    /// `/` and the CLI search find the same sessions for one query, for every kind of term
    #[test]
    fn global_search_and_cli_search_agree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        store
            .upsert_nodes(&[root("s000", 3), root("s001", 2), root("s002", 1)])
            .unwrap();
        let (events, _) = Claude::default().read(&fixture(), 0).unwrap();
        let mut items: Vec<Item> = SessionFile::default().fold_node("s000", &events);
        items.truncate(3);
        for (i, (node, text)) in [
            ("s000", "take a snapshot now"),
            ("s001", "x foo bar y"),
            ("s002", "bar foo zq"),
        ]
        .into_iter()
        .enumerate()
        {
            items[i].node = node.into();
            items[i].seq = 0;
            items[i].text = text.into();
        }
        store.append_items(&items).unwrap();
        let filters = annals::models::SearchFilters {
            provider: None,
            path_prefix: None,
            since: None,
            limit: 10,
        };
        for (query, want) in [
            ("napshot", vec!["s000"]),
            ("\"foo bar\"", vec!["s001"]),
            ("/sn.p/", vec!["s000"]),
            ("^bar", vec!["s002"]),
            ("zq", vec!["s002"]),
            ("foo -bar", vec![]),
        ] {
            let mut tui: Vec<String> = read_found(&store, query, Sort::Start)
                .unwrap()
                .sessions
                .iter()
                .map(|s| s.id.clone())
                .collect();
            let mut cli: Vec<String> = annals::sessions::search(&store, query, &filters, None)
                .unwrap()
                .iter()
                .map(|h| h.session.provider_session_id.clone())
                .collect();
            tui.sort();
            cli.sort();
            assert_eq!(tui, want, "{query}");
            assert_eq!(cli, want, "{query}");
        }
    }

    /// Sends `Ctrl-S`
    fn ctrl_s(app: &mut App) {
        app.event(AppEvent::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)));
    }

    /// Picks the order `sort` in the open sort picker
    fn pick(app: &mut App, sort: Sort) {
        let at = app
            .sort_picker
            .as_ref()
            .unwrap()
            .1
            .iter()
            .position(|s| *s == sort)
            .unwrap();
        let mut key = |c| app.key(KeyEvent::new(c, KeyModifiers::NONE));
        for _ in 0..Sort::ALL.len() {
            key(KeyCode::Up);
        }
        for _ in 0..at {
            key(KeyCode::Down);
        }
        key(KeyCode::Enter);
    }

    /// Opens the sort picker with `Ctrl-S` and picks the order `sort`
    fn sort_to(app: &mut App, sort: Sort) {
        ctrl_s(app);
        pick(app, sort);
    }

    /// A store of `count` sessions where the order by start, last and tokens all differ
    fn varied(dir: &Path, count: usize) -> PathBuf {
        let path = dir.join("store.db");
        let mut store = Store::open(&path).unwrap();
        let nodes: Vec<StoreNode> = (0..count)
            .map(|i| StoreNode {
                provider: ["codex", "claude", "pi"][i % 3].into(),
                cwd: format!("/w/{}/P{}", i % 5, (i * 3) % 7),
                model: ["opus", "Sonnet", "haiku", ""][i % 4].into(),
                tools: ((i * 31) % 17) as u64,
                last: 2_000_000 + ((i * 37) % count) as i64,
                tokens: annals::core::event::Tokens {
                    output: ((i * 7919) % 1009) as u64 + 1,
                    ..Default::default()
                },
                ..root(&format!("s{i:03}"), 1_000_000 - i as i64)
            })
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        path
    }

    /// The ids of the sessions of the app, hot first
    fn ids(app: &App) -> Vec<String> {
        app.sessions.iter().map(|s| s.id.clone()).collect()
    }

    /// Receives events until a page and, with a filter on, a search answer arrived, and applies them
    fn settle(app: &mut App, rx: &Receiver<AppEvent>) {
        let (mut page, mut found) = (false, !app.filter.active());
        while !(page && found) {
            let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            page |= matches!(ev, AppEvent::Page { .. });
            found |= matches!(ev, AppEvent::Found { .. });
            app.event(ev);
        }
    }

    /// Each order sorts the stored sessions, and the next page continues in that order
    #[test]
    fn stored_orders_page_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(varied(dir.path(), PAGE + 5));
        next(&mut app, &rx);
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        for (sort, order) in [
            (Sort::Last, Order::Last),
            (Sort::Tokens, Order::Tokens),
            (Sort::Tools, Order::Tools),
            (Sort::Duration, Order::Duration),
            (Sort::Provider, Order::Provider),
            (Sort::Project, Order::Project),
            (Sort::Model, Order::Model),
            (Sort::Start, Order::Start),
        ] {
            sort_to(&mut app, sort);
            assert_eq!(app.sort, sort);
            settle(&mut app, &rx);
            assert_eq!(app.sessions.len(), PAGE);
            app.select(app.rows.len() - 1);
            app.event(AppEvent::Tick);
            while app.paging {
                next(&mut app, &rx);
            }
            let mut want = store.nodes().unwrap();
            want.sort_by(|a, b| {
                order
                    .compare(std::slice::from_ref(a), std::slice::from_ref(b))
                    .then(b.start.cmp(&a.start))
                    .then(a.id.cmp(&b.id))
            });
            let want: Vec<String> = want.into_iter().map(|n| n.id).collect();
            assert_eq!(ids(&app), want, "{sort:?}");
        }
    }

    /// The hot sessions sort in every order and stay above the stored ones; start brings the scan order back
    #[test]
    fn hot_sessions_sort_above_the_stored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(varied(dir.path(), 3));
        next(&mut app, &rx);
        let hot = |id: &str, start: i64, last: i64, out: u64| {
            let n = StoreNode {
                last,
                tokens: annals::core::event::Tokens {
                    output: out,
                    ..Default::default()
                },
                ..root(id, start)
            };
            session(&n, std::slice::from_ref(&n))
        };
        app.event(AppEvent::Sessions(vec![
            hot("h1", 600, 700, 50),
            hot("h0", 500, 900, 1),
            hot("h2", 400, 800, 20),
        ]));
        let top = |app: &App| ids(app)[..3].to_vec();
        // The default sort puts the most recently touched session first
        assert_eq!(top(&app), ["h0", "h2", "h1"]);
        for (sort, want, stored) in [
            (Sort::Last, ["h0", "h2", "h1"], ["s002", "s001", "s000"]),
            (Sort::Tokens, ["h1", "h2", "h0"], ["s001", "s002", "s000"]),
            (Sort::Start, ["h1", "h0", "h2"], ["s000", "s001", "s002"]),
        ] {
            sort_to(&mut app, sort);
            settle(&mut app, &rx);
            let all = ids(&app);
            assert_eq!(all[..3], want, "{:?}", app.sort);
            assert_eq!(all[3..], stored, "{:?}", app.sort);
        }
    }

    /// The orders the open sort picker lists
    fn listed(app: &App) -> Vec<Sort> {
        app.sort_picker.as_ref().unwrap().1.clone()
    }

    /// Sends one key without modifiers
    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// `Ctrl-S` opens the picker on the current order, `Enter` applies the pick and `Esc` keeps the old order
    #[test]
    fn ctrl_s_opens_a_picker_that_applies_or_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        ctrl_s(&mut app);
        assert!(screen(&app).contains("Sort"));
        assert_eq!(listed(&app), &Sort::ALL[..9]);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        assert!(app.sort_picker.is_none());
        assert_eq!(app.sort, Sort::Tokens);
        assert_eq!(app.notice.as_ref().map(|n| n.text.as_str()), Some("sort: tokens"));
        settle(&mut app, &rx);
        ctrl_s(&mut app);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Esc);
        assert!(app.sort_picker.is_none());
        assert_eq!(app.sort, Sort::Tokens);
        ctrl_s(&mut app);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('q'));
        assert!(app.sort_picker.is_none() && app.sort == Sort::Tokens);
    }

    /// `Ctrl-S` opens the picker while the filter types; relevance is listed only while a text search is on
    #[test]
    fn picker_lists_relevance_only_while_searching() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(searchable(dir.path()));
        next(&mut app, &rx);
        search(&mut app, &rx, "state:done");
        app.filter.start();
        assert!(app.filter.typing());
        ctrl_s(&mut app);
        assert_eq!(listed(&app), &Sort::ALL[..9]);
        press(&mut app, KeyCode::Esc);
        search(&mut app, &rx, "zebra");
        ctrl_s(&mut app);
        assert_eq!(listed(&app), Sort::ALL);
        pick(&mut app, Sort::Relevance);
        settle(&mut app, &rx);
        assert_eq!(app.sort, Sort::Relevance);
        ctrl_s(&mut app);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sort, Sort::Relevance);
        app.filter.clear();
        app.refilter();
        assert_eq!(app.sort, Sort::Active);
    }

    /// Sends `Ctrl-P`
    fn ctrl_p(app: &mut App) {
        app.event(AppEvent::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)));
    }

    /// Feeds reader events until the search answer arrives
    fn found(app: &mut App, rx: &Receiver<AppEvent>) {
        loop {
            let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let done = matches!(ev, AppEvent::Found { .. });
            app.event(ev);
            if done {
                break;
            }
        }
    }

    /// An app with the `searchable` store (claude s0 s1, codex s2) and the hot sessions h0 (claude), h1 (codex), h2 (pi)
    fn with_hot(dir: &Path) -> (App, Receiver<AppEvent>) {
        let (mut app, rx) = attached(searchable(dir));
        next(&mut app, &rx);
        let hot = |id: &str, provider: &str| {
            let n = StoreNode {
                provider: provider.into(),
                ..root(id, 5_000_000)
            };
            session(&n, std::slice::from_ref(&n))
        };
        app.event(AppEvent::Sessions(vec![
            hot("h0", "claude"),
            hot("h1", "codex"),
            hot("h2", "pi"),
        ]));
        (app, rx)
    }

    /// `Ctrl-P` lists the providers of the hot and the stored sessions, and `Enter` on one sets its `provider:` term
    #[test]
    fn ctrl_p_picks_a_provider_for_hot_and_stored_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = with_hot(dir.path());
        ctrl_p(&mut app);
        assert!(screen(&app).contains("all providers"));
        assert_eq!(app.provider_picker.as_ref().unwrap().1, ["claude", "codex", "pi"]);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.provider_picker.is_none());
        assert_eq!(app.filter.text(), "provider:codex");
        found(&mut app, &rx);
        let mut ids = shown(&app);
        ids.sort();
        assert_eq!(ids, ["h1", "s2"]);
    }

    /// "all providers" removes the term and keeps the other words, and `Esc` changes nothing
    #[test]
    fn ctrl_p_all_removes_the_term_and_esc_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = with_hot(dir.path());
        search(&mut app, &rx, "zebra provider:claude -provider:pi");
        ctrl_p(&mut app);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Esc);
        assert!(app.provider_picker.is_none());
        assert_eq!(app.filter.text(), "zebra provider:claude -provider:pi");
        ctrl_p(&mut app);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.filter.text(), "zebra");
        found(&mut app, &rx);
        assert_eq!(shown(&app), ["s2", "s1"]);
        ctrl_p(&mut app);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(app.filter.text(), "zebra");
    }

    /// `Ctrl-P` works while the filter types, keeps the typed words and keeps typing on
    #[test]
    fn ctrl_p_works_while_typing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = with_hot(dir.path());
        for c in "zebra".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(app.filter.typing());
        ctrl_p(&mut app);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.filter.text(), "zebra provider:claude");
        assert!(app.filter.typing());
    }

    /// The hot and the stored sessions sort by tool calls, duration, provider, project and model
    #[test]
    fn new_orders_sort_hot_and_stored_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = attached(varied(dir.path(), 3));
        next(&mut app, &rx);
        let hot = |id: &str, start: i64, last: i64, tools: u64, provider: &str, cwd: &str, model: &str| {
            let n = StoreNode {
                last,
                tools,
                provider: provider.into(),
                cwd: cwd.into(),
                model: model.into(),
                ..root(id, start)
            };
            session(&n, std::slice::from_ref(&n))
        };
        app.event(AppEvent::Sessions(vec![
            hot("h1", 600, 700, 5, "pi", "/x/b", "opus"),
            hot("h0", 500, 900, 9, "claude", "/x/c", "haiku"),
            hot("h2", 400, 800, 1, "claude", "/x/a", "haiku"),
        ]));
        for (sort, want, stored) in [
            (Sort::Tools, ["h0", "h1", "h2"], ["s001", "s002", "s000"]),
            (Sort::Duration, ["h0", "h2", "h1"], ["s002", "s001", "s000"]),
            (Sort::Provider, ["h0", "h2", "h1"], ["s001", "s000", "s002"]),
            (Sort::Project, ["h2", "h1", "h0"], ["s000", "s001", "s002"]),
            (Sort::Model, ["h0", "h2", "h1"], ["s002", "s000", "s001"]),
        ] {
            sort_to(&mut app, sort);
            settle(&mut app, &rx);
            let all = ids(&app);
            assert_eq!(all[..3], want, "{sort:?}");
            assert_eq!(all[3..], stored, "{sort:?}");
        }
    }

    /// Relevance puts the session with the better full-text match first, in the search answer
    #[test]
    fn relevance_orders_the_search_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        store.upsert_nodes(&[root("s0", 1_000), root("s1", 2_000)]).unwrap();
        let item = |node: &str, text: &str| Item {
            node: node.into(),
            seq: 0,
            at: None,
            kind: annals::core::event::ItemKind::Prompt,
            name: String::new(),
            line: text.into(),
            text: text.into(),
            source: annals::core::event::Source {
                file: PathBuf::from("none.jsonl"),
                offset: 0,
            },
        };
        store
            .append_items(&[
                item("s0", "needle needle needle"),
                item("s1", "a single needle in a much longer line of other words and filler"),
            ])
            .unwrap();
        let (mut app, rx) = attached(path);
        next(&mut app, &rx);
        search(&mut app, &rx, "needle");
        assert_eq!(shown(&app), ["s1", "s0"]);
        sort_to(&mut app, Sort::Relevance);
        settle(&mut app, &rx);
        assert_eq!(app.sort, Sort::Relevance);
        assert_eq!(shown(&app), ["s0", "s1"]);
        sort_to(&mut app, Sort::Start);
        settle(&mut app, &rx);
        assert_eq!(shown(&app), ["s1", "s0"]);
    }
}
