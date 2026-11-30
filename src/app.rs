//! The main loop of the binary: events and the live view they drive

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use anyhow::{Result, anyhow};
use bs_tui_common::notice::Notice;
use bs_tui_common::term;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};

use annals::config::Config;
use annals::ingest::{self, Queue, Roots};
use annals::models::SessionRecord;
use annals::sessions;
use annals::store::Store;

use crate::live::manager::Manager;
use crate::live::tui::{self, spawn_input};
use crate::live::{model, scan, watch};

/// Everything the main loop waits for comes through one channel
pub enum AppEvent {
    /// The files changed; the new state of every session in scope
    Sessions(Vec<model::Session>),
    /// A page of cold sessions from the store: the request it answers, the root rows read and the sessions
    Page {
        req: u64,
        count: usize,
        sessions: Vec<model::Session>,
    },
    /// The items of a cold session from the store: the request it answers, the session, the node and item id
    /// of the first hit it found for the filter and, for each of its nodes, the node id, its source file and its items
    Items {
        req: u64,
        session: String,
        hit: Option<(String, String)>,
        agents: Vec<(String, PathBuf, Vec<model::Turn>)>,
    },
    /// The sessions that match the filter from the store: the request it answers, the sessions, the ids of the
    /// nodes that match and the node and item id of the best full-text hit
    Found {
        req: u64,
        sessions: Vec<model::Session>,
        nodes: Vec<String>,
        first: Option<(String, String)>,
    },
    /// The hits of an in-session search from the store: the request it answers, the session and the node and item id
    /// of every hit
    Within {
        req: u64,
        session: String,
        hits: Vec<(String, String)>,
    },
    /// A key press
    Key(KeyEvent),
    /// A mouse event
    Mouse(MouseEvent),
    /// The terminal size changed
    Resize(u16, u16),
    /// A short time passed while an agent works
    Tick,
}

/// What the live view shows
pub struct LiveOptions {
    /// The Claude projects folder, or none for the default
    pub root: Option<PathBuf>,
    /// The filter text the live list opens with
    pub filter: Option<String>,
    /// How many plain agents a session shows, 0 for all (running ones always show)
    pub limit: usize,
    /// The main file of a session to keep loaded, whatever its age
    pub pin: Option<PathBuf>,
}

impl Default for LiveOptions {
    /// The default limit, no filter and no pinned session
    fn default() -> Self {
        LiveOptions {
            root: None,
            filter: None,
            limit: tui::LIMIT,
            pin: None,
        }
    }
}

/// What ends or hands off the loop
pub enum AppAction {
    Quit,
    Resume(Box<SessionRecord>),
}

/// Ends the loop with the session the live view asked to resume
///
/// A session the store at `store` lacks gives a notice in the live view.
fn live_resume(live: &mut tui::App, store: &Path) -> Option<AppAction> {
    let id = live.take_resume()?;
    match Store::open(store).and_then(|s| sessions::resolve(&s, &format!("claude:{id}"))) {
        Ok(found) => Some(AppAction::Resume(Box::new(found))),
        Err(_) => {
            live.notify(Notice::info("not indexed yet; try again in a moment"));
            None
        }
    }
}

/// Routes one event to the live view; returns the action when the event ends the program or hands off
fn event(live: &mut tui::App, ev: AppEvent, store: &Path) -> Option<AppAction> {
    let key = matches!(ev, AppEvent::Key(_));
    live.event(ev);
    if !key {
        return None;
    }
    live_resume(live, store).or_else(|| live.quitting().then_some(AppAction::Quit))
}

