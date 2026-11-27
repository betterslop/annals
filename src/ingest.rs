//! Background ingest of session files into the store
//!
//! A queue of paths, hot paths first, feeds one worker. A Claude file is read from its stored offset and its new
//! items and node totals are written. A Codex or Pi file, or an OpenCode session (`<db path>#<session id>`), is read
//! whole and replaces the items of its session.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use regex::Regex;

use crate::config::Config;
use crate::core::adapters::Adapter;
use crate::core::adapters::claude::Claude;
use crate::core::adapters::codex::Codex;
use crate::core::adapters::opencode::{self, OpenCode};
use crate::core::adapters::pi::Pi;
use crate::core::layout::{Kind, files_under, locate};
use crate::core::model::{Activity, State, Tokens};
use crate::core::reduce::SessionFile;
use crate::store::{FileRow, Node, Store, millis};
use crate::util::find_repo_root;

/// Version of the Claude reading rules; a change re-reads every Claude file
pub const CLAUDE_VERSION: u32 = 2;

/// Version of the Codex reading rules; a change re-reads every Codex file
pub const CODEX_VERSION: u32 = 1;

/// Version of the Pi reading rules; a change re-reads every Pi file
pub const PI_VERSION: u32 = 1;

/// Version of the OpenCode reading rules; a change re-reads every OpenCode session
pub const OPENCODE_VERSION: u32 = 1;

/// A file changed within this long is hot
pub const HOT_WINDOW: Duration = Duration::from_secs(600);

/// The paths waiting to be ingested, hot lane first
#[derive(Default)]
pub struct Queue {
    lanes: Mutex<Lanes>,
    ready: Condvar,
}

/// The state behind a `Queue`
#[derive(Default)]
struct Lanes {
    hot: VecDeque<PathBuf>,
    cold: VecDeque<PathBuf>,
    queued: HashSet<PathBuf>,
    closed: bool,
}

impl Lanes {
    /// Takes the next path, hot lane first
    fn take(&mut self) -> Option<PathBuf> {
        let path = self.hot.pop_front().or_else(|| self.cold.pop_front())?;
        self.queued.remove(&path);
        Some(path)
    }
}

impl Queue {
    /// Adds a path
    ///
    /// A path that waits already stays where it is, except that a hot push moves it to the hot lane.
    pub fn push(&self, path: PathBuf, hot: bool) {
        let mut lanes = self.lanes.lock().unwrap();
        if hot && lanes.queued.contains(&path) && !lanes.hot.contains(&path) {
            lanes.cold.retain(|p| *p != path);
            lanes.queued.remove(&path);
        }
        if lanes.queued.insert(path.clone()) {
            if hot {
                lanes.hot.push_back(path);
            } else {
                lanes.cold.push_back(path);
            }
            self.ready.notify_one();
        }
    }

    /// Takes the next path, or `None` at once when the queue is empty
    pub fn try_pop(&self) -> Option<PathBuf> {
        self.lanes.lock().unwrap().take()
    }

    /// Waits for the next path, or `None` when the queue is closed and empty
    pub fn pop(&self) -> Option<PathBuf> {
        let mut lanes = self.lanes.lock().unwrap();
        loop {
            if let Some(path) = lanes.take() {
                return Some(path);
            }
            if lanes.closed {
                return None;
            }
            lanes = self.ready.wait(lanes).unwrap();
        }
    }

    /// Ends the wait of `pop` once the queue is empty
    #[cfg(test)]
    pub fn close(&self) {
        self.lanes.lock().unwrap().closed = true;
        self.ready.notify_all();
    }
}

/// The providers whose files are ingested
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Claude,
    Codex,
    Pi,
    OpenCode,
}

impl Provider {
    const ALL: [Provider; 4] = [Provider::Claude, Provider::Codex, Provider::Pi, Provider::OpenCode];

    /// The name stored in `provider` columns
    fn label(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Pi => "pi",
            Provider::OpenCode => "opencode",
        }
    }

    /// The version of the provider's reading rules
    fn version(self) -> u32 {
        match self {
            Provider::Claude => CLAUDE_VERSION,
            Provider::Codex => CODEX_VERSION,
            Provider::Pi => PI_VERSION,
            Provider::OpenCode => OPENCODE_VERSION,
        }
    }

    /// The adapter that reads the provider's files
    fn adapter(self) -> Box<dyn Adapter> {
        match self {
            Provider::Claude => Box::new(Claude::default()),
            Provider::Codex => Box::new(Codex),
            Provider::Pi => Box::new(Pi),
            Provider::OpenCode => Box::new(OpenCode),
        }
    }
}

