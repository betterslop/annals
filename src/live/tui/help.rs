//! The `?` key table of the list screen

use bs_tui_common::help::{COMMAND_LINE, COMPLETION, Section};

pub const LIST: &[Section<'static>] = &[
    Section {
        title: "Move",
        keys: &[
            ("j k ↑ ↓  ctrl-j ctrl-k", "select row (while typing: not j k)"),
            ("g G  home end", "first / last row"),
            ("ctrl-d ctrl-u", "half a page"),
            ("ctrl-f ctrl-b  pgdn pgup", "a page (pgdn pgup also while typing)"),
            ("wheel, click", "move the selection, select a row and focus the list"),
            ("enter", "open the selected row (also while typing)"),
            (
                "enter, click on ┄ more, show less, a done run",
                "expand or fold that session or run",
            ),
        ],
    },
    Section {
        title: "Conversation",
        keys: &[
            (
                "l →",
                "focus the conversation, on the newest item, with the item pane open (not while typing)",
            ),
            (
                "tab",
                "focus the other pane, also while typing; shift-tab: back to the list",
            ),
            ("h ←  esc  q", "back to the list, closing the item pane"),
            (
                "j k ↑ ↓  ctrl-j ctrl-k  g G  home end",
                "move the item cursor; the item pane follows (ctrl-j ctrl-k and ↑ ↓ also while typing)",
            ),
            ("ctrl-d ctrl-u  ctrl-f ctrl-b  pgdn pgup", "half a page, a page"),
            ("enter", "hide or show the item pane"),
            (
                "\\  n N",
                "search this session: type, then next and previous hit; esc clears",
            ),
            ("click a line", "focus the conversation and open that item"),
            (
                "wheel",
                "over the conversation: move the item cursor; over the item pane: scroll it",
            ),
        ],
    },
    Section {
        title: "Scroll",
        keys: &[(
            "ctrl-e ctrl-y  shift-↓ shift-↑",
            "scroll the item pane, or the conversation when it is closed (shift keys also while typing)",
        )],
    },
    Section {
        title: "Find",
        keys: &[
            (
                "/",
                "search all sessions (words, -not, a | b, \"a b\", /re/; state: phase: type: model: effort: project: run: session: cache: provider: title:)",
            ),
            ("esc", "stop typing; then clear the filter; then back to the overview"),
            ("ctrl-l", "clear the filter and the search, and type"),
        ],
    },
    Section {
        title: "Other",
        keys: &[
            (
                "o ctrl-o",
                "agent menu: copy id, copy transcript path, open in $EDITOR, resume",
            ),
            (
                "ctrl-s",
                "sort picker: start, last, tokens, tool calls, duration, provider, project, model, relevance (only while a text search is on); live sessions stay on top",
            ),
            (
                "ctrl-p",
                "provider picker: all providers or one that has sessions; sets the `provider:` term of the filter",
            ),
            ("D", "delete the session: asks first, then moves its files to the trash"),
            ("? F1", "this help (while typing, only F1)"),
            ("q", "quit"),
            ("ctrl-c", "quit, from anywhere"),
        ],
    },
    Section {
        title: "Typing (filter)",
        keys: &[
            ("← →  home end", "move in the text (also ctrl-b ctrl-f ctrl-a ctrl-e)"),
            ("backspace ctrl-h  delete", "delete the char before / under the cursor"),
            ("ctrl-w ctrl-u", "delete a word, to the start"),
        ],
    },
    COMPLETION,
    COMMAND_LINE,
    Section {
        title: "Menu",
        keys: &[
            ("j k ↑ ↓  ctrl-j ctrl-k", "move"),
            ("enter", "run the selected item"),
            (
                "i p e r",
                "copy id, copy transcript path, open in $EDITOR, resume session",
            ),
            ("esc q", "close"),
        ],
    },
];

pub const DETAIL: &[Section<'static>] = &[
    Section {
        title: "Detail",
        keys: &[
            ("j k ↑ ↓", "scroll a line"),
            ("g G  home end", "top / bottom"),
            ("ctrl-d ctrl-u", "scroll half a page"),
            ("ctrl-f ctrl-b  pgdn pgup  space", "scroll a page (space: down)"),
            ("ctrl-e ctrl-y  shift-↓ shift-↑", "scroll a line"),
            ("wheel", "scroll"),
            ("\\  n N", "search: highlight, next, previous"),
            ("esc", "clear the search, then go back"),
            ("q", "back to the list"),
            ("? F1", "this help (while typing, only F1)"),
            ("ctrl-c", "quit"),
        ],
    },
    Section {
        title: "Typing (search)",
        keys: &[
            ("← →  home end", "move in the text (also ctrl-b ctrl-f ctrl-a ctrl-e)"),
            ("backspace ctrl-h  delete", "delete the char before / under the cursor"),
            ("ctrl-w ctrl-u", "delete a word, to the start"),
            ("↑ ↓  pgup pgdn", "scroll"),
            ("enter", "stop typing and jump to the first match"),
            ("esc", "stop typing; esc again clears"),
            ("ctrl-l", "clear the search, and type"),
        ],
    },
    COMMAND_LINE,
];
