//! The list screen: sessions, runs, phases and agents as a tree, with a summary of the selected agent.
//! With no row selected, the right pane shows an overview of every agent.
//! `Enter` on an agent or a session opens its detail screen.
//!
//! `App` is plain state. `run` feeds it terminal input, a tick and the sessions that the watcher sends.

mod cold;
mod detail;
mod draw;
mod format;
mod help;
mod item;
mod keys;
mod syntax;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use annals::util::FIELDS;
use anyhow::Result;
use bs_tui_common::clipboard;
use bs_tui_common::cmdline::{self, CommandLine};
use bs_tui_common::filter::FilterBox;
use bs_tui_common::list;
use bs_tui_common::notice::Notice;
use bs_tui_common::picker::Picker;
use bs_tui_common::query::{FieldValue, Kind, Record};
use bs_tui_common::term;
use bs_tui_common::theme;
use crossbeam_channel::Sender;
use ratatui::crossterm::event::{self, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{DefaultTerminal, Frame};

use self::cold::Sort;
use self::detail::Detail;
use self::item::ItemPane;
use crate::app::AppEvent;
use crate::live::model::{Agent, Cache, Run, Session, State, Turn};

/// How many plain agents a session shows by default
pub const LIMIT: usize = 5;

/// How often the screen redraws while an agent works, for the spinner and the `ago` times
const TICK: Duration = Duration::from_millis(100);

/// Shown for a workflow agent with no phase title
pub(super) const NO_PHASE: &str = "(no phase)";

/// The pane that has the movement keys
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    List,
    Conversation,
}

/// A place in the session tree, as indexes into `App::sessions`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Node {
    Session(usize),
    Run(usize, usize),
    Phase(usize, usize, usize),
    Plain(usize, usize),
    Member(usize, usize, usize, usize),
    More(usize),
}

impl Node {
    /// How far the row is indented
    pub(super) fn depth(self) -> usize {
        match self {
            Node::Session(_) => 0,
            Node::Run(..) | Node::Plain(..) | Node::More(_) => 1,
            Node::Phase(..) => 2,
            Node::Member(..) => 3,
        }
    }
}

impl Node {
    /// The index of the session the node belongs to
    pub(super) fn session(self) -> usize {
        match self {
            Node::Session(si)
            | Node::Run(si, _)
            | Node::Phase(si, ..)
            | Node::Plain(si, _)
            | Node::Member(si, ..)
            | Node::More(si) => si,
        }
    }
}

/// One visible row: its place in the tree and a key that survives a new snapshot
pub(super) struct Row {
    pub(super) node: Node,
    pub(super) key: String,
}

/// What the screen asks the event loop to do
pub(super) enum Cmd {
    Quit,
    Run(Job),
}

/// A program the terminal is given to, with its arguments
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Job {
    pub(super) program: String,
    pub(super) args: Vec<String>,
}

impl Job {
    /// Opens `path` in `$EDITOR` (default `vi`)
    pub(super) fn editor(path: &Path) -> Self {
        let editor = std::env::var("EDITOR").unwrap_or_default();
        let mut words = editor.split_whitespace().map(str::to_string);
        let program = words.next().unwrap_or_else(|| "vi".to_string());
        let mut args: Vec<String> = words.collect();
        args.push(path.display().to_string());
        Job { program, args }
    }
}

/// The values the filter popup offers after a field name, from the loaded agents
fn filter_values(sessions: &[Session], field: &str) -> Vec<String> {
    let mut values: BTreeSet<String> = BTreeSet::new();
    if field == "state" {
        values.extend(
            [
                State::Working,
                State::Waiting,
                State::Stalled,
                State::Done,
                State::Error,
            ]
            .map(|s| s.label().to_string()),
        );
    }
    if field == "cache" {
        values.extend([Cache::Warm, Cache::Expiring, Cache::Cold].map(|c| c.label().to_string()));
    }
    for s in sessions {
        match field {
            "project" => {
                values.insert(s.label.clone());
            }
            "session" => {
                values.insert(s.id.clone());
            }
            "run" => values.extend(s.runs.iter().map(|r| r.name.clone())),
            "phase" => values.extend(s.runs.iter().flat_map(|r| r.phases.iter()).map(|p| p.title.clone())),
            "type" => values.extend(s.all_agents().map(|a| a.kind.clone())),
            "model" => values.extend(s.all_agents().map(|a| a.model.clone())),
            "effort" => values.extend(s.all_agents().map(|a| a.effort.clone())),
            _ => {}
        }
    }
    values.into_iter().filter(|v| !v.is_empty()).collect()
}