/// The folders that hold session files, per provider, and the OpenCode database files
#[derive(Clone, Debug, Default)]
pub struct Roots {
    pub claude: PathBuf,
    pub codex: Vec<PathBuf>,
    pub pi: Vec<PathBuf>,
    pub opencode: Vec<PathBuf>,
}

impl Roots {
    /// The folders of the enabled providers of `config`
    ///
    /// The Claude folder is `$CLAUDE_CONFIG_DIR/projects` when that variable is set, else the first configured one.
    pub fn from_config(config: &Config) -> Self {
        let providers = &config.providers;
        let folders = |enabled: bool, paths: Vec<PathBuf>| if enabled { paths } else { Vec::new() };
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|d| !d.is_empty())
            .map(|d| PathBuf::from(d).join("projects"))
            .or_else(|| config.claude_paths().into_iter().next())
            .filter(|_| providers.claude.enabled)
            .unwrap_or_default();
        Roots {
            claude,
            codex: folders(providers.codex.enabled, config.codex_paths()),
            pi: folders(providers.pi.enabled, config.pi_paths()),
            opencode: folders(providers.opencode.enabled, config.opencode_paths()),
        }
    }

    /// The folders of a provider
    fn dirs(&self, provider: Provider) -> &[PathBuf] {
        match provider {
            Provider::Claude => std::slice::from_ref(&self.claude),
            Provider::Codex => &self.codex,
            Provider::Pi => &self.pi,
            Provider::OpenCode => &self.opencode,
        }
    }

    /// The provider that owns a path, or `None` for files that hold no conversation
    ///
    /// A Pi session sits at most one folder below its root; deeper files are sub-agent transcripts. An OpenCode
    /// session is a path `<db path>#<session id>` of one of the databases; the database itself is no session.
    fn provider_of(&self, path: &Path) -> Option<Provider> {
        if target(&self.claude, path).is_some() {
            return Some(Provider::Claude);
        }
        if let Some((db, _)) = path.to_str().and_then(|p| p.rsplit_once('#'))
            && self.opencode.iter().any(|d| d == Path::new(db))
        {
            return Some(Provider::OpenCode);
        }
        if path.extension().is_none_or(|e| e != "jsonl") {
            return None;
        }
        if self.codex.iter().any(|r| path.starts_with(r)) {
            return Some(Provider::Codex);
        }
        let top_level = |r: &PathBuf| {
            path.strip_prefix(r)
                .is_ok_and(|rel| matches!(rel.components().count(), 1 | 2))
        };
        self.pi.iter().any(top_level).then_some(Provider::Pi)
    }
}

/// A Claude file that holds a conversation, placed in the tree
struct Target {
    project: String,
    session: String,
    id: String,
    parent: Option<String>,
    kind: &'static str,
}

/// Places a path under the root, or `None` for files that hold no conversation
fn target(root: &Path, path: &Path) -> Option<Target> {
    let loc = locate(root, path)?;
    let (id, parent, kind) = match loc.kind {
        Kind::Session => (loc.session.clone(), None, "main"),
        Kind::Plain { id, meta: false } => (id, Some(loc.session.clone()), "agent"),
        Kind::RunAgent { id, meta: false, .. } => (id, Some(loc.session.clone()), "workflow"),
        _ => return None,
    };
    Some(Target {
        project: loc.project,
        session: loc.session,
        id,
        parent,
        kind,
    })
}

/// The parent agent id (`parentAgentId`) and the description of the plain agent of `path`, from its meta file
fn agent_meta(path: &Path) -> (Option<String>, Option<String>) {
    let meta = path.with_extension("meta.json");
    let Some(v) = std::fs::read(meta)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return (None, None);
    };
    let text = |key: &str| v[key].as_str().filter(|p| !p.is_empty()).map(str::to_string);
    (text("parentAgentId"), text("description"))
}

/// Size and modification time in milliseconds of a file
fn stat(path: &Path) -> Result<(u64, i64)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), millis(meta.modified()?)))
}

/// Size and modification time in milliseconds of a file, or message count and update time of an OpenCode session
fn stamp(provider: Provider, path: &Path) -> Result<(u64, i64)> {
    match provider {
        Provider::OpenCode => opencode::stamp(path),
        _ => stat(path),
    }
}

/// The state name of a node: done when its file is cold, else waiting or working
fn state(activity: Option<Activity>, modified: i64, now: SystemTime) -> &'static str {
    let age = millis(now).saturating_sub(modified);
    match activity {
        _ if age > HOT_WINDOW.as_millis() as i64 => State::Done,
        Some(Activity::Waiting) => State::Waiting,
        _ => State::Working,
    }
    .label()
}

