use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use bs_tui_common::notice::Notice;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use bs_tui_common::keys::Nav;
use bs_tui_common::list::WHEEL_STEP;

use super::draw::{CLAUDE_GLYPH, MAIN_GLYPH, SUB_GLYPH, WKFL_GLYPH};
use super::{App, Cmd, Focus, Job, run_job};
use crate::live::model::{Cache, FileOp, State, Turn};
use crate::live::scan::{Options, Scan};

/// An app over the fixtures, `w` x `h`, that copies nowhere
fn app(w: u16, h: u16) -> App {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/projects");
    let main = root.join("-tmp-demo/aaaaaaaa-0000-4000-8000-000000000001.jsonl");
    let now = std::fs::metadata(main).and_then(|m| m.modified()).unwrap();
    let mut scan = Scan::new(Options {
        root,
        current: "-tmp-demo".to_string(),
        home: None,
    });
    scan.load(now);
    let mut a = App::new(scan.sessions(now), now);
    a.copy = |_| Ok(());
    a.resize(w, h);
    a
}

/// The screen as one string per row
fn render(a: &App, w: u16, h: u16) -> Vec<String> {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| super::draw::draw(a, f)).unwrap();
    let buf = t.backend().buffer();
    (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect()).collect()
}

/// The screen as one string
fn screen(a: &App, w: u16, h: u16) -> String {
    render(a, w, h).join("\n")
}

/// Presses a key with no modifier
fn press(a: &mut App, code: KeyCode) {
    a.key(KeyEvent::new(code, KeyModifiers::NONE));
}

/// Presses a key with Ctrl
fn ctrl(a: &mut App, c: char) {
    a.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
}

/// Types the text key by key
fn type_text(a: &mut App, s: &str) {
    for c in s.chars() {
        press(a, KeyCode::Char(c));
    }
}

/// Is a quit command queued
fn quit_queued(a: &App) -> bool {
    a.cmds.iter().any(|c| matches!(c, Cmd::Quit))
}

/// The labels of the agent rows
fn agent_labels(a: &App) -> Vec<String> {
    a.rows
        .iter()
        .filter_map(|r| a.agent_at(r.node))
        .map(|x| x.label.clone())
        .collect()
}

/// The tree shows one run with its phases and agents, and the plain agents
#[test]
fn tree_shows_run_phases_and_agents() {
    let a = app(140, 30);
    let s = screen(&a, 140, 30);
    for want in [
        "demo-flow",
        "Crate",
        "Tools",
        "crate: first",
        "tools: second",
        "plain done",
        "plain running",
    ] {
        assert!(s.contains(want), "{want} missing:\n{s}");
    }
    assert!(s.contains("Agents"), "{s}");
    assert_eq!(agent_labels(&a).len(), 5);
}

/// Rows start with the kind tag
#[test]
fn rows_show_kind_tags() {
    let a = app(180, 30);
    let lines = render(&a, 180, 30);
    let row_of = |label: &str| lines.iter().find(|l| l.contains(label)).unwrap();
    assert!(row_of("crate: first").contains(WKFL_GLYPH));
    assert!(row_of("plain done").contains(SUB_GLYPH));
    assert!(row_of("demo-flow").contains(WKFL_GLYPH));
    let session = a.sessions[0].title.as_str();
    let row = row_of(session);
    assert!(row.contains(&format!("{MAIN_GLYPH} {CLAUDE_GLYPH} ")), "{row}");
    assert!(row.contains("t ") && row.contains("f"), "{row}");
}

/// A session row is a main agent: a tool count, `type:main` keeps it and `Enter` opens its detail
#[test]
fn main_session_row_acts_as_an_agent() {
    let mut a = app(140, 30);
    let main = a.sessions[0].main.as_ref().unwrap();
    assert!(main.tools.values().sum::<u32>() > 0);
    type_text(&mut a, "type:main");
    assert_eq!(a.rows.len(), 1);
    assert!(a.rows.iter().all(|r| matches!(r.node, super::Node::Session(_))));
    a.select(0);
    assert!(screen(&a, 140, 30).contains("┌ Conversation"));
    press(&mut a, KeyCode::Enter);
    assert!(a.detail.is_some());
}

/// Icons follow the state of the agent
#[test]
fn icons_follow_states() {
    let a = app(140, 30);
    let row_of = |label: &str| render(&a, 140, 30).into_iter().find(|l| l.contains(label)).unwrap();
    assert!(row_of("crate: first").contains('✓'));
    assert!(row_of("tools: second").contains(SPINNER));
    assert!(row_of("plain done").contains('✓'));
    assert!(row_of("plain running").contains(SPINNER));
    assert!(row_of(MAIN_GLYPH).contains(SPINNER));
    assert!(row_of(WKFL_GLYPH).contains(SPINNER));
}

/// The spinner frames
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// The spinner frame of a working row changes with time
#[test]
fn spinner_advances() {
    let a = app(140, 30);
    let frame = || {
        let row = render(&a, 140, 30)
            .into_iter()
            .find(|l| l.contains("tools: second"))
            .unwrap();
        row.chars().find(|c| SPINNER.contains(c)).unwrap()
    };
    let first = frame();
    std::thread::sleep(Duration::from_millis(150));
    assert_ne!(first, frame());
}

/// The title and status bars show a spinner and the counts while agents work, and not otherwise
#[test]
fn bars_show_activity_while_agents_work() {
    let mut a = app(140, 30);
    let n = a
        .sessions
        .iter()
        .flat_map(|s| s.all_agents())
        .filter(|x| x.state == State::Working)
        .count();
    assert!(n > 0);
    let rows = render(&a, 140, 30);
    let (top, bottom) = (&rows[0], &rows[29]);
    assert!(top.trim_end().ends_with(&format!("{n} ACTIVE")), "{top}");
    assert!(top.chars().any(|c| SPINNER.contains(&c)), "{top}");
    assert!(!bottom.contains("working"), "{bottom}");
    assert!(!bottom.chars().any(|c| SPINNER.contains(&c)), "{bottom}");
    let mut t = Terminal::new(TestBackend::new(140, 30)).unwrap();
    t.draw(|f| super::draw::draw(&a, f)).unwrap();
    let cell = &t.backend().buffer()[(138, 0)];
    assert!(cell.modifier.contains(ratatui::style::Modifier::REVERSED), "{cell:?}");
    for s in &mut a.sessions {
        let runs = s
            .runs
            .iter_mut()
            .flat_map(|r| r.phases.iter_mut().flat_map(|p| p.agents.iter_mut()));
        for x in s.main.iter_mut().chain(runs).chain(s.agents.iter_mut()) {
            x.state = State::Done;
        }
    }
    let rows = render(&a, 140, 30);
    let (top, bottom) = (&rows[0], &rows[29]);
    assert!(
        !top.contains("ACTIVE") && !bottom.contains("working"),
        "{top}\n{bottom}"
    );
    assert!(!top.chars().any(|c| SPINNER.contains(&c)), "{top}");
    assert!(!bottom.chars().any(|c| SPINNER.contains(&c)), "{bottom}");
}

/// Waiting and stalled rows show `○` and their words, and a row shows no `ago`
#[test]
fn waiting_stalled_and_ago() {
    let mut a = app(200, 30);
    let main = a.sessions[0].main.as_mut().unwrap();
    main.state = State::Waiting;
    a.sessions[0].runs[0].phases[1].agents[0].state = State::Done;
    a.sessions[0].agents[0].state = State::Stalled;
    a.sessions[0].agents[0].last_action = "Bash ls".to_string();
    a.now += Duration::from_secs(3600);
    let rows = render(&a, 200, 30);
    let row_of = |label: &str| rows.iter().find(|l| l.contains(label)).unwrap();
    assert!(row_of("plain running").contains('○') && row_of("plain running").contains("stalled · Bash ls"));
    assert!(row_of(MAIN_GLYPH).contains('○'), "{}", row_of(MAIN_GLYPH));
    assert!(row_of(MAIN_GLYPH).contains("waiting"), "{}", row_of(MAIN_GLYPH));
    assert!(!row_of(MAIN_GLYPH).contains("ago"));
}

/// A done row has no action and shows `Nt Mf`, a working row shows its action, a stalled row `stalled · <tool>`
#[test]
fn row_action_follows_state() {
    let mut a = app(200, 30);
    let ag = &mut a.sessions[0].agents[0];
    ag.state = State::Done;
    ag.last_action = "Grep zzdone".to_string();
    ag.label = "rowdone".to_string();
    let ag = &mut a.sessions[0].agents[1];
    ag.state = State::Working;
    ag.last_action = "Edit zzwork".to_string();
    ag.label = "rowwork".to_string();
    let rows = render(&a, 200, 30);
    let row_of = |label: &str| rows.iter().find(|l| l.contains(label)).unwrap();
    let done = row_of("rowdone");
    assert!(!done.contains("Grep") && !done.contains("zzdone"), "{done}");
    let (t, f) = (
        a.sessions[0].agents[0].tools.values().sum::<u32>(),
        a.sessions[0].agents[0].edited.len(),
    );
    assert!(done.contains(&format!("{t}t {f}f")), "{done}");
    assert!(row_of("rowwork").contains("Edit zzwork"));
    a.sessions[0].agents[1].state = State::Stalled;
    assert!(
        render(&a, 200, 30)
            .iter()
            .any(|l| l.contains("rowwork") && l.contains("stalled · Edit zzwork"))
    );
}

/// A resumed agent shows `×N` and the time of its last run, a single run shows no mark, MAIN stays one run
#[test]
fn rows_show_runs() {
    let mut a = app(200, 60);
    let now = a.now;
    let sub = &mut a.sessions[0].agents[0];
    sub.state = State::Done;
    sub.runs = 3;
    sub.start = Some(now - Duration::from_secs(7200));
    sub.run_start = Some(now - Duration::from_secs(309));
    sub.last = Some(now);
    let label = sub.label.clone();
    a.sessions[0].agents[1].runs = 1;
    let rows = render(&a, 200, 60);
    let row_of = |label: &str| rows.iter().find(|l| l.contains(label)).unwrap();
    let row = row_of(&label);
    assert!(row.contains(&format!("{label} ×3")), "{row}");
    assert!(row.contains("5m09s"), "{row}");
    assert_eq!(
        rows.join("\n").matches('×').count(),
        2,
        "list row and working or recent line only"
    );
    assert_eq!(a.sessions[0].main.as_ref().unwrap().runs, 1);
}

/// The summary pane describes the selected agent
#[test]
fn summary_follows_selection() {
    let mut a = app(140, 30);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == "crate: first"))
        .unwrap();
    a.select(i);
    let s = screen(&a, 140, 30);
    assert!(s.contains("┌ Conversation"), "{s}");
    assert!(s.contains("┌ #3 · workflow-subagent · crate: first"), "{s}");
}

/// A reply item with no time
fn reply(text: &str) -> Turn {
    Turn::Reply {
        uuid: String::new(),
        text: text.into(),
        at: None,
    }
}

/// A tool item with no time
fn tool(id: &str, name: &str, arg: &str, done: bool, error: bool, result: &str) -> Turn {
    Turn::Tool {
        id: id.into(),
        name: name.into(),
        arg: arg.into(),
        done,
        error,
        result: result.into(),
        at: None,
    }
}

/// Selects the plain agent `label` and gives it the conversation `turns`, oldest first
fn with_turns(a: &mut App, label: &str, turns: Vec<Turn>) {
    let mut next = a.sessions.clone();
    next[0].agents.iter_mut().find(|x| x.label == label).unwrap().recent = turns;
    a.set_sessions(next);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == label))
        .unwrap();
    a.select(i);
}

/// Selects the plain agent `label` and gives it `n` replies
fn with_replies(a: &mut App, label: &str, n: usize) {
    with_turns(a, label, (0..n).map(|i| reply(&format!("reply {i}"))).collect());
}

/// The summary shows two header lines, the rule and the conversation without the hidden tool calls
#[test]
fn summary_shows_the_conversation() {
    let mut a = app(140, 40);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == "crate: first"))
        .unwrap();
    a.select(i);
    let rows = render(&a, 140, 40);
    let at = |want: &str| {
        rows.iter()
            .position(|l| l.contains(want))
            .unwrap_or_else(|| panic!("{want}"))
    };
    assert!(!rows.join("\n").contains("type    "));
    assert!(rows[0..3].join("\n").contains("workflow-subagent · crate: first"));
    assert!(rows[at("state ")].contains("✓ done"));
    assert!(rows[at("tokens ")].contains("4.7k"), "{}", rows[at("tokens ")]);
    assert!(rows[at("tools ")].contains("Edit 50%"), "{}", rows[at("tools ")]);
    assert!(at("┌ Conversation") < at("prompt  synthetic prompt"));
    assert!(rows[at("┌ Conversation") - 1].contains('└'));
    assert!(!rows[at("┌ Conversation")..].join("\n").contains("SubagentHandback"));
}