/// One agent as the `/` filter sees it
struct Rec<'a> {
    session: &'a Session,
    run: Option<&'a Run>,
    phase: &'a str,
    agent: &'a Agent,
    now: SystemTime,
    hits: &'a [String],
}

impl Record for Rec<'_> {
    /// The cells joined: the agent's own and those of the rows above it in the tree
    fn text(&self) -> Cow<'_, str> {
        Cow::Owned(self.cells().join(" "))
    }

    /// The label and the last action, then the session title, project label and folder, and the run and phase
    ///
    /// The words that a full-text search found in the agent's items come last
    ///
    /// A text term on a parent row then keeps or drops the whole subtree, so `-word` drops a session with its agents
    fn cells(&self) -> Vec<Cow<'_, str>> {
        let mut cells = vec![
            Cow::Borrowed(self.agent.label.as_str()),
            Cow::Borrowed(self.agent.last_action.as_str()),
            Cow::Borrowed(self.session.title.as_str()),
            Cow::Borrowed(self.session.label.as_str()),
            Cow::Borrowed(self.session.project.as_str()),
        ];
        if let Some(r) = self.run {
            cells.push(Cow::Borrowed(r.name.as_str()));
            cells.push(Cow::Borrowed(self.phase));
        }
        cells.extend(self.hits.iter().map(|h| Cow::Borrowed(h.as_str())));
        cells
    }

    /// The fields `state`, `phase`, `type`, `model`, `effort`, `project`, `run`, `session`, `cache`, `provider` and
    /// `title`
    ///
    /// `effort` never matches an agent whose effort is unknown
    /// `session` matches the start of the session id; a `/regex/` value matches anywhere. `project` matches the
    /// label or the project folder name
    fn field(&self, name: &str, value: &FieldValue) -> bool {
        match name {
            "state" => value.is_match(self.agent.state.label()),
            "cache" => self
                .agent
                .cache(self.now)
                .is_some_and(|(c, _)| value.is_match(c.label())),
            "phase" => value.is_match(self.phase),
            "provider" => value.is_match(&self.session.provider),
            "title" => value.is_match(&self.session.title) || value.is_match(&self.agent.label),
            "type" => value.is_match(&self.agent.kind),
            "model" => value.is_match(&self.agent.model),
            "effort" => !self.agent.effort.is_empty() && value.is_match(&self.agent.effort),
            "project" => value.is_match(&self.session.label) || value.is_match(&self.session.project),
            "run" => self
                .run
                .is_some_and(|r| value.is_match(&r.name) || value.is_match(&r.id)),
            "session" if value.pattern.kind == Kind::Regex => value.is_match(&self.session.id),
            "session" => {
                let (id, want) = (self.session.id.as_bytes(), value.pattern.text.as_bytes());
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

/// The list screen state
pub(crate) struct App {
    sessions: Vec<Session>,
    rows: Vec<Row>,
    sel: Option<usize>,
    limit: usize,
    open: BTreeSet<String>,
    offset: usize,
    scroll: usize,
    files_scroll: usize,
    focus: Focus,
    cursor: usize,
    cursor_turn: Option<(String, Turn)>,
    item: Option<ItemPane>,
    home: Option<PathBuf>,
    filter: FilterBox,
    cmdline: CommandLine,
    help: Option<u16>,
    menu: Option<usize>,
    sort_picker: Option<(Picker, Vec<Sort>)>,
    provider_picker: Option<(Picker, Vec<String>)>,
    delete: Option<Delete>,
    detail: Option<Detail>,
    notice: Option<Notice>,
    size: (u16, u16),
    now: SystemTime,
    scope: Option<Duration>,
    cmds: Vec<Cmd>,
    reader: Option<cold::Reader>,
    sort: Sort,
    base: Vec<String>,
    answer: Vec<String>,
    hot: usize,
    /// The tint of each session in the overview conversation by id, for `draw::session_tint`. A session keeps its tint
    /// while it stays there
    tints: BTreeMap<String, usize>,
    page_req: u64,
    paging: bool,
    exhausted: bool,
    store_offset: usize,
    items_req: u64,
    items_for: Option<String>,
    search_req: u64,
    found: BTreeSet<String>,
    extra: BTreeSet<String>,
    hit: Option<(String, String)>,
    seek: bool,
    pane_search: FilterBox,
    pane_req: u64,
    pane_found: Vec<(String, String)>,
    resume: Option<String>,
    copy: fn(&str) -> io::Result<()>,
    remove: fn(&[PathBuf]) -> Result<(), String>,
}

/// A session delete that waits for `y`: the selected popup item, the session and the paths that go to the trash
pub(super) struct Delete {
    pub(super) selected: usize,
    pub(super) id: String,
    pub(super) title: String,
    pub(super) paths: Vec<PathBuf>,
    pub(super) files: usize,
}

/// The files of session `s`: `<id>.jsonl` and the `<id>/` folder next to it, those that exist
fn session_paths(s: &Session) -> Vec<PathBuf> {
    let file = format!("{}.jsonl", s.id);
    let Some(project) = s.all_agents().find_map(|a| {
        a.path
            .ancestors()
            .skip(1)
            .find(|p| p.join(&file).is_file() || p.join(&s.id).is_dir())
    }) else {
        return Vec::new();
    };
    [project.join(&file), project.join(&s.id)]
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

/// The number of files at `path`, counting every file under a folder
fn count_files(path: &Path) -> usize {
    match std::fs::read_dir(path) {
        Ok(entries) => entries.flatten().map(|e| count_files(&e.path())).sum(),
        Err(_) => usize::from(path.is_file()),
    }
}

impl App {
    /// A screen of `sessions` with typing on
    fn new(sessions: Vec<Session>, now: SystemTime) -> Self {
        let mut app = App {
            hot: sessions.len(),
            tints: BTreeMap::new(),
            base: sessions.iter().map(|s| s.id.clone()).collect(),
            sessions,
            rows: Vec::new(),
            sel: None,
            limit: LIMIT,
            open: BTreeSet::new(),
            offset: 0,
            scroll: 0,
            files_scroll: 0,
            focus: Focus::List,
            cursor: 0,
            cursor_turn: None,
            item: None,
            home: None,
            filter: FilterBox::new(FIELDS),
            cmdline: CommandLine::new(cmdline::with_shared(&[])),
            help: None,
            menu: None,
            sort_picker: None,
            provider_picker: None,
            delete: None,
            detail: None,
            notice: None,
            size: (0, 0),
            now,
            scope: None,
            cmds: Vec::new(),
            reader: None,
            sort: Sort::default(),
            answer: Vec::new(),
            page_req: 0,
            paging: false,
            exhausted: false,
            store_offset: 0,
            items_req: 0,
            items_for: None,
            search_req: 0,
            found: BTreeSet::new(),
            extra: BTreeSet::new(),
            hit: None,
            seek: false,
            pane_search: FilterBox::closed(&[]),
            pane_req: 0,
            pane_found: Vec::new(),
            resume: None,
            copy: clipboard::copy,
            remove: |paths| trash::delete_all(paths).map_err(|e| e.to_string()),
        };
        app.set_tints();
        app.rebuild();
        app
    }

    /// Gives a tint to each session with a line in the overview conversation
    ///
    /// A session keeps its tint while it has a line there. A new one gets the least used tint, so up to
    /// `theme::TINTS` sessions get different tints. The screen height is the most lines the conversation can show
    fn set_tints(&mut self) {
        let mut shown: Vec<String> = Vec::new();
        for (_, _, s, ..) in draw::overview_entries(self).into_iter().take(self.size.1 as usize) {
            if !shown.contains(&s.id) {
                shown.push(s.id.clone());
            }
        }
        self.tints.retain(|id, _| shown.contains(id));
        for id in shown {
            if !self.tints.contains_key(&id) {
                let mut used = [0usize; theme::TINTS];
                for n in self.tints.values() {
                    used[n % theme::TINTS] += 1;
                }
                let least = (0..theme::TINTS).min_by_key(|n| used[*n]).unwrap_or(0);
                self.tints.insert(id, least);
            }
        }
    }

    /// Takes the new state of every hot session and keeps the selected row
    ///
    /// The cold sessions stay after the hot ones, except those that are hot now. A scrolled summary keeps its top
    /// item in place when new items arrive. The item pane stays on its item
    fn set_sessions(&mut self, sessions: Vec<Session>) {
        let top = Some(self.scroll)
            .filter(|n| *n > 0)
            .and_then(|n| draw::conversation(self).get(n).map(draw::ConvItem::key));
        let cold = self.sessions.split_off(self.hot);
        self.hot = sessions.len();
        let ids: BTreeSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let cold: Vec<Session> = cold.into_iter().filter(|s| !ids.contains(s.id.as_str())).collect();
        self.sessions = sessions;
        self.sessions.extend(cold);
        self.set_tints();
        if self.sort != Sort::Start {
            self.sort_hot();
        }
        self.exhausted = false;
        self.rebuild();
        let moved = top.and_then(|(id, turn)| {
            draw::conversation(self)
                .iter()
                .position(|c| c.agent.id == id && c.turn.same(&turn))
        });
        if let Some(i) = moved {
            self.scroll = i;
        }
        self.refresh_item();
        self.fix_cursor();
        self.refresh_detail();
    }

    /// Sets the filter text, stops typing and selects the first match
    fn start_filter(&mut self, text: &str) {
        for c in text.chars() {
            self.filter.key(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        self.filter.stop();
        self.refilter();
    }

    /// Stores the terminal size
    fn resize(&mut self, w: u16, h: u16) {
        self.size = (w, h);
        self.set_tints();
        self.fix_offset();
        self.fit_item();
    }

    /// Does any agent work
    fn working(&self) -> bool {
        self.sessions.iter().any(Session::working)
    }

    /// Does any agent have a cache that is warm or expiring
    fn warm(&self) -> bool {
        self.sessions
            .iter()
            .flat_map(Session::all_agents)
            .any(|a| matches!(a.cache(self.now), Some((Cache::Warm | Cache::Expiring, _))))
    }

    /// Does the filter keep this agent
    fn keeps(&self, session: &Session, run: Option<&Run>, phase: &str, agent: &Agent) -> bool {
        self.filter.is_match(&Rec {
            session,
            run,
            phase,
            agent,
            now: self.now,
            hits: &[],
        })
    }

    /// Does the list keep this agent: the store found it, or the filter keeps it
    ///
    /// With a store attached, the filter does not decide for a cold session
    fn kept(&self, si: usize, run: Option<&Run>, phase: &str, agent: &Agent) -> bool {
        self.found.contains(&agent.id)
            || (!(self.reader.is_some() && si >= self.hot) && self.keeps(&self.sessions[si], run, phase, agent))
    }

    /// Is plain agent `ai` of `s` left out of the list by the limit
    ///
    /// Agents are newest first. A working agent always shows, and so does every agent with a filter on, with the
    /// limit 0 or while the session is expanded
    fn cut(&self, s: &Session, ai: usize) -> bool {
        self.limit > 0
            && !self.filter.active()
            && ai >= self.limit
            && s.agents[ai].state != State::Working
            && !self.open.contains(&format!("x:{}", s.id))
    }

    /// Does the session end with an expander row: `K more`, or `show less` once expanded
    fn has_more(&self, s: &Session) -> bool {
        (0..s.agents.len()).any(|ai| self.cut(s, ai))
            || (self.limit > 0
                && !self.filter.active()
                && s.agents.len() > self.limit
                && self.open.contains(&format!("x:{}", s.id)))
    }

    /// Is the run folded to one row
    ///
    /// A done run folds unless it was expanded; a filter shows every row
    fn folded(&self, r: &Run) -> bool {
        self.foldable(r) && !self.open.contains(&format!("r:{}", r.id))
    }

    /// Can the run fold: it is done and no filter is on
    fn foldable(&self, r: &Run) -> bool {
        !self.filter.active() && r.state() == State::Done
    }

    /// The key that `Enter` or a click on `node` toggles in `open`, for an expander row or a done run
    fn toggle_key(&self, node: Node) -> Option<String> {
        match node {
            Node::More(si) => Some(format!("x:{}", self.sessions[si].id)),
            Node::Run(si, ri) => Some(&self.sessions[si].runs[ri])
                .filter(|r| self.foldable(r))
                .map(|r| format!("r:{}", r.id)),
            _ => None,
        }
    }

    /// Expands or folds the session or run that `key` names
    ///
    /// The selection stays on its row by key; when that row is gone it moves to the row of `key`
    fn toggle(&mut self, key: String) {
        let keep = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.key.clone());
        if !self.open.remove(&key) {
            self.open.insert(key.clone());
        }
        self.rebuild();
        let at = |k: &str| self.rows.iter().position(|r| r.key == k);
        if let Some(i) = keep.and_then(|k| at(&k)).or_else(|| at(&key)) {
            self.sel = Some(i);
        }
        self.fix_offset();
    }

    /// Builds the visible rows: every row, or only the matching agents with their parents
    ///
    /// The selection stays on the same row by key; when that row is gone it stays on the same index.
    /// With no selection, none is made: the overview shows.
    fn rebuild(&mut self) {
        let keep = self.sel.and_then(|i| self.rows.get(i)).map(|r| r.key.clone());
        let all = !self.filter.active();
        let mut rows = Vec::new();
        for (si, s) in self.sessions.iter().enumerate() {
            let mut body = Vec::new();
            for (ri, r) in s.runs.iter().enumerate() {
                let mut run_rows = Vec::new();
                for (pi, p) in r.phases.iter().enumerate() {
                    let phase = if p.title.is_empty() { NO_PHASE } else { p.title.as_str() };
                    let mut members: Vec<Row> = p
                        .agents
                        .iter()
                        .enumerate()
                        .filter(|(_, a)| all || self.kept(si, Some(r), phase, a))
                        .map(|(ai, a)| Row {
                            node: Node::Member(si, ri, pi, ai),
                            key: a.id.clone(),
                        })
                        .collect();
                    if all || !members.is_empty() {
                        run_rows.push(Row {
                            node: Node::Phase(si, ri, pi),
                            key: format!("p:{}:{}", r.id, p.title),
                        });
                        run_rows.append(&mut members);
                    }
                }
                if self.folded(r) {
                    run_rows.clear();
                }
                if all || !run_rows.is_empty() {
                    body.push(Row {
                        node: Node::Run(si, ri),
                        key: format!("r:{}", r.id),
                    });
                    body.append(&mut run_rows);
                }
            }
            for (ai, a) in s.agents.iter().enumerate() {
                if (all || self.kept(si, None, "", a)) && !self.cut(s, ai) {
                    body.push(Row {
                        node: Node::Plain(si, ai),
                        key: a.id.clone(),
                    });
                }
            }
            if self.has_more(s) {
                body.push(Row {
                    node: Node::More(si),
                    key: format!("x:{}", s.id),
                });
            }
            let main_kept = s.main.as_ref().is_some_and(|m| self.kept(si, None, "", m));
            if all || main_kept || !body.is_empty() {
                rows.push(Row {
                    node: Node::Session(si),
                    key: format!("s:{}", s.id),
                });
                rows.append(&mut body);
            }
        }
        self.rows = rows;
        if let Some(i) = keep.and_then(|k| self.rows.iter().position(|r| r.key == k)) {
            self.sel = Some(i);
        }
        if self.sel.is_some() {
            list::clamp(&mut self.sel, self.rows.len());
        }
        self.fix_offset();
    }

    /// Rebuilds the rows after the filter changed and asks the store for the matches
    ///
    /// With no selection, it selects the first row.
    fn refilter(&mut self) {
        if self.sort == Sort::Relevance && !self.searching() {
            self.set_sort(Sort::Active);
            self.notice = Some(Notice::info("sort: active"));
        }
        self.search();
        self.rebuild();
        list::clamp(&mut self.sel, self.rows.len());
        self.fix_offset();
    }

    /// The agent of a node
    ///
    /// An agent row, or a session row with a main agent
    fn agent_at(&self, node: Node) -> Option<&Agent> {
        match node {
            Node::Session(si) => self.sessions[si].main.as_ref(),
            Node::Plain(si, ai) => self.sessions[si].agents.get(ai),
            Node::Member(si, ri, pi, ai) => self.sessions[si].runs[ri].phases[pi].agents.get(ai),
            _ => None,
        }
    }

    /// The selected agent, if an agent row is selected
    fn selected_agent(&self) -> Option<&Agent> {
        let row = self.rows.get(self.sel?)?;
        self.agent_at(row.node)
    }

    /// Selects visible row `i`
    fn select(&mut self, i: usize) {
        self.sel = Some(i);
        self.fix_offset();
    }

    /// Scrolls the list so the selected row shows
    fn fix_offset(&mut self) {
        let h = draw::list_height(self.size).max(1);
        if let Some(s) = self.sel {
            if s < self.offset {
                self.offset = s;
            } else if s >= self.offset + h {
                self.offset = s + 1 - h;
            }
        }
        if self.rows.len() <= h {
            self.offset = 0;
        } else {
            self.offset = self.offset.min(self.rows.len() - h);
        }
    }

    /// Copies `text` and shows a notice with the result
    fn copy_text(&mut self, text: &str) {
        self.notice = Some(match (self.copy)(text) {
            Ok(()) => Notice::ok("copied to clipboard"),
            Err(e) => Notice::error(format!("copy failed: {e}")),
        });
    }
}

/// Sends key and mouse events, a tick every `TICK` while an agent works and a tick every second while a cache is warm
///
/// It stops when the channel closes. While `paused`, it leaves the terminal alone.
pub(crate) fn spawn_input(
    tx: Sender<AppEvent>,
    paused: Arc<AtomicBool>,
    working: Arc<AtomicBool>,
    warm: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        loop {
            if paused.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let wait = if working.load(Ordering::Relaxed) {
                TICK
            } else {
                Duration::from_secs(1)
            };
            let ev = match event::poll(wait) {
                Ok(true) => match event::read() {
                    Ok(Input::Key(k)) if k.kind != KeyEventKind::Release => AppEvent::Key(k),
                    Ok(Input::Mouse(m)) => AppEvent::Mouse(m),
                    Ok(Input::Resize(w, h)) => AppEvent::Resize(w, h),
                    Ok(_) => continue,
                    Err(_) => break,
                },
                Ok(false) if working.load(Ordering::Relaxed) || warm.load(Ordering::Relaxed) => AppEvent::Tick,
                Ok(false) => continue,
                Err(_) => break,
            };
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
}

/// Runs `job` and returns its exit code, or 0 when a signal ended it
fn spawn(job: &Job) -> io::Result<i32> {
    Ok(Command::new(&job.program).args(&job.args).status()?.code().unwrap_or(0))
}

/// Gives the terminal to `job`, waits, and takes it back
fn hand_over(terminal: &mut DefaultTerminal, job: &Job) -> io::Result<i32> {
    term::restore();
    let code = spawn(job);
    *terminal = term::init(true);
    code
}

/// Runs `job` with `runner` and returns the notice for a missing program or a failure
///
/// A program that is not on PATH gives an info notice, a non-zero exit code an error notice.
fn run_job(runner: &mut dyn FnMut(&Job) -> io::Result<i32>, job: &Job) -> Option<Notice> {
    match runner(job) {
        Ok(0) => None,
        Ok(code) => Some(Notice::error(format!("{} exited with code {code}", job.program))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Some(Notice::info(format!("{} not found on PATH", job.program)))
        }
        Err(e) => Some(Notice::error(format!("cannot run {}: {e}", job.program))),
    }
}

impl App {
    /// A screen of `sessions` sized `size`, with `filter` text applied
    ///
    /// `scope` is the time the empty overview names, or none. `home` is the home folder the summary shows as `~`.
    /// `limit` is how many plain agents a session shows, 0 for all
    pub(crate) fn setup(
        sessions: Vec<Session>,
        scope: Option<Duration>,
        filter: Option<&str>,
        home: Option<PathBuf>,
        limit: usize,
        size: (u16, u16),
    ) -> Self {
        let mut app = App::new(sessions, SystemTime::now());
        app.scope = scope;
        app.limit = limit;
        app.home = home;
        if let Some(text) = filter {
            app.start_filter(text);
        }
        app.resize(size.0, size.1);
        app
    }

    /// Applies one event
    pub(crate) fn event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Sessions(s) => {
                self.base = s.iter().map(|s| s.id.clone()).collect();
                self.set_sessions(s);
            }
            AppEvent::Key(k) => {
                self.exhausted = false;
                self.key(k);
            }
            AppEvent::Mouse(m) => {
                self.exhausted = false;
                self.mouse(m);
            }
            AppEvent::Resize(w, h) => self.resize(w, h),
            AppEvent::Tick => self.refresh_detail(),
            AppEvent::Page { req, count, sessions } => self.page(req, count, sessions),
            AppEvent::Items {
                req,
                session,
                hit,
                agents,
            } => self.cold_items(req, &session, hit, agents),
            AppEvent::Found {
                req,
                sessions,
                nodes,
                first,
            } => self.found(req, sessions, nodes, first),
            AppEvent::Within { req, session, hits } => self.within(req, &session, hits),
        }
        self.read_more();
    }

    /// Updates the clock and tells the input thread whether agents work and whether a cache is warm
    pub(crate) fn before_draw(&mut self, working: &AtomicBool, warm: &AtomicBool) {
        working.store(self.working(), Ordering::Relaxed);
        self.now = SystemTime::now();
        warm.store(self.warm(), Ordering::Relaxed);
    }

    /// Draws the list screen
    pub(crate) fn draw(&self, f: &mut Frame) {
        draw::draw(self, f);
    }

    /// Takes the id of the session the user asked to resume
    pub(crate) fn take_resume(&mut self) -> Option<String> {
        self.resume.take()
    }

    /// Shows `notice` until the next key
    pub(crate) fn notify(&mut self, notice: Notice) {
        self.notice = Some(notice);
    }

    /// Did the user ask to quit
    pub(crate) fn quitting(&self) -> bool {
        self.cmds.iter().any(|c| matches!(c, Cmd::Quit))
    }

    /// Runs the pending commands and returns whether the user quit
    ///
    /// The input thread stays quiet while `paused` is set and a program has the terminal.
    pub(crate) fn run_cmds(&mut self, terminal: &mut DefaultTerminal, paused: &AtomicBool) -> Result<bool> {
        for cmd in std::mem::take(&mut self.cmds) {
            match cmd {
                Cmd::Quit => return Ok(true),
                Cmd::Run(job) => {
                    // The input thread must not read the keys of the program.
                    paused.store(true, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(150));
                    let notice = run_job(&mut |j| hand_over(terminal, j), &job);
                    paused.store(false, Ordering::Relaxed);
                    if notice.is_some() {
                        self.notice = notice;
                    }
                    let size = terminal.size()?;
                    self.resize(size.width, size.height);
                }
            }
        }
        Ok(false)
    }
}