/// Reads one file into the store, with the rules of the provider that owns it
///
/// Returns false for a path that is not a conversation file.
pub fn ingest_file(store: &mut Store, roots: &Roots, path: &Path, now: SystemTime) -> Result<bool> {
    match roots.provider_of(path) {
        Some(Provider::Claude) => ingest_claude(store, &roots.claude, path, now),
        Some(provider) => ingest_whole(store, provider, path, now),
        None => Ok(false),
    }
}

/// Reads the new rows of one Claude file into the store
///
/// Reads from the stored offset and appends the new items after the stored ones. The node starts from its
/// stored values, so a message whose rows span the stored offset counts its tokens twice, a file edited again
/// after a restart can count a path twice in `edited`, and a title row replaces the stored title whatever its
/// kind. A file smaller than its stored offset is read from the start. Returns false for a path that is not
/// a conversation file.
fn ingest_claude(store: &mut Store, root: &Path, path: &Path, now: SystemTime) -> Result<bool> {
    let Some(mut t) = target(root, path) else {
        return Ok(false);
    };
    let mut description = None;
    if t.kind == "agent" {
        let (parent, text) = agent_meta(path);
        t.parent = parent.or(t.parent);
        description = text;
    }
    let (size, mtime) = stat(path)?;
    let key = path.to_string_lossy().into_owned();
    let from = store
        .file(&key)?
        .map_or(0, |r| if r.offset <= size { r.offset } else { 0 });
    let (base, seq) = if from > 0 {
        let stored = store.session_nodes(&t.session)?.into_iter().find(|n| n.id == t.id);
        (stored.unwrap_or_default(), store.next_seq(&t.id)?)
    } else {
        (Node::default(), 0)
    };
    let (events, offset) = Claude::default().read(path, from)?;
    let mut file = SessionFile::default();
    let mut items = file.fold_node(&t.id, &events);
    for item in &mut items {
        item.seq += seq;
    }
    let m = &file.main;
    let at = |v: Option<SystemTime>| v.map_or(0, millis);
    let title = file
        .custom_title
        .clone()
        .or_else(|| file.ai_title.clone())
        .or_else(|| Some(base.title.clone()).filter(|s| !s.is_empty()))
        .or_else(|| file.title().map(str::to_string))
        .or(description)
        .unwrap_or_default();
    let node = Node {
        id: t.id,
        session: t.session,
        parent: t.parent,
        kind: t.kind.to_string(),
        provider: "claude".to_string(),
        project: t.project,
        cwd: if base.cwd.is_empty() {
            file.cwd.clone().unwrap_or_default()
        } else {
            base.cwd
        },
        title,
        first_prompt: if base.first_prompt.is_empty() {
            file.first_prompt.clone().unwrap_or_default()
        } else {
            base.first_prompt
        },
        model: m.model.clone().unwrap_or(base.model),
        effort: m.effort.clone().unwrap_or(base.effort),
        state: state(m.activity, mtime, now).to_string(),
        start: [base.start, at(m.start)]
            .into_iter()
            .filter(|v| *v > 0)
            .min()
            .unwrap_or(0),
        last: base.last.max(at(m.last)),
        tokens: Tokens {
            input: base.tokens.input + m.tokens.input,
            output: base.tokens.output + m.tokens.output,
            cache_read: base.tokens.cache_read + m.tokens.cache_read,
            cache_write: base.tokens.cache_write + m.tokens.cache_write,
        },
        tools: base.tools + m.tools.values().map(|n| *n as u64).sum::<u64>(),
        edited: base.edited + m.edited.len() as u64,
    };
    let file_row = FileRow {
        path: key,
        provider: Provider::Claude.label().to_string(),
        size,
        mtime,
        offset,
        parser_version: CLAUDE_VERSION,
    };
    store.append_session(&node, &items, &file_row)?;
    Ok(true)
}

/// The id of a session in a file name: the last UUID in it, else the file stem
fn session_id(path: &Path) -> String {
    static UUID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").expect("valid regex")
    });
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    UUID.find_iter(&name).last().map_or_else(
        || name.trim_end_matches(".jsonl").to_string(),
        |m| m.as_str().to_string(),
    )
}