/// The newest item comes first, each item takes one line and a narrow pane cuts it with an ellipsis
#[test]
fn summary_newest_first_one_line() {
    let mut a = app(140, 40);
    let long = "x".repeat(200);
    let turns = vec![
        reply("older"),
        tool("a", "Bash", &long, true, false, "ok"),
        reply("newer"),
    ];
    with_turns(&mut a, "plain done", turns);
    let rows = render(&a, 140, 40);
    let at = |want: &str| rows.iter().position(|l| l.contains(want)).unwrap();
    assert!(at("newer") < at("Bash    x") && at("Bash    x") < at("older"));
    assert!(rows[at("Bash    x")].contains('…'));
    assert_eq!(rows.iter().filter(|l| l.contains("xxxx")).count(), 1);
    let narrow = render(&a, 100, 20);
    let line = narrow.iter().find(|l| l.contains("Bash    x")).unwrap();
    assert!(line.contains('…') && line.contains("ok"), "{line}");
    assert_eq!(narrow.iter().filter(|l| l.contains("xxxx")).count(), 1);
}

/// Tool calls hide `SubagentHandback` and `StructuredOutput`, and file tools show no result
#[test]
fn summary_hides_and_omits() {
    let mut a = app(140, 40);
    let turns = vec![
        tool("a", "SubagentHandback", "x", true, false, "hidden one"),
        tool("b", "StructuredOutput", "y", true, false, "hidden two"),
        tool("c", "Edit", "src/lib.rs", true, false, "file updated"),
    ];
    with_turns(&mut a, "plain done", turns);
    let rows = render(&a, 140, 40);
    let s = rows[rows.iter().position(|l| l.contains("┌ Conversation")).unwrap()..].join("\n");
    assert!(
        !s.contains("SubagentHandback") && !s.contains("StructuredOutput"),
        "{s}"
    );
    assert!(s.contains("Edit    src/lib.rs") && !s.contains("file updated"), "{s}");
}

/// A failed call shows its result in the error role, and `Exit code 1` reads `exit 1`
#[test]
fn summary_error_result() {
    let mut a = app(140, 40);
    with_turns(
        &mut a,
        "plain done",
        vec![tool("a", "Bash", "false", true, true, "Exit code 1")],
    );
    let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
    t.draw(|f| super::draw::draw(&a, f)).unwrap();
    let buf = t.backend().buffer();
    let rows = render(&a, 140, 40);
    let y = rows.iter().position(|l| l.contains("exit 1")).unwrap();
    let x = rows[y]
        .chars()
        .position(|c| c == 'e' && rows[y].contains("exit 1"))
        .unwrap();
    let x = rows[y]
        .find("exit 1")
        .map(|b| rows[y][..b].chars().count())
        .unwrap_or(x);
    assert_eq!(
        buf[(x as u16, y as u16)].fg,
        bs_tui_common::theme::palette().error.fg.unwrap()
    );
    assert!(!rows[y].contains("Exit code"));
}

/// Arguments lose the session folder and a leading `cd`, and the home folder becomes `~`
#[test]
fn summary_arg_shortening() {
    let home = Some(Path::new("/home/u"));
    let f = |name, arg| super::draw::shorten_arg(name, arg, "/home/u/proj/", home);
    assert_eq!(f("Edit", "/home/u/proj/src/a.rs"), "src/a.rs");
    assert_eq!(f("Read", "/home/u/other/b.rs"), "~/other/b.rs");
    assert_eq!(f("Read", "/etc/hosts"), "/etc/hosts");
    assert_eq!(f("Bash", "cd /home/u/proj && cargo  test\n-q"), "cargo test -q");
    assert_eq!(f("Bash", "cd /x; ls"), "ls");
    assert_eq!(f("Edit", "cd /x && ls"), "cd /x && ls");
}

/// The time is `HH:MM` within a day and `MM-DD HH:MM` before, in the given zone
#[test]
fn summary_time_format() {
    let tz = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let now = at(1_700_000_000);
    assert_eq!(super::draw::stamp(at(1_700_000_000 - 3600), now, &tz), "23:13");
    assert_eq!(super::draw::stamp(at(1_700_000_000 - 90_000), now, &tz), "11-13 23:13");
}

/// Scrolling down keeps its place across a snapshot with new items, scrolling back to the top follows the newest, a new selection resets
#[test]
fn summary_scroll() {
    let mut a = app(140, 20);
    with_replies(&mut a, "plain done", 40);
    let s = screen(&a, 140, 20);
    assert!(s.contains("reply 39") && !s.contains("reply 20"), "{s}");
    press(&mut a, KeyCode::Esc);
    for _ in 0..3 {
        ctrl(&mut a, 'y');
    }
    assert_eq!(a.scroll, 0);
    for _ in 0..3 {
        ctrl(&mut a, 'e');
    }
    assert_eq!(a.scroll, 3);
    let s = screen(&a, 140, 20);
    assert!(s.contains("reply 36") && !s.contains("reply 37"), "{s}");
    let mut next = a.sessions.clone();
    next[0]
        .agents
        .iter_mut()
        .find(|x| x.label == "plain done")
        .unwrap()
        .recent
        .push(reply("reply 40"));
    a.set_sessions(next);
    assert_eq!(a.scroll, 4);
    let s = screen(&a, 140, 20);
    assert!(
        s.contains("reply 36") && !s.contains("reply 37") && !s.contains("reply 40"),
        "{s}"
    );
    ctrl(&mut a, 'y');
    ctrl(&mut a, 'y');
    ctrl(&mut a, 'y');
    ctrl(&mut a, 'y');
    assert_eq!(a.scroll, 0);
    assert!(screen(&a, 140, 20).contains("reply 40"));
    ctrl(&mut a, 'e');
    assert_eq!(a.scroll, 1);
    press(&mut a, KeyCode::Up);
    assert_eq!(a.scroll, 0);
}

/// The list opens with the overview: its title, the counts and a spinner row for a working agent
#[test]
fn opens_with_the_overview() {
    let a = app(140, 60);
    assert_eq!(a.sel, None);
    let s = screen(&a, 140, 60);
    for want in [
        "Overview", "now", "working", "done", "kinds", "models", "tokens", "tools", "projects", "recent",
    ] {
        assert!(s.contains(want), "{want} missing:\n{s}");
    }
    assert!(!s.contains("Summary"), "{s}");
    let n = a
        .sessions
        .iter()
        .flat_map(|x| x.all_agents())
        .filter(|x| x.state == State::Working)
        .count();
    let rows = render(&a, 140, 40);
    let now = rows.iter().find(|l| l.contains(" waiting")).unwrap();
    assert!(now.contains(&format!("{n} working")), "{now}");
    assert!(now.chars().any(|c| SPINNER.contains(&c)), "{now}");
    let line = rows.iter().find(|l| l.contains("kinds")).unwrap();
    assert!(
        line.contains(&format!("{MAIN_GLYPH} 1"))
            && line.contains(&format!("{SUB_GLYPH} 2"))
            && line.contains("1 runs"),
        "{line}"
    );
    let row = rows
        .iter()
        .find(|l| l.contains("plain running") && l.contains("ago") && l.contains("│ "))
        .unwrap();
    assert!(row.contains("plain running"), "{row}");
}

/// The overview ends with a live conversation of all sessions, with a session column
#[test]
fn overview_shows_the_merged_conversation() {
    let a = app(140, 60);
    let rows = render(&a, 140, 60);
    let at = rows.iter().position(|l| l.contains("┌ Conversation")).expect("rule");
    let label = &a.sessions[0].label;
    assert!(rows[at + 1..].iter().any(|l| l.contains(label.as_str())), "{rows:#?}");
}

/// A move key selects the first row and shows its summary, then `Esc` brings the overview back without quitting
#[test]
fn move_selects_and_esc_returns_to_the_overview() {
    let mut a = app(140, 40);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Down);
    assert_eq!(a.sel, Some(0));
    let s = screen(&a, 140, 40);
    assert!(s.contains("┌ main · ") && !s.contains("Overview"), "{s}");
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.sel, None);
    assert!(screen(&a, 140, 40).contains("Overview"));
    press(&mut a, KeyCode::Esc);
    assert!(!quit_queued(&a));
    press(&mut a, KeyCode::End);
    assert_eq!(a.sel, Some(a.rows.len() - 1));
}

/// A click and the wheel select a row from the overview
#[test]
fn click_and_wheel_leave_the_overview() {
    let mut a = app(140, 30);
    a.mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(a.sel, Some(0));
}

/// A new snapshot makes no selection, and the filter selects the first match
#[test]
fn snapshot_keeps_no_selection() {
    let mut a = app(140, 30);
    a.set_sessions(a.sessions.clone());
    assert_eq!(a.sel, None);
    type_text(&mut a, "plain");
    assert!(a.sel.is_some());
}

/// With no agents, the overview names the scope
#[test]
fn empty_overview_names_the_scope() {
    let mut a = app(140, 30);
    a.scope = Some(Duration::from_secs(86_400));
    a.set_sessions(Vec::new());
    let s = screen(&a, 140, 30);
    assert!(s.contains("no agents in the last 24h"), "{s}");
    a.scope = None;
    let s = screen(&a, 140, 30);
    assert!(s.contains("no agents") && !s.contains("in the last"), "{s}");
}

/// `/state:working` keeps only working agents and their parents
#[test]
fn filter_by_state() {
    let mut a = app(140, 30);
    type_text(&mut a, "state:working");
    let labels = agent_labels(&a);
    assert!(labels.contains(&"tools: second".to_string()), "{labels:?}");
    assert!(!labels.contains(&"plain done".to_string()));
    let s = screen(&a, 140, 30);
    assert!(s.contains("/state:working"), "{s}");
    assert!(s.contains("demo-flow"));
}

/// `session:` matches the start of the session id and keeps the main row and every agent
#[test]
fn filter_by_session_prefix() {
    let mut a = app(140, 30);
    type_text(&mut a, "session:aaaaaaaa-0000");
    assert_eq!(agent_labels(&a).len(), 5);
    assert!(a.rows.iter().any(|r| matches!(r.node, super::Node::Session(_))));
    for text in ["session:0000-4000", "session:bbbb"] {
        let mut a = app(140, 30);
        type_text(&mut a, text);
        assert!(a.rows.is_empty(), "{text}");
    }
}

/// The session row shows the label, and `project:` matches the label and the raw project name
#[test]
fn project_label_in_rows_and_filter() {
    let a = app(140, 30);
    let s = render(&a, 140, 30).join("\n");
    assert!(s.contains("  demo"), "{s}");
    assert!(!s.contains("-tmp-demo"), "{s}");
    for text in ["project:demo", "project:-tmp-demo"] {
        let mut a = app(140, 30);
        type_text(&mut a, text);
        assert_eq!(agent_labels(&a).len(), 5, "{text}");
    }
}

/// `start_filter` sets the text, stops typing and selects the first row
#[test]
fn start_filter_opens_filtered_with_typing_off() {
    let mut a = app(140, 30);
    a.start_filter("state:working");
    assert!(!a.filter.typing());
    assert_eq!(a.filter.text(), "state:working");
    assert_eq!(a.sel, Some(0));
    let labels = agent_labels(&a);
    assert!(labels.contains(&"tools: second".to_string()), "{labels:?}");
    assert!(!labels.contains(&"plain done".to_string()));
}

/// The session id completes after `session:`
#[test]
fn completion_offers_session_ids() {
    let a = app(140, 30);
    assert_eq!(
        super::filter_values(&a.sessions, "session"),
        vec!["aaaaaaaa-0000-4000-8000-000000000001".to_string()]
    );
}

/// `st` then Ctrl-Space then Tab completes `state:`
#[test]
fn completion_completes_field_names() {
    let mut a = app(140, 30);
    type_text(&mut a, "st");
    ctrl(&mut a, ' ');
    assert!(screen(&a, 140, 30).contains("state:"));
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.filter.text(), "state:");
    assert!(screen(&a, 140, 30).contains("stalled"));
}

/// Values of `phase:` come from the loaded agents
#[test]
fn completion_offers_loaded_values() {
    let mut a = app(140, 30);
    type_text(&mut a, "phase:");
    let s = screen(&a, 140, 30);
    assert!(s.contains("Crate") && s.contains("Tools"), "{s}");
}

/// `?` lists the keys of the screen
#[test]
fn help_popup_lists_keys() {
    let mut a = app(140, 60);
    press(&mut a, KeyCode::F(1));
    let s = screen(&a, 140, 60);
    for want in [
        "Move",
        "Conversation",
        "Find",
        "ctrl-o",
        "Typing (filter)",
        "Completion popup",
        "Command line",
        "Menu",
        "ctrl-c",
    ] {
        assert!(s.contains(want), "{want} missing:\n{s}");
    }
    press(&mut a, KeyCode::Esc);
    assert!(a.help.is_none());
}

/// `Esc` stops typing and clears the filter but never quits
#[test]
fn esc_never_quits() {
    let mut a = app(140, 30);
    type_text(&mut a, "plain");
    press(&mut a, KeyCode::Esc);
    assert!(!a.filter.typing() && a.filter.active());
    press(&mut a, KeyCode::Esc);
    assert!(!a.filter.active());
    press(&mut a, KeyCode::Esc);
    assert!(!quit_queued(&a));
    press(&mut a, KeyCode::Char('q'));
    assert!(quit_queued(&a));
}

/// `Ctrl-C` quits while typing
#[test]
fn ctrl_c_quits_while_typing() {
    let mut a = app(140, 30);
    type_text(&mut a, "x");
    ctrl(&mut a, 'c');
    assert!(quit_queued(&a));
}

/// The `:` line runs `:q`, and `q` is a letter while typing
#[test]
fn command_line_quits() {
    let mut a = app(140, 30);
    type_text(&mut a, "q");
    assert!(!quit_queued(&a));
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    type_text(&mut a, ":q");
    press(&mut a, KeyCode::Enter);
    assert!(quit_queued(&a));
}

