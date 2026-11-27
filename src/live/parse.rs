use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde_json::Value;

pub use annals::core::adapters::claude::{prompt_text, timestamp, value_text};
pub use annals::core::adapters::read_rows;
pub use annals::core::reduce::{SessionFile, TaskNotice, Transcript};

use crate::live::model::{Activity, State};

/// An agent that works but whose file did not change for this long is stalled
pub const STALL_AFTER: Duration = Duration::from_secs(600);

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bname:\s*['"]([^'"]+)['"]"#).unwrap());
static TITLE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\btitle:\s*['"]([^'"]+)['"]"#).unwrap());

/// Fields of `agent-<id>.meta.json`
#[derive(Default, Debug, PartialEq, Eq)]
pub struct AgentMeta {
    pub agent_type: String,
    pub description: String,
    pub tool_use_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub phase: Option<String>,
    pub finished: bool,
}

/// Reads an agent meta file. Returns `None` when it is missing or not JSON
pub fn read_meta(path: &Path) -> Option<AgentMeta> {
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let text = |k: &str| v[k].as_str().map(str::to_string);
    Some(AgentMeta {
        agent_type: text("agentType").unwrap_or_default(),
        description: text("description").unwrap_or_default(),
        tool_use_id: text("toolUseId"),
        parent_agent_id: text("parentAgentId"),
        phase: text("workflowPhase"),
        finished: v["finished"].as_bool() == Some(true),
    })
}

/// A `started` row of a workflow journal
#[derive(Debug, PartialEq, Eq)]
pub struct Started {
    pub agent_id: String,
    pub label: String,
    pub phase: String,
}

/// Everything read so far from one workflow journal
#[derive(Default, Debug)]
pub struct Journal {
    offset: u64,
    pub started: Vec<Started>,
    pub results: HashMap<String, String>,
}

