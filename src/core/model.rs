use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// What an agent did to a file: created it, edited it or deleted it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOp {
    Create,
    Edit,
    Delete,
}

impl FileOp {
    /// The Nerd Font glyph the files pane shows: new file, edit, delete
    pub fn glyph(self) -> char {
        match self {
            FileOp::Create => '\u{ea7f}',
            FileOp::Edit => '\u{ea73}',
            FileOp::Delete => '\u{f01b4}',
        }
    }
}

/// State of an agent or a run
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Working,
    Waiting,
    Stalled,
    Done,
    Error,
}

impl State {
    /// Name used by the `state` filter field
    pub fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "waiting",
            State::Stalled => "stalled",
            State::Done => "done",
            State::Error => "error",
        }
    }
}

/// Prompt cache TTL used when no cache write is known
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(300);

/// Shortest time before expiry in which a cache counts as expiring
const CACHE_EXPIRING_MIN: Duration = Duration::from_secs(60);

/// State of the prompt cache of an agent
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    Warm,
    Expiring,
    Cold,
}

impl Cache {
    /// Name used by the `cache` filter field
    pub fn label(self) -> &'static str {
        match self {
            Cache::Warm => "warm",
            Cache::Expiring => "expiring",
            Cache::Cold => "cold",
        }
    }
}

/// What an agent does, from the last conversation row of its transcript
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    /// A tool call has no result yet
    Tool,
    /// A prompt or a tool result waits for the reply
    Thinking,
    /// The last reply holds no tool call
    Waiting,
}

/// Token totals of an agent, one per usage field
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    /// Swaps the usage `prev` of one message for `new` in the totals
    pub fn replace(&mut self, prev: Tokens, new: Tokens) {
        self.input = self.input.saturating_sub(prev.input) + new.input;
        self.output = self.output.saturating_sub(prev.output) + new.output;
        self.cache_read = self.cache_read.saturating_sub(prev.cache_read) + new.cache_read;
        self.cache_write = self.cache_write.saturating_sub(prev.cache_write) + new.cache_write;
    }

    /// The totals as `in 12.3k  out 4.1k  cache read 1.2M  cache write 80k`
    pub fn text(&self) -> String {
        format!(
            "in {}  out {}  cache read {}  cache write {}",
            compact(self.input),
            compact(self.output),
            compact(self.cache_read),
            compact(self.cache_write)
        )
    }
}

/// A count as `950`, `12.3k` or `1.2M`
pub fn compact(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// One item of the recent conversation of an agent
///
/// `at` is the time of its row, for a tool call the time of the call. `uuid` is the id of its row
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Prompt {
        uuid: String,
        text: String,
        at: Option<SystemTime>,
    },
    Reply {
        uuid: String,
        text: String,
        at: Option<SystemTime>,
    },
    Tool {
        id: String,
        name: String,
        arg: String,
        done: bool,
        error: bool,
        result: String,
        at: Option<SystemTime>,
    },
}

impl Turn {
    /// Is this a tool call the summary leaves out
    pub fn hidden(&self) -> bool {
        matches!(self, Turn::Tool { name, .. } if hidden_tool(name))
    }

    /// Do both items stand for the same row, whatever the state of a tool call
    pub fn same(&self, other: &Turn) -> bool {
        match (self, other) {
            (Turn::Tool { id: a, .. }, Turn::Tool { id: b, .. }) => a == b,
            (Turn::Prompt { text: a, at: x, .. }, Turn::Prompt { text: b, at: y, .. })
            | (Turn::Reply { text: a, at: x, .. }, Turn::Reply { text: b, at: y, .. }) => a == b && x == y,
            _ => false,
        }
    }
}

/// One subagent, plain or part of a workflow run
#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub model: String,
    pub effort: String,
    pub phase: String,
    pub state: State,
    pub start: Option<SystemTime>,
    pub last: Option<SystemTime>,
    pub runs: u32,
    pub run_start: Option<SystemTime>,
    pub tools: BTreeMap<String, u32>,
    pub edited: Vec<(FileOp, String)>,
    pub commands: Vec<String>,
    pub last_action: String,
    pub recent: Vec<Turn>,
    pub tokens: Tokens,
    pub last_call: Option<SystemTime>,
    pub cache_ttl: Option<Duration>,
    pub speed: Vec<f32>,
    pub speed_at: Vec<(SystemTime, u64)>,
    pub result: String,
    pub path: PathBuf,
    pub tool_use: String,
    pub short: usize,
    pub stored: Option<(u32, u32)>,
    pub parent: String,
    pub depth: usize,
}

