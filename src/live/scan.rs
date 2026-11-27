use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use annals::core::layout::{Kind, Located, files_under, locate, mtime};

use crate::live::model::{Activity, Agent, Phase, Run, Session, State, nest};
use crate::live::parse::{
    AgentMeta, Journal, ScriptMeta, SessionFile, Transcript, live_state, plain_live, plain_state, read_meta,
    script_meta,
};

/// How long a session that is not done stays hot after its last file change
pub const NOT_DONE_WINDOW: Duration = Duration::from_secs(8 * 3600);

/// What to scan
pub struct Options {
    pub root: PathBuf,
    pub current: String,
    pub home: Option<PathBuf>,
}

/// Picks the projects folder: `--root`, else `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`
pub fn root(arg: Option<PathBuf>, config_dir: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(p) = arg {
        return Some(p);
    }
    if let Some(d) = config_dir.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d).join("projects"));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

/// Name of the project folder that Claude Code uses for a working folder
pub fn project_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect()
}

/// Readable label for a session's project
///
/// The repo folder name, with the working folder name added when it is below the repo root. Without a repo
/// it is `~` for the home folder, else the working folder name.
pub fn project_label(cwd: &str, home: Option<&Path>) -> String {
    let name = |p: &Path| {
        p.file_name()
            .map_or_else(|| p.to_string_lossy(), |n| n.to_string_lossy())
            .into_owned()
    };
    let cwd = Path::new(cwd.trim_end_matches('/'));
    let repo = cwd.ancestors().find(|a| a.join(".git").exists());
    match repo {
        Some(r) if r != cwd => format!("{}/{}", name(r), name(cwd)),
        Some(r) => name(r),
        None if home.is_some_and(|h| h == cwd) => "~".to_string(),
        None => name(cwd),
    }
}

/// One agent's files and what was read from them
#[derive(Default)]
struct AgentFiles {
    path: PathBuf,
    meta: AgentMeta,
    meta_modified: Option<SystemTime>,
    transcript: Transcript,
    modified: Option<SystemTime>,
}

/// One workflow run's files and what was read from them
#[derive(Default)]
struct RunFiles {
    journal: Journal,
    script: Option<ScriptMeta>,
    agents: BTreeMap<String, AgentFiles>,
}

/// One session's files and what was read from them
struct SessionFiles {
    id: String,
    project: String,
    label: Option<String>,
    file: SessionFile,
    path: PathBuf,
    modified: Option<SystemTime>,
    plain: BTreeMap<String, AgentFiles>,
    runs: BTreeMap<String, RunFiles>,
}

/// Reads a changed agent file into the agent's entry, or drops the entry when its transcript is gone
fn apply_agent(map: &mut BTreeMap<String, AgentFiles>, id: &str, path: &Path, meta: bool) {
    let jsonl = path.with_file_name(format!("agent-{id}.jsonl"));
    let entry = map.entry(id.to_string()).or_default();
    entry.path = jsonl.clone();
    if meta {
        entry.meta = read_meta(path).unwrap_or_default();
        entry.meta_modified = mtime(path);
        return;
    }
    match entry.transcript.update(&jsonl) {
        Ok(()) => entry.modified = mtime(&jsonl),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            map.remove(id);
        }
        Err(_) => {}
    }
}

/// Everything read so far for the sessions in scope
pub struct Scan {
    opts: Options,
    sessions: BTreeMap<PathBuf, SessionFiles>,
}

impl Scan {
    /// Creates an empty scan
    pub fn new(opts: Options) -> Self {
        Scan {
            opts,
            sessions: BTreeMap::new(),
        }
    }