impl Journal {
    /// Reads the new rows of the file and folds them in
    ///
    /// A file that shrank drops what was read before.
    pub fn update(&mut self, path: &Path) -> io::Result<()> {
        let mut offset = self.offset;
        let (rows, reset) = read_rows(path, &mut offset)?;
        if reset {
            *self = Self::default();
        }
        self.offset = offset;
        for row in &rows {
            let Some(id) = row["agentId"].as_str() else {
                continue;
            };
            match row["type"].as_str() {
                Some("started") => {
                    let text = |k: &str| row[k].as_str().unwrap_or("").to_string();
                    self.started.push(Started {
                        agent_id: id.to_string(),
                        label: text("label"),
                        phase: text("phase"),
                    });
                }
                Some("result") => {
                    self.results.insert(id.to_string(), value_text(&row["result"]));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Name and phase titles of a workflow from its script
#[derive(Debug, PartialEq, Eq)]
pub struct ScriptMeta {
    pub name: String,
    pub phases: Vec<String>,
}

/// Reads the `name:` and `title:` values of the script's `meta` literal
///
/// The name falls back to the run id when the script has none.
pub fn script_meta(text: &str, run_id: &str) -> ScriptMeta {
    let head = text.split("export const meta").nth(1).unwrap_or("");
    let name = NAME_RE
        .captures(head)
        .map_or_else(|| run_id.to_string(), |c| c[1].to_string());
    let phases = TITLE_RE.captures_iter(head).map(|c| c[1].to_string()).collect();
    ScriptMeta { name, phases }
}

/// State of a plain agent, by the signals in `FORMAT.md`, best first
///
/// A done signal counts only when no conversation row is newer, so a resumed
/// agent follows its activity. `notice` is the parent's task notification.
/// `meta_modified` is the mtime of the meta file and `modified` the mtime of
/// the transcript. `now` is an input so callers can fix it.
pub fn plain_state(
    meta: &AgentMeta,
    t: &Transcript,
    notice: Option<&TaskNotice>,
    meta_modified: Option<SystemTime>,
    modified: Option<SystemTime>,
    now: SystemTime,
) -> State {
    let resumed = matches!((t.last, meta_modified), (Some(l), Some(m)) if l > m);
    if (meta.finished && !resumed) || t.ends_turn || t.stop_reason.as_deref() == Some("end_turn") {
        return State::Done;
    }
    match notice {
        Some(n) if n.at.is_none_or(|at| t.last.is_none_or(|l| at >= l)) => match n.status.as_str() {
            "completed" => return State::Done,
            "killed" | "failed" => return State::Error,
            _ => {}
        },
        _ => {}
    }
    plain_live(t, modified, now)
}

/// State of a plain or workflow agent with no done signal: working, or stalled
///
/// An agent never waits: a reply with no tool call counts as work.
pub fn plain_live(t: &Transcript, modified: Option<SystemTime>, now: SystemTime) -> State {
    live_state(t.activity.filter(|a| *a != Activity::Waiting), modified, now)
}

/// State of an agent or main session with no done signal
///
/// Waiting after a reply with no tool call. Else working, or stalled when the
/// file did not change for `STALL_AFTER`.
pub fn live_state(activity: Option<Activity>, modified: Option<SystemTime>, now: SystemTime) -> State {
    match (activity, modified.and_then(|m| now.duration_since(m).ok())) {
        (Some(Activity::Waiting), _) => State::Waiting,
        (_, Some(age)) if age > STALL_AFTER => State::Stalled,
        _ => State::Working,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;

    use annals::core::reduce::SPEED_MAX;

    use super::*;
    use crate::live::model::{Tokens, Turn};

    const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

    /// Path of the session folder in the fixtures
    fn fixture(rel: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push("testdata/projects/-tmp-demo");
        p.push(rel);
        p
    }

    /// Path of a file in the subagents folder of the fixture session
    fn sub(rel: &str) -> PathBuf {
        fixture(&format!("{SESSION}/subagents/{rel}"))
    }

    /// Reads a fixture transcript from the start
    fn transcript(rel: &str) -> Transcript {
        let mut t = Transcript::default();
        t.update(&sub(rel)).unwrap();
        t
    }

    /// A time `secs` seconds after the epoch
    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// Plain agent a1 has counts, edits, tokens and a done signal
    #[test]
    fn plain_done_agent() {
        let t = transcript("agent-a1111111111111111.jsonl");
        let meta = read_meta(&sub("agent-a1111111111111111.meta.json")).unwrap();
        assert_eq!(meta.agent_type, "build");
        assert_eq!(meta.description, "plain done");
        assert_eq!(meta.tool_use_id.as_deref(), Some("toolu_parent01"));
        assert!(meta.finished);
        assert_eq!(t.model.as_deref(), Some("claude-demo-1"));
        assert_eq!(t.tools.get("Read"), Some(&1));
        assert_eq!(t.tools.get("SubagentHandback"), Some(&1));
        assert_eq!(
            t.tokens,
            Tokens {
                input: 400,
                output: 80,
                cache_read: 4000,
                cache_write: 200
            }
        );
        assert!(t.ends_turn);
        assert!(t.last > t.start);
        assert_eq!(plain_state(&meta, &t, None, None, None, SystemTime::now()), State::Done);
    }

    /// Plain agent a2 skips a bad line and moves from working to stalled
    #[test]
    fn plain_running_agent() {
        let t = transcript("agent-a2222222222222222.jsonl");
        let meta = read_meta(&sub("agent-a2222222222222222.meta.json")).unwrap();
        assert_eq!(t.tools.values().sum::<u32>(), 3);
        assert_eq!(
            t.edited.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(),
            ["/tmp/demo/NOTES.md"]
        );
        assert_eq!(t.commands, ["ls"]);
        assert_eq!(t.last_action.as_deref(), Some("Bash ls"));
        assert_eq!(t.stop_reason.as_deref(), Some("tool_use"));
        assert!(!t.ends_turn);
        let now = at(10_000);
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(9_950)), now), State::Working);
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(9_500)), now), State::Working);
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(9_000)), now), State::Stalled);
    }

    /// The state signals apply in the documented order
    #[test]
    fn state_order() {
        let meta = AgentMeta::default();
        let mut t = Transcript::default();
        let now = at(10_000);
        let old = Some(at(0));
        let notice = |status: &str| TaskNotice {
            status: status.into(),
            at: None,
        };
        let state = |t: &Transcript, n: &str| plain_state(&meta, t, Some(&notice(n)), None, old, now);
        assert_eq!(state(&t, "killed"), State::Error);
        assert_eq!(state(&t, "failed"), State::Error);
        assert_eq!(state(&t, "completed"), State::Done);
        t.stop_reason = Some("end_turn".into());
        assert_eq!(state(&t, "killed"), State::Done);
        t.stop_reason = None;
        t.ends_turn = true;
        assert_eq!(state(&t, "killed"), State::Done);
        let finished = AgentMeta {
            finished: true,
            ..AgentMeta::default()
        };
        assert_eq!(
            plain_state(&finished, &Transcript::default(), None, None, old, now),
            State::Done
        );
    }

    /// The journal gives workflow agent states and results
    #[test]
    fn journal_states() {
        let mut j = Journal::default();
        j.update(&sub("workflows/wf_demo0001-aaa/journal.jsonl")).unwrap();
        assert_eq!(j.started.len(), 2);
        assert_eq!(
            j.started[0],
            Started {
                agent_id: "a3333333333333333".into(),
                label: "crate: first".into(),
                phase: "Crate".into()
            }
        );
        assert!(j.results.contains_key("a3333333333333333"));
        assert!(!j.results.contains_key("a4444444444444444"));
        assert_eq!(
            j.results["a3333333333333333"],
            r#"{"files_changed":["Cargo.toml"],"tasks_done":1}"#
        );
    }

    /// Folds synthetic rows into a transcript and returns its activity
    fn activity_of(rows: &[Value]) -> Option<Activity> {
        let mut t = Transcript::default();
        for r in rows {
            t.apply(r);
        }
        t.activity
    }

    /// A synthetic assistant row with the given content items and stop reason
    fn assistant(stop: Option<&str>, content: Value) -> Value {
        serde_json::json!({"type": "assistant", "message": {"stop_reason": stop, "content": content}})
    }

    /// A synthetic user row with the given content
    fn user(content: Value) -> Value {
        serde_json::json!({"type": "user", "message": {"content": content}})
    }

    /// A `tool_use` item with an id
    fn tool_use(id: &str) -> Value {
        serde_json::json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": "/x"}})
    }

    /// An assistant row at `ts` with the given cache write counts, or no `cache_creation` for `None`
    fn call(ts: &str, writes: Option<(u64, u64)>) -> Value {
        let mut usage = serde_json::json!({"input_tokens": 1});
        if let Some((m5, h1)) = writes {
            usage["cache_creation"] =
                serde_json::json!({"ephemeral_5m_input_tokens": m5, "ephemeral_1h_input_tokens": h1});
        }
        serde_json::json!({"type": "assistant", "timestamp": ts, "message": {"usage": usage, "content": []}})
    }

    /// Without `api-request` rows `last_call` is the newest assistant time and `cache_ttl` follows the latest cache write
    #[test]
    fn cache_ttl_follows_writes() {
        let mut t = Transcript::default();
        t.apply(&call("2026-01-01T10:00:00Z", None));
        assert_eq!(t.cache_ttl, None);
        t.apply(&call("2026-01-01T10:01:00Z", Some((10, 0))));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(300)));
        t.apply(&call("2026-01-01T10:02:00Z", Some((0, 10))));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(3600)));
        t.apply(&call("2026-01-01T10:03:00Z", Some((0, 0))));
        t.apply(&call("2026-01-01T10:04:00Z", None));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(3600)));
        t.apply(&call("2026-01-01T10:05:00Z", Some((10, 0))));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(300)));
        assert_eq!(t.last_call, timestamp(&call("2026-01-01T10:05:00Z", None)));
    }

    /// A synthetic `api-request` row with the `ttl` of each cache entry, where `None` is an entry without `ttl`
    fn request(ts: &str, ttls: Option<&[Option<&str>]>) -> Value {
        let mut row = serde_json::json!({"type": "api-request", "timestamp": ts});
        if let Some(ttls) = ttls {
            row["cacheControl"] = ttls
                .iter()
                .map(|t| {
                    let mut value = serde_json::json!({"type": "ephemeral"});
                    if let Some(t) = t {
                        value["ttl"] = (*t).into();
                    }
                    serde_json::json!({"path": ["system", 0], "value": value})
                })
                .collect();
        }
        row
    }

    /// The `api-request` start time wins over a later assistant row
    #[test]
    fn last_call_is_request_start() {
        let mut t = Transcript::default();
        t.apply(&call("2026-01-01T10:00:30Z", None));
        t.apply(&request("2026-01-01T10:01:00Z", None));
        t.apply(&call("2026-01-01T10:03:00Z", None));
        assert_eq!(t.last_call, timestamp(&request("2026-01-01T10:01:00Z", None)));
        t.apply(&request("2026-01-01T10:04:00Z", None));
        assert_eq!(t.last_call, timestamp(&request("2026-01-01T10:04:00Z", None)));
    }

    /// `effort` is that of the newest `api-request` row, and a newer row without it clears it
    #[test]
    fn effort_follows_newest_request() {
        let with = |ts: &str, e: &str| {
            let mut r = request(ts, None);
            r["params"] = serde_json::json!({"output_config": {"effort": e}});
            r
        };
        let mut t = Transcript::default();
        assert_eq!(t.effort, None);
        t.apply(&with("2026-01-01T10:00:00Z", "medium"));
        assert_eq!(t.effort.as_deref(), Some("medium"));
        t.apply(&with("2026-01-01T10:01:00Z", "xhigh"));
        assert_eq!(t.effort.as_deref(), Some("xhigh"));
        t.apply(&request("2026-01-01T10:02:00Z", None));
        assert_eq!(t.effort, None);
    }

    /// `cache_ttl` comes from `cacheControl`: 1h when any entry has it, else 5m, and usage decides without entries
    #[test]
    fn cache_ttl_from_cache_control() {
        let mut t = Transcript::default();
        t.apply(&request("2026-01-01T10:00:00Z", Some(&[None])));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(300)));
        t.apply(&request("2026-01-01T10:01:00Z", Some(&[None, Some("1h")])));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(3600)));
        t.apply(&call("2026-01-01T10:02:00Z", Some((10, 0))));
        t.apply(&request("2026-01-01T10:03:00Z", None));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(3600)));
        t.apply(&request("2026-01-01T10:04:00Z", Some(&[Some("1h")])));
        t.apply(&request("2026-01-01T10:05:00Z", Some(&[None])));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(300)));
        let mut t = Transcript::default();
        t.apply(&request("2026-01-01T10:00:00Z", None));
        t.apply(&call("2026-01-01T10:01:00Z", Some((0, 10))));
        assert_eq!(t.cache_ttl, Some(Duration::from_secs(3600)));
    }

    /// The activity follows the last conversation row and ignores other rows
    #[test]
    fn activity_rows() {
        let prompt = user(serde_json::json!("synthetic prompt"));
        let call = assistant(Some("tool_use"), serde_json::json!([tool_use("t1"), tool_use("t2")]));
        let result = |id: &str| user(serde_json::json!([{"type": "tool_result", "tool_use_id": id}]));
        let noise = serde_json::json!({"type": "attachment"});
        let end = assistant(
            Some("end_turn"),
            serde_json::json!([{"type": "text", "text": "synthetic"}]),
        );
        assert_eq!(activity_of(&[]), None);
        assert_eq!(activity_of(std::slice::from_ref(&prompt)), Some(Activity::Thinking));
        assert_eq!(activity_of(&[prompt.clone(), call.clone()]), Some(Activity::Tool));
        let one = [prompt.clone(), call.clone(), result("t1"), noise.clone()];
        assert_eq!(activity_of(&one), Some(Activity::Tool));
        let both = [prompt.clone(), call.clone(), result("t1"), result("t2"), noise.clone()];
        assert_eq!(activity_of(&both), Some(Activity::Thinking));
        let ended = [prompt, call, result("t1"), result("t2"), end, noise];
        assert_eq!(activity_of(&ended), Some(Activity::Waiting));
        let text = assistant(None, serde_json::json!([{"type": "text", "text": "synthetic"}]));
        assert_eq!(activity_of(&[text]), Some(Activity::Waiting));
        let thought = assistant(None, serde_json::json!([{"type": "thinking", "thinking": "synthetic"}]));
        assert_eq!(activity_of(&[thought]), Some(Activity::Thinking));
    }

    /// A transcript over `rows`
    fn transcript_of(rows: &[Value]) -> Transcript {
        let mut t = Transcript::default();
        for r in rows {
            t.apply(r);
        }
        t
    }

    /// A Bash call shows its description in `recent`, else its command; the last action keeps the command
    #[test]
    fn bash_description_in_recent() {
        let call = |id: &str, input: serde_json::Value| serde_json::json!({"type": "tool_use", "id": id, "name": "Bash", "input": input});
        let rows = [assistant(
            Some("tool_use"),
            serde_json::json!([
                call(
                    "b1",
                    serde_json::json!({"command": "cargo test", "description": "Run the tests"})
                ),
                call("b2", serde_json::json!({"command": "ls", "description": " "}))
            ]),
        )];
        let t = transcript_of(&rows);
        let args: Vec<&str> = t
            .recent
            .iter()
            .map(|r| match r {
                Turn::Tool { arg, .. } => arg.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(args, ["Run the tests", "ls"]);
        assert_eq!(t.last_action.as_deref(), Some("Bash ls"));
    }

    /// Prompts, replies and tool calls fill `recent`, a result closes its call and a tool result row is no prompt
    #[test]
    fn recent_turns() {
        let call = assistant(
            Some("tool_use"),
            serde_json::json!([
                {"type": "thinking", "thinking": "synthetic"},
                {"type": "text", "text": "synthetic reply"},
                tool_use("t1"),
                tool_use("t2")
            ]),
        );
        let ok = serde_json::json!({"type": "tool_result", "tool_use_id": "t1", "content": "\n first line\nsecond"});
        let bad = serde_json::json!({"type": "tool_result", "tool_use_id": "t2", "is_error": true,
            "content": [{"type": "text", "text": "failed"}]});
        let mut rows = vec![user(serde_json::json!("synthetic prompt")), call];
        let t = transcript_of(&rows);
        assert_eq!(t.recent.len(), 4);
        assert!(matches!(&t.recent[2], Turn::Tool { done: false, .. }));
        rows.push(user(serde_json::json!([ok, bad])));
        let t = transcript_of(&rows);
        assert_eq!(t.recent.len(), 4);
        assert!(matches!(&t.recent[0], Turn::Prompt { text, at: None, .. } if text == "synthetic prompt"));
        assert!(matches!(&t.recent[1], Turn::Reply { text, at: None, .. } if text == "synthetic reply"));
        let Turn::Tool {
            done,
            error,
            result,
            arg,
            ..
        } = &t.recent[2]
        else {
            panic!()
        };
        assert_eq!(
            (*done, *error, result.as_str(), arg.as_str()),
            (true, false, "first line", "/x")
        );
        let Turn::Tool {
            done, error, result, ..
        } = &t.recent[3]
        else {
            panic!()
        };
        assert_eq!((*done, *error, result.as_str()), (true, true, "failed"));
    }

    /// Each item takes the time of its row
    #[test]
    fn recent_times() {
        let mut call = assistant(Some("tool_use"), serde_json::json!([tool_use("t1")]));
        call["timestamp"] = "2026-01-02T03:04:05Z".into();
        let t = transcript_of(&[call]);
        let Turn::Tool { at, .. } = &t.recent[0] else { panic!() };
        assert_eq!(
            *at,
            timestamp(&serde_json::json!({"timestamp": "2026-01-02T03:04:05Z"}))
        );
        assert!(at.is_some());
    }

    /// `recent` keeps the last 50 items and cuts long texts
    #[test]
    fn recent_ring_and_cut() {
        let rows: Vec<Value> = (0..60)
            .map(|i| user(serde_json::json!(format!("prompt {i}"))))
            .collect();
        let t = transcript_of(&rows);
        assert_eq!(t.recent.len(), 50);
        assert!(matches!(&t.recent[0], Turn::Prompt { text, .. } if text == "prompt 10"));
        let long = transcript_of(&[user(serde_json::json!("x".repeat(500)))]);
        let Turn::Prompt { text: p, .. } = &long.recent[0] else {
            panic!()
        };
        assert_eq!(p.chars().count(), 401);
    }

    /// An old file stalls an agent that works, but a waiting main session keeps waiting
    #[test]
    fn stalled_after_ten_minutes() {
        let now = at(10_000);
        let fresh = Some(at(9_900));
        let old = Some(at(9_000));
        for a in [Activity::Tool, Activity::Thinking] {
            assert_eq!(live_state(Some(a), fresh, now), State::Working);
            assert_eq!(live_state(Some(a), old, now), State::Stalled);
        }
        assert_eq!(live_state(Some(Activity::Waiting), old, now), State::Waiting);
        assert_eq!(live_state(None, None, now), State::Working);
    }

    /// An agent never waits, and the done signals win over a stall
    #[test]
    fn plain_agent_activity() {
        let mut t = Transcript::default();
        t.apply(&assistant(
            None,
            serde_json::json!([{"type": "text", "text": "synthetic"}]),
        ));
        assert_eq!(t.activity, Some(Activity::Waiting));
        let now = at(10_000);
        let meta = AgentMeta::default();
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(9_900)), now), State::Working);
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(0)), now), State::Stalled);
        t.apply(&assistant(Some("end_turn"), serde_json::json!([])));
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(0)), now), State::Done);
    }

    /// A synthetic conversation row with a timestamp
    fn stamped(mut row: Value, secs: u64) -> Value {
        row["timestamp"] = Value::String(format!("1970-01-01T00:{:02}:{:02}Z", secs / 60, secs % 60));
        row
    }

    /// A synthetic user row that hands the agent back
    fn hand_back() -> Value {
        let mut row = user(serde_json::json!([{"type": "tool_result", "tool_use_id": "h1"}]));
        row["toolEndsTurn"] = Value::Bool(true);
        row
    }

    /// A done signal counts only while no newer conversation row follows it
    #[test]
    fn resumed_agent() {
        let meta = AgentMeta::default();
        let now = at(10_000);
        let mut t = Transcript::default();
        t.apply(&stamped(
            assistant(Some("tool_use"), serde_json::json!([tool_use("h1")])),
            10,
        ));
        t.apply(&stamped(hand_back(), 20));
        assert_eq!(plain_state(&meta, &t, None, None, Some(at(9_900)), now), State::Done);
        let done = TaskNotice {
            status: "completed".into(),
            at: Some(at(30)),
        };
        t.apply(&stamped(user(serde_json::json!("synthetic message")), 40));
        assert_eq!(
            plain_state(&meta, &t, Some(&done), None, Some(at(9_900)), now),
            State::Working
        );
        t.apply(&stamped(
            assistant(Some("tool_use"), serde_json::json!([tool_use("t1")])),
            50,
        ));
        assert_eq!(t.activity, Some(Activity::Tool));
        assert!(!t.ends_turn);
        assert_eq!(
            plain_state(&meta, &t, Some(&done), None, Some(at(9_900)), now),
            State::Working
        );
        let newer = TaskNotice {
            at: Some(at(50)),
            ..done
        };
        assert_eq!(
            plain_state(&meta, &t, Some(&newer), None, Some(at(9_900)), now),
            State::Done
        );
    }

    /// An end_turn reply followed by a new prompt is no longer a done signal
    #[test]
    fn end_turn_then_prompt() {
        let meta = AgentMeta::default();
        let mut t = Transcript::default();
        t.apply(&stamped(assistant(Some("end_turn"), serde_json::json!([])), 10));
        assert_eq!(plain_state(&meta, &t, None, None, None, at(20)), State::Done);
        t.apply(&stamped(user(serde_json::json!("synthetic message")), 20));
        assert_eq!(plain_state(&meta, &t, None, None, None, at(20)), State::Working);
    }

    /// `meta.finished` is ignored when the transcript has rows newer than the meta file
    #[test]
    fn finished_then_resumed() {
        let finished = AgentMeta {
            finished: true,
            ..AgentMeta::default()
        };
        let mut t = Transcript::default();
        t.apply(&stamped(
            assistant(Some("tool_use"), serde_json::json!([tool_use("t1")])),
            10,
        ));
        let now = at(100);
        assert_eq!(plain_state(&finished, &t, None, Some(at(20)), None, now), State::Done);
        t.apply(&stamped(user(serde_json::json!("synthetic message")), 30));
        assert_eq!(
            plain_state(&finished, &t, None, Some(at(20)), None, now),
            State::Working
        );
    }

    /// Workflow agent meta has a phase and no notification id
    #[test]
    fn workflow_meta() {
        let meta = read_meta(&sub("workflows/wf_demo0001-aaa/agent-a4444444444444444.meta.json")).unwrap();
        assert_eq!(meta.agent_type, "workflow-subagent");
        assert_eq!(meta.phase.as_deref(), Some("Tools"));
        assert_eq!(meta.tool_use_id, None);
        assert!(!meta.finished);
        assert_eq!(read_meta(&sub("missing.meta.json")), None);
    }

    /// The script gives the name and phases, with the run id as fallback
    #[test]
    fn script_names() {
        let text = std::fs::read_to_string(fixture(&format!(
            "{SESSION}/workflows/scripts/demo-flow-wf_demo0001-aaa.js"
        )))
        .unwrap();
        let m = script_meta(&text, "wf_demo0001-aaa");
        assert_eq!(
            m,
            ScriptMeta {
                name: "demo-flow".into(),
                phases: vec!["Crate".into(), "Tools".into()]
            }
        );
        let m = script_meta("no meta here", "wf_x");
        assert_eq!(
            m,
            ScriptMeta {
                name: "wf_x".into(),
                phases: vec![]
            }
        );
    }

    /// The session file gives the title, cwd and notification statuses
    #[test]
    fn session_file() {
        let mut s = SessionFile::default();
        s.update(&fixture(&format!("{SESSION}.jsonl"))).unwrap();
        assert_eq!(s.title(), Some("Synthetic demo session"));
        assert_eq!(s.first_prompt.as_deref(), Some("synthetic first prompt"));
        assert_eq!(s.cwd.as_deref(), Some("/tmp/demo"));
        assert!(s.main.start.is_some());
        assert!(s.main.tools.values().sum::<u32>() > 0);
        assert_eq!(
            s.notices.get("a1111111111111111").map(|n| n.status.as_str()),
            Some("completed")
        );
        assert_eq!(s.notices.get("a2222222222222222"), None);
        s.custom_title = Some("Mine".into());
        assert_eq!(s.title(), Some("Mine"));
    }

    /// Later calls read only new complete lines, and a shrunk file restarts
    #[test]
    fn offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, "{\"type\":\"x\"}\n{\"type\":").unwrap();
        let mut off = 0;
        let (rows, reset) = read_rows(&path, &mut off).unwrap();
        assert_eq!((rows.len(), reset, off), (1, false, 13));
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"\"y\"}\nnot json\n{\"type\":\"z\"}\n").unwrap();
        let (rows, _) = read_rows(&path, &mut off).unwrap();
        let kinds: Vec<_> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["y", "z"]);
        let (rows, reset) = read_rows(&path, &mut off).unwrap();
        assert_eq!((rows.len(), reset), (0, false));
        std::fs::write(&path, "{\"type\":\"n\"}\n").unwrap();
        let (rows, reset) = read_rows(&path, &mut off).unwrap();
        assert_eq!((rows.len(), reset), (1, true));
    }

    /// Rows that share a message id count their usage once, from the last row
    #[test]
    fn tokens_once_per_message_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let a1 = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"id":"msg_1","usage":{"input_tokens":100,"output_tokens":5}}}"#;
        let a2 = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:01Z","message":{"id":"msg_1","usage":{"input_tokens":100,"output_tokens":20}}}"#;
        let b = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:02Z","message":{"id":"msg_2","usage":{"input_tokens":10,"output_tokens":1}}}"#;
        let none = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:03Z","message":{"usage":{"input_tokens":7}}}"#;
        std::fs::write(&path, format!("{a1}\n{a2}\n{b}\n{none}\n{none}\n")).unwrap();
        let mut t = Transcript::default();
        t.update(&path).unwrap();
        let want = Tokens {
            input: 100 + 10 + 14,
            output: 20 + 1,
            ..Tokens::default()
        };
        assert_eq!(t.tokens, want);
        std::fs::write(&path, format!("{a1}\n{a2}\n{b}\n{none}\n{none}\n{a2}\n")).unwrap();
        t.update(&path).unwrap();
        assert_eq!(t.tokens, want);
    }

    /// A `toolEndsTurn` row ends a run and the next conversation row starts one
    #[test]
    fn transcript_counts_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let user =
            |ts: &str| format!(r#"{{"type":"user","timestamp":"2026-11-19T{ts}Z","message":{{"content":"go"}}}}"#);
        let work = |ts: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-19T{ts}Z","message":{{"content":[{{"type":"text","text":"x"}}]}}}}"#
            )
        };
        let hand = |ts: &str| {
            format!(
                r#"{{"type":"user","timestamp":"2026-11-19T{ts}Z","toolEndsTurn":true,"message":{{"content":[]}}}}"#
            )
        };
        let rows = [
            user("10:00:00"),
            work("10:05:00"),
            hand("10:06:00"),
            user("11:00:00"),
            hand("11:02:00"),
            user("12:00:00"),
            work("12:05:00"),
        ];
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();
        let mut t = Transcript::default();
        t.update(&path).unwrap();
        assert_eq!(t.runs, 3);
        let secs = |s: SystemTime| s.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs(t.last.unwrap()) - secs(t.run_start.unwrap()), 300);
        assert_eq!(secs(t.last.unwrap()) - secs(t.start.unwrap()), 7500);
    }

    /// A transcript that shrinks is rebuilt from the file
    #[test]
    fn transcript_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let row = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
        std::fs::write(&path, format!("{row}\n{row}\n")).unwrap();
        let mut t = Transcript::default();
        t.update(&path).unwrap();
        assert_eq!(t.tools["Read"], 2);
        std::fs::write(&path, format!("{row}\n")).unwrap();
        t.update(&path).unwrap();
        assert_eq!(t.tools["Read"], 1);
    }

    /// A synthetic assistant row of message `id` at `ts` with `out` output tokens
    fn part(ts: &str, id: &str, out: u64) -> Value {
        serde_json::json!({"type": "assistant", "timestamp": ts, "message": {"id": id, "usage": {"output_tokens": out}, "content": []}})
    }

    /// A message pairs with the request before it: the last row of the message gives the tokens and the end time
    #[test]
    fn speed_pairs_request_and_message() {
        let mut t = Transcript::default();
        t.apply(&request("2026-01-01T10:00:00Z", None));
        t.apply(&part("2026-01-01T10:00:02Z", "m1", 50));
        t.apply(&part("2026-01-01T10:00:04Z", "m1", 200));
        assert_eq!(t.speed, [50.0]);
        t.apply(&request("2026-01-01T10:01:00Z", None));
        t.apply(&part("2026-01-01T10:01:10Z", "m2", 300));
        assert_eq!(t.speed, [50.0, 30.0]);
        t.apply(&part("2026-01-01T10:01:20Z", "m3", 300));
        assert_eq!(t.speed.len(), 2, "no request before m3");
    }

    /// Each sample keeps the end time and the output tokens of its message, and a replaced sample is replaced there too
    #[test]
    fn speed_records_time_and_tokens() {
        let mut t = Transcript::default();
        t.apply(&request("2026-01-01T10:00:00Z", None));
        t.apply(&part("2026-01-01T10:00:02Z", "m1", 50));
        t.apply(&part("2026-01-01T10:00:04Z", "m1", 200));
        assert_eq!(t.speed_at, [(at(1_767_261_604), 200)]);
        assert_eq!(t.speed_at.len(), t.speed.len());
    }

    /// Short responses and small messages give no sample
    #[test]
    fn speed_skips_noise() {
        let mut t = Transcript::default();
        t.apply(&request("2026-01-01T10:00:00Z", None));
        t.apply(&part("2026-01-01T10:00:00.4Z", "m1", 100));
        t.apply(&request("2026-01-01T10:01:00Z", None));
        t.apply(&part("2026-01-01T10:01:05Z", "m2", 19));
        assert!(t.speed.is_empty());
    }

    /// The ring keeps the last `SPEED_MAX` samples
    #[test]
    fn speed_ring_is_capped() {
        let mut t = Transcript::default();
        for i in 0..25u64 {
            t.apply(&request(&format!("2026-01-01T10:{i:02}:00Z"), None));
            t.apply(&part(&format!("2026-01-01T10:{i:02}:10Z"), &format!("m{i}"), 100 + i));
        }
        assert_eq!(t.speed.len(), SPEED_MAX);
        assert_eq!(t.speed.back().copied(), Some(12.4));
        assert_eq!(t.speed.front().copied(), Some(10.5));
    }

    /// The adapter's events give the same fields as `Transcript` and `SessionFile` on the fixtures
    #[test]
    fn adapter_matches_transcript() {
        use annals::core::adapters::Adapter;
        use annals::core::adapters::claude::{Claude, TITLE_KINDS};
        use annals::core::event::{Event, Role};

        let main = fixture(&format!("{SESSION}.jsonl"));
        let files = [
            main.clone(),
            sub("agent-a1111111111111111.jsonl"),
            sub("agent-a2222222222222222.jsonl"),
        ];
        for path in files {
            let t = if path == main {
                let mut f = SessionFile::default();
                f.update(&path).unwrap();
                let (events, _) = Claude::default().read(&path, 0).unwrap();
                let title = TITLE_KINDS.iter().find_map(|k| {
                    events.iter().find_map(|e| match e {
                        Event::Title { kind, text, .. } if kind == k => Some(text.as_str()),
                        _ => None,
                    })
                });
                assert_eq!(title, f.title());
                let cwd = events.iter().find_map(|e| match e {
                    Event::Meta { cwd: Some(c), .. } => Some(c.as_str()),
                    _ => None,
                });
                assert_eq!(cwd, f.cwd.as_deref());
                let ended = events.iter().filter(|e| matches!(e, Event::AgentEnd { .. })).count();
                assert_eq!(ended, f.notices.values().filter(|n| n.status != "running").count());
                f.main
            } else {
                transcript(path.file_name().unwrap().to_str().unwrap())
            };
            let (events, offset) = Claude::default().read(&path, 0).unwrap();
            assert_eq!(offset, std::fs::metadata(&path).unwrap().len());
            let mut tools: BTreeMap<String, u32> = BTreeMap::new();
            let mut usage: HashMap<String, annals::core::event::Tokens> = HashMap::new();
            let (mut prompts, mut replies, mut results) = (0, 0, 0);
            let mut model = None;
            for e in &events {
                match e {
                    Event::ToolCall { name, .. } => *tools.entry(name.clone()).or_insert(0) += 1,
                    Event::Usage { message_id, tokens, .. } => {
                        let key = if message_id.is_empty() {
                            format!("row{}", usage.len())
                        } else {
                            message_id.clone()
                        };
                        usage.insert(key, *tokens);
                    }
                    Event::Meta { model: Some(m), .. } => model = Some(m.clone()),
                    Event::Message { role: Role::User, .. } => prompts += 1,
                    Event::Message {
                        role: Role::Assistant, ..
                    } => replies += 1,
                    Event::ToolResult { .. } => results += 1,
                    _ => {}
                }
            }
            assert_eq!(tools, t.tools);
            assert_eq!(model, t.model);
            let sum = |f: fn(&annals::core::event::Tokens) -> u64| usage.values().map(f).sum::<u64>();
            assert_eq!(sum(|u| u.input), t.tokens.input);
            assert_eq!(sum(|u| u.output), t.tokens.output);
            assert_eq!(sum(|u| u.cache_read), t.tokens.cache_read);
            assert_eq!(sum(|u| u.cache_write), t.tokens.cache_write);
            let turns = |f: fn(&Turn) -> bool| t.recent.iter().filter(|x| f(x)).count();
            assert_eq!(prompts, turns(|x| matches!(x, Turn::Prompt { .. })));
            assert_eq!(replies, turns(|x| matches!(x, Turn::Reply { .. })));
            assert_eq!(
                events.iter().filter(|e| matches!(e, Event::ToolCall { .. })).count(),
                turns(|x| matches!(x, Turn::Tool { .. }))
            );
            assert_eq!(
                results,
                t.recent
                    .iter()
                    .filter(|x| matches!(x, Turn::Tool { done: true, .. }))
                    .count()
            );
        }
    }
}
