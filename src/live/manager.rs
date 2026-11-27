use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use annals::ingest::{HOT_WINDOW, Queue};

use crate::live::model::Session;
use crate::live::scan::{Options, Scan};

/// The hot Claude sessions in memory
///
/// A session is hot while a file changed within `HOT_WINDOW`, or an agent is working, waiting or stalled and a file
/// changed within `NOT_DONE_WINDOW`. A session that stops being hot is dropped and its files go to
/// the ingest queue, so the store has it. A pinned session stays loaded.
pub struct Manager {
    scan: Scan,
    queue: Arc<Queue>,
    pinned: BTreeSet<PathBuf>,
}

impl Manager {
    /// Creates a manager with nothing loaded
    pub fn new(opts: Options, queue: Arc<Queue>) -> Self {
        Manager {
            scan: Scan::new(opts),
            queue,
            pinned: BTreeSet::new(),
        }
    }

    /// Loads the sessions in scope of the options and keeps the hot ones
    ///
    /// The rest are the store's, so nothing is queued for them.
    pub fn load(&mut self, now: SystemTime) {
        self.scan.load(now);
        self.scan.evict(now, HOT_WINDOW, &self.pinned);
    }

    /// Reads a changed file and queues it hot
    ///
    /// A file of a session that is not loaded loads the session, so it is hot again.
    pub fn touch(&mut self, path: &Path) {
        if self.scan.key(path).is_some() {
            self.queue.push(path.to_path_buf(), true);
            self.scan.refresh(path);
        }
    }

    /// Loads the session that owns a path and keeps it loaded
    pub fn pin(&mut self, path: &Path) {
        if let Some(key) = self.scan.key(path) {
            self.pinned.insert(key);
            self.scan.refresh(path);
        }
    }

    /// Drops the sessions that are no longer hot and queues their files
    pub fn tick(&mut self, now: SystemTime) {
        for path in self.scan.evict(now, HOT_WINDOW, &self.pinned) {
            self.queue.push(path, false);
        }
    }

    /// The loaded sessions: the current project first, then the newest start first
    pub fn sessions(&self, now: SystemTime) -> Vec<Session> {
        self.scan.sessions(now)
    }

    /// Is no session loaded
    pub fn is_empty(&self) -> bool {
        self.scan.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use annals::core::layout::files_under;

    use super::*;
    use crate::live::scan::NOT_DONE_WINDOW;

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

    /// Sets the mtime of every file below a folder
    fn touch_all(dir: &Path, t: SystemTime) {
        for f in files_under(dir) {
            std::fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
    }

    /// Temp root with the fixture project and every file older than the hot window
    fn cold_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects/-tmp-demo");
        copy(&src, &dir.path().join("-tmp-demo"));
        touch_all(dir.path(), SystemTime::now() - Duration::from_secs(3 * 24 * 3600));
        dir
    }

    /// A manager over `root`
    fn manager(root: &Path) -> (Manager, Arc<Queue>) {
        let queue = Arc::new(Queue::default());
        let opts = Options {
            root: root.to_path_buf(),
            current: "-tmp-demo".to_string(),
            home: None,
        };
        (Manager::new(opts, queue.clone()), queue)
    }

    /// The main file of the fixture session
    fn main_file(root: &Path) -> PathBuf {
        root.join("-tmp-demo").join(format!("{SESSION}.jsonl"))
    }

    /// Pops every queued path
    fn queued(queue: &Queue) -> Vec<PathBuf> {
        std::iter::from_fn(|| queue.try_pop()).collect()
    }

    /// A session that is not done stays only while a file changed within `NOT_DONE_WINDOW`
    #[test]
    fn not_done_session_is_bound_by_the_window() {
        let dir = cold_root();
        touch_all(dir.path(), SystemTime::now() - Duration::from_secs(1800));
        let (mut m, queue) = manager(dir.path());
        m.load(SystemTime::now());
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);
        m.tick(SystemTime::now() + NOT_DONE_WINDOW);
        assert!(m.is_empty());
        assert_eq!(queued(&queue).len(), 5);
    }

    /// A session with a recent file loads and stays; startup drops cold ones without queueing
    #[test]
    fn load_keeps_hot_and_drops_cold() {
        let dir = cold_root();
        let (mut cold, queue) = manager(dir.path());
        cold.load(SystemTime::now());
        assert!(cold.is_empty());
        assert!(queued(&queue).is_empty());

        touch_all(dir.path(), SystemTime::now());
        let (mut hot, _) = manager(dir.path());
        hot.load(SystemTime::now());
        assert_eq!(hot.sessions(SystemTime::now()).len(), 1);
    }

    /// A session that leaves the hot set leaves memory and its files reach the queue
    #[test]
    fn leaving_the_hot_set_queues_files_and_drops_memory() {
        let dir = cold_root();
        touch_all(dir.path(), SystemTime::now());
        let (mut m, queue) = manager(dir.path());
        m.load(SystemTime::now());
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);

        m.tick(SystemTime::now());
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);
        assert!(queued(&queue).is_empty());

        m.tick(SystemTime::now() + Duration::from_secs(3 * 24 * 3600));
        assert!(m.is_empty());
        let paths = queued(&queue);
        assert!(paths.contains(&main_file(dir.path())));
        assert_eq!(paths.len(), 5);
    }

    /// A changed file of a cold session makes it hot and queues the file
    #[test]
    fn touch_makes_a_session_hot() {
        let dir = cold_root();
        let (mut m, queue) = manager(dir.path());
        m.load(SystemTime::now());
        assert!(m.is_empty());

        touch_all(dir.path(), SystemTime::now());
        let main = main_file(dir.path());
        m.touch(&main);
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);
        assert_eq!(queued(&queue), vec![main]);
        m.tick(SystemTime::now());
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);
    }

    /// A pinned session stays loaded when it is cold
    #[test]
    fn pinned_session_stays() {
        let dir = cold_root();
        let (mut m, queue) = manager(dir.path());
        m.pin(&main_file(dir.path()));
        m.tick(SystemTime::now());
        assert_eq!(m.sessions(SystemTime::now()).len(), 1);
        assert!(queued(&queue).is_empty());
    }

    /// A file outside the root is ignored
    #[test]
    fn touch_ignores_foreign_paths() {
        let dir = cold_root();
        let (mut m, queue) = manager(dir.path());
        m.touch(Path::new("/elsewhere/x.jsonl"));
        assert!(m.is_empty());
        assert!(queued(&queue).is_empty());
    }
}