    /// Loads every session in scope
    ///
    /// A session is in scope when its main file or one of its subagent files
    /// changed within `NOT_DONE_WINDOW` of `now`.
    pub fn load(&mut self, now: SystemTime) {
        let cutoff = now.checked_sub(NOT_DONE_WINDOW);
        let Ok(projects) = std::fs::read_dir(&self.opts.root) else {
            return;
        };
        for project in projects.flatten().filter(|p| p.path().is_dir()) {
            let Some(pname) = project.file_name().to_str().map(str::to_string) else {
                continue;
            };
            for file in std::fs::read_dir(project.path()).into_iter().flatten().flatten() {
                let Some(sid) = file
                    .file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".jsonl"))
                    .map(str::to_string)
                else {
                    continue;
                };
                let dir = project.path().join(&sid);
                let newest = files_under(&dir.join("subagents"))
                    .iter()
                    .chain([&file.path()])
                    .filter_map(|f| mtime(f))
                    .max();
                let in_scope = match (newest, cutoff) {
                    (None, _) => false,
                    (Some(n), Some(c)) => n >= c,
                    (Some(_), None) => true,
                };
                if in_scope {
                    self.load_session(&pname, &sid);
                }
            }
        }
    }

    /// Reads one changed file into the state
    ///
    /// A file of a session that is not loaded loads the whole session. Files
    /// the tool does not read are ignored.
    pub fn refresh(&mut self, path: &Path) {
        let Some(loc) = locate(&self.opts.root, path) else {
            return;
        };
        let key = self.opts.root.join(&loc.project).join(&loc.session);
        let main = self.opts.root.join(&loc.project).join(format!("{}.jsonl", loc.session));
        if !main.exists() && !key.exists() {
            self.sessions.remove(&key);
        } else if self.sessions.contains_key(&key) {
            self.apply(path, loc);
        } else {
            self.load_session(&loc.project, &loc.session);
        }
    }

    /// Is no session loaded
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// The key of the session that owns a path, or `None` for files the tool does not read
    pub fn key(&self, path: &Path) -> Option<PathBuf> {
        let loc = locate(&self.opts.root, path)?;
        Some(self.opts.root.join(loc.project).join(loc.session))
    }

    /// Drops the loaded sessions that are not hot and returns their files
    ///
    /// A session is hot when a file changed within `window` of `now`, or an agent is working, waiting or stalled
    /// and a file changed within `NOT_DONE_WINDOW`. Sessions in `keep` stay.
    pub fn evict(&mut self, now: SystemTime, window: Duration, keep: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
        let cutoff = now.checked_sub(window);
        let scope = now.checked_sub(NOT_DONE_WINDOW);
        let mut files = Vec::new();
        self.sessions.retain(|key, s| {
            let newest = s
                .plain
                .values()
                .chain(s.runs.values().flat_map(|r| r.agents.values()))
                .filter_map(|a| a.modified)
                .chain(s.modified)
                .max();
            let hot = keep.contains(key)
                || newest.zip(cutoff).is_none_or(|(n, c)| n >= c)
                || newest.zip(scope).is_none_or(|(n, c)| n >= c)
                    && build_session(s, now)
                        .all_agents()
                        .any(|a| matches!(a.state, State::Working | State::Waiting | State::Stalled));
            if !hot {
                files.push(s.path.clone());
                files.extend(s.plain.values().map(|a| a.path.clone()));
                files.extend(s.runs.values().flat_map(|r| r.agents.values().map(|a| a.path.clone())));
            }
            hot
        });
        files
    }

    /// Reads all files of one session
    fn load_session(&mut self, project: &str, session: &str) {
        let base = self.opts.root.join(project);
        let dir = base.join(session);
        let mut files = vec![base.join(format!("{session}.jsonl"))];
        files.extend(files_under(&dir.join("subagents")));
        files.extend(files_under(&dir.join("workflows").join("scripts")));
        for f in files {
            if let Some(loc) = locate(&self.opts.root, &f) {
                self.apply(&f, loc);
            }
        }
    }

    /// Reads one file into its place in the state
    ///
    /// A session file also sets the mtime of the main agent.
    fn apply(&mut self, path: &Path, loc: Located) {
        let key = self.opts.root.join(&loc.project).join(&loc.session);
        let s = self.sessions.entry(key).or_insert_with(|| SessionFiles {
            id: loc.session.clone(),
            project: loc.project.clone(),
            label: None,
            file: SessionFile::default(),
            path: self.opts.root.join(&loc.project).join(format!("{}.jsonl", loc.session)),
            modified: None,
            plain: BTreeMap::new(),
            runs: BTreeMap::new(),
        });
        match loc.kind {
            Kind::Session => {
                if s.file.update(path).is_ok() {
                    s.modified = mtime(path);
                }
                if let (None, Some(cwd)) = (&s.label, &s.file.cwd) {
                    s.label = Some(project_label(cwd, self.opts.home.as_deref()));
                }
            }
            Kind::Plain { id, meta } => apply_agent(&mut s.plain, &id, path, meta),
            Kind::Journal { run } => {
                let _ = s.runs.entry(run).or_default().journal.update(path);
            }
            Kind::RunAgent { run, id, meta } => {
                apply_agent(&mut s.runs.entry(run).or_default().agents, &id, path, meta);
            }
            Kind::Script { run } => {
                let text = std::fs::read_to_string(path).ok();
                s.runs.entry(run.clone()).or_default().script = text.map(|t| script_meta(&t, &run));
            }
        }
    }

    /// Builds the sessions: the current project first, then the newest start first
    ///
    /// The start is the earliest agent start. Ties break by session id, then project.
    pub fn sessions(&self, now: SystemTime) -> Vec<Session> {
        let mut out: Vec<(bool, Option<SystemTime>, Session)> = self
            .sessions
            .values()
            .map(|s| {
                let start = s
                    .plain
                    .values()
                    .chain(s.runs.values().flat_map(|r| r.agents.values()))
                    .filter_map(|a| a.transcript.start)
                    .min()
                    .or(s.file.main.start);
                (s.project != self.opts.current, start, build_session(s, now))
            })
            .collect();
        out.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.cmp(&a.1))
                .then_with(|| a.2.id.cmp(&b.2.id))
                .then_with(|| a.2.project.cmp(&b.2.project))
        });
        out.into_iter().map(|(_, _, s)| s).collect()
    }
}