/// The selection stays on the same agent when a new snapshot arrives
#[test]
fn selection_survives_new_snapshot() {
    let mut a = app(140, 30);
    let i = a.rows.iter().position(|r| r.key == "a4444444444444444").unwrap();
    a.select(i);
    let mut next = a.sessions.clone();
    next[0].agents.reverse();
    next[0].title = "changed".into();
    a.set_sessions(next);
    assert_eq!(a.rows[a.sel.unwrap()].key, "a4444444444444444");
}

/// The menu copies the id and queues the editor for the transcript
#[test]
fn menu_acts_on_the_selected_agent() {
    let mut a = app(140, 40);
    let i = a.rows.iter().position(|r| r.key == "a4444444444444444").unwrap();
    a.select(i);
    ctrl(&mut a, 'o');
    assert!(screen(&a, 140, 40).contains("Copy agent id"));
    press(&mut a, KeyCode::Char('i'));
    assert_eq!(a.notice, Some(Notice::ok("copied to clipboard")));
    ctrl(&mut a, 'o');
    press(&mut a, KeyCode::Char('e'));
    assert!(a.cmds.iter().any(
        |c| matches!(c, Cmd::Run(j) if j.args.last().is_some_and(|p| p.ends_with("agent-a4444444444444444.jsonl")))
    ));
}

/// `r` asks to resume the parent session
#[test]
fn menu_resumes_parent_session() {
    let mut a = app(140, 40);
    let i = a.rows.iter().position(|r| r.key == "a4444444444444444").unwrap();
    a.select(i);
    let sid = a.sessions[a.rows[i].node.session()].id.clone();
    ctrl(&mut a, 'o');
    press(&mut a, KeyCode::Char('r'));
    assert_eq!(a.take_resume(), Some(sid));
    assert_eq!(a.take_resume(), None);
}

/// A missing program is an info notice, a failing one an error notice with the code
#[test]
fn run_job_notices() {
    let job = Job {
        program: "annals".to_string(),
        args: vec!["resume".to_string(), "claude:x".to_string()],
    };
    let mut calls = 0;
    let mut ok = |_: &Job| {
        calls += 1;
        Ok(0)
    };
    assert_eq!(run_job(&mut ok, &job), None);
    assert_eq!(calls, 1);
    let mut missing = |_: &Job| Err(io::Error::from(io::ErrorKind::NotFound));
    assert_eq!(
        run_job(&mut missing, &job),
        Some(Notice::info("annals not found on PATH"))
    );
    let mut failing = |_: &Job| Ok(3);
    assert_eq!(
        run_job(&mut failing, &job),
        Some(Notice::error("annals exited with code 3"))
    );
}

/// The wheel over the summary moves the item cursor and keeps the selection, over the list it moves the selection
#[test]
fn wheel_follows_the_pane() {
    let mut a = app(140, 30);
    with_replies(&mut a, "plain done", 40);
    let sel = a.sel;
    let wheel = |kind, column| MouseEvent {
        kind,
        column,
        row: 6,
        modifiers: KeyModifiers::NONE,
    };
    a.mouse(wheel(MouseEventKind::ScrollDown, 120));
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, WHEEL_STEP));
    assert_eq!(a.sel, sel);
    a.mouse(wheel(MouseEventKind::Down(MouseButton::Left), 120));
    assert_eq!(a.sel, sel);
    a.mouse(wheel(MouseEventKind::ScrollUp, 120));
    assert_eq!(a.cursor, 0);
    a.mouse(wheel(MouseEventKind::ScrollUp, 5));
    assert_ne!(a.sel, sel);
}

/// A click selects the row under it, from the visible rows
#[test]
fn click_selects_a_row() {
    let mut a = app(140, 30);
    a.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(a.sel, Some(2));
}

/// A click closes the filter popup, as in the other tools
#[test]
fn click_closes_the_popup() {
    let mut a = app(140, 30);
    type_text(&mut a, "phase:");
    assert!(a.filter.completion().is_some());
    a.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert!(a.filter.completion().is_none());
}

/// A workflow agent with no phase title shows a name
#[test]
fn empty_phase_has_a_name() {
    let mut a = app(140, 30);
    a.sessions[0].runs[0].phases[0].title.clear();
    a.rebuild();
    assert!(screen(&a, 140, 30).contains("(no phase)"));
}

/// Selects the agent with `id` and opens its detail screen
fn open_detail(a: &mut App, id: &str) {
    let i = a.rows.iter().position(|r| r.key == id).unwrap();
    a.select(i);
    press(a, KeyCode::Enter);
}

/// `Enter` on an agent opens the pager with every section and the result
#[test]
fn enter_opens_detail_with_sections() {
    let mut a = app(120, 50);
    open_detail(&mut a, "a3333333333333333");
    assert!(a.detail.is_some());
    let s = screen(&a, 120, 50);
    for want in [
        "agent",
        "a3333333333333333",
        "crate: first",
        "workflow-subagent",
        "claude-demo-1",
        "Crate",
        "UTC",
        "edited files (",
        "commands (",
        "tools",
        "tokens",
        "result",
        "\"files_changed\": [",
        "\"tasks_done\": 1",
    ] {
        assert!(s.contains(want), "{want} missing:\n{s}");
    }
    assert!(!s.contains("Summary"), "{s}");
}

/// `Enter` on a run or phase row shows a notice and stays on the list
#[test]
fn enter_on_a_tree_row_does_nothing() {
    let mut a = app(120, 30);
    let i = a
        .rows
        .iter()
        .position(|r| matches!(r.node, super::Node::Run(..)))
        .unwrap();
    a.select(i);
    press(&mut a, KeyCode::Enter);
    assert!(a.detail.is_none());
    assert_eq!(a.notice, Some(Notice::info("select an agent first")));
}

/// `Enter` opens the detail while the filter types
#[test]
fn enter_opens_detail_while_typing() {
    let mut a = app(120, 30);
    type_text(&mut a, "plain done");
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(a.detail.is_some());
}

/// `\` finds a term, jumps to it and counts the matches
#[test]
fn search_finds_a_term() {
    let mut a = app(120, 12);
    open_detail(&mut a, "a3333333333333333");
    assert_eq!(a.detail.as_ref().unwrap().scroll, 0);
    press(&mut a, KeyCode::Char('\\'));
    type_text(&mut a, "tasks_done");
    assert!(a.detail.as_ref().unwrap().search.typing());
    press(&mut a, KeyCode::Enter);
    let d = a.detail.as_ref().unwrap();
    assert!(!d.search.typing());
    assert_eq!(d.hits.len(), 1);
    assert!(d.scroll > 0);
    let s = screen(&a, 120, 12);
    assert!(s.contains("\\tasks_done") && s.contains("1/1"), "{s}");
    assert!(s.contains("\"tasks_done\": 1"), "{s}");
}

/// `n` and `N` move between matches with wrap-around
#[test]
fn search_next_and_previous() {
    let mut a = app(120, 50);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('\\'));
    type_text(&mut a, "e");
    press(&mut a, KeyCode::Enter);
    let n = a.detail.as_ref().unwrap().hits.len();
    assert!(n >= 2, "{n}");
    assert_eq!(a.detail.as_ref().unwrap().cur, Some(0));
    press(&mut a, KeyCode::Char('n'));
    assert_eq!(a.detail.as_ref().unwrap().cur, Some(1));
    press(&mut a, KeyCode::Char('N'));
    press(&mut a, KeyCode::Char('N'));
    assert_eq!(a.detail.as_ref().unwrap().cur, Some(n - 1));
}

/// `Esc` while typing the search stops typing only; then it clears; then it goes back; it never quits
#[test]
fn esc_steps_out_of_the_detail() {
    let mut a = app(120, 30);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('\\'));
    type_text(&mut a, "tools");
    press(&mut a, KeyCode::Esc);
    assert!(a.detail.is_some() && !a.detail.as_ref().unwrap().search.typing());
    assert!(!a.detail.as_ref().unwrap().search.text().is_empty());
    press(&mut a, KeyCode::Esc);
    assert!(a.detail.is_some() && a.detail.as_ref().unwrap().search.text().is_empty());
    press(&mut a, KeyCode::Esc);
    assert!(a.detail.is_none() && !quit_queued(&a));
    assert!(screen(&a, 120, 30).contains("Agents"));
}

/// `q` goes back to the list, and `q` is a letter while typing the search
#[test]
fn q_goes_back() {
    let mut a = app(120, 30);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('\\'));
    press(&mut a, KeyCode::Char('q'));
    assert!(a.detail.is_some());
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('q'));
    assert!(a.detail.is_none() && !quit_queued(&a));
}

/// `Ctrl-C` quits from the detail screen, also while typing the search
#[test]
fn ctrl_c_quits_from_the_detail() {
    let mut a = app(120, 30);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('\\'));
    ctrl(&mut a, 'c');
    assert!(quit_queued(&a));
}

/// The detail help lists the keys of the detail screen only
#[test]
fn detail_help_lists_its_keys() {
    let mut a = app(120, 40);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('?'));
    assert!(a.help.is_some());
    let s = screen(&a, 120, 40);
    for want in [
        "Detail",
        "search: highlight, next, previous",
        "back to the list",
        "Typing (search)",
        "Command line",
    ] {
        assert!(s.contains(want), "{want} missing:\n{s}");
    }
    assert!(!s.contains("agent menu"), "{s}");
    press(&mut a, KeyCode::Esc);
    assert!(a.help.is_none() && a.detail.is_some());
}

/// A new snapshot updates the text and keeps the scroll position
#[test]
fn snapshot_updates_detail_and_keeps_scroll() {
    let mut a = app(120, 12);
    open_detail(&mut a, "a3333333333333333");
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Char('j'));
    assert_eq!(a.detail.as_ref().unwrap().scroll, 2);
    let mut next = a.sessions.clone();
    for ag in next[0].runs[0].phases.iter_mut().flat_map(|p| p.agents.iter_mut()) {
        if ag.id == "a3333333333333333" {
            ag.tokens.input = 987_654;
            ag.result = "changed result".into();
        }
    }
    a.set_sessions(next);
    assert_eq!(a.detail.as_ref().unwrap().scroll, 2);
    press(&mut a, KeyCode::Char('G'));
    let s = screen(&a, 120, 12);
    assert!(s.contains("changed result"), "{s}");
    press(&mut a, KeyCode::Char('\\'));
    type_text(&mut a, "987.7k");
    assert_eq!(a.detail.as_ref().unwrap().hits.len(), 1);
}

/// Control characters in the text do not reach the screen
#[test]
fn detail_text_is_sanitized() {
    let mut a = app(120, 50);
    a.sessions[0].runs[0].phases[0].agents[0].result = "bad\x1b[2Jtext".into();
    open_detail(&mut a, "a3333333333333333");
    let s = screen(&a, 120, 50);
    assert!(s.contains("badtext"), "{s}");
    assert!(!s.contains('\x1b'));
}

/// The short model name maps a family, cuts an unknown id and is empty with no model
#[test]
fn short_model_names() {
    use super::draw::short_model;
    assert_eq!(short_model("claude-opus-5-5"), "opus");
    assert_eq!(short_model("claude-sonnet-5-5"), "sonnet");
    assert_eq!(short_model("claude-haiku-4-5"), "haiku");
    assert_eq!(short_model("claude-fable-5-1"), "fable");
    assert_eq!(short_model("some-unknown-model-id"), "some-unknown");
    assert_eq!(short_model(""), "");
}

/// A row shows the short model, the summary shows the token split and `model:` filters
#[test]
fn model_on_rows_and_token_split() {
    let mut a = app(200, 30);
    for ag in a.sessions[0].agents.iter_mut() {
        if ag.label == "plain done" {
            ag.model = "claude-sonnet-5-5".into();
            ag.tokens = crate::live::model::Tokens {
                input: 12_300,
                output: 4_100,
                cache_read: 1_200_000,
                cache_write: 80_000,
            };
        }
    }
    a.set_sessions(a.sessions.clone());
    let row = render(&a, 200, 30)
        .into_iter()
        .find(|l| l.contains("plain done"))
        .unwrap();
    assert!(row.contains("sonnet"), "{row}");
    type_text(&mut a, "model:sonnet");
    assert_eq!(a.rows.len(), 2);
    assert!(matches!(a.rows[1].node, super::Node::Plain(..)));
    a.select(1);
    let s = screen(&a, 200, 30);
    assert!(s.contains("1.3M"), "{s}");
}

/// A row shows the short effort after the model, the summary the full word, and `effort:` filters known values only
#[test]
fn effort_on_rows_summary_and_filter() {
    let mut a = app(200, 30);
    edit_agent(&mut a, "plain done", |x| {
        x.model = "claude-opus-5-5".into();
        x.effort = "medium".into();
    });
    edit_agent(&mut a, "crate: first", |x| {
        x.model = "claude-sonnet-5-5".into();
        x.effort = "xhigh".into();
    });
    let rows = render(&a, 200, 30);
    let row = |l: &str| rows.iter().find(|r| r.contains(l) && r.contains("f ")).unwrap().clone();
    assert!(row("plain done").contains("opus/med"), "{}", row("plain done"));
    assert!(row("crate: first").contains("sonnet/xhigh"), "{}", row("crate: first"));
    assert!(!row("tools: second").contains("med"), "{}", row("tools: second"));
    edit_agent(&mut a, "plain done", |_| {});
    assert!(screen(&a, 200, 30).contains("claude-opus-5-5/medium"));
    edit_agent(&mut a, "tools: second", |x| x.model = "claude-haiku-4-5".into());
    let s = screen(&a, 200, 30);
    assert!(!s.contains("claude-haiku-4-5/"), "{s}");
    type_text(&mut a, "effort:xhigh");
    let agents: Vec<_> = a.rows.iter().filter_map(|r| a.agent_at(r.node)).collect();
    assert!(agents.iter().any(|x| x.label == "crate: first"));
    assert!(agents.iter().all(|x| x.effort == "xhigh" || x.kind == "main"));
}

