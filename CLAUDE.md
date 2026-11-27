# annals

A TUI, CLI and MCP server for coding-agent sessions (Claude Code, Codex, Pi,
OpenCode). One tree shows the hot Claude Code sessions live, with their
subagents and workflows, and every other session from one local SQLite store.
The CLI and the MCP server read the same store. One crate, package `annals`,
bins `annals` and `annals-mcp`. Rust (edition 2024, MSRV 1.94), Apache-2.0.
Fork of [sessiongrep](https://github.com/braincompany/sessiongrep) by Brain Co.
Repo: https://github.com/betterslop/annals

## Files

| Path | Holds |
| --- | --- |
| `src/main.rs` | `annals` binary entry; `term::main(cli::run)` |
| `src/lib.rs` | Library: `collect`, `config`, `core`, `ingest`, `models`, `providers`, `sessions`, `store`, `timeline`, `util` |
| `src/cli.rs` | clap commands and the tree flags (`--root --filter --limit`). No subcommand or `tui` opens the tree, `watch <id>` opens it on one session. `reindex [--full]`, `doctor` and `paths` work on the store. |
| `src/app.rs` | Main loop: input, watcher and store events, the background ingest after the first draw, `AppAction`, `ANNALS_LOG` |
| `src/core/` | Shared session model. `adapters/` turn the files of each provider (`claude`, `codex`, `pi`, `opencode`) into `event`s; `reduce` folds events into transcripts and items; `model` holds `Session`, `Agent`, `State`, `Tokens`; `layout` places a file in its project and session |
| `src/ingest.rs` | Reads new and changed session files into the store: `Roots`, `Queue`, `catch_up`, the worker thread, `HOT_WINDOW` |
| `src/store/` | SQLite store of nodes and items with full-text search. `schema.rs` (version in `user_version`; a new version drops and recreates the tables), `read.rs`, `write.rs` |
| `src/sessions.rs` | Store nodes as `SessionRecord`s for the CLI and MCP: lookup by id, list, search, transcripts |
| `src/live/` | Hot Claude Code sessions: `scan` (root, grouping into sessions, runs and agents, `NOT_DONE_WINDOW`), `parse` (journal, meta, script meta, state rules), `watch` (`notify` watcher), `manager` (which sessions stay hot), `model` (re-exports `core::model`) |
| `src/live/tui/mod.rs` | `App` state, filter fields and values, tick, editor and clipboard |
| `src/live/tui/cold.rs` | Stored sessions below the hot ones: pages, items, the `/` search, the sort and provider pickers |
| `src/live/tui/draw.rs`, `keys.rs`, `help.rs` | Tree and summary drawing, keys, menu and mouse, the `?` tables |
| `src/live/tui/detail.rs` | Detail pager and `\` search |
| `src/live/tui/item.rs`, `format.rs` | Item pane: transcript lookup by id, cache, the formatters |
| `src/live/tui/syntax.rs`, `build.rs`, `assets/` | Syntax colors for code in the item pane (syntect). `build.rs` packs the grammars and `assets/syntaxes` into a dump; `assets/themes` has the Monokai Extended themes. Copied from qf, with their licenses |
| `src/live/tui/tests.rs` | Tree model and `TestBackend` render tests |
| `src/mcp.rs` | `annals-mcp` binary: stdio MCP server, 5 tools |
| `src/providers/opencode.rs` | Read-only access to the OpenCode database, for the store adapter and `collect` |
| `src/collect.rs` | `annals collect`: full-session JSONL dump with secret redaction (Claude, Codex, OpenCode only) |
| `src/config.rs` | `$XDG_CONFIG_HOME/annals/config.toml`, default paths, `CODEX_HOME`, the store path |
| `src/util.rs` | Query glue (`FIELDS`, `parse_store_query`), session cells, snippets, match marking, resume commands, path helpers |
| `src/timeline.rs` | Per-repo timeline for the MCP tool |
| `src/models.rs` | Shared types (`Provider`, `SessionRecord`, `SearchFilters`, ...) |
| `FORMAT.md` | The Claude Code file format, the version it was checked against, unknowns |
| `testdata/` | Synthetic fixtures (no real transcript text) |
| `rustfmt.toml` | `max_width = 120` |
| `dist-workspace.toml` | cargo-dist release config |
| `.github/workflows/ci.yml`, `release.yml` | CI; cargo-dist release (generated, do not edit by hand) |
| `.github/assets/` | `banner.png` (README top), `demo.gif` (README demo) and `betterslop.png` (footer logo) |
| `demo/` | Git-ignored, local only. The README demo: `make-data.py` writes synthetic sessions with times relative to now, `demo.tape` is the VHS script, `record.sh` builds and records `demo.gif`. Needs `vhs` and Hack Nerd Font Mono 3.4 or later (the provider glyphs) |

Tests are unit tests inside the source files (`#[cfg(test)]`). There is no `tests/` folder.

## Build, test, lint

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI adds `--locked`. `bs-tui-common` is a git dependency on
`https://github.com/betterslop/bs-tui-common`. A local `[patch]` can point it
at a checkout; then `Cargo.lock` records a path package. Before you commit
`Cargo.lock`, regenerate it without the patch, or `cargo build --locked` fails
in a clean clone.

## Run by hand

Build first (`cargo build --release`) and run `target/release/annals`, not an
older `annals` on PATH. To keep the real store and `~/.claude` out of a test,
set `XDG_DATA_HOME` and `XDG_CONFIG_HOME` to a temp folder, point the config's
provider paths at `testdata/projects`, and pass `--root` with a copy of it.

```sh
tmux new-session -d -s t -x 120 -y 30 "target/release/annals; sleep 30"
tmux send-keys -t t Tab        # focus the other pane
tmux capture-pane -t t -p      # add -e to see colors
```

tmux sends two fast `Esc` presses as one Alt-Esc. Pause between them.

## Shared look and keys

Follows the bs-tui-common specs:
[KEYS.md](https://github.com/betterslop/bs-tui-common/blob/main/KEYS.md),
[LOOK.md](https://github.com/betterslop/bs-tui-common/blob/main/LOOK.md),
[QUERY.md](https://github.com/betterslop/bs-tui-common/blob/main/QUERY.md).
Change a shared behavior in the spec and the crate first, not here. Use the
shared modules; do not write a local copy.

## Gotchas

- `Tab` moves the focus between the tree and the conversation, also while the
  filter types (`keys.rs`, `handle_key`). A popup, menu or `:` line takes `Tab`
  first.
- Provider filter (`Ctrl-P` opens the shared `picker`, `open_provider` in `live/tui/cold.rs`): `all providers` and each provider of the store (`Store::providers`) and of the loaded sessions. `Enter` rewrites the `/` filter text: it drops the `provider:` terms and adds `provider:<name>`, so search, highlights, `Ctrl-L` and the status line need no extra state. An open completion popup takes `Ctrl-P` first.
- Sort (`Ctrl-S` opens the shared `picker`, `Sort` in `live/tui/cold.rs`): start, last, tokens, tool calls, duration,
  provider, project, model, relevance (listed only with a text term). Numbers sort largest first, names A-Z, ties by
  newest start. Tool calls and duration, and the provider, project (folder name of `cwd`, else `project`) and model, use
  the root node. The hot sessions sort in memory
  (`App::sort_hot`), the stored ones in SQL (`Store::sessions_page` with `store::Order`), and `read_found` sorts the
  search answer the same way, so paging and search agree. Only the start order puts the current project first (the
  scan order, kept in `App.base`). Last and tokens use the whole session (every node). Relevance is the summed bm25 of
  the best item per text term (`Store::session_scores`); it needs a text term, and clearing the filter returns to start.
  There is no `:sort`: the `:` line has no tool commands here.
- Startup: the first frame draws before the store updates. The ingest runs on
  a thread with its own `Store` (`ingest::spawn`) after that draw. Do not move
  it before the first draw.
- Hot sessions are Claude Code only (`src/live/`). Every provider reaches the
  tree, the CLI and the MCP server through the store. Claude transcript rows
  are parsed once, in `core/adapters/claude.rs`; `live/parse.rs` adds the
  journal, meta and state rules.
- The Claude Code format is internal to Claude Code and can change in any
  release. Parse with `serde_json::Value`, take known fields, skip the rest.
  Update `FORMAT.md` with the version you checked.
- Read-only. Never write under `~/.claude` or to provider databases. The one
  exception is `D`: after a `y` in its popup it moves
  `<project>/<id>.jsonl` and `<project>/<id>/` to the system trash. It refuses
  a session where an agent works. The `App.remove` field does the move, so tests replace it.
- The store and config are under `annals/` (`$XDG_DATA_HOME/annals/store.db`).
  `reindex --full` deletes the store and its `-wal` and `-shm` files, then
  reads every file again.
- "Resume session" (`r` in the `o` menu) is in-process: `app::run` returns
  `AppAction::Resume` and `cli::run_tui` runs the resume after the terminal is
  restored.
- `resume` supports Claude, Codex, Pi and OpenCode. `resume` refuses `[agent]`
  subagent rows.
- The tables in `live/tui/help.rs` must match the keys in `keys.rs`.
- A text term matches the cells in `util::session_cells`, never the raw
  transcript or `repo_root`. Do not match or highlight with substrings.
- Query fields are `util::FIELDS`: `state`, `phase`, `type`, `model`,
  `project`, `run`, `session`, `cache`, `effort`, `provider`, `title`. A new
  field needs the MCP tool descriptions too.
- `collect` refuses to run without a terminal unless `--yes` is given.
  Redaction is best effort. Never claim more in docs.
- Transcripts can hold secrets. Never copy transcript text into fixtures,
  docs or logs.

## README

Keep it short, plain and humble, and true to the code: say what annals does,
with no backstory. Check every key, flag and path against the source. Keep the
banner, the Credits section and the footer unchanged. After a change to the
tree, the keys or the look, run `demo/record.sh` (if you have the local
`demo/` folder) to record `demo.gif` again, and check its frames. Demo data
must stay synthetic.