/// Builds an agent from its transcript
///
/// Label, kind and phase are empty and the state is still to set.
fn base_agent(id: &str, t: &Transcript, path: &Path) -> Agent {
    Agent {
        id: id.to_string(),
        label: String::new(),
        kind: String::new(),
        model: t.model.clone().unwrap_or_default(),
        effort: t.effort.clone().unwrap_or_default(),
        phase: String::new(),
        state: State::Working,
        start: t.start,
        last: t.last,
        runs: t.runs,
        run_start: t.run_start,
        tools: t.tools.clone(),
        edited: t.edited.clone(),
        commands: t.commands.clone(),
        last_action: t.last_action.clone().unwrap_or_default(),
        recent: t.recent.iter().cloned().collect(),
        tokens: t.tokens,
        last_call: t.last_call,
        cache_ttl: t.cache_ttl,
        speed: t.speed.iter().copied().collect(),
        speed_at: t.speed_at.iter().copied().collect(),
        result: t.last_text.clone().unwrap_or_default(),
        path: path.to_path_buf(),
        tool_use: String::new(),
        short: 0,
        stored: None,
        parent: String::new(),
        depth: 0,
    }
}

/// Sets the state of an agent and the last action that goes with it
///
/// A thinking agent shows `thinking` as its action, other states keep the real last action
fn set_state(a: &mut Agent, state: State, activity: Option<Activity>) {
    a.state = state;
    match state {
        State::Working if activity == Some(Activity::Thinking) => a.last_action = "thinking".to_string(),
        _ => {}
    }
}

/// Builds the base agent from its files
///
/// The state is still to set.
fn build_agent(id: &str, f: &AgentFiles) -> Agent {
    Agent {
        label: f.meta.description.clone(),
        kind: f.meta.agent_type.clone(),
        phase: f.meta.phase.clone().unwrap_or_default(),
        tool_use: f.meta.tool_use_id.clone().unwrap_or_default(),
        parent: f.meta.parent_agent_id.clone().unwrap_or_default(),
        ..base_agent(id, &f.transcript, &f.path)
    }
}