/// Color codes from tool output are removed, other control characters become spaces
#[test]
fn clean_strips_ansi_codes() {
    assert_eq!(
        super::draw::clean("\u{1b}[0;38;2;99;109;166mok\u{1b}[m done\tx"),
        "ok done x"
    );
}

/// The transcript rows of the item pane tests, oldest first, with the ids that the tests look up
fn item_rows() -> Vec<String> {
    use serde_json::json;
    let prompt =
        "# Title\n\n- one\n- two\n\n`code` and **bold**\n\n```\nlet x = 1;\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |";
    let call = |ts: &str, uuid: &str, id: &str, name: &str, input: serde_json::Value| json!({"type":"assistant","timestamp":ts,"uuid":uuid,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}});
    let result = |ts: &str, uuid: &str, id: &str, error: bool, content: &str| json!({"type":"user","timestamp":ts,"uuid":uuid,"message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":error,"content":content}]}});
    let chain = "cd /tmp/demo && cargo build --release && cargo test --all -- --nocapture | tail -n 20 ; echo done";
    [
        json!({"type":"user","timestamp":"2026-11-19T10:00:00Z","uuid":"u-prompt","message":{"content":prompt}}),
        call("2026-11-19T10:00:01Z", "u-c1", "t1", "Bash", json!({"command": chain, "description": "build it"})),
        result("2026-11-19T10:00:03Z", "u-r1", "t1", true, "Exit code 1\nfailed"),
        call("2026-11-19T10:00:04Z", "u-c2", "t2", "Bash", json!({"command": "curl x"})),
        result("2026-11-19T10:00:05Z", "u-r2", "t2", false, "{\"a\":1,\"b\":[true,null,\"s\"]}"),
        call("2026-11-19T10:00:06Z", "u-c3", "t3", "Edit", json!({"file_path":"/tmp/demo/a.rs","old_string":"a\nb","new_string":"c","replace_all":true})),
        result("2026-11-19T10:00:07Z", "u-r3", "t3", false, "updated"),
        call("2026-11-19T10:00:08Z", "u-c4", "t4", "Read", json!({"file_path":"/tmp/demo/a.rs","offset":5})),
        result("2026-11-19T10:00:09Z", "u-r4", "t4", false, "     1→fn main() {\n     2→}"),
        json!({"type":"assistant","timestamp":"2026-11-19T10:00:10Z","uuid":"u-reply","message":{"content":[{"type":"text","text":"\u{1b}[31mred\u{1b}[0m ✨ done"}]}}),
    ]
    .iter()
    .map(|r| r.to_string())
    .collect()
}

/// Writes `rows` as a transcript, gives the plain agent `label` its path and conversation and selects it
fn with_transcript(a: &mut App, label: &str, dir: &Path, rows: &[String]) {
    let path = dir.join("t.jsonl");
    std::fs::write(&path, rows.join("\n") + "\n").unwrap();
    let mut t = crate::live::parse::Transcript::default();
    t.update(&path).unwrap();
    let mut next = a.sessions.clone();
    let agent = next[0].agents.iter_mut().find(|x| x.label == label).unwrap();
    agent.recent = t.recent.iter().cloned().collect();
    agent.path = path;
    a.set_sessions(next);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == label))
        .unwrap();
    a.select(i);
}

/// An app with the item pane transcript on `plain done`
fn item_app(dir: &Path) -> App {
    let mut a = app(140, 40);
    with_transcript(&mut a, "plain done", dir, &item_rows());
    a
}

/// A press of Shift with a key
fn shift(a: &mut App, code: KeyCode) {
    a.key(KeyEvent::new(code, KeyModifiers::SHIFT));
}

/// A left click at a cell
fn click(a: &mut App, column: u16, row: u16) {
    a.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

/// The text of formatted lines
fn flat(lines: &[ratatui::text::Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
}

/// The style of the first span of a line that holds `text`
fn style_of(lines: &[ratatui::text::Line<'static>], text: &str) -> ratatui::style::Style {
    lines
        .iter()
        .flat_map(|l| &l.spans)
        .find(|s| s.content.contains(text))
        .unwrap_or_else(|| panic!("{text} missing in {:?}", flat(lines)))
        .style
}

/// Formats a tool call of `name` as a test would see it, 40 columns wide
fn tool_lines(
    name: &str,
    input: serde_json::Value,
    out: Option<(&str, bool)>,
    width: usize,
) -> Vec<ratatui::text::Line<'static>> {
    use super::format::{Ctx, format};
    use super::item::{Output, Source};
    let src = Source::Tool {
        name: name.to_string(),
        input,
        output: out.map(|(t, e)| Output {
            text: t.to_string(),
            error: e,
            at: None,
        }),
        at: None,
    };
    format(
        &src,
        &Ctx {
            width,
            cwd: "/tmp/demo",
            home: None,
        },
    )
}

/// Formats a text item at `width` columns
fn text_lines(text: &str, width: usize) -> Vec<ratatui::text::Line<'static>> {
    use super::format::{Ctx, format};
    use super::item::Source;
    let src = Source::Text {
        name: "reply",
        text: text.to_string(),
        at: None,
    };
    format(
        &src,
        &Ctx {
            width,
            cwd: "",
            home: None,
        },
    )
}

/// An app with the item pane transcript, typing off, and the conversation focused
fn focused_app(dir: &Path) -> App {
    let mut a = item_app(dir);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    a
}

/// `l` and `→` focus the conversation, put the cursor on the newest item and open the pane
#[test]
fn l_focuses_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.focus, Focus::List);
    assert!(a.item.is_none());
    press(&mut a, KeyCode::Char('l'));
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 0));
    let s = screen(&a, 140, 40);
    assert!(s.contains(" reply · "), "{s}");
    assert!(s.contains("red") && s.contains("done"), "{s}");
    assert!(!s.contains('\u{1b}'));
    assert!(s.contains('▌'));
    press(&mut a, KeyCode::Char('h'));
    press(&mut a, KeyCode::Right);
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 0));
}

/// `Tab` focuses the conversation and back; `Ctrl-J` moves the selection in the list and the cursor in the conversation
#[test]
fn tab_moves_focus_between_the_panes() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Tab);
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 0));
    let sel = a.sel;
    ctrl(&mut a, 'j');
    assert_eq!((a.sel, a.cursor, a.focus), (sel, 1, Focus::Conversation));
    ctrl(&mut a, 'k');
    assert_eq!(a.cursor, 0);
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.focus, Focus::List);
    ctrl(&mut a, 'k');
    assert_ne!(a.sel, sel);
    press(&mut a, KeyCode::Tab);
    shift(&mut a, KeyCode::BackTab);
    assert_eq!(a.focus, Focus::List);
}

/// While the filter types, `Tab` focuses the conversation, `Ctrl-J` moves its cursor and letters still edit the filter
#[test]
fn tab_works_while_the_filter_types() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    assert!(a.filter.typing());
    type_text(&mut a, "plain");
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == "plain done"))
        .unwrap();
    a.select(i);
    let sel = a.sel;
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.focus, Focus::Conversation);
    assert!(a.filter.typing());
    ctrl(&mut a, 'j');
    assert_eq!((a.sel, a.cursor, a.filter.text().as_str()), (sel, 1, "plain"));
    assert!(a.filter.typing());
    press(&mut a, KeyCode::Char('x'));
    assert_eq!(a.filter.text(), "plainx");
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.focus, Focus::List);
    assert!(a.filter.typing());
    assert_eq!(a.filter.text(), "plainx");
}

/// A menu or the `:` line takes `Tab` first
#[test]
fn tab_does_not_move_focus_under_a_popup() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    press(&mut a, KeyCode::Esc);
    ctrl(&mut a, 'o');
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.focus, Focus::List);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char(':'));
    press(&mut a, KeyCode::Tab);
    assert_eq!(a.focus, Focus::List);
}

/// The list keys move the item cursor with the results of the shared helper, and the pane follows
#[test]
fn movement_keys_move_the_item_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    let count = super::draw::shown(a.selected_agent().unwrap()).count();
    let room = super::draw::conversation_room(&a);
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Down);
    assert_eq!(a.cursor, 2);
    assert!(screen(&a, 140, 40).contains(" Edit · "));
    press(&mut a, KeyCode::Char('k'));
    press(&mut a, KeyCode::Up);
    assert_eq!(a.cursor, 0);
    press(&mut a, KeyCode::Char('G'));
    assert_eq!(a.cursor, count - 1);
    press(&mut a, KeyCode::Char('g'));
    assert_eq!(a.cursor, 0);
    ctrl(&mut a, 'd');
    assert_eq!(a.cursor, Nav::HalfDown.apply(0, count, room));
    ctrl(&mut a, 'u');
    assert_eq!(a.cursor, 0);
    ctrl(&mut a, 'f');
    assert_eq!(a.cursor, Nav::PageDown.apply(0, count, room));
    press(&mut a, KeyCode::Home);
    press(&mut a, KeyCode::End);
    assert_eq!(a.cursor, count - 1);
    assert_eq!(
        a.item.as_ref().unwrap().turn(),
        &super::draw::shown(a.selected_agent().unwrap())
            .nth(count - 1)
            .cloned()
            .unwrap()
    );
}

/// `Enter` hides and shows the item pane and keeps the focus
#[test]
fn enter_toggles_the_item_pane() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Enter);
    assert!(a.item.is_none());
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 1));
    assert!(screen(&a, 140, 40).contains('▌'));
    press(&mut a, KeyCode::Enter);
    assert!(a.item.is_some());
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 1));
}

/// `h`, `←`, `Esc` and `q` give the focus back to the list and close the pane, and never quit
#[test]
fn back_keys_return_to_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    for code in [KeyCode::Char('h'), KeyCode::Left, KeyCode::Esc, KeyCode::Char('q')] {
        press(&mut a, KeyCode::Char('l'));
        assert_eq!(a.focus, Focus::Conversation);
        press(&mut a, code);
        assert_eq!(a.focus, Focus::List);
        assert!(a.item.is_none());
        assert!(!quit_queued(&a));
    }
    assert!(a.sel.is_some());
}

/// `Esc` on the list still clears the selection, and `l` types a letter while typing
#[test]
fn list_esc_and_typing_are_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    press(&mut a, KeyCode::Char('l'));
    press(&mut a, KeyCode::Right);
    assert_eq!(a.focus, Focus::List);
    assert_eq!(a.filter.text(), "l");
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    assert!(a.sel.is_none());
    assert_eq!(a.focus, Focus::List);
}

/// `Esc` leaves the conversation first, then goes on with the old steps
#[test]
fn esc_returns_to_the_list_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    a.start_filter("plain");
    assert!(a.filter.active());
    press(&mut a, KeyCode::Char('l'));
    assert_eq!(a.focus, Focus::Conversation);
    press(&mut a, KeyCode::Esc);
    assert!(a.item.is_none());
    assert!(a.filter.active());
    assert!(!quit_queued(&a));
    press(&mut a, KeyCode::Esc);
    assert!(!a.filter.active());
}

/// `Shift-↓` `Shift-↑` and `Ctrl-E` `Ctrl-Y` scroll the item pane while it is open, else the conversation
#[test]
fn shift_arrows_scroll_the_open_pane_or_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    // More conversation lines than the pane holds, so the conversation can scroll
    let mut rows = item_rows();
    let filler = (0..20).map(|i| {
        serde_json::json!({"type":"assistant","timestamp":"2026-11-19T10:00:00Z","uuid":format!("u-fill{i}"),"message":{"content":[{"type":"text","text":format!("step {i}")}]}}).to_string()
    });
    rows.splice(1..1, filler);
    let mut a = app(140, 40);
    with_transcript(&mut a, "plain done", dir.path(), &rows);
    a.resize(140, 24);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    press(&mut a, KeyCode::Char('G'));
    assert_eq!(a.item.as_ref().unwrap().scroll, 0);
    let cursor = a.cursor;
    shift(&mut a, KeyCode::Down);
    assert_eq!(a.item.as_ref().unwrap().scroll, 1);
    ctrl(&mut a, 'e');
    assert_eq!(a.item.as_ref().unwrap().scroll, 2);
    ctrl(&mut a, 'y');
    shift(&mut a, KeyCode::Up);
    assert_eq!(a.item.as_ref().unwrap().scroll, 0);
    assert_eq!(a.cursor, cursor);
    press(&mut a, KeyCode::Enter);
    a.scroll = 0;
    shift(&mut a, KeyCode::Down);
    assert_eq!((a.scroll, a.cursor), (1, cursor));
}