/// Reads one whole-source session (Codex, Pi or OpenCode) into the store
///
/// The session's items are replaced and its node is built fresh. A file that gives no events, such as a Codex
/// sub-agent rollout, stores no node and is only marked as seen.
fn ingest_whole(store: &mut Store, provider: Provider, path: &Path, now: SystemTime) -> Result<bool> {
    let (size, mtime) = stamp(provider, path)?;
    let (events, offset) = provider.adapter().read(path, 0)?;
    let file_row = FileRow {
        path: path.to_string_lossy().into_owned(),
        provider: provider.label().to_string(),
        size,
        mtime,
        offset,
        parser_version: provider.version(),
    };
    if events.is_empty() {
        store.set_file(&file_row)?;
        return Ok(true);
    }
    let sid = match provider {
        Provider::OpenCode => path
            .to_str()
            .and_then(|p| p.rsplit_once('#'))
            .map_or("", |(_, id)| id)
            .to_string(),
        _ => session_id(path),
    };
    let id = format!("{}:{sid}", provider.label());
    let mut file = SessionFile::default();
    let items = file.fold_node(&id, &events);
    let m = &file.main;
    let cwd = file.cwd.clone().unwrap_or_default();
    let times = items.iter().filter_map(|i| i.at).map(millis);
    let node = Node {
        session: id.clone(),
        id,
        kind: "main".to_string(),
        provider: provider.label().to_string(),
        project: find_repo_root(&cwd).unwrap_or_else(|| cwd.clone()),
        cwd,
        title: file.title().unwrap_or_default().to_string(),
        first_prompt: file.first_prompt.clone().unwrap_or_default(),
        model: m.model.clone().unwrap_or_default(),
        state: state(m.activity, mtime, now).to_string(),
        start: times.clone().min().unwrap_or(0),
        last: times.max().unwrap_or(0),
        tokens: m.tokens,
        tools: m.tools.values().map(|n| *n as u64).sum(),
        edited: m.edited.len() as u64,
        ..Node::default()
    };
    store.replace_session(&node, &items, &file_row)?;
    Ok(true)
}

/// Queues the files under `roots` that are new or changed since the store saw them
///
/// When a stored file has another parser version, that provider's data is deleted first so its files are new.
/// Files changed within `HOT_WINDOW` go to the hot lane. Returns how many were queued.
pub fn discover(store: &mut Store, roots: &Roots, queue: &Queue, now: SystemTime) -> Result<usize> {
    let mut found = Vec::new();
    for provider in Provider::ALL {
        for dir in roots.dirs(provider) {
            if provider == Provider::OpenCode {
                found.extend(
                    opencode::sessions(dir)
                        .into_iter()
                        .map(|(p, size, mtime)| (provider, p, size, mtime)),
                );
                continue;
            }
            for path in files_under(dir) {
                if roots.provider_of(&path) == Some(provider)
                    && let Ok((size, mtime)) = stat(&path)
                {
                    found.push((provider, path, size, mtime));
                }
            }
        }
    }
    for provider in Provider::ALL {
        let mut stale = false;
        for (p, path, ..) in &found {
            if *p == provider {
                let row = store.file(&path.to_string_lossy())?;
                stale |= row.is_some_and(|r| r.parser_version != provider.version());
            }
        }
        if stale {
            store.delete_provider(provider.label())?;
        }
    }
    queue_changed(
        store,
        queue,
        found
            .into_iter()
            .map(|(_, path, size, mtime)| (path, size, mtime))
            .collect(),
        now,
    )
}

/// Queues the sources whose size or time differ from the stored ones, newest first
fn queue_changed(
    store: &mut Store,
    queue: &Queue,
    mut found: Vec<(PathBuf, u64, i64)>,
    now: SystemTime,
) -> Result<usize> {
    found.sort_by_key(|(_, _, mtime)| std::cmp::Reverse(*mtime));
    let hot_after = millis(now) - HOT_WINDOW.as_millis() as i64;
    let mut queued = 0;
    for (path, size, mtime) in found {
        let row = store.file(&path.to_string_lossy())?;
        if row.is_none_or(|r| r.size != size || r.mtime != mtime) {
            queue.push(path, mtime >= hot_after);
            queued += 1;
        }
    }
    Ok(queued)
}

/// Queues the sessions of one OpenCode database that are new or changed
///
/// The watcher sees only the database file change, so it calls this with that path. Returns 0 for a path that is
/// not one of `roots.opencode`.
pub fn discover_db(store: &mut Store, roots: &Roots, queue: &Queue, db: &Path, now: SystemTime) -> Result<usize> {
    if !roots.opencode.iter().any(|d| d == db) {
        return Ok(0);
    }
    queue_changed(store, queue, opencode::sessions(db), now)
}

/// Ingests every queued path on this thread and returns how many files were read
#[cfg(test)]
pub fn drain(store: &mut Store, roots: &Roots, queue: &Queue, now: SystemTime) -> Result<usize> {
    let mut read = 0;
    while let Some(path) = queue.try_pop() {
        read += usize::from(ingest_file(store, roots, &path, now)?);
    }
    Ok(read)
}

/// Reads every new or changed file under `roots` into the store on this thread and returns how many were read
///
/// A file that fails to read is skipped.
pub fn catch_up(store: &mut Store, roots: &Roots) -> Result<usize> {
    let queue = Queue::default();
    let now = SystemTime::now();
    discover(store, roots, &queue, now)?;
    let mut read = 0;
    while let Some(path) = queue.try_pop() {
        read += usize::from(ingest_file(store, roots, &path, now).unwrap_or(false));
    }
    Ok(read)
}