/// Builds the main agent of a session
///
/// It works, waits or stalls by its last conversation row. It is `None` when the main file was not read.
fn build_main(s: &SessionFiles, now: SystemTime) -> Option<Agent> {
    s.modified?;
    let t = &s.file.main;
    let mut a = Agent {
        label: s.file.title().unwrap_or(&s.id).to_string(),
        kind: "main".to_string(),
        runs: 1,
        run_start: t.start,
        ..base_agent(&s.id, t, &s.path)
    };
    set_state(&mut a, live_state(t.activity, s.modified, now), t.activity);
    Some(a)
}

/// Builds one run: phases in script order, unknown phases after
fn build_run(id: &str, r: &RunFiles, now: SystemTime) -> Run {
    let empty = AgentFiles::default();
    let mut ids: Vec<&str> = r.journal.started.iter().map(|s| s.agent_id.as_str()).collect();
    ids.extend(
        r.agents
            .keys()
            .map(String::as_str)
            .filter(|k| !ids.contains(k))
            .collect::<Vec<_>>(),
    );
    let mut phases: Vec<Phase> = r
        .script
        .iter()
        .flat_map(|s| &s.phases)
        .map(|title| Phase {
            title: title.clone(),
            agents: Vec::new(),
        })
        .collect();
    for aid in ids {
        let files = r.agents.get(aid).unwrap_or(&empty);
        let started = r.journal.started.iter().find(|s| s.agent_id == aid);
        let mut a = build_agent(aid, files);
        if a.label.is_empty() {
            a.label = started.map(|s| s.label.clone()).unwrap_or_default();
        }
        if let Some(s) = started {
            a.phase = s.phase.clone();
        }
        if let Some(res) = r.journal.results.get(aid) {
            a.state = State::Done;
            a.result = res.clone();
        } else {
            let t = &files.transcript;
            set_state(&mut a, plain_live(t, files.modified, now), t.activity);
        }
        match phases.iter_mut().find(|p| p.title == a.phase) {
            Some(p) => p.agents.push(a),
            None => phases.push(Phase {
                title: a.phase.clone(),
                agents: vec![a],
            }),
        }
    }
    Run {
        id: id.to_string(),
        name: r.script.as_ref().map_or_else(|| id.to_string(), |s| s.name.clone()),
        phases,
    }
}

