//! Keys and the mouse of the list screen (spec: `KEYS.md`)

use bs_tui_common::cmdline::{self, CommandLine, Shared};
use bs_tui_common::filter::Outcome;
use bs_tui_common::help;
use bs_tui_common::keys::{Nav, is_quit, is_reset, nav, scroll_line};
use bs_tui_common::list::{self, WHEEL_STEP};
use bs_tui_common::menu::{self, Item};
use bs_tui_common::notice::Notice;
use bs_tui_common::theme;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use super::{App, Cmd, Focus, Job, detail, draw, filter_values};

/// The items of the `o` menu
pub(super) const MENU: &[Item<'static>] = &[
    Item {
        key: 'i',
        label: "Copy agent id",
    },
    Item {
        key: 'p',
        label: "Copy transcript path",
    },
    Item {
        key: 'e',
        label: "Open transcript in $EDITOR",
    },
    Item {
        key: 'r',
        label: "Resume session",
    },
];

/// The items of the `D` confirm popup; `n` is selected first, so `Enter` cancels
pub(super) const CONFIRM: &[Item<'static>] = &[
    Item {
        key: 'y',
        label: "Move to the trash",
    },
    Item {
        key: 'n',
        label: "Cancel",
    },
];

/// What a key in the open `:` line asks the screen to do
enum CmdKey {
    Quit,
    Help,
    Done,
}

/// Handles a key while the `:` line is open
///
/// It runs the shared commands (`:theme` here) and puts errors in `notice`.
fn command_key(cmd: &mut CommandLine, k: &KeyEvent, notice: &mut Option<Notice>) -> CmdKey {
    match cmd.key(k) {
        cmdline::Outcome::Run(line) => match cmdline::parse_shared(&line) {
            Some(Ok(Shared::Quit)) => return CmdKey::Quit,
            Some(Ok(Shared::Help)) => return CmdKey::Help,
            Some(Ok(Shared::Theme(bg))) => {
                theme::switch(bg);
            }
            Some(Err(e)) => *notice = Some(Notice::error(e)),
            None => *notice = Some(Notice::error(format!("unknown command :{line}"))),
        },
        cmdline::Outcome::Error(e) => *notice = Some(Notice::error(e)),
        cmdline::Outcome::Ignored if k.code == KeyCode::F(1) => return CmdKey::Help,
        _ => {}
    }
    CmdKey::Done
}

/// The movement for `Ctrl-J` and `Ctrl-K`
fn ctrl_move(k: &KeyEvent) -> Option<Nav> {
    if !k.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match k.code {
        KeyCode::Char('j') => Some(Nav::Down),
        KeyCode::Char('k') => Some(Nav::Up),
        _ => None,
    }
}

impl App {
    /// The key of the selected row
    fn sel_key(&self) -> Option<String> {
        self.rows.get(self.sel?).map(|r| r.key.clone())
    }

    /// Handles one key press, and resets the summary scroll and focuses the list when the selection changed
    pub(super) fn key(&mut self, k: KeyEvent) {
        let before = self.sel_key();
        let text = self.filter.text();
        self.handle_key(k);
        if self.sel_key() != before {
            self.scroll = 0;
            self.files_scroll = 0;
            self.hit = None;
            self.focus_list();
            self.seek_hit(self.filter.text() == text);
        }
    }

    /// Scrolls the summary conversation by `delta` lines, down being toward the oldest line
    pub(crate) fn scroll_summary(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(draw::summary_scroll_max(self));
    }

    /// Scrolls the item pane by `delta` lines when it is open, else the summary conversation
    fn scroll_right(&mut self, delta: isize) {
        let height = draw::item_inner(self.size).height as usize;
        match &mut self.item {
            Some(p) => p.scroll_by(delta, height),
            None => self.scroll_summary(delta),
        }
    }

