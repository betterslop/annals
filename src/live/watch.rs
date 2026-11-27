use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use annals::ingest::{Queue, Roots, discover_db};
use annals::store::Store;
use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::app::AppEvent;
use crate::live::manager::Manager;
use crate::live::model::Session;

/// Wait for file events to stop for this long before reading the changed files
const DEBOUNCE: Duration = Duration::from_millis(200);

/// While an agent works, send fresh sessions this often, so a quiet working agent turns stalled
const REFRESH: Duration = Duration::from_secs(10);

/// What the watcher thread is told
pub enum Change {
    /// These files changed
    Files(Vec<PathBuf>),
    /// Load the sessions that own these files and keep them loaded
    Pin(Vec<PathBuf>),
}

/// Does any agent of these sessions work
fn any_working(sessions: &[Session]) -> bool {
    sessions.iter().any(Session::working)
}

/// The OpenCode database that a changed path belongs to: the database file or its write-ahead log
fn db_of<'a>(dbs: &'a [PathBuf], path: &Path) -> Option<&'a PathBuf> {
    dbs.iter().find(|d| {
        path == d.as_path()
            || (path.parent() == d.parent()
                && path.file_name().zip(d.file_name()).is_some_and(|(p, d)| {
                    p.to_string_lossy()
                        .strip_prefix(d.to_string_lossy().as_ref())
                        .is_some_and(|rest| rest == "-wal")
                }))
    })
}

/// Watches the session folders and sends the new sessions to the app channel
///
/// The watcher thread owns `manager`. After a quiet period of `DEBOUNCE` it reads the changed Claude files into the
/// manager, queues the changed Codex and Pi files, and sends one `AppEvent::Sessions`. An OpenCode database change
/// goes to a thread that queues the changed sessions with its own store. While a session is loaded it also sends
/// one every `REFRESH` with no file change, because the stalled state and the hot set depend on the clock. The
/// thread ends when the returned watcher is dropped, so the caller must keep it alive.
pub fn spawn(
    mut manager: Manager,
    queue: Arc<Queue>,
    roots: Roots,
    store_path: PathBuf,
    app_tx: Sender<AppEvent>,
) -> notify::Result<(RecommendedWatcher, Sender<Change>)> {
    let (tx, rx) = unbounded::<Change>();
    let mut bases: Vec<PathBuf> = vec![roots.claude.clone()];
    bases.extend(roots.codex.iter().chain(&roots.pi).cloned());
    let db_dirs: Vec<PathBuf> = roots
        .opencode
        .iter()
        .filter_map(|d| d.parent().map(Path::to_path_buf))
        .collect();
    // Event paths are canonical; the roots are matched as given.
    let pairs: Vec<(PathBuf, PathBuf)> = bases
        .iter()
        .chain(&db_dirs)
        .map(|b| (std::fs::canonicalize(b).unwrap_or_else(|_| b.clone()), b.clone()))
        .collect();
    let loader = tx.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && matches!(
                ev.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            let paths = ev
                .paths
                .into_iter()
                .map(|p| {
                    pairs
                        .iter()
                        .find_map(|(canon, base)| p.strip_prefix(canon).ok().map(|r| base.join(r)))
                        .unwrap_or(p)
                })
                .collect();
            let _ = tx.send(Change::Files(paths));
        }
    })?;
    // A machine without Claude Code has no projects folder; the live view is then empty
    if roots.claude.is_dir() {
        watcher.watch(&roots.claude, RecursiveMode::Recursive)?;
    }
    for dir in roots.codex.iter().chain(&roots.pi) {
        let _ = watcher.watch(dir, RecursiveMode::Recursive);
    }
    for dir in &db_dirs {
        let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
    }
    let (db_tx, db_rx) = unbounded::<PathBuf>();
    let (db_roots, db_queue) = (roots.clone(), queue.clone());
    std::thread::spawn(move || {
        let mut store = None;
        for db in db_rx {
            if store.is_none() {
                store = Store::open(&store_path).ok();
            }
            if let Some(store) = &mut store {
                let _ = discover_db(store, &db_roots, &db_queue, &db, SystemTime::now());
            }
        }
    });
    std::thread::spawn(move || {
        let mut working = any_working(&manager.sessions(SystemTime::now()));
        loop {
            let first = match rx.recv_timeout(REFRESH) {
                Ok(change) => vec![change],
                Err(RecvTimeoutError::Timeout) if working || !manager.is_empty() => Vec::new(),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut changes = first;
            while let Ok(more) = rx.recv_timeout(DEBOUNCE) {
                changes.push(more);
            }
            let mut changed = BTreeSet::new();
            for change in changes {
                match change {
                    Change::Files(paths) => changed.extend(paths),
                    Change::Pin(paths) => paths.iter().for_each(|p| manager.pin(p)),
                }
            }
            let mut dbs = BTreeSet::new();
            for p in &changed {
                if let Some(db) = db_of(&roots.opencode, p) {
                    dbs.insert(db.clone());
                } else if p.starts_with(&roots.claude) {
                    manager.touch(p);
                } else if roots.codex.iter().chain(&roots.pi).any(|r| p.starts_with(r)) {
                    queue.push(p.clone(), true);
                }
            }
            for db in dbs {
                let _ = db_tx.send(db);
            }
            let now = SystemTime::now();
            manager.tick(now);
            let sessions = manager.sessions(now);
            working = any_working(&sessions);
            if app_tx.send(AppEvent::Sessions(sessions)).is_err() {
                break;
            }
        }
    });
    Ok((watcher, loader))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::Command;
    use std::time::Instant;

    use super::*;
    use crate::live::model::Session;
    use crate::live::scan::Options;

    const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

    /// Counts the Read calls of one plain agent
    fn reads(sessions: &[Session]) -> u32 {
        sessions
            .iter()
            .flat_map(|s| &s.agents)
            .find(|a| a.id == "a2222222222222222")
            .map_or(0, |a| a.tools.get("Read").copied().unwrap_or(0))
    }

    /// An appended line reaches the app channel as new sessions
    #[test]
    fn append_sends_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects/-tmp-demo");
        let proj = dir.path().join("-tmp-demo");
        assert!(
            Command::new("cp")
                .arg("-R")
                .arg(&src)
                .arg(&proj)
                .status()
                .unwrap()
                .success()
        );
        let queue = Arc::new(Queue::default());
        let mut manager = Manager::new(
            Options {
                root: dir.path().to_path_buf(),
                current: "-tmp-demo".to_string(),
                home: None,
            },
            queue.clone(),
        );
        manager.load(SystemTime::now());
        let before = reads(&manager.sessions(SystemTime::now()));
        let (tx, rx) = unbounded();
        let roots = Roots {
            claude: dir.path().to_path_buf(),
            ..Roots::default()
        };
        let (_watcher, _loader) = spawn(manager, queue.clone(), roots, dir.path().join("s.db"), tx).unwrap();

        let path = proj.join(SESSION).join("subagents/agent-a2222222222222222.jsonl");
        let row = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{row}").unwrap();
        drop(f);

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ev = rx.recv_timeout(left).expect("no update before the timeout");
            let AppEvent::Sessions(sessions) = ev else { continue };
            if reads(&sessions) == before + 1 {
                break;
            }
        }
        assert!(queue.try_pop().is_some());
    }
}