/// Builds one session from its files
///
/// The main agent comes from the session file. Runs are newest first, by start time. Plain agents are newest first
/// within each level, a subagent after its parent. Run and plain
/// agents get `short` as their 1-based place by start time, then by id
fn build_session(s: &SessionFiles, now: SystemTime) -> Session {
    let mut agents: Vec<Agent> = s
        .plain
        .iter()
        .map(|(id, f)| {
            let mut a = build_agent(id, f);
            let state = plain_state(
                &f.meta,
                &f.transcript,
                s.file.notices.get(id),
                f.meta_modified,
                f.modified,
                now,
            );
            set_state(&mut a, state, f.transcript.activity);
            a
        })
        .collect();
    agents.sort_by_key(|a| std::cmp::Reverse(a.start));
    let mut agents = nest(agents);
    let mut runs: Vec<Run> = s.runs.iter().map(|(id, r)| build_run(id, r, now)).collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.phases.iter().flat_map(|p| &p.agents).filter_map(|a| a.start).min()));
    let mut order: Vec<(bool, Option<SystemTime>, String)> = runs
        .iter()
        .flat_map(|r| r.phases.iter().flat_map(|p| &p.agents))
        .chain(&agents)
        .map(|a| (a.start.is_none(), a.start, a.id.clone()))
        .collect();
    order.sort();
    let number = |a: &mut Agent| {
        a.short = order.iter().position(|o| o.2 == a.id).map_or(0, |n| n + 1);
    };
    runs.iter_mut()
        .flat_map(|r| r.phases.iter_mut().flat_map(|p| &mut p.agents))
        .chain(&mut agents)
        .for_each(number);
    Session {
        id: s.id.clone(),
        provider: "claude".to_string(),
        project: s.project.clone(),
        label: s.label.clone().unwrap_or_else(|| s.project.clone()),
        title: s.file.title().unwrap_or(&s.id).to_string(),
        cwd: s.file.cwd.clone().unwrap_or_default(),
        main: build_main(s, now),
        runs,
        agents,
    }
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

    /// Temp root with the fixture project `-tmp-demo` and a copy named `-tmp-other`
    fn temp_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects/-tmp-demo");
        copy(&src, &dir.path().join("-tmp-demo"));
        copy(&src, &dir.path().join("-tmp-other"));
        dir
    }

    /// A subagent with `parentAgentId` shows under its parent at any depth, newest first in each level
    #[test]
    fn nests_subagents_under_their_parent() {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/nested/-tmp-nest");
        copy(&src, &dir.path().join("-tmp-nest"));
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-nest"));
        scan.load(now);
        let sessions = scan.sessions(now);
        let rows: Vec<_> = sessions[0]
            .agents
            .iter()
            .map(|a| (a.label.as_str(), a.depth, a.short))
            .collect();
        assert_eq!(
            rows,
            [
                ("top new", 0, 4),
                ("top old", 0, 1),
                ("child", 1, 2),
                ("grandchild", 2, 3)
            ]
        );
    }

    /// Options for a root
    fn opts(root: &Path, current: &str) -> Options {
        Options {
            root: root.to_path_buf(),
            current: current.to_string(),
            home: None,
        }
    }

    /// The label is the repo name, with the folder below the repo root, `~` for home, else the folder name
    #[test]
    fn project_label_rules() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let repo = base.join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub/deep")).unwrap();
        let wt = base.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: x").unwrap();
        let notes = base.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let label = |p: &Path| project_label(&p.to_string_lossy(), Some(base));
        assert_eq!(label(&repo), "app");
        assert_eq!(label(&repo.join("sub")), "app/sub");
        assert_eq!(label(&repo.join("sub/deep")), "app/deep");
        assert_eq!(label(&wt), "wt");
        assert_eq!(label(&notes), "notes");
        assert_eq!(label(base), "~");
        assert_eq!(label(&base.join("gone/old")), "old");
        assert_eq!(project_label("/x/y/", None), "y");
    }

    /// The root comes from the flag, then the config dir, then home
    #[test]
    fn root_order() {
        let s = |v: &str| Some(OsString::from(v));
        assert_eq!(root(Some("/r".into()), s("/c"), s("/h")), Some("/r".into()));
        assert_eq!(root(None, s("/c"), s("/h")), Some("/c/projects".into()));
        assert_eq!(root(None, s(""), s("/h")), Some("/h/.claude/projects".into()));
        assert_eq!(root(None, None, None), None);
    }

    /// The project name replaces slashes and dots with dashes
    #[test]
    fn project_names() {
        assert_eq!(project_name(Path::new("/Users/a/my.repo")), "-Users-a-my-repo");
    }

    /// The fixture session groups into one run with phases and two plain agents
    #[test]
    fn groups_fixture() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let sessions = scan.sessions(now);
        assert_eq!(sessions.len(), 2);
        let s = &sessions[0];
        assert_eq!((s.id.as_str(), s.project.as_str()), (SESSION, "-tmp-demo"));
        assert_eq!(s.title, "Synthetic demo session");
        assert_eq!(s.cwd, "/tmp/demo");
        assert_eq!(s.runs.len(), 1);
        let run = &s.runs[0];
        assert_eq!((run.id.as_str(), run.name.as_str()), ("wf_demo0001-aaa", "demo-flow"));
        let phases: Vec<_> = run.phases.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(phases, ["Crate", "Tools"]);
        let first = &run.phases[0].agents[0];
        assert_eq!((first.id.as_str(), first.state), ("a3333333333333333", State::Done));
        assert_eq!(first.label, "crate: first");
        assert!(first.result.contains("tasks_done"));
        let second = &run.phases[1].agents[0];
        assert_eq!(
            (second.id.as_str(), second.state),
            ("a4444444444444444", State::Working)
        );
        assert_eq!(second.last_action, "Bash cargo build");
        assert_eq!(run.state(), State::Working);
        let plain: Vec<_> = s.agents.iter().map(|a| (a.id.as_str(), a.state)).collect();
        assert!(plain.contains(&("a1111111111111111", State::Done)));
        assert!(plain.contains(&("a2222222222222222", State::Working)));
        let a2 = s.agents.iter().find(|a| a.id == "a2222222222222222").unwrap();
        assert_eq!(a2.last_action, "Bash ls");
        let main = s.main.as_ref().unwrap();
        assert_eq!((main.state, main.last_action.as_str()), (State::Working, "thinking"));
    }

    /// Sessions older than the not-done window are left out
    #[test]
    fn window_scope() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now - NOT_DONE_WINDOW - Duration::from_secs(60));
        touch_all(&dir.path().join("-tmp-other"), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let projects: Vec<_> = scan.sessions(now).into_iter().map(|s| s.project).collect();
        assert_eq!(projects, ["-tmp-other"]);
    }

    /// The current project comes first, then the newest start
    #[test]
    fn current_first() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(&dir.path().join("-tmp-demo"), now);
        touch_all(&dir.path().join("-tmp-other"), now - Duration::from_secs(60));
        let projects = |current: &str| {
            let mut scan = Scan::new(opts(dir.path(), current));
            scan.load(now);
            scan.sessions(now).into_iter().map(|s| s.project).collect::<Vec<_>>()
        };
        assert_eq!(projects("-tmp-other"), ["-tmp-other", "-tmp-demo"]);
        assert_eq!(projects("-none"), ["-tmp-demo", "-tmp-other"]);
    }

    /// New writes to the older session do not change the order
    #[test]
    fn order_is_stable() {
        let dir = temp_root();
        let now = SystemTime::now();
        let old = dir
            .path()
            .join("-tmp-demo")
            .join(SESSION)
            .join("subagents/agent-a1111111111111111.jsonl");
        let newer = dir.path().join("-tmp-other").join(SESSION).join("subagents");
        for f in files_under(&newer)
            .into_iter()
            .filter(|f| f.extension().is_some_and(|e| e == "jsonl"))
        {
            let text = std::fs::read_to_string(&f)
                .unwrap()
                .replace("2026-11-19T", "2026-11-20T");
            std::fs::write(f, text).unwrap();
        }
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-none"));
        scan.load(now);
        let order = |scan: &Scan| scan.sessions(now).into_iter().map(|s| s.project).collect::<Vec<_>>();
        assert_eq!(order(&scan), ["-tmp-other", "-tmp-demo"]);
        let row = r#"{"type":"assistant","timestamp":"2026-11-21T10:00:00Z","message":{"content":[]}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&old).unwrap();
        writeln!(f, "{row}").unwrap();
        scan.refresh(&old);
        assert_eq!(order(&scan), ["-tmp-other", "-tmp-demo"]);
    }

    /// Plain agents come newest start first
    #[test]
    fn plain_agents_newest_first() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let sessions = scan.sessions(now);
        let starts: Vec<_> = sessions[0].agents.iter().map(|a| a.start).collect();
        assert!(
            starts.len() > 1 && starts.windows(2).all(|w| w[0] >= w[1]),
            "{starts:?}"
        );
    }

    /// A refresh reads only the changed file into the loaded state
    #[test]
    fn refresh_path() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let path = dir
            .path()
            .join("-tmp-demo")
            .join(SESSION)
            .join("subagents/agent-a2222222222222222.jsonl");
        let reads = |scan: &Scan| {
            scan.sessions(now)[0]
                .agents
                .iter()
                .find(|a| a.id == "a2222222222222222")
                .map(|a| a.tools.get("Read").copied().unwrap_or(0))
                .unwrap()
        };
        let before = reads(&scan);
        let row = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{row}").unwrap();
        scan.refresh(&path);
        assert_eq!(reads(&scan), before + 1);
        scan.refresh(&dir.path().join("-tmp-demo/notes.txt"));
    }

    /// A session whose file and folder are gone leaves the scan
    #[test]
    fn refresh_drops_deleted_session() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let before = scan.sessions(now).len();
        let base = dir.path().join("-tmp-demo");
        std::fs::remove_file(base.join(format!("{SESSION}.jsonl"))).unwrap();
        std::fs::remove_dir_all(base.join(SESSION)).unwrap();
        scan.refresh(&base.join(format!("{SESSION}.jsonl")));
        assert_eq!(scan.sessions(now).len(), before - 1);
    }

    /// Short ids count by start time and keep their number when a newer agent starts
    #[test]
    fn short_ids_stay_when_a_newer_agent_starts() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let ids = |scan: &Scan| {
            let s = &scan.sessions(now)[0];
            let mut v: Vec<(String, usize)> = s.all_agents().skip(1).map(|a| (a.id.clone(), a.short)).collect();
            v.sort();
            v
        };
        let before = ids(&scan);
        assert_eq!(before.iter().map(|x| x.1).max(), Some(4));
        let path = dir
            .path()
            .join("-tmp-demo")
            .join(SESSION)
            .join("subagents/agent-a9999999999999999.jsonl");
        let row = r#"{"type":"assistant","timestamp":"2026-11-19T23:00:00Z","message":{"content":[{"type":"text","text":"x"}]}}"#;
        std::fs::write(&path, format!("{row}\n")).unwrap();
        touch_all(dir.path(), now);
        scan.refresh(&path);
        let after = ids(&scan);
        assert_eq!(after.len(), before.len() + 1);
        assert!(before.iter().all(|b| after.contains(b)), "{after:?}");
        assert_eq!(after.iter().find(|x| x.0 == "a9999999999999999").unwrap().1, 5);
    }

    /// The main file gives the main agent, and a session with no subagents is in scope
    #[test]
    fn main_only_session() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("-tmp-solo");
        std::fs::create_dir_all(&proj).unwrap();
        let row = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
        let file = proj.join("solo.jsonl");
        std::fs::write(&file, format!("{row}\n")).unwrap();
        let now = SystemTime::now();
        let mut scan = Scan::new(opts(dir.path(), "-tmp-solo"));
        scan.load(now);
        let sessions = scan.sessions(now);
        assert_eq!(sessions.len(), 1);
        let main = sessions[0].main.as_ref().unwrap();
        assert_eq!((main.kind.as_str(), main.state), ("main", State::Working));
        assert_eq!(main.tools.get("Read"), Some(&1));
        let later = now + Duration::from_secs(700);
        let main = scan.sessions(later)[0].main.clone().unwrap();
        assert_eq!((main.state, main.last_action.as_str()), (State::Stalled, "Read /x"));
        touch_all(dir.path(), now - NOT_DONE_WINDOW - Duration::from_secs(60));
        let mut scan = Scan::new(opts(dir.path(), "-tmp-solo"));
        scan.load(now);
        assert!(scan.sessions(now).is_empty());
    }

    /// A workflow agent with a `started` row and no `result` row stalls, and a result row ends it
    #[test]
    fn workflow_agent_stalls() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now);
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        let state = |scan: &Scan, at| scan.sessions(at)[0].runs[0].phases[1].agents[0].state;
        assert_eq!(state(&scan, now), State::Working);
        let later = now + Duration::from_secs(700);
        assert_eq!(state(&scan, later), State::Stalled);
        assert_eq!(scan.sessions(later)[0].runs[0].state(), State::Stalled);
        let journal = dir
            .path()
            .join("-tmp-demo")
            .join(SESSION)
            .join("subagents/workflows/wf_demo0001-aaa/journal.jsonl");
        let row = r#"{"type":"result","key":"v2:k2","agentId":"a4444444444444444","result":"synthetic"}"#;
        let mut f = std::fs::OpenOptions::new().append(true).open(&journal).unwrap();
        writeln!(f, "{row}").unwrap();
        scan.refresh(&journal);
        assert_eq!(state(&scan, later), State::Done);
    }

    /// A change in a session that is not loaded loads that session
    #[test]
    fn refresh_loads_new_session() {
        let dir = temp_root();
        let now = SystemTime::now();
        touch_all(dir.path(), now - NOT_DONE_WINDOW - Duration::from_secs(60));
        let mut scan = Scan::new(opts(dir.path(), "-tmp-demo"));
        scan.load(now);
        assert!(scan.sessions(now).is_empty());
        scan.refresh(
            &dir.path()
                .join("-tmp-demo")
                .join(SESSION)
                .join("subagents/agent-a1111111111111111.jsonl"),
        );
        assert_eq!(scan.sessions(now).len(), 1);
    }
}