/// A click on a conversation line focuses the conversation and opens that item; a click on the list focuses the list
#[test]
fn click_focuses_the_pane_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    let rows = render(&a, 140, 40);
    let y = rows.iter().rposition(|l| l.contains("Edit")).unwrap() as u16;
    click(&mut a, 100, y);
    assert_eq!((a.focus, a.cursor), (Focus::Conversation, 2));
    let s = screen(&a, 140, 40);
    assert!(s.contains(" Edit · "), "{s}");
    assert!(s.contains("── file ──"), "{s}");
    let inner = super::draw::list_inner(a.size);
    let row = a.sel.unwrap().saturating_sub(a.offset) as u16;
    click(&mut a, inner.x + 2, inner.y + row);
    assert_eq!(a.focus, Focus::List);
    assert!(a.item.is_none());
}

/// A click on another list row closes the pane
#[test]
fn selection_change_closes_the_item_pane() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    let inner = super::draw::list_inner(a.size);
    click(&mut a, inner.x + 2, inner.y);
    assert_eq!(a.focus, Focus::List);
    assert!(a.item.is_none());
}

/// A wheel event at a cell
fn wheel(a: &mut App, kind: MouseEventKind, column: u16, row: u16) {
    a.mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

/// The wheel moves the item cursor over the conversation, scrolls the pane over the item pane, and moves the selection
/// over the list
#[test]
fn wheel_acts_on_the_pane_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    a.resize(140, 16);
    press(&mut a, KeyCode::Esc);
    let summary = super::draw::summary_area(a.size, false);
    wheel(&mut a, MouseEventKind::ScrollDown, summary.x + 5, summary.y + 2);
    assert_eq!(a.focus, Focus::Conversation);
    assert_eq!(a.cursor, WHEEL_STEP);
    wheel(&mut a, MouseEventKind::ScrollDown, summary.x + 5, summary.y + 2);
    assert_eq!(a.cursor, 5);
    wheel(&mut a, MouseEventKind::ScrollUp, summary.x + 5, summary.y + 2);
    assert_eq!(a.cursor, 2);
    press(&mut a, KeyCode::Char('G'));
    assert_eq!(a.cursor, 5);
    let bottom = draw_item_row(&a);
    wheel(&mut a, MouseEventKind::ScrollDown, 100, bottom);
    assert!(a.item.as_ref().unwrap().scroll > 0);
    wheel(&mut a, MouseEventKind::ScrollUp, 100, bottom);
    assert_eq!(a.item.as_ref().unwrap().scroll, 0);
    assert_eq!(a.cursor, 5);
    let before = a.sel;
    let inner = super::draw::list_inner(a.size);
    wheel(&mut a, MouseEventKind::ScrollUp, inner.x + 2, inner.y + 1);
    assert_ne!(a.sel, before);
    assert_eq!(a.focus, Focus::List);
}

/// A row inside the item pane
fn draw_item_row(a: &App) -> u16 {
    super::draw::item_inner(a.size).y + 1
}

/// The focused pane has its border in `accent`, the other panes in `border`
#[test]
fn focused_pane_border_is_accent() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    press(&mut a, KeyCode::Esc);
    let pal = bs_tui_common::theme::palette();
    let border = |a: &App| {
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| super::draw::draw(a, f)).unwrap();
        let list = super::draw::list_inner(a.size);
        let summary = super::draw::summary_area(a.size, a.item.is_some());
        let buf = t.backend().buffer();
        let conv = (summary.y + 1..summary.bottom())
            .find(|y| buf[(summary.x, *y)].symbol() == "┌")
            .expect("conversation pane corner");
        (buf[(list.x - 1, list.y - 1)].fg, buf[(summary.x, conv)].fg)
    };
    assert_eq!(border(&a), (pal.accent.fg.unwrap(), pal.border.fg.unwrap()));
    press(&mut a, KeyCode::Char('l'));
    assert_eq!(border(&a), (pal.border.fg.unwrap(), pal.accent.fg.unwrap()));
    press(&mut a, KeyCode::Char('h'));
    assert_eq!(border(&a), (pal.accent.fg.unwrap(), pal.border.fg.unwrap()));
}

/// A new snapshot keeps the pane on its item and fills in the result of a running tool
#[test]
fn snapshot_keeps_the_item_and_fills_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = app(140, 40);
    let mut rows = item_rows();
    rows.push(
        serde_json::json!({"type":"assistant","timestamp":"2026-11-19T10:00:11Z","uuid":"u-c5","message":{"content":[{"type":"tool_use","id":"t5","name":"Bash","input":{"command":"sleep 1"}}]}})
            .to_string(),
    );
    with_transcript(&mut a, "plain done", dir.path(), &rows);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    let s = screen(&a, 140, 40);
    assert!(s.contains(" Bash · ") && s.contains("running"), "{s}");
    assert!(s.contains("(no result yet)"), "{s}");
    rows.push(
        serde_json::json!({"type":"user","timestamp":"2026-11-19T10:00:13Z","uuid":"u-r5","message":{"content":[{"type":"tool_result","tool_use_id":"t5","content":"slept"}]}})
            .to_string(),
    );
    with_transcript(&mut a, "plain done", dir.path(), &rows);
    let s = screen(&a, 140, 40);
    assert!(s.contains("ok · "), "{s}");
    assert!(s.contains("2.0s"), "{s}");
    assert!(s.contains("slept"), "{s}");
    assert_eq!(a.cursor, 0);
}

/// A new item keeps the cursor on its item while the pane is hidden, and a dropped item clamps the cursor
#[test]
fn snapshot_keeps_the_cursor_item_with_the_pane_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Enter);
    assert!(a.item.is_none());
    let turn = super::draw::shown(a.selected_agent().unwrap()).nth(2).cloned().unwrap();
    let mut rows = item_rows();
    rows.push(
        serde_json::json!({"type":"assistant","timestamp":"2026-11-19T10:00:11Z","uuid":"u-new","message":{"content":[{"type":"text","text":"later"}]}})
            .to_string(),
    );
    with_transcript(&mut a, "plain done", dir.path(), &rows);
    assert_eq!(a.cursor, 3);
    assert!(
        super::draw::shown(a.selected_agent().unwrap())
            .nth(3)
            .unwrap()
            .same(&turn)
    );
    let mut next = a.sessions.clone();
    next[0]
        .agents
        .iter_mut()
        .find(|x| x.label == "plain done")
        .unwrap()
        .recent
        .truncate(2);
    a.set_sessions(next);
    assert_eq!(a.cursor, 1);
}

/// A snapshot that drops the item from the conversation closes the pane and returns the focus to the list
#[test]
fn snapshot_without_the_item_closes_the_pane() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = focused_app(dir.path());
    let mut next = a.sessions.clone();
    next[0]
        .agents
        .iter_mut()
        .find(|x| x.label == "plain done")
        .unwrap()
        .recent
        .clear();
    a.set_sessions(next);
    assert!(a.item.is_none());
    assert_eq!(a.focus, Focus::List);
}

/// A long Bash chain splits at `&&`, `|` and `;`, with the program names in `accent`
#[test]
fn bash_chain_splits_and_json_output_is_pretty() {
    let pal = bs_tui_common::theme::palette();
    let chain = "cd /tmp/demo && cargo build --release && cargo test --all | tail -n 20 ; echo done";
    let lines = tool_lines(
        "Bash",
        serde_json::json!({"command": chain, "description": "build it"}),
        Some(("{\"a\":1,\"b\":[true,null,\"s\"]}", false)),
        40,
    );
    let text = flat(&lines);
    assert_eq!(text[0], "build it");
    assert_eq!(text[1], "");
    assert_eq!(text[2], "── command ──");
    assert_eq!(text[3], "$ cd /tmp/demo");
    assert_eq!(text[4], "  && cargo build --release");
    assert!(text.contains(&"  | tail -n 20 ;".to_string()), "{text:?}");
    assert!(text.contains(&"  echo done".to_string()), "{text:?}");
    assert_eq!(style_of(&lines, "cargo"), pal.accent);
    assert!(text.contains(&"── output ──".to_string()));
    assert!(text.contains(&"{".to_string()));
    assert!(text.contains(&"  \"a\": 1,".to_string()), "{text:?}");
    assert!(text.contains(&"    true,".to_string()));
    assert_eq!(style_of(&lines, "\"a\""), pal.accent);
    assert_eq!(style_of(&lines, "1"), pal.info);
    assert!(text.iter().all(|l| l.chars().count() <= 40));
}

/// A short chain stays on one line; an error output is in `error`; grep lines have a dim `path:line:`
#[test]
fn bash_short_chain_error_and_grep_output() {
    let pal = bs_tui_common::theme::palette();
    let lines = tool_lines(
        "Bash",
        serde_json::json!({"command": "ls | wc"}),
        Some(("src/a.rs:12: hit", false)),
        60,
    );
    assert_eq!(flat(&lines)[0], "── command ──");
    assert_eq!(flat(&lines)[1], "$ ls | wc");
    assert_eq!(flat(&lines)[2], "");
    assert_eq!(flat(&lines)[3], "── output ──");
    assert_eq!(style_of(&lines, "src/a.rs:12:"), pal.dim);
    let lines = tool_lines(
        "Bash",
        serde_json::json!({"command": "false"}),
        Some(("Exit code 1\nboom", true)),
        60,
    );
    assert_eq!(style_of(&lines, "boom"), pal.error);
}

/// Edit shows removed lines in `error` and added lines in `ok`
#[test]
fn edit_diff_roles() {
    let pal = bs_tui_common::theme::palette();
    let input =
        serde_json::json!({"file_path":"/tmp/demo/a.rs","old_string":"x\ny","new_string":"z","replace_all":true});
    let lines = tool_lines("Edit", input, Some(("updated", false)), 40);
    let text = flat(&lines);
    assert_eq!(
        text,
        ["── file ──", "a.rs", "", "- x", "- y", "+ z", "replace all occurrences"]
    );
    assert_eq!(style_of(&lines, "- "), pal.error);
    assert_eq!(style_of(&lines, "+ "), pal.ok);
    assert_eq!(lines.last().unwrap().style, pal.dim);
}

/// Read shows the number column dim and the text default, with the offset in the header
#[test]
fn read_number_column() {
    let pal = bs_tui_common::theme::palette();
    let lines = tool_lines(
        "Read",
        serde_json::json!({"file_path":"/tmp/demo/a.rs","offset":5}),
        Some(("     9→fn main() {\n    10\t}", false)),
        40,
    );
    let text = flat(&lines);
    assert_eq!(text[1], "a.rs  offset 5");
    assert_eq!(text[2], "");
    assert_eq!(text[3], "── output ──");
    assert_eq!(text[4], " 9  fn main() {");
    assert_eq!(text[5], "10  }");
    assert_eq!(style_of(&lines[4..], " 9  "), pal.dim);
}

/// Other tools show a key and value table with the long values wrapped
#[test]
fn generic_tool_table_wraps() {
    let lines = tool_lines(
        "Agent",
        serde_json::json!({"description":"d","prompt":"one two three four five six"}),
        None,
        26,
    );
    let text = flat(&lines);
    assert_eq!(text[0], "── input ──");
    assert_eq!(text[1], "description  d");
    assert_eq!(text[2], "prompt       one two three");
    assert_eq!(text[3], "             four five six");
    assert!(text.contains(&"(no result yet)".to_string()));
}

/// Markdown: headings, lists, code, quotes, links and tables
#[test]
fn markdown_blocks() {
    let pal = bs_tui_common::theme::palette();
    let md = "# Head\n\n- one\n- two **b**\n\n1. first\n\nuse `x` [t](http://u)\n\n```\nlet a = 1;\n```\n\n> quoted\n\n| k | long |\n|---|---|\n| 1 | 2 |\n\n---";
    let lines = text_lines(md, 30);
    let text = flat(&lines);
    assert_eq!(text[0], "Head");
    assert_eq!(style_of(&lines, "Head"), pal.accent.bold());
    assert!(text.contains(&"• one".to_string()), "{text:?}");
    assert!(text.contains(&"• two b".to_string()));
    assert!(text.contains(&"1. first".to_string()));
    assert!(text.contains(&"use x t (http://u)".to_string()), "{text:?}");
    assert_eq!(style_of(&lines, "x"), pal.info);
    assert!(text.contains(&"│ let a = 1;".to_string()));
    assert_eq!(style_of(&lines, "let a"), ratatui::style::Style::new());
    assert!(text.contains(&"│ quoted".to_string()));
    assert_eq!(style_of(&lines, "quoted"), pal.dim);
    assert!(text.contains(&"k  long".to_string()), "{text:?}");
    assert!(text.contains(&"─  ────".to_string()));
    assert!(text.contains(&"1  2".to_string()));
    assert!(text.last().unwrap().starts_with("───"));
}

/// A list item wraps with a hanging indent
#[test]
fn markdown_list_hanging_indent() {
    let text = flat(&text_lines("- aaa bbb ccc ddd", 10));
    assert_eq!(text, ["• aaa bbb", "  ccc ddd"]);
}

/// Control characters and ANSI codes never reach the lines
#[test]
fn formatted_text_has_no_control_characters() {
    let text = flat(&text_lines("\u{1b}[31mred\u{1b}[0m\tx\u{7}", 40));
    assert_eq!(text, ["red    x "]);
}