impl Agent {
    /// The tool call count: the stored one for a cold agent, else the sum over `tools`
    pub fn tool_count(&self) -> u32 {
        self.stored.map_or_else(|| self.tools.values().sum(), |(t, _)| t)
    }

    /// The edited file count: the stored one for a cold agent, else the length of `edited`
    pub fn edit_count(&self) -> u32 {
        self.stored.map_or(self.edited.len() as u32, |(_, e)| e)
    }

    /// The prompt cache TTL: the last written one, else `DEFAULT_CACHE_TTL`
    pub fn ttl(&self) -> Duration {
        self.cache_ttl.unwrap_or(DEFAULT_CACHE_TTL)
    }

    /// The cache state and the time since the last model call at `now`
    ///
    /// Warm before the last fifth of the TTL (at least 60 s), expiring in it, cold after. `None` for a done or
    /// failed agent and when no call is known
    pub fn cache(&self, now: SystemTime) -> Option<(Cache, Duration)> {
        if matches!(self.state, State::Done | State::Error) {
            return None;
        }
        let age = now.duration_since(self.last_call?).unwrap_or_default();
        let ttl = self.ttl();
        let state = if age >= ttl {
            Cache::Cold
        } else if age + (ttl / 5).max(CACHE_EXPIRING_MIN) >= ttl {
            Cache::Expiring
        } else {
            Cache::Warm
        };
        Some((state, age))
    }
}

/// Orders agents as a tree and sets their `depth`
///
/// Agents come newest first. Each agent follows its parent, a sibling group keeps its order, and an agent whose
/// `parent` names no agent of the list is a top-level one
pub fn nest(agents: Vec<Agent>) -> Vec<Agent> {
    /// Moves the children of `parent` out of `left` into `out`, each one followed by its own children
    fn place(left: &mut [Option<Agent>], parent: &str, depth: usize, out: &mut Vec<Agent>) {
        for i in 0..left.len() {
            if left[i].as_ref().is_some_and(|a| a.parent == parent) {
                let mut a = left[i].take().expect("checked");
                a.depth = depth;
                let id = a.id.clone();
                out.push(a);
                place(left, &id, depth + 1, out);
            }
        }
    }
    let ids: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
    let mut left: Vec<Option<Agent>> = agents.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(left.len());
    for i in 0..left.len() {
        if left[i].as_ref().is_some_and(|a| !ids.contains(&a.parent)) {
            let a = left[i].take().expect("checked");
            let id = a.id.clone();
            out.push(a);
            place(&mut left, &id, 1, &mut out);
        }
    }
    out.extend(left.into_iter().flatten());
    out
}

/// One phase of a workflow run with its agents
#[derive(Clone, Debug)]
pub struct Phase {
    pub title: String,
    pub agents: Vec<Agent>,
}

/// One workflow run
#[derive(Clone, Debug)]
pub struct Run {
    pub id: String,
    pub name: String,
    pub phases: Vec<Phase>,
}

impl Run {
    /// Working while one of its agents works, else stalled while one is stalled, else done
    pub fn state(&self) -> State {
        let has = |state| self.phases.iter().flat_map(|p| &p.agents).any(|a| a.state == state);
        if has(State::Working) {
            State::Working
        } else if has(State::Stalled) {
            State::Stalled
        } else {
            State::Done
        }
    }
}

/// One session with its main agent, runs and plain agents
#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub provider: String,
    pub project: String,
    pub label: String,
    pub title: String,
    pub cwd: String,
    pub main: Option<Agent>,
    pub runs: Vec<Run>,
    pub agents: Vec<Agent>,
}

impl Session {
    /// Does the main agent or any other agent of the session work
    pub fn working(&self) -> bool {
        self.all_agents().any(|a| a.state == State::Working)
    }

    /// Every agent of the session: the main agent, then run agents, then plain agents
    pub fn all_agents(&self) -> impl Iterator<Item = &Agent> {
        self.main
            .iter()
            .chain(
                self.runs
                    .iter()
                    .flat_map(|r| r.phases.iter().flat_map(|p| p.agents.iter())),
            )
            .chain(self.agents.iter())
    }
}

/// Is this a tool that only hands the result back, so the screen leaves it out
pub fn hidden_tool(name: &str) -> bool {
    matches!(name, "SubagentHandback" | "StructuredOutput")
}