/// Starts the worker thread
///
/// It opens its own store, queues what changed under `roots`, then ingests paths until the queue is closed.
/// A file that fails to read is skipped.
pub fn spawn(store_path: PathBuf, roots: Roots, queue: Arc<Queue>) -> JoinHandle<()> {
    thread::spawn(move || {
        let Ok(mut store) = Store::open(&store_path) else {
            return;
        };
        let _ = discover(&mut store, &roots, &queue, SystemTime::now());
        while let Some(path) = queue.pop() {
            let _ = ingest_file(&mut store, &roots, &path, SystemTime::now());
        }
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

    /// Copies a folder tree
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let dest = to.join(e.file_name());
            if e.path().is_dir() {
                copy(&e.path(), &dest);
            } else {
                std::fs::copy(e.path(), dest).unwrap();
            }
        }
    }

    /// Temp roots with a copy of the fixture project, and an open store beside them
    fn setup() -> (tempfile::TempDir, Roots, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        copy(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects/-tmp-demo"),
            &root.join("-tmp-demo"),
        );
        let roots = Roots {
            claude: root,
            codex: vec![dir.path().join("codex")],
            pi: vec![dir.path().join("pi")],
            opencode: vec![dir.path().join("opencode.db")],
        };
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, roots, store)
    }

    /// The path of the main session file
    fn main_file(roots: &Roots) -> PathBuf {
        roots.claude.join("-tmp-demo").join(format!("{SESSION}.jsonl"))
    }

    /// Appends text to a file
    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// The main node as stored
    fn main_node(store: &Store) -> Node {
        store
            .session_nodes(SESSION)
            .unwrap()
            .into_iter()
            .find(|n| n.id == SESSION)
            .unwrap()
    }

    const CODEX_ID: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const PI_ID: &str = "cccccccc-0000-4000-8000-000000000003";
    const CODEX_ROWS: &str = r#"{"type":"session_meta","timestamp":"2026-11-19T10:00:00Z","payload":{"id":"x","cwd":"/tmp/demo"}}
{"type":"turn_context","timestamp":"2026-11-19T10:00:01Z","payload":{"model":"codex-demo"}}
{"type":"response_item","timestamp":"2026-11-19T10:00:03Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic codex prompt"}]}}
{"type":"response_item","timestamp":"2026-11-19T10:00:05Z","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":\"ls\"}","call_id":"c1"}}
"#;
    const CODEX_MORE: &str = r#"{"type":"response_item","timestamp":"2026-11-19T10:00:09Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"synthetic codex reply"}]}}
"#;
    const PI_ROWS: &str = r#"{"type":"session","id":"x","timestamp":"2026-11-19T10:00:00.000Z","cwd":"/tmp/demo"}
{"type":"model_change","timestamp":"2026-11-19T10:00:01.000Z","modelId":"pi-demo"}
{"type":"message","id":"m1","timestamp":"2026-11-19T10:00:03.000Z","message":{"role":"user","content":[{"type":"text","text":"synthetic pi prompt"}]}}
"#;
    const SUBAGENT_ROWS: &str = r#"{"type":"session_meta","payload":{"id":"y","parent_thread_id":"x","cwd":"/tmp/demo"}}