/// Wide characters count two columns: lines and cuts never pass the width
#[test]
fn wide_characters_fit() {
    use unicode_width::UnicodeWidthStr;
    assert_eq!(super::draw::fit("✨✨✨", 4), "✨…");
    assert_eq!(super::draw::pad("✨", 4), "✨  ");
    for l in flat(&text_lines(&"✨ ab ".repeat(20), 15)) {
        assert!(l.width() <= 15, "{l}");
    }
    for l in flat(&text_lines(&"✨".repeat(40), 15)) {
        assert!(l.width() <= 15, "{l}");
    }
    let mut a = app(60, 20);
    with_turns(
        &mut a,
        "plain done",
        (0..3)
            .map(|i| reply(&format!("✨✨✨ reply {i} ✨✨✨ ✨✨✨ ✨✨✨ ✨✨✨ ✨✨✨")))
            .collect(),
    );
    let rows = render(&a, 60, 20);
    let shown: Vec<&String> = rows.iter().filter(|l| l.contains("reply")).collect();
    assert_eq!(shown.len(), 3, "{rows:#?}");
    assert!(shown.iter().all(|l| l.ends_with('│') && l.contains('…')), "{shown:#?}");
}

/// Every section rule but the first line of an item has one blank line before it
#[test]
fn sections_are_separated_by_a_blank_line() {
    let cases = [
        tool_lines(
            "Bash",
            serde_json::json!({"command": "ls", "description": "d"}),
            Some(("ok", false)),
            40,
        ),
        tool_lines(
            "Edit",
            serde_json::json!({"file_path":"/tmp/demo/a.rs","old_string":"x","new_string":"y"}),
            Some(("bad", true)),
            40,
        ),
        tool_lines(
            "Write",
            serde_json::json!({"file_path":"/tmp/demo/a.rs","content":"x"}),
            None,
            40,
        ),
        tool_lines(
            "Read",
            serde_json::json!({"file_path":"/tmp/demo/a.rs"}),
            Some(("1→x", false)),
            40,
        ),
        tool_lines("Agent", serde_json::json!({"prompt":"p"}), Some(("done", false)), 40),
    ];
    for lines in cases {
        let text = flat(&lines);
        let rules: Vec<usize> = (0..text.len()).filter(|&i| text[i].starts_with("── ")).collect();
        assert!(rules.len() >= 2, "{text:?}");
        for i in rules {
            assert!(
                i == 0 || (i > 1 && text[i - 1].is_empty() && !text[i - 2].is_empty()),
                "{text:?}"
            );
        }
    }
}

/// The distinct foreground colors of the line with `text`
fn fg_colors(lines: &[ratatui::text::Line<'static>], text: &str) -> Vec<ratatui::style::Color> {
    let line = lines
        .iter()
        .find(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .contains(text)
        })
        .unwrap();
    let mut colors: Vec<_> = line.spans.iter().filter_map(|s| s.style.fg).collect();
    colors.dedup();
    colors
}

/// A Read of a `.rs` file colors the code with several colors and keeps the number column dim
#[test]
fn read_colors_code() {
    let pal = bs_tui_common::theme::palette();
    let out = "     1→fn demo(a: u32) -> &str {\n     2→    \"text\"\n     3→}";
    let lines = tool_lines(
        "Read",
        serde_json::json!({"file_path":"/tmp/demo/a.rs"}),
        Some((out, false)),
        60,
    );
    assert!(fg_colors(&lines, "fn demo").len() > 2);
    assert_eq!(style_of(&lines, "1  "), pal.dim);
    let plain = tool_lines(
        "Read",
        serde_json::json!({"file_path":"/tmp/demo/a.zzz"}),
        Some((out, false)),
        60,
    );
    assert!(fg_colors(&plain, "fn demo").len() == 1);
}

/// Write colors the content by the file name
#[test]
fn write_colors_code() {
    let lines = tool_lines(
        "Write",
        serde_json::json!({"file_path":"/tmp/demo/a.rs","content":"fn demo() {}\n"}),
        None,
        60,
    );
    assert!(fg_colors(&lines, "fn demo").len() > 2);
}

/// Edit colors the code of both sides and keeps the markers in `error` and `ok`
#[test]
fn edit_colors_code() {
    let pal = bs_tui_common::theme::palette();
    let input = serde_json::json!({"file_path":"/tmp/demo/a.rs","old_string":"let a = 1;","new_string":"let a = 2;"});
    let lines = tool_lines("Edit", input, None, 40);
    assert_eq!(style_of(&lines, "- "), pal.error);
    assert_eq!(style_of(&lines, "+ "), pal.ok);
    assert!(fg_colors(&lines, "- let").len() > 2);
    assert!(fg_colors(&lines, "+ let").len() > 2);
}

/// A fenced block with a language tag is colored, an untagged one is not
#[test]
fn fenced_code_colors() {
    let lines = text_lines("```rust\nfn demo() {}\n```\n\n```\nfn demo() {}\n```", 40);
    let tagged = fg_colors(&lines[..1], "fn demo");
    assert!(tagged.len() > 2);
    assert_eq!(fg_colors(&lines[1..], "fn demo").len(), 1);
}

/// No color, an unknown tag and an unknown file type give unstyled spans
#[test]
fn syntax_off_gives_plain_spans() {
    use super::syntax::{highlight, highlight_token};
    assert!(
        highlight("/tmp/a.zzz", &["fn a() {}"])[0]
            .iter()
            .all(|s| s.style.fg.is_none())
    );
    assert!(
        highlight_token("nonesuch", &["fn a() {}"])[0]
            .iter()
            .all(|s| s.style.fg.is_none())
    );
}

/// A wrapped colored line keeps its colors on every row and the hanging indent
#[test]
fn wrapped_code_keeps_colors() {
    let code = "fn demo() { let value = compute(first, second, third); }";
    let lines = text_lines(&format!("```rust\n{code}\n```"), 20);
    assert!(lines.len() > 2);
    for l in &lines {
        assert!(
            l.spans.iter().any(|s| s.style.fg.is_some() && s.content != "│ "),
            "{l:?}"
        );
    }
    assert!(flat(&lines).iter().all(|l| l.starts_with("│ ")));
}

/// Sets the last call `age` seconds before `now` and the TTL of the agent with `label`
fn set_cache(a: &mut App, label: &str, age: u64, ttl: Option<u64>) {
    let now = a.now;
    let ag = a
        .sessions
        .iter_mut()
        .flat_map(|s| {
            let runs = s
                .runs
                .iter_mut()
                .flat_map(|r| r.phases.iter_mut().flat_map(|p| p.agents.iter_mut()));
            s.main.iter_mut().chain(runs).chain(s.agents.iter_mut())
        })
        .find(|x| x.label == label)
        .unwrap();
    ag.last_call = Some(now - Duration::from_secs(age));
    ag.cache_ttl = ttl.map(Duration::from_secs);
}

/// The cache is warm, expiring in the last fifth of the TTL (at least 60 s) and cold after, for both TTLs and an unknown one
#[test]
fn cache_states_at_fixed_now() {
    let mut a = app(200, 30);
    let at = |a: &mut App, age, ttl| {
        set_cache(a, "plain running", age, ttl);
        let ag = &a.sessions[0].agents[0];
        ag.cache(a.now).map(|(c, _)| c)
    };
    assert_eq!(at(&mut a, 100, Some(300)), Some(Cache::Warm));
    assert_eq!(at(&mut a, 239, Some(300)), Some(Cache::Warm));
    assert_eq!(at(&mut a, 240, Some(300)), Some(Cache::Expiring));
    assert_eq!(at(&mut a, 300, Some(300)), Some(Cache::Cold));
    assert_eq!(at(&mut a, 3600 - 13 * 60, Some(3600)), Some(Cache::Warm));
    assert_eq!(at(&mut a, 3600 - 11 * 60, Some(3600)), Some(Cache::Expiring));
    assert_eq!(at(&mut a, 3601, Some(3600)), Some(Cache::Cold));
    assert_eq!(at(&mut a, 250, None), Some(Cache::Expiring));
}

/// The cache column is the time left, right-aligned in 5 characters, or an unpadded `⏲` once cold, before the label; no column without a tag
#[test]
fn cache_tag_on_rows() {
    let mut a = app(200, 30);
    set_cache(&mut a, "plain running", 192, Some(3600));
    set_cache(&mut a, "plain done", 10, Some(300));
    a.sessions[0].agents[1].state = State::Done;
    let row = |a: &App, label: &str| render(a, 200, 30).into_iter().find(|l| l.contains(label)).unwrap();
    let before = |a: &App, label: &str| {
        let r = row(a, label);
        let i = r.find(label).unwrap();
        let head: Vec<char> = r[..i].chars().collect();
        head[head.len() - 6..].iter().collect::<String>()
    };
    assert_eq!(before(&a, "plain running"), "56:48 ", "{}", row(&a, "plain running"));
    set_cache(&mut a, "plain running", 3600 - 221, Some(3600));
    assert_eq!(before(&a, "plain running"), " 3:41 ");
    set_cache(&mut a, "plain running", 248, Some(300));
    assert_eq!(before(&a, "plain running"), " 0:52 ");
    set_cache(&mut a, "plain running", 720, Some(300));
    let r = row(&a, "plain running");
    let i = r.find("⏲ plain running").unwrap();
    let mut head = r[..i].chars().rev();
    assert_eq!(head.next(), Some(' '), "{r}");
    assert!(!head.next().unwrap().is_whitespace(), "{r}");
    assert!(
        row(&a, "plain done").contains("✓ plain done"),
        "{}",
        row(&a, "plain done")
    );
    assert!(!row(&a, "plain done").contains('⏲'));
}

/// Warm, expiring and cold use the `ok`, `warn` and `error` roles, with 13 and 11 minutes left of an hour
#[test]
fn cache_tag_roles() {
    let mut a = app(200, 30);
    let pal = bs_tui_common::theme::palette();
    let mut t = Terminal::new(TestBackend::new(200, 30)).unwrap();
    let fg = |a: &App, t: &mut Terminal<TestBackend>| {
        t.draw(|f| super::draw::draw(a, f)).unwrap();
        let buf = t.backend().buffer();
        let y = (0..30)
            .find(|y| {
                (0..200)
                    .map(|x| buf[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("plain running")
            })
            .unwrap();
        let line: Vec<&str> = (0..200).map(|x| buf[(x, y)].symbol()).collect();
        let x = line.iter().position(|c| *c == "⏲" || *c == ":").unwrap();
        buf[(x as u16, y)].fg
    };
    set_cache(&mut a, "plain running", 3600 - 13 * 60, Some(3600));
    assert_eq!(fg(&a, &mut t), pal.ok.fg.unwrap());
    set_cache(&mut a, "plain running", 3600 - 11 * 60, Some(3600));
    assert_eq!(fg(&a, &mut t), pal.warn.fg.unwrap());
    set_cache(&mut a, "plain running", 720, Some(300));
    assert_eq!(fg(&a, &mut t), pal.error.fg.unwrap());
}

/// A MAIN row shows the time left once a call is known, and no column before
#[test]
fn main_row_has_cache_column() {
    let mut a = app(200, 30);
    let main = a.sessions[0].main.as_mut().unwrap();
    main.last_call = None;
    let r = render(&a, 200, 30)
        .into_iter()
        .find(|l| l.contains(MAIN_GLYPH))
        .unwrap();
    assert!(!r.contains('⏲'), "{r}");
    let main = a.sessions[0].main.as_mut().unwrap();
    main.last_call = Some(a.now - Duration::from_secs(60));
    let r = render(&a, 200, 30)
        .into_iter()
        .find(|l| l.contains(MAIN_GLYPH))
        .unwrap();
    assert!(r.contains(" 4:00 "), "{r}");
}

/// The summary has a `cache` line for a live agent and the overview counts the states
#[test]
fn cache_summary_and_overview() {
    let mut a = app(200, 40);
    set_cache(&mut a, "plain running", 192, Some(3600));
    set_cache(&mut a, "tools: second", 250, Some(300));
    set_cache(&mut a, "crate: first", 500, Some(300));
    a.sessions[0].runs[0].phases[0].agents[0].state = State::Waiting;
    let s = screen(&a, 200, 40);
    assert!(s.contains("1 warm  1 expiring  2 cold"), "{s}");
    type_text(&mut a, "plain running");
    a.select(
        a.rows
            .iter()
            .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == "plain running"))
            .unwrap(),
    );
    let s = screen(&a, 200, 40);
    assert!(s.contains("cache"), "{s}");
    assert!(s.contains("warm · 56m48s left · 1h ttl"), "{s}");
    set_cache(&mut a, "plain running", 720, Some(300));
    assert!(screen(&a, 200, 40).contains("· 5m ttl"));
    assert!(screen(&a, 200, 40).contains("cold for 7m00s"));
}

/// `cache:cold` keeps only agents with an expired cache
#[test]
fn filter_by_cache() {
    let mut a = app(200, 30);
    set_cache(&mut a, "plain running", 720, Some(300));
    set_cache(&mut a, "tools: second", 10, Some(300));
    type_text(&mut a, "cache:cold");
    let labels = agent_labels(&a);
    assert!(labels.contains(&"plain running".to_string()) && !labels.contains(&"tools: second".to_string()));
}

/// The one-second tick runs while a warm or expiring cache exists and stops when none is left
#[test]
fn tick_follows_warm_caches() {
    let mut a = app(200, 30);
    let labels = agent_labels(&a);
    for l in &labels {
        set_cache(&mut a, l, 720, Some(300));
    }
    assert!(!a.warm());
    set_cache(&mut a, "plain running", 100, Some(300));
    assert!(a.warm());
    a.sessions[0].agents[0].state = State::Done;
    assert!(!a.warm());
}