    /// Handles one key press
    ///
    /// `Tab` and `Shift-Tab` move the focus between the panes when no popup, menu, `:` line or detail screen is open
    fn handle_key(&mut self, k: KeyEvent) {
        self.notice = None;
        if is_quit(&k) {
            self.cmds.push(Cmd::Quit);
            return;
        }
        if let Some(scroll) = self.help {
            self.help = help::key(scroll, &k);
            return;
        }
        if self.sort_picker.is_some() {
            self.sort_key(&k);
            return;
        }
        if self.provider_picker.is_some() {
            self.provider_key(&k);
            return;
        }
        if let Some(mut selected) = self.menu {
            match menu::key(&mut selected, MENU, &k) {
                menu::Outcome::Open => self.menu = Some(selected),
                menu::Outcome::Close => self.menu = None,
                menu::Outcome::Pick(i) => {
                    self.menu = None;
                    self.run_menu(i);
                }
            }
            return;
        }
        if let Some(d) = &mut self.delete {
            match menu::key(&mut d.selected, CONFIRM, &k) {
                menu::Outcome::Open => {}
                menu::Outcome::Pick(0) => self.run_delete(),
                _ => self.delete = None,
            }
            return;
        }
        if self.cmdline.is_open() {
            match command_key(&mut self.cmdline, &k, &mut self.notice) {
                CmdKey::Quit => self.cmds.push(Cmd::Quit),
                CmdKey::Help => self.help = Some(0),
                CmdKey::Done => self.fit_item(),
            }
            return;
        }
        if k.code == KeyCode::F(1) {
            self.help = Some(0);
            return;
        }
        if self.detail.is_none() && is_reset(&k) {
            self.reset_query();
            return;
        }
        if self.detail.is_none() && k.code == KeyCode::Char('o') && k.modifiers.contains(KeyModifiers::CONTROL) {
            self.filter.close_completion();
            self.menu = Some(0);
            return;
        }
        if self.detail.is_none() && k.code == KeyCode::Char('s') && k.modifiers.contains(KeyModifiers::CONTROL) {
            self.filter.close_completion();
            self.open_sort();
            return;
        }
        if self.detail.is_none()
            && self.filter.completion().is_none()
            && k.code == KeyCode::Char('p')
            && k.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.open_provider();
            return;
        }
        if self.detail.is_none()
            && let Some(d) = scroll_line(&k)
            && ((!self.filter.typing() && !self.pane_search.typing()) || k.modifiers.contains(KeyModifiers::SHIFT))
        {
            self.scroll_right(d);
            return;
        }
        if self.detail.is_none() && self.filter.completion().is_none() {
            match (k.code, self.focus) {
                (KeyCode::Tab, Focus::List) => {
                    self.focus_conversation();
                    return;
                }
                (KeyCode::Tab | KeyCode::BackTab, Focus::Conversation) => {
                    self.focus_list();
                    return;
                }
                (KeyCode::BackTab, Focus::List) => return,
                _ => {}
            }
        }
        let (typing, empty) = match &self.detail {
            Some(d) => (d.search.typing(), d.search.text().is_empty()),
            None if self.pane_search.typing() => (true, self.pane_search.text().is_empty()),
            None => (self.filter.typing(), self.filter.text().is_empty()),
        };
        if cmdline::opens(&k, typing, empty) {
            self.filter.close_completion();
            self.cmdline.open();
            return;
        }
        if self.detail.is_some() {
            self.detail_key(&k);
            return;
        }
        if self.focus == Focus::Conversation && self.pane_search.typing() {
            self.pane_key(&k);
        } else if self.filter.typing() {
            self.filter_key(&k);
        } else if self.focus == Focus::Conversation {
            self.conversation_key(&k);
        } else {
            self.normal_key(&k);
        }
    }

    /// Handles a mouse event, and resets the summary scroll and focuses the list when the selection changed
    pub(super) fn mouse(&mut self, m: MouseEvent) {
        let before = self.sel_key();
        self.handle_mouse(m);
        if self.sel_key() != before {
            self.scroll = 0;
            self.files_scroll = 0;
            self.hit = None;
            self.focus_list();
            self.seek_hit(true);
        }
    }

    /// Handles a mouse event
    ///
    /// Over the list the wheel moves the selection and a click focuses the list and selects a row. Over the summary the
    /// wheel moves the item cursor and a click focuses the conversation and opens the item under it. Over the item pane
    /// the wheel scrolls it. On the detail screen the wheel scrolls the pager
    fn handle_mouse(&mut self, m: MouseEvent) {
        if self.help.is_some()
            || self.menu.is_some()
            || self.sort_picker.is_some()
            || self.provider_picker.is_some()
            || self.cmdline.is_open()
        {
            return;
        }
        if let Some(d) = &mut self.detail {
            let inner = detail::body(self.size);
            let down = match m.kind {
                MouseEventKind::ScrollUp => false,
                MouseEventKind::ScrollDown => true,
                _ => return,
            };
            d.wheel(down, inner.width as usize, inner.height as usize);
            return;
        }
        let step = WHEEL_STEP as isize;
        let at = Position::new(m.column, m.row);
        let open = self.item.is_some();
        if open && draw::item_area(self.size, true).contains(at) {
            let height = draw::item_inner(self.size).height as usize;
            if let Some(p) = &mut self.item {
                match m.kind {
                    MouseEventKind::ScrollUp => p.scroll_by(-step, height),
                    MouseEventKind::ScrollDown => p.scroll_by(step, height),
                    _ => {}
                }
            }
            return;
        }
        if let Some(files) = draw::files_box(self)
            && files.contains(at)
        {
            // The files pane sits inside the summary, so it is checked first
            let most = self
                .sel
                .and_then(|i| self.rows.get(i))
                .and_then(|r| self.agent_at(r.node));
            let shown = files.height as usize;
            let max = most.map_or(0, |a| a.edited.len().saturating_sub(shown));
            // The newest file shows first, as in the draw code
            let path = most.and_then(|a| {
                let start = self.files_scroll.min(max);
                let row = (m.row - files.y) as usize;
                a.edited.iter().rev().skip(start).nth(row).map(|(_, p)| p.clone())
            });
            match m.kind {
                MouseEventKind::ScrollUp => self.files_scroll = self.files_scroll.saturating_sub(1),
                MouseEventKind::ScrollDown => self.files_scroll = (self.files_scroll + 1).min(max),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(p) = path {
                        self.cmds.push(Cmd::Run(Job::editor(std::path::Path::new(&p))));
                    }
                }
                _ => {}
            }
            return;
        }
        if draw::summary_area(self.size, open).contains(at) {
            match m.kind {
                MouseEventKind::ScrollUp => self.wheel_conversation(-step),
                MouseEventKind::ScrollDown => self.wheel_conversation(step),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = draw::conversation_at(self, m.column, m.row) {
                        self.focus = Focus::Conversation;
                        self.open_item(i);
                    }
                }
                _ => {}
            }
            return;
        }
        match m.kind {
            MouseEventKind::ScrollUp => self.move_by(-step),
            MouseEventKind::ScrollDown => self.move_by(step),
            MouseEventKind::Down(MouseButton::Left) => {
                // A click closes the popup, as in the other tools.
                self.filter.close_completion();
                self.focus_list();
                let inner = draw::list_inner(self.size);
                if m.column >= inner.x
                    && m.column < inner.right()
                    && let Some(i) = list::row_at(inner, m.row, self.offset, 1, self.rows.len())
                {
                    self.select(i);
                    if let Some(key) = self.toggle_key(self.rows[i].node) {
                        self.toggle(key);
                    }
                }
            }
            _ => {}
        }
    }

    /// Moves the item cursor by `delta` items and focuses the conversation first
    fn wheel_conversation(&mut self, delta: isize) {
        if self.focus != Focus::Conversation {
            self.focus_conversation();
        }
        if self.focus == Focus::Conversation {
            self.move_cursor(|at, len| {
                let mut to = Some(at);
                list::step(&mut to, len, delta);
                to.unwrap_or(at)
            });
        }
    }

    /// Moves the selection by `delta` rows
    ///
    /// With no selection, it selects the first row.
    fn move_by(&mut self, delta: isize) {
        if self.sel.is_none() && !self.rows.is_empty() {
            self.sel = Some(0);
        } else {
            list::step(&mut self.sel, self.rows.len(), delta);
        }
        self.fix_offset();
    }

    /// Moves the selection by a movement key
    ///
    /// With no selection, every key but the one for the last row selects the first row.
    fn nav_key(&mut self, n: Nav) {
        if self.sel.is_none() && n != Nav::Bottom && !self.rows.is_empty() {
            self.sel = Some(0);
        } else {
            list::apply(&mut self.sel, n, self.rows.len(), draw::list_height(self.size));
        }
        self.fix_offset();
    }

    /// Handles a key while the filter types: the popup first, then the movement keys, then the text keys
    fn filter_key(&mut self, k: &KeyEvent) {
        let sessions = &self.sessions;
        let values = |field: &str| filter_values(sessions, field);
        // The popup is above the status bar, so `↑` is its next item.
        if let Some(out) = self.filter.popup_key(k, true, &values) {
            if out == Outcome::Changed {
                self.refilter();
            }
            return;
        }
        if self.typing_move(k) {
            return;
        }
        let sessions = &self.sessions;
        let values = |field: &str| filter_values(sessions, field);
        match self.filter.key_with(k, true, &values) {
            Outcome::Changed => self.refilter(),
            Outcome::Kept => {}
            Outcome::Ignored => {
                if k.code == KeyCode::Enter {
                    self.enter();
                }
            }
        }
    }

    /// Moves the selection of the focused pane while the filter types; the text keys win
    fn typing_move(&mut self, k: &KeyEvent) -> bool {
        let n = match k.code {
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => nav(k),
            _ => ctrl_move(k),
        };
        let Some(n) = n else { return false };
        self.move_focused(n);
        true
    }

    /// Moves the item cursor when the conversation has the focus, else the selection
    fn move_focused(&mut self, n: Nav) {
        if self.focus != Focus::Conversation {
            self.nav_key(n);
            return;
        }
        let page = draw::conversation_room(self);
        self.move_cursor(|at, len| {
            let mut to = Some(at);
            list::apply(&mut to, n, len, page);
            to.unwrap_or(at)
        });
    }

    /// Clears the filter and the pane search, drops the pending hit, and types a new filter
    fn reset_query(&mut self) {
        self.pane_search.clear();
        self.pane_search.stop();
        self.find_in_pane();
        self.focus_list();
        self.filter.reset();
        self.refilter();
    }

    /// Handles a key while the conversation has the focus
    ///
    /// The movement keys, also `Ctrl-J` and `Ctrl-K`, move the item cursor, `Enter` shows or hides the item pane, and `h`, `←`, `Esc` and `q` give the
    /// focus back to the list. Other keys act as on the list
    fn conversation_key(&mut self, k: &KeyEvent) {
        if let Some(n) = nav(k).or_else(|| ctrl_move(k)) {
            self.move_focused(n);
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        match k.code {
            KeyCode::Enter => self.toggle_item(),
            KeyCode::Esc if self.pane_search.clear() => self.find_in_pane(),
            KeyCode::Char('h' | 'q') | KeyCode::Left | KeyCode::Esc => self.focus_list(),
            KeyCode::Char('\\') => self.pane_search.start(),
            KeyCode::Char('n') => self.jump_hit(Some(true)),
            KeyCode::Char('N') => self.jump_hit(Some(false)),
            KeyCode::Char('/') => {
                self.focus_list();
                self.normal_key(k);
            }
            KeyCode::Char('l') | KeyCode::Right => {}
            _ => self.normal_key(k),
        }
    }

    /// Handles a key while the filter does not type
    ///
    /// `l` and `→` focus the conversation. `Ctrl-J` and `Ctrl-K` move the selection. `Esc` clears the filter, then the selection, which brings the overview back
    fn normal_key(&mut self, k: &KeyEvent) {
        if let Some(n) = nav(k).or_else(|| ctrl_move(k)) {
            self.nav_key(n);
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        match k.code {
            KeyCode::Char('q') => self.cmds.push(Cmd::Quit),
            KeyCode::Char('l') | KeyCode::Right => self.focus_conversation(),
            KeyCode::Enter => self.enter(),
            KeyCode::Char('o') => self.menu = Some(0),
            KeyCode::Char('D') => self.ask_delete(),
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('/') => self.filter.start(),
            KeyCode::Esc if self.filter.clear() => self.refilter(),
            KeyCode::Esc => self.sel = None,
            _ => {}
        }
    }

    /// Handles `Enter` on the list
    ///
    /// An expander row and a done run expand or fold; any other row opens its detail
    fn enter(&mut self) {
        match self
            .sel
            .and_then(|i| self.rows.get(i))
            .and_then(|r| self.toggle_key(r.node))
        {
            Some(key) => self.toggle(key),
            None => self.open_detail(),
        }
    }

    /// Opens the confirm popup to delete the session of the selected row
    ///
    /// A session where an agent works is refused with a notice.
    fn ask_delete(&mut self) {
        let Some(s) = self
            .sel
            .and_then(|i| self.rows.get(i))
            .map(|r| &self.sessions[r.node.session()])
        else {
            self.notice = Some(Notice::info("select a session first"));
            return;
        };
        if s.working() {
            self.notice = Some(Notice::warn("the session works; delete it when it stops"));
            return;
        }
        let paths = super::session_paths(s);
        if paths.is_empty() {
            self.notice = Some(Notice::error("no session files found"));
            return;
        }
        let files = paths.iter().map(|p| super::count_files(p)).sum();
        let title = if s.title.is_empty() {
            s.id.clone()
        } else {
            s.title.clone()
        };
        self.delete = Some(super::Delete {
            selected: 1,
            id: s.id.clone(),
            title,
            paths,
            files,
        });
    }

    /// Moves the session files of the open confirm popup to the trash and drops the session from the list
    ///
    /// It checks again that no agent works, because the state can change while the popup is open.
    fn run_delete(&mut self) {
        let Some(d) = self.delete.take() else { return };
        if self.sessions.iter().any(|s| s.id == d.id && s.working()) {
            self.notice = Some(Notice::warn("the session works; delete it when it stops"));
            return;
        }
        match (self.remove)(&d.paths) {
            Ok(()) => {
                let mut sessions = std::mem::take(&mut self.sessions);
                self.sessions = sessions.split_off(self.hot);
                self.hot = 0;
                sessions.retain(|s| s.id != d.id);
                self.sessions.retain(|s| s.id != d.id);
                self.set_sessions(sessions);
                self.notice = Some(Notice::ok(format!("moved {} files to the trash", d.files)));
            }
            Err(e) => self.notice = Some(Notice::error(format!("delete failed: {e}"))),
        }
    }

    /// Runs item `i` of the menu on the selected agent
    fn run_menu(&mut self, i: usize) {
        let Some(a) = self.selected_agent() else {
            self.notice = Some(Notice::info("select an agent first"));
            return;
        };
        let (id, path) = (a.id.clone(), a.path.clone());
        let session = self
            .sel
            .and_then(|s| self.rows.get(s))
            .map(|r| self.sessions[r.node.session()].id.clone());
        match i {
            0 => self.copy_text(&id),
            1 => self.copy_text(&path.display().to_string()),
            2 => self.cmds.push(Cmd::Run(Job::editor(&path))),
            _ => {
                self.resume = Some(session.unwrap_or(id));
            }
        }
    }
}