"#;

    /// Writes the synthetic Codex and Pi files and returns their paths
    fn write_others(roots: &Roots) -> (PathBuf, PathBuf) {
        let codex = roots.codex[0]
            .join("2026/11/19")
            .join(format!("rollout-2026-11-19T10-00-00-{CODEX_ID}.jsonl"));
        let pi = roots.pi[0]
            .join("--tmp-demo--")
            .join(format!("2026-11-19T10-00-00-000Z_{PI_ID}.jsonl"));
        let nested = roots.pi[0].join("--tmp-demo--").join("sess/agent/run-1/session.jsonl");
        let sub =
            roots.codex[0].join("2026/11/19/rollout-2026-11-19T10-00-01-dddddddd-0000-4000-8000-000000000004.jsonl");
        for (path, text) in [
            (&codex, CODEX_ROWS),
            (&pi, PI_ROWS),
            (&nested, PI_ROWS),
            (&sub, SUBAGENT_ROWS),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        (codex, pi)
    }

    const USER: &str = r#"{"type":"user","timestamp":"2026-11-19T10:10:00Z","uuid":"x-u1","message":{"role":"user","content":"synthetic follow up"}}"#;
    const ASSISTANT: &str = r#"{"type":"assistant","timestamp":"2026-11-19T10:10:05Z","uuid":"x-a1","message":{"id":"msg_x1","role":"assistant","model":"claude-demo-2","stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":3},"content":[{"type":"text","text":"synthetic answer"},{"type":"tool_use","id":"toolu_x1","name":"Edit","input":{"file_path":"/tmp/demo/x.rs"}}]}}"#;

    /// A subagent with `parentAgentId` in its meta file stores that agent as its parent
    #[test]
    fn stores_the_parent_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        copy(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/nested/-tmp-nest"),
            &root.join("-tmp-nest"),
        );
        let roots = Roots {
            claude: root.clone(),
            codex: Vec::new(),
            pi: Vec::new(),
            opencode: Vec::new(),
        };
        let mut store = Store::open(&dir.path().join("store.db")).unwrap();
        let session = "dddddddd-0000-4000-8000-000000000005";
        let agents = root.join("-tmp-nest").join(session).join("subagents");
        for id in ["a5555555555555555", "a6666666666666666"] {
            ingest_file(
                &mut store,
                &roots,
                &agents.join(format!("agent-{id}.jsonl")),
                SystemTime::now(),
            )
            .unwrap();
        }
        let nodes = store.session_nodes(session).unwrap();
        let parents: Vec<_> = nodes.iter().map(|n| (n.id.clone(), n.parent.clone())).collect();
        assert_eq!(
            parents,
            [
                ("a5555555555555555".to_string(), Some(session.to_string())),
                ("a6666666666666666".to_string(), Some("a5555555555555555".to_string())),
            ]
        );
        let titles: Vec<_> = nodes.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(titles, ["top old", "child"]);
    }

    /// The first ingest stores the node, its items and the read offset
    #[test]
    fn ingests_a_file() {
        let (_dir, roots, mut store) = setup();
        let path = main_file(&roots);
        assert!(ingest_file(&mut store, &roots, &path, SystemTime::now()).unwrap());
        let node = main_node(&store);
        assert_eq!(
            (node.kind.as_str(), node.parent, node.project.as_str()),
            ("main", None, "-tmp-demo")
        );
        assert_eq!(
            (node.title.as_str(), node.cwd.as_str()),
            ("Synthetic demo session", "/tmp/demo")
        );
        assert_eq!(node.first_prompt, "synthetic first prompt");
        let items = store.node_items(SESSION).unwrap();
        assert!(!items.is_empty());
        let row = store.file(&path.to_string_lossy()).unwrap().unwrap();
        assert_eq!(row.offset, std::fs::metadata(&path).unwrap().len());
        assert_eq!(row.parser_version, CLAUDE_VERSION);
    }

    /// A later ingest reads only the new complete lines and keeps the totals right
    #[test]
    fn resumes_from_the_stored_offset() {
        let (_dir, roots, mut store) = setup();
        let path = main_file(&roots);
        let now = SystemTime::now();
        ingest_file(&mut store, &roots, &path, now).unwrap();
        let before = store.node_items(SESSION).unwrap();
        let first = main_node(&store);
        let stored = store.file(&path.to_string_lossy()).unwrap().unwrap().offset;
        let (head, tail) = ASSISTANT.split_at(40);
        append(&path, &format!("{USER}\n{head}"));
        ingest_file(&mut store, &roots, &path, now).unwrap();
        let after = store.node_items(SESSION).unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after[before.len()].seq, before.len() as u64);
        assert_eq!(after[before.len()].source.offset, stored);
        assert_eq!(&after[..before.len()], &before[..]);
        let row = store.file(&path.to_string_lossy()).unwrap().unwrap();
        assert_eq!(row.offset, stored + USER.len() as u64 + 1);
        append(&path, &format!("{tail}\n"));
        ingest_file(&mut store, &roots, &path, now).unwrap();
        let after = store.node_items(SESSION).unwrap();
        assert_eq!(after.len(), before.len() + 3);
        assert_eq!(
            after.iter().map(|i| i.seq).collect::<Vec<_>>(),
            (0..after.len() as u64).collect::<Vec<_>>()
        );
        let node = main_node(&store);
        assert_eq!(
            (node.tokens.input, node.tokens.output),
            (first.tokens.input + 7, first.tokens.output + 3)
        );
        assert_eq!((node.tools, node.edited), (first.tools + 1, first.edited + 1));
        assert_eq!(
            (node.model.as_str(), node.title.as_str()),
            ("claude-demo-2", "Synthetic demo session")
        );
        assert_eq!(node.first_prompt, first.first_prompt);
        assert!(node.last > first.last);
        assert_eq!(store.search("answer", &[], None, 10).unwrap().len(), 1);
    }

    /// Discover queues new and changed files, and skips files the store has seen
    #[test]
    fn discovers_new_and_changed_files() {
        let (_dir, roots, mut store) = setup();
        let queue = Queue::default();
        let now = SystemTime::now();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 5);
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 5);
        assert_eq!(store.session_nodes(SESSION).unwrap().len(), 5);
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 0);
        append(&main_file(&roots), &format!("{USER}\n"));
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 1);
        assert_eq!(queue.try_pop(), Some(main_file(&roots)));
    }

    /// A new parser version deletes the provider's data and reads every file again
    #[test]
    fn parser_version_change_rereads_files() {
        let (_dir, roots, mut store) = setup();
        let queue = Queue::default();
        let now = SystemTime::now();
        discover(&mut store, &roots, &queue, now).unwrap();
        drain(&mut store, &roots, &queue, now).unwrap();
        let items = store.node_items(SESSION).unwrap().len();
        let key = main_file(&roots).to_string_lossy().into_owned();
        let row = store.file(&key).unwrap().unwrap();
        store
            .set_file(&FileRow {
                parser_version: CLAUDE_VERSION - 1,
                ..row
            })
            .unwrap();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 5);
        assert!(store.node_items(SESSION).unwrap().is_empty());
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 5);
        assert_eq!(store.node_items(SESSION).unwrap().len(), items);
        assert_eq!(store.file(&key).unwrap().unwrap().parser_version, CLAUDE_VERSION);
    }

    /// Hot paths come out before cold ones, and a hot push moves a waiting path up
    #[test]
    fn queue_serves_hot_paths_first() {
        let queue = Queue::default();
        queue.push("a".into(), false);
        queue.push("b".into(), false);
        queue.push("c".into(), true);
        queue.push("b".into(), true);
        queue.push("c".into(), true);
        let order: Vec<_> = std::iter::from_fn(|| queue.try_pop()).collect();
        assert_eq!(order, [PathBuf::from("c"), "b".into(), "a".into()]);
        queue.close();
        assert_eq!(queue.pop(), None);
    }

    /// The worker discovers and ingests, then ends when the queue closes
    #[test]
    fn worker_ingests_and_stops() {
        let (dir, roots, _store) = setup();
        let queue = Arc::new(Queue::default());
        queue.close();
        spawn(dir.path().join("store.db"), roots, queue).join().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        assert_eq!(store.session_nodes(SESSION).unwrap().len(), 5);
    }

    /// Codex and Pi files are discovered, sub-agent files give no node, and each session is one main node
    #[test]
    fn ingests_codex_and_pi_files() {
        let (_dir, roots, mut store) = setup();
        let (codex, pi) = write_others(&roots);
        let queue = Queue::default();
        let now = SystemTime::now();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 5 + 3);
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 5 + 3);
        let id = format!("codex:{CODEX_ID}");
        let node = store.session_nodes(&id).unwrap().remove(0);
        assert_eq!(
            (node.kind.as_str(), node.provider.as_str(), node.parent),
            ("main", "codex", None)
        );
        assert_eq!((node.cwd.as_str(), node.model.as_str()), ("/tmp/demo", "codex-demo"));
        assert_eq!(node.title, "synthetic codex prompt");
        assert_eq!((node.tools, node.state.as_str()), (1, "working"));
        assert!(node.start > 0 && node.last > node.start);
        let items = store.node_items(&id).unwrap();
        assert_eq!(items.len(), 2);
        let row = store.file(&codex.to_string_lossy()).unwrap().unwrap();
        assert_eq!((row.provider.as_str(), row.offset), ("codex", CODEX_ROWS.len() as u64));
        let pi_node = store.session_nodes(&format!("pi:{PI_ID}")).unwrap().remove(0);
        assert_eq!((pi_node.provider.as_str(), pi_node.model.as_str()), ("pi", "pi-demo"));
        assert_eq!(store.node_items(&pi_node.id).unwrap().len(), 1);
        assert!(store.file(&pi.to_string_lossy()).unwrap().is_some());
        assert_eq!(store.search("codex", &[], None, 10).unwrap().len(), 1);
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 0);
    }

    /// A changed whole file replaces the items of its session instead of adding to them
    #[test]
    fn rereading_a_whole_file_replaces_items() {
        let (_dir, roots, mut store) = setup();
        let (codex, _) = write_others(&roots);
        let now = SystemTime::now();
        let id = format!("codex:{CODEX_ID}");
        ingest_file(&mut store, &roots, &codex, now).unwrap();
        let before = store.node_items(&id).unwrap();
        append(&codex, CODEX_MORE);
        ingest_file(&mut store, &roots, &codex, now).unwrap();
        let after = store.node_items(&id).unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(&after[..before.len()], &before[..]);
        assert_eq!(store.search("prompt", &[], None, 10).unwrap().len(), 1);
        assert_eq!(store.search("reply", &[], None, 10).unwrap().len(), 1);
        assert_eq!(store.session_nodes(&id).unwrap().len(), 1);
    }

    /// A new Codex parser version deletes and re-reads Codex data only
    #[test]
    fn version_change_rereads_one_provider() {
        let (_dir, roots, mut store) = setup();
        let (codex, pi) = write_others(&roots);
        let queue = Queue::default();
        let now = SystemTime::now();
        discover(&mut store, &roots, &queue, now).unwrap();
        drain(&mut store, &roots, &queue, now).unwrap();
        let row = store.file(&codex.to_string_lossy()).unwrap().unwrap();
        store
            .set_file(&FileRow {
                parser_version: CODEX_VERSION - 1,
                ..row
            })
            .unwrap();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 2);
        assert!(store.node_items(&format!("codex:{CODEX_ID}")).unwrap().is_empty());
        assert_eq!(store.node_items(&format!("pi:{PI_ID}")).unwrap().len(), 1);
        assert!(store.file(&pi.to_string_lossy()).unwrap().is_some());
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 2);
        assert_eq!(store.node_items(&format!("codex:{CODEX_ID}")).unwrap().len(), 2);
    }

    /// OpenCode sessions are discovered per session, replaced on re-read, and only changed ones are queued again
    #[test]
    fn ingests_opencode_sessions() {
        let (dir, roots, mut store) = setup();
        let db = roots.opencode[0].clone();
        crate::core::adapters::opencode::tests::write_db(&db);
        let queue = Queue::default();
        let now = SystemTime::now();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 5 + 2);
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 5 + 2);
        let node = store.session_nodes("opencode:ses_1").unwrap().remove(0);
        assert_eq!((node.kind.as_str(), node.provider.as_str()), ("main", "opencode"));
        assert_eq!((node.cwd.as_str(), node.model.as_str()), ("/tmp/demo", "oc-demo"));
        assert_eq!(
            (node.title.as_str(), node.tokens.input, node.tools),
            ("synthetic oc prompt", 10, 1)
        );
        assert_eq!(store.node_items("opencode:ses_1").unwrap().len(), 3);
        let source = format!("{}#ses_1", db.display());
        let row = store.file(&source).unwrap().unwrap();
        assert_eq!(
            (row.provider.as_str(), row.size, row.mtime),
            ("opencode", 3, 1775839779464)
        );
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 0);
        assert_eq!(discover_db(&mut store, &roots, &queue, &db, now).unwrap(), 0);

        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "update session_v2 set time_updated = 1775839999999 where id = 'ses_2';
             insert into session_message values ('m5','ses_2','assistant',2,1775839999000,
               '{\"content\":[{\"type\":\"text\",\"text\":\"second session reply\"}]}');",
        )
        .unwrap();
        drop(conn);
        assert_eq!(discover_db(&mut store, &roots, &queue, &db, now).unwrap(), 1);
        assert_eq!(queue.try_pop(), Some(PathBuf::from(format!("{}#ses_2", db.display()))));
        assert_eq!(
            discover_db(&mut store, &roots, &queue, &dir.path().join("other.db"), now).unwrap(),
            0
        );
        queue.push(PathBuf::from(format!("{}#ses_2", db.display())), true);
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 1);
        assert_eq!(store.node_items("opencode:ses_2").unwrap().len(), 2);
        assert_eq!(store.search("second", &[], None, 10).unwrap().len(), 2);
        assert_eq!(store.session_nodes("opencode:ses_2").unwrap().len(), 1);
        assert_eq!(store.node_items("opencode:ses_1").unwrap().len(), 3);
        assert!(!dir.path().join("opencode.db-wal").exists());
        assert!(!dir.path().join("opencode.db-shm").exists());
    }

    /// A new OpenCode parser version deletes and re-reads OpenCode data only
    #[test]
    fn opencode_version_change_rereads_one_provider() {
        let (_dir, roots, mut store) = setup();
        crate::core::adapters::opencode::tests::write_db(&roots.opencode[0]);
        let queue = Queue::default();
        let now = SystemTime::now();
        discover(&mut store, &roots, &queue, now).unwrap();
        drain(&mut store, &roots, &queue, now).unwrap();
        let row = store
            .file(&format!("{}#ses_1", roots.opencode[0].display()))
            .unwrap()
            .unwrap();
        store
            .set_file(&FileRow {
                parser_version: OPENCODE_VERSION - 1,
                ..row
            })
            .unwrap();
        assert_eq!(discover(&mut store, &roots, &queue, now).unwrap(), 2);
        assert!(store.node_items("opencode:ses_1").unwrap().is_empty());
        assert!(!store.node_items(SESSION).unwrap().is_empty());
        assert_eq!(drain(&mut store, &roots, &queue, now).unwrap(), 2);
        assert_eq!(store.node_items("opencode:ses_1").unwrap().len(), 3);
    }
}