/// Replaces the plain agents of the first session with one per state, newest first, labeled `sub N`
fn crowd(a: &mut App, states: &[State]) {
    let proto = a.sessions[0].agents[0].clone();
    let now = a.now;
    a.sessions[0].agents = states
        .iter()
        .enumerate()
        .map(|(i, st)| {
            let mut x = proto.clone();
            x.id = format!("n{i}");
            x.label = format!("sub {i}");
            x.state = *st;
            x.start = Some(now - Duration::from_secs(60 * i as u64));
            x
        })
        .collect();
    a.rebuild();
}

/// Eight agents: seven done and one stalled, all older than the newest five
fn eight() -> Vec<State> {
    let mut v = vec![State::Done; 7];
    v.push(State::Stalled);
    v
}

/// The index of the row with `key`
fn row_of_key(a: &App, key: &str) -> usize {
    a.rows.iter().position(|r| r.key == key).unwrap()
}

/// The labels of the plain agent rows
fn subs(a: &App) -> Vec<String> {
    a.rows
        .iter()
        .filter(|r| matches!(r.node, super::Node::Plain(..)))
        .filter_map(|r| a.agent_at(r.node))
        .map(|x| x.label.clone())
        .collect()
}

/// The number of plain agent rows
fn plain_rows(a: &App) -> usize {
    a.rows
        .iter()
        .filter(|r| matches!(r.node, super::Node::Plain(..)))
        .count()
}

/// The newest five agents show, then a `K more` row with the counts by state
#[test]
fn limit_shows_newest_and_an_expander() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    assert_eq!(plain_rows(&a), 5);
    assert_eq!(subs(&a), ["sub 0", "sub 1", "sub 2", "sub 3", "sub 4"]);
    let s = screen(&a, 140, 40);
    assert!(s.contains("┄┄┄┄  3 more  ·  2 done · 1 stalled  ┄┄┄┄"), "{s}");
    assert!(matches!(a.rows.last().unwrap().node, super::Node::More(0)));
}

/// An older agent that works shows anyway, in the newest first order
#[test]
fn working_agent_beyond_the_limit_shows() {
    let mut a = app(140, 40);
    let mut states = vec![State::Done; 8];
    states[6] = State::Working;
    crowd(&mut a, &states);
    assert_eq!(plain_rows(&a), 6);
    assert_eq!(subs(&a), ["sub 0", "sub 1", "sub 2", "sub 3", "sub 4", "sub 6"]);
    assert!(screen(&a, 140, 40).contains("2 more  ·  2 done"));
}

/// With a filter on every match shows and there is no expander
#[test]
fn filter_shows_all_matches() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    type_text(&mut a, "sub");
    assert_eq!(plain_rows(&a), 8);
    assert!(!a.rows.iter().any(|r| matches!(r.node, super::Node::More(_))));
}

/// `--limit 0` shows every agent and no expander
#[test]
fn limit_zero_shows_all() {
    let mut a = app(140, 40);
    a.limit = 0;
    crowd(&mut a, &eight());
    assert_eq!(plain_rows(&a), 8);
    assert!(!a.rows.iter().any(|r| matches!(r.node, super::Node::More(_))));
}

/// `Enter` on the expander shows every agent and `show less`; `Enter` on that folds again onto the expander
#[test]
fn enter_expands_and_collapses() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    a.select(row_of_key(&a, "x:aaaaaaaa-0000-4000-8000-000000000001"));
    press(&mut a, KeyCode::Enter);
    assert!(a.detail.is_none());
    assert_eq!(plain_rows(&a), 8);
    assert!(screen(&a, 140, 40).contains("┄┄┄┄  show less  ┄┄┄┄"));
    assert!(matches!(a.rows[a.sel.unwrap()].node, super::Node::More(0)));
    a.select(row_of_key(&a, "n7"));
    a.select(a.rows.len() - 1);
    press(&mut a, KeyCode::Enter);
    assert_eq!(plain_rows(&a), 5);
    assert!(screen(&a, 140, 40).contains("3 more"));
}

/// The selection stays on its row across an expand, and moves to the expander when collapse hides it
#[test]
fn selection_follows_expand_and_collapse() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    a.select(row_of_key(&a, "n1"));
    a.toggle("x:aaaaaaaa-0000-4000-8000-000000000001".to_string());
    assert_eq!(a.rows[a.sel.unwrap()].key, "n1");
    a.select(row_of_key(&a, "n7"));
    a.toggle("x:aaaaaaaa-0000-4000-8000-000000000001".to_string());
    assert!(a.rows[a.sel.unwrap()].key.starts_with("x:"));
}

/// A click on the expander row expands it, and the summary is the session's
#[test]
fn click_expands() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    let i = a.rows.len() - 1;
    a.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 2 + i as u16,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(plain_rows(&a), 8);
    assert!(screen(&a, 140, 40).contains("show less"));
    press(&mut a, KeyCode::Char('l'));
    assert_eq!(a.focus, Focus::List);
}

/// A snapshot keeps the expanded state and the selection
#[test]
fn snapshot_keeps_expand_state() {
    let mut a = app(140, 40);
    crowd(&mut a, &eight());
    a.toggle("x:aaaaaaaa-0000-4000-8000-000000000001".to_string());
    a.select(row_of_key(&a, "n6"));
    let s = a.sessions.clone();
    a.set_sessions(s);
    assert_eq!(plain_rows(&a), 8);
    assert_eq!(a.rows[a.sel.unwrap()].key, "n6");
}

/// A done run folds to one row with its counts; `Enter` expands it and `Enter` folds it; a working run stays open
#[test]
fn done_run_folds() {
    let mut a = app(160, 40);
    assert!(screen(&a, 160, 40).contains("Crate"));
    for p in &mut a.sessions[0].runs[0].phases {
        for x in &mut p.agents {
            x.state = State::Done;
        }
    }
    a.rebuild();
    assert!(!a.rows.iter().any(|r| matches!(r.node, super::Node::Phase(..))));
    let s = screen(&a, 160, 40);
    assert!(s.contains("2 phases · 2 agents  ┄ expand"), "{s}");
    let i = a
        .rows
        .iter()
        .position(|r| matches!(r.node, super::Node::Run(..)))
        .unwrap();
    a.select(i);
    press(&mut a, KeyCode::Enter);
    assert!(a.notice.is_none());
    let s = screen(&a, 160, 40);
    assert!(s.contains("Crate") && s.contains("┄ fold"), "{s}");
    press(&mut a, KeyCode::Enter);
    assert!(!screen(&a, 160, 40).contains("Crate"));
}

/// Selects the agent `label` after `f` changed it
fn edit_agent(a: &mut App, label: &str, f: impl FnOnce(&mut crate::live::model::Agent)) {
    let mut next = a.sessions.clone();
    let s = &mut next[0];
    let agents = s.agents.iter_mut().chain(
        s.runs
            .iter_mut()
            .flat_map(|r| r.phases.iter_mut().flat_map(|p| p.agents.iter_mut())),
    );
    f(agents.into_iter().find(|x| x.label == label).unwrap());
    a.set_sessions(next);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == label))
        .unwrap();
    a.select(i);
}

/// The summary title is `type · label` for an agent, `main · title` for MAIN, cut with an ellipsis, and `Overview` or `Summary` otherwise
#[test]
fn summary_title_names_the_agent() {
    let mut a = app(140, 30);
    assert!(render(&a, 140, 30)[0..3].join("\n").contains("Overview"));
    edit_agent(&mut a, "crate: first", |x| x.kind = "build".into());
    let s = screen(&a, 140, 30);
    assert!(s.contains("┌ #3 · build · crate: first ─"), "{s}");
    let si = a
        .rows
        .iter()
        .position(|r| matches!(r.node, super::Node::Session(_)))
        .unwrap();
    a.select(si);
    let title = a.sessions[0].title.clone();
    assert!(screen(&a, 140, 30).contains(&format!("┌ main · {title}")));
    let run = a
        .rows
        .iter()
        .position(|r| matches!(r.node, super::Node::Run(..)))
        .unwrap();
    a.select(run);
    assert!(screen(&a, 140, 30).contains("┌ Summary ─"));
    edit_agent(&mut a, "crate: first", |x| x.kind = "long kind ".repeat(10));
    let s = screen(&a, 60, 30);
    assert!(s.contains("long kind long"), "{s}");
    assert!(s.contains("…"), "{s}");
}

/// A row shows the last speed only while the agent works, the summary shows the line, the overview the mean
#[test]
fn speed_in_rows_summary_and_overview() {
    let mut a = app(200, 30);
    edit_agent(&mut a, "crate: first", |x| {
        x.state = State::Working;
        x.speed = vec![30.0, 60.0];
    });
    let s = screen(&a, 200, 30);
    assert!(s.contains("60t/s"), "{s}");
    assert!(s.contains("4t 1f  60t/s"), "{s}");
    assert!(s.contains("speed    avg 45 t/s · last 60"), "{s}");
    edit_agent(&mut a, "crate: first", |x| x.state = State::Done);
    let s = screen(&a, 200, 30);
    assert!(!s.contains("60t/s"), "{s}");
    edit_agent(&mut a, "crate: first", |x| x.state = State::Working);
    a.sel = None;
    let s = screen(&a, 200, 30);
    assert!(s.contains("avg 45 t/s · 2 requests"), "{s}");
}

/// The overview draws the output rate of all agents per minute, newest last, and keeps the newest minutes in a narrow pane
#[test]
fn overview_rate_sparkline() {
    let mut a = app(200, 30);
    let now = a.now;
    edit_agent(&mut a, "crate: first", |x| {
        x.state = State::Working;
        x.speed = vec![30.0];
        x.speed_at = vec![
            (now - Duration::from_secs(5), 600),
            (now - Duration::from_secs(65), 300),
            (now - Duration::from_secs(60 * 29 + 30), 60),
            (now - Duration::from_secs(60 * 31), 9000),
        ];
    });
    a.sel = None;
    let s = screen(&a, 200, 60);
    assert!(s.contains("· 1 requests  ") && s.contains('█'), "{s}");
    let narrow = screen(&a, 50, 60);
    assert!(narrow.contains("· 1 requests") && narrow.contains('█'), "{narrow}");
}

/// With no agent working, the overview still draws the rate of the last minutes
#[test]
fn overview_rate_sparkline_with_nothing_working() {
    let mut a = app(200, 30);
    let now = a.now;
    edit_agent(&mut a, "crate: first", |x| {
        x.state = State::Done;
        x.speed = vec![30.0];
        x.speed_at = vec![(now - Duration::from_secs(5), 600)];
    });
    a.sel = None;
    let s = screen(&a, 200, 30);
    assert!(s.contains("last 30m  ") && s.contains('█'), "{s}");
}

/// A reply item at `secs` seconds after the epoch, `None` for no time
fn reply_at(text: &str, secs: Option<u64>) -> Turn {
    Turn::Reply {
        uuid: String::new(),
        text: text.into(),
        at: secs.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
    }
}

/// Gives the agents of the demo session conversations and selects the MAIN row
///
/// `main`, `done` (`#1`) and `running` (`#2`) hold replies as (text, seconds), oldest first
fn merged_app(main: &[(&str, Option<u64>)], done: &[(&str, Option<u64>)], running: &[(&str, Option<u64>)]) -> App {
    let mut a = app(160, 40);
    let turns = |v: &[(&str, Option<u64>)]| v.iter().map(|(t, s)| reply_at(t, *s)).collect::<Vec<_>>();
    let mut next = a.sessions.clone();
    next[0].main.as_mut().unwrap().recent = turns(main);
    for r in &mut next[0].runs {
        for x in r.phases.iter_mut().flat_map(|p| &mut p.agents) {
            x.recent.clear();
        }
    }
    for (label, list) in [("plain done", done), ("plain running", running)] {
        next[0].agents.iter_mut().find(|x| x.label == label).unwrap().recent = turns(list);
    }
    a.set_sessions(next);
    let i = a
        .rows
        .iter()
        .position(|r| matches!(r.node, super::Node::Session(_)))
        .unwrap();
    a.select(i);
    a
}