/// Appends one line to the file in `ANNALS_LOG`, if set
pub fn debug(line: &str) {
    let Ok(path) = std::env::var("ANNALS_LOG") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Runs the live view on one terminal until the user quits or resumes a session
pub fn run(config: &Config, opts: &LiveOptions) -> Result<AppAction> {
    let home = std::env::var_os("HOME");
    let root = scan::root(opts.root.clone(), std::env::var_os("CLAUDE_CONFIG_DIR"), home.clone())
        .ok_or_else(|| anyhow!("cannot find the home folder; use --root"))?;
    let current = std::env::current_dir()
        .map(|d| scan::project_name(&d))
        .unwrap_or_default();
    let home = home.map(PathBuf::from);
    let queue = Arc::new(Queue::default());
    let mut manager = Manager::new(
        scan::Options {
            root: root.clone(),
            current,
            home: home.clone(),
        },
        queue.clone(),
    );
    let now = SystemTime::now();
    manager.load(now);
    let sessions = manager.sessions(now);
    let roots = Roots {
        claude: root,
        codex: config.codex_paths(),
        pi: config.pi_paths(),
        opencode: config.opencode_paths(),
    };
    debug(&format!("start, {} sessions", sessions.len()));
    let store = Config::store_path();
    let (tx, rx) = crossbeam_channel::unbounded();
    let store_tx = tx.clone();
    let (_watcher, loader) = watch::spawn(manager, queue.clone(), roots.clone(), store.clone(), tx.clone())?;
    if let Some(path) = &opts.pin {
        let _ = loader.send(watch::Change::Pin(vec![path.clone()]));
    }
    let paused = Arc::new(AtomicBool::new(false));
    let working = Arc::new(AtomicBool::new(false));
    let warm = Arc::new(AtomicBool::new(false));

    // `term::init` asks the terminal for its background and reads the answer; start the key reader after it
    let mut terminal = term::init(true);
    spawn_input(tx, paused.clone(), working.clone(), warm.clone());
    let result = (|| {
        let size = terminal.size()?;
        let mut live = tui::App::setup(
            sessions,
            None,
            opts.filter.as_deref(),
            home,
            opts.limit,
            (size.width, size.height),
        );
        let mut started = false;
        loop {
            live.before_draw(&working, &warm);
            terminal.draw(|f| live.draw(f))?;
            if !started {
                started = true;
                ingest::spawn(store.clone(), roots.clone(), queue.clone());
                live.attach_store(store.clone(), store_tx.clone());
                continue;
            }
            let Ok(first) = rx.recv() else {
                return Ok(AppAction::Quit);
            };
            for ev in std::iter::once(first).chain(rx.try_iter().collect::<Vec<_>>()) {
                if let Some(action) = event(&mut live, ev, &store) {
                    return Ok(action);
                }
            }
            if live.run_cmds(&mut terminal, &paused)? {
                return Ok(AppAction::Quit);
            }
        }
    })();
    term::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    /// A temp folder and a store path in it
    fn store() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        (dir, path)
    }

    /// Sends a key to the live view; returns the action it caused
    fn press(live: &mut tui::App, store: &Path, code: KeyCode, mods: KeyModifiers) -> Option<AppAction> {
        event(live, AppEvent::Key(KeyEvent::new(code, mods)), store)
    }

    /// Sends each char as a key
    fn type_text(live: &mut tui::App, store: &Path, text: &str) {
        for c in text.chars() {
            press(live, store, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    /// A live view over an empty list
    fn empty() -> tui::App {
        tui::App::setup(Vec::new(), None, None, None, tui::LIMIT, (100, 30))
    }

    #[test]
    fn quit_ends_the_loop() {
        let (_dir, store) = store();
        let mut live = empty();
        let action = press(&mut live, &store, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(action, Some(AppAction::Quit)), "ctrl-c");

        let mut live = empty();
        type_text(&mut live, &store, ":q");
        let action = press(&mut live, &store, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(action, Some(AppAction::Quit)), ":q");

        let mut live = empty();
        press(&mut live, &store, KeyCode::Esc, KeyModifiers::NONE);
        let action = press(&mut live, &store, KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(matches!(action, Some(AppAction::Quit)), "q");
    }

    /// Adds a Claude session named `id` to the store at `path`
    fn index(path: &Path, id: &str) {
        let node = annals::store::Node {
            id: id.to_string(),
            session: id.to_string(),
            kind: "main".to_string(),
            provider: "claude".to_string(),
            title: "deploy".to_string(),
            start: 1,
            last: 1,
            ..annals::store::Node::default()
        };
        Store::open(path).unwrap().upsert_nodes(&[node]).unwrap();
    }

    /// The text on the screen
    fn screen(live: &tui::App) -> String {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        t.draw(|f| live.draw(f)).unwrap();
        t.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    /// The live view over the fixtures, filtered to the fixture session, with its agent menu open
    fn live_menu(store: &Path) -> tui::App {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects");
        let main = root.join("-tmp-demo/aaaaaaaa-0000-4000-8000-000000000001.jsonl");
        let now = std::fs::metadata(main).and_then(|m| m.modified()).unwrap();
        let mut scan = scan::Scan::new(scan::Options {
            root,
            current: "-tmp-demo".to_string(),
            home: None,
        });
        scan.load(now);
        let mut live = tui::App::setup(
            scan.sessions(now),
            None,
            Some("session:aaaaaaaa-0000-4000-8000-000000000001"),
            None,
            tui::LIMIT,
            (100, 30),
        );
        press(&mut live, store, KeyCode::Char('o'), KeyModifiers::CONTROL);
        live
    }

    #[test]
    fn live_resume_of_an_indexed_session_ends_the_loop_with_it() {
        let (_dir, store) = store();
        let id = "aaaaaaaa-0000-4000-8000-000000000001";
        index(&store, id);
        let mut live = live_menu(&store);
        let action = press(&mut live, &store, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(action, Some(AppAction::Resume(s)) if s.id == format!("claude:{id}")));
    }

    #[test]
    fn live_resume_of_an_unknown_session_shows_a_notice() {
        let (_dir, store) = store();
        let mut live = live_menu(&store);
        let action = press(&mut live, &store, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(action.is_none());
        assert!(screen(&live).contains("not indexed yet"));
    }
}