/// The reply texts of the conversation of the selected row
fn conversation_texts(a: &App) -> Vec<String> {
    super::draw::conversation(a)
        .iter()
        .map(|c| match c.turn {
            Turn::Reply { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect()
}

/// Short ids follow the start order of the agents of a session, and the rows and titles show them
#[test]
fn short_ids_follow_start_order() {
    let a = app(140, 30);
    let mut subs: Vec<_> = a.sessions[0].all_agents().skip(1).collect();
    subs.sort_by_key(|x| x.short);
    assert_eq!(subs.iter().map(|x| x.short).collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert!(subs.windows(2).all(|w| w[0].start <= w[1].start));
    assert_eq!(a.sessions[0].main.as_ref().unwrap().short, 0);
    let s = screen(&a, 140, 30);
    assert!(s.contains(&format!("{SUB_GLYPH} #1   ✓ plain done")), "{s}");
    assert!(s.contains(&format!("{WKFL_GLYPH} #4   ")), "{s}");
}

/// The main row merges its items with the subagent items by time, newest first, untimed items after the item before them
#[test]
fn main_row_merges_items_by_time() {
    let a = merged_app(
        &[("m1", Some(100)), ("m2", Some(400))],
        &[("s1a", Some(200)), ("s1b", Some(500))],
        &[("s2a", Some(300))],
    );
    assert_eq!(conversation_texts(&a), ["s1b", "m2", "s2a", "s1a", "m1"]);
    let a = merged_app(
        &[("m1", Some(100)), ("mx", None)],
        &[("s1", Some(50)), ("sx", None)],
        &[("lead", None)],
    );
    assert_eq!(conversation_texts(&a), ["mx", "m1", "sx", "s1", "lead"]);
}

/// The merged conversation keeps the newest 50 items
#[test]
fn merged_conversation_is_capped() {
    let many: Vec<(String, Option<u64>)> = (0..60).map(|i| (format!("d{i}"), Some(1000 + i))).collect();
    let many: Vec<(&str, Option<u64>)> = many.iter().map(|(t, s)| (t.as_str(), *s)).collect();
    let a = merged_app(&[("old", Some(1))], &many, &[("r", Some(2000))]);
    let texts = conversation_texts(&a);
    assert_eq!(texts.len(), 50);
    assert_eq!((texts[0].as_str(), texts[1].as_str()), ("r", "d59"));
    assert!(!texts.contains(&"old".to_string()));
}

/// Subagent items show their `#N` after the time and main items show none
#[test]
fn sub_items_show_their_id() {
    let a = merged_app(
        &[("mainreply", Some(100))],
        &[("donereply", Some(200))],
        &[("runreply", Some(300))],
    );
    let rows = render(&a, 160, 40);
    let line = |t: &str| rows.iter().find(|l| l.contains(t)).unwrap().clone();
    assert!(line("donereply").contains("#1"), "{rows:#?}");
    assert!(line("runreply").contains("#2"), "{rows:#?}");
    let main = line("mainreply");
    let right = main.split('│').nth(2).unwrap();
    assert!(!right.contains('#'), "{main}");
}

/// A call of the main agent that started a subagent shows `→#N`, and one with no match keeps its name
#[test]
fn spawn_call_shows_the_agent_id() {
    let mut a = merged_app(&[], &[], &[]);
    let mut next = a.sessions.clone();
    next[0].main.as_mut().unwrap().recent = vec![
        tool("toolu_parent01", "Agent", "started one", true, false, ""),
        tool("toolu_nomatch", "Agent", "started none", true, false, ""),
    ];
    a.set_sessions(next);
    let rows = render(&a, 160, 40);
    let line = |t: &str| rows.iter().find(|l| l.contains(t)).unwrap().clone();
    assert!(line("started one").contains("→#1"), "{rows:#?}");
    assert!(!line("started one").contains("Agent"), "{rows:#?}");
    assert!(line("started none").contains("Agent"), "{rows:#?}");
}

/// A subagent row shows only its own items
#[test]
fn sub_row_shows_only_its_items() {
    let mut a = merged_app(&[("m", Some(100))], &[("d", Some(200))], &[("r", Some(300))]);
    let i = a
        .rows
        .iter()
        .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == "plain done"))
        .unwrap();
    a.select(i);
    assert_eq!(conversation_texts(&a), ["d"]);
    assert!(super::draw::conversation(&a).iter().all(|c| !c.sub));
}

/// The item pane of a subagent item reads the file of that agent and the title has its id
#[test]
fn item_pane_loads_the_sub_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub.jsonl");
    let row = serde_json::json!({"type":"assistant","timestamp":"2026-11-19T10:00:00Z","uuid":"u-sub","message":{"content":[{"type":"text","text":"full sub text"}]}});
    std::fs::write(&path, format!("{row}\n")).unwrap();
    let mut a = merged_app(&[("m", Some(100))], &[], &[]);
    let mut next = a.sessions.clone();
    let sub = next[0].agents.iter_mut().find(|x| x.label == "plain done").unwrap();
    sub.path = path;
    sub.recent = vec![Turn::Reply {
        uuid: "u-sub".into(),
        text: "ring text".into(),
        at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(200)),
    }];
    a.set_sessions(next);
    a.open_item(0);
    let s = screen(&a, 160, 40);
    assert!(s.contains("full sub text"), "{s}");
    assert!(s.contains(" #1 · reply"), "{s}");
    a.open_item(1);
    assert!(!screen(&a, 160, 40).contains("full sub text"));
}

/// The item pane draws the words of the filter in the match style, and keeps other text in its own style
#[test]
fn item_pane_marks_the_filter_matches() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = item_app(dir.path());
    a.open_item(0);
    a.start_filter("done");
    assert!(a.item.is_some());
    let matched = bs_tui_common::theme::palette().matched;
    let lines = a.item.as_ref().unwrap().visible(40, &a.filter);
    assert_eq!(style_of(&lines, "done").fg, matched.fg);
    assert_ne!(style_of(&lines, "red").fg, matched.fg);
}

/// The cursor keeps its (agent, item) when a snapshot adds items to another agent
#[test]
fn cursor_keeps_its_agent_item_across_snapshots() {
    let mut a = merged_app(&[("m", Some(100))], &[("d", Some(200))], &[("r", Some(300))]);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    press(&mut a, KeyCode::Char('j'));
    assert_eq!(
        (a.cursor, a.item.as_ref().unwrap().agent()),
        (1, a.sessions[0].agents[1].id.as_str())
    );
    let mut next = a.sessions.clone();
    next[0]
        .agents
        .iter_mut()
        .find(|x| x.label == "plain running")
        .unwrap()
        .recent
        .push(reply_at("r2", Some(900)));
    a.set_sessions(next);
    assert_eq!(a.cursor, 2);
    assert_eq!(conversation_texts(&a)[2], "d");
}

/// A text term on the session title or project keeps or drops the whole session with its agents
#[test]
fn text_term_covers_the_subtree() {
    let all = app(200, 30).rows.len();
    let mut a = app(200, 30);
    type_text(&mut a, "-\"Synthetic demo\"");
    assert_eq!(a.rows.len(), 0);
    let mut a = app(200, 30);
    type_text(&mut a, "-demo");
    assert_eq!(a.rows.len(), 0);
    let mut a = app(200, 30);
    type_text(&mut a, "Synthetic");
    assert_eq!(a.rows.len(), all);
    let mut a = app(200, 30);
    type_text(&mut a, "-tools");
    assert!(a.rows.len() < all && !a.rows.is_empty());
}

/// The paths the test remover got
static REMOVED: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// `D` asks first: `n` and `Enter` cancel, `y` moves the session file and folder to the trash and drops the session
#[test]
fn delete_session_asks_then_removes() {
    let mut a = app(140, 40);
    a.remove = |p| {
        REMOVED.lock().unwrap().extend_from_slice(p);
        Ok(())
    };
    for s in &mut a.sessions {
        let runs = s
            .runs
            .iter_mut()
            .flat_map(|r| r.phases.iter_mut().flat_map(|p| p.agents.iter_mut()));
        for ag in s.main.iter_mut().chain(runs).chain(s.agents.iter_mut()) {
            ag.state = State::Done;
        }
    }
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('j'));
    let sid = a.sessions[a.rows[a.sel.unwrap()].node.session()].id.clone();
    press(&mut a, KeyCode::Char('D'));
    assert!(screen(&a, 140, 40).contains("Move to the trash"));
    press(&mut a, KeyCode::Enter);
    assert!(a.delete.is_none());
    assert!(REMOVED.lock().unwrap().is_empty());
    press(&mut a, KeyCode::Char('D'));
    press(&mut a, KeyCode::Char('y'));
    let removed = REMOVED.lock().unwrap().clone();
    assert!(
        removed.iter().any(|p| p.ends_with(format!("{sid}.jsonl"))),
        "{removed:?}"
    );
    assert!(removed.iter().any(|p| p.ends_with(&sid)), "{removed:?}");
    assert!(a.sessions.iter().all(|s| s.id != sid));
}

/// `D` on a session where an agent works shows a notice and opens no popup
#[test]
fn delete_refuses_working_session() {
    let mut a = app(140, 40);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('j'));
    let si = a.rows[a.sel.unwrap()].node.session();
    a.sessions[si].main.as_mut().unwrap().state = State::Working;
    press(&mut a, KeyCode::Char('D'));
    assert!(a.delete.is_none());
    assert_eq!(
        a.notice,
        Some(Notice::warn("the session works; delete it when it stops"))
    );
}

/// `\` in the conversation of a hot session matches its items in memory; `n` `N` wrap; `Esc` clears, then leaves
#[test]
fn backslash_searches_a_hot_conversation() {
    let mut a = app(140, 40);
    let turns = vec![reply("zebra one"), reply("plain"), reply("zebra two"), reply("other")];
    with_turns(&mut a, "plain done", turns);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    press(&mut a, KeyCode::Char('\\'));
    assert!(a.pane_search.typing());
    type_text(&mut a, "zebra");
    press(&mut a, KeyCode::Enter);
    assert!(!a.pane_search.typing());
    assert_eq!(a.cursor, 1);
    press(&mut a, KeyCode::Char('n'));
    assert_eq!(a.cursor, 3);
    press(&mut a, KeyCode::Char('n'));
    assert_eq!(a.cursor, 1);
    press(&mut a, KeyCode::Char('N'));
    assert_eq!(a.cursor, 3);
    assert!(screen(&a, 140, 40).contains("2/2"));
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.focus, Focus::Conversation);
    assert!(a.pane_search.text().is_empty());
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.focus, Focus::List);
}

/// `Ctrl-L` clears the filter and the pane search and types a new filter
#[test]
fn ctrl_l_clears_filter_and_search() {
    let mut a = app(140, 40);
    let turns = vec![reply("zebra one"), reply("plain")];
    with_turns(&mut a, "plain done", turns);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Char('l'));
    press(&mut a, KeyCode::Char('\\'));
    type_text(&mut a, "zebra");
    press(&mut a, KeyCode::Enter);
    ctrl(&mut a, 'l');
    assert!(a.pane_search.text().is_empty() && !a.pane_search.typing());
    assert!(a.filter.text().is_empty() && a.filter.typing());
    assert!(a.hit.is_none() && a.focus == Focus::List);
}

/// `\` on the list does nothing, and the detail pager keeps its own `\`
#[test]
fn backslash_on_the_list_and_in_the_pager_is_unchanged() {
    let mut a = app(140, 40);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Char('\\'));
    assert!(!a.pane_search.typing());
    press(&mut a, KeyCode::Enter);
    assert!(a.detail.is_some());
    press(&mut a, KeyCode::Char('\\'));
    assert!(a.detail.as_ref().unwrap().search.typing());
    assert!(!a.pane_search.typing());
}

/// An agent with edited files has a files pane below the conversation, with at most 3 files, newest first; an agent with none has no files pane
#[test]
fn files_pane_below_conversation() {
    let mut a = app(150, 40);
    let pick = |a: &App, label: &str| {
        a.rows
            .iter()
            .position(|r| a.agent_at(r.node).is_some_and(|x| x.label == label))
            .unwrap()
    };
    let i = pick(&a, "plain done");
    a.select(i);
    let rows = render(&a, 150, 40);
    let at = |want: &str| rows.iter().position(|l| l.contains(want));
    let files = at("┌ Files").expect("files pane");
    assert!(at("┌ Conversation").unwrap() < files);
    assert!(rows[files + 1].contains("lib.rs"), "{}", rows[files + 1]);
    assert!(!rows[..files].iter().any(|l| l.contains("files ")));

    edit_agent(&mut a, "plain done", |x| {
        x.edited = (1..=5).map(|n| (FileOp::Edit, format!("/tmp/demo/f{n}.rs"))).collect();
    });
    let rows = render(&a, 150, 40);
    let files = rows.iter().position(|l| l.contains("┌ Files")).expect("files pane");
    assert!(rows[files + 1].contains("f5.rs") && rows[files + 2].contains("f4.rs"));
    assert!(rows.iter().any(|l| l.contains('└')));

    assert_eq!(super::draw::clip_start("/a/bb/file.ts", 8), "…file.ts");
    assert_eq!(super::draw::clip_start("/a/b.ts", 20), "/a/b.ts");

    let i = pick(&a, "tools: second");
    a.select(i);
    assert!(!render(&a, 150, 40).join("\n").contains("┌ Files"));
}

/// Each session in the overview conversation gets its own tint. The session title on its row and in the overview
/// conversation, and the `#N` of its subagents, use it
#[test]
fn session_tint_shows_on_row_and_overview() {
    let mut a = app(160, 40);
    assert!(!a.tints.is_empty());
    let distinct: BTreeSet<usize> = a.tints.values().copied().collect();
    assert_eq!(distinct.len(), a.tints.len().min(bs_tui_common::theme::TINTS));
    let s = a.sessions.iter().find(|s| a.tints.contains_key(&s.id)).unwrap();
    let style = super::draw::session_tint(&a, s).unwrap();
    let title = super::draw::session_title(s)[..10].to_string();
    let tinted = |a: &App| {
        let mut t = Terminal::new(TestBackend::new(160, 40)).unwrap();
        t.draw(|f| super::draw::draw(a, f)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..40u16)
            .filter(|&y| {
                let row: String = (0..160u16).map(|x| buf[(x, y)].symbol()).collect();
                row.find(&title).is_some_and(|i| {
                    let x = row[..i].chars().count() as u16;
                    buf[(x, y)].fg == style.fg.unwrap()
                })
            })
            .count()
    };
    assert!(tinted(&a) >= 1);
    a.sel = None;
    assert!(tinted(&a) > 1);
}
