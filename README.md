<p align="center">
  <img src=".github/assets/banner.png" alt="annals" width="640">
</p>

# annals

Yeah, yeah, yeah: a bunch of utilities do something similar, and this is far from the first. Our approach with `annals` is a lightning-quick, unified view of what your local agents are doing, plus a way to find text in all your local sessions quickly (and we mean QUICKLY).

annals keeps the sessions of Claude Code, Codex, Pi and OpenCode in one local index. Live Claude Code sessions sit at the top of the tree. Your older sessions are below them, ready to search, read and resume, including the one from last Tuesday that you only half remember. Everything stays on your machine.

## Real-time updates

- See all agentic activity in real time
- See all input, tool calls, output and errors
- See metrics from the provider: tokens per second, tokens used and more
- Easily view primary agents, subagents and workflows in a nested tree
- In addition to a clean nested tree, `annals` shows a roll-up summary for each level of nesting: see all activity, filter down to just what one session is doing, or dive right into what a single subagent or workflow is 
doing
- Identify stalled agents that have been waiting for a long time (sooo annoying)
- See added, modified and deleted files along the way

![annals: the tree with working agents, an open conversation, a search and the provider picker](.github/assets/demo.gif)

## Install

```sh
cargo install --locked --git https://github.com/betterslop/annals
```

This installs two programs: `annals` and the MCP server `annals-mcp`.

## Use

```sh
annals                            # open the tree
annals --filter 'state:working'   # open with this filter, typing off
annals --limit 10                 # the newest 10 subagents per session (0 for all)
annals --root DIR                 # read another Claude Code projects folder
annals watch 79accec8             # open on one Claude Code session
```

The first screen draws at once. annals reads new and changed files into the store on a background thread after that.

The tree is session, then workflow run, phase and agent. Each agent row shows its state (a spinner while it works, `✓` done, `✗` error, `○` waiting or stalled), its label, how long it ran, tool and file counts, the cache countdown, the model and effort, the output speed and its last action. Rows use Nerd Font glyphs, so the terminal font must be a Nerd Font. A working agent whose file did not change for 10 minutes is `stalled`.

The pane next to the tree shows the selected agent: model, state, tokens, id and path, then its conversation, newest first. With no row selected it shows an overview of every loaded agent.

The shared keys (`?`, `/`, `:`, `j`/`k`, `Esc`, `q`, `Ctrl-C`) work as the [KEYS.md spec](https://github.com/betterslop/bs-tui-common/blob/main/KEYS.md) says. Press `?` for every key. These are special to annals:

| Key | Does |
|---|---|
| `/` | Search all sessions, also the stored ones. The syntax is in [QUERY.md](https://github.com/betterslop/bs-tui-common/blob/main/QUERY.md) |
| `Enter` | Open the agent's detail screen, also while typing. On a `more` or `show less` row or a done run, expand or fold it |
| `l` `→` | Focus the conversation and open the item pane: one item, formatted |
| `Tab` | Focus the other pane, also while typing |
| `h` `←`, `Esc`, `q` | Back to the tree |
| `\`, `n`, `N` | Search the open session or the detail screen: next and previous match |
| `o`, `Ctrl-O` | Menu: copy the agent id, copy the transcript path, open it in `$EDITOR`, resume the session |
| `Ctrl-S` | Sort: start (the default), last activity, tokens, tool calls, duration, provider, project, model, relevance (with a text search only). Live sessions stay on top |
| `Ctrl-P` | Provider: all, or one that has sessions. It sets the `provider:` term of the filter |
| `D` | Delete the session (not while one of its agents works). A popup asks first; `y` moves the files to the trash |
| `Ctrl-L` | Clear the filter and the search, and type a new filter |

The filter fields are `state:` (`working`, `waiting`, `stalled`, `done`, `error`), `phase:`, `type:`, `model:`, `effort:`, `project:`, `run:`, `session:`, `cache:` (`warm`, `expiring`, `cold`), `provider:` and `title:`.

## Command line

```sh
annals search 'provider:codex redis -draft'
annals list --path ~/src/app
annals show 79accec8                      # an ID prefix is enough
annals resume 79accec8                    # asks before it runs the command
annals export 79accec8 --format markdown  # or text, or json
annals reindex                            # read new and changed files now
annals reindex --full                     # rebuild the store from the files on disk
annals doctor                             # check paths, CLIs and the store
annals paths                              # print the paths in use
```

Every command except `paths` reads new and changed session files into the store first.

The query syntax is the same in the TUI, the CLI and the MCP server. A term matches the text as the list and the preview draw it: the title, the first prompt, the directory and each line of the conversation. `annals search` marks the matches when it writes to a terminal.

`resume` runs the session's own tool: `claude --resume`, `codex resume`, `pi --session` or `opencode --session`. Claude Code subagent rows start with `[agent]`, and `resume` refuses them: resume the parent session instead.

### Let your agent search

```sh
claude mcp add --scope user --transport stdio annals -- annals-mcp   # Claude Code
codex mcp add annals -- annals-mcp                                   # Codex
```

The server gives the agent `search_sessions`, `get_session`, `list_sessions`, `timeline_for_repo` and `get_resume_command`.

### Collect sessions as JSONL

`annals collect -o ./sessions` copies whole Claude Code, Codex and OpenCode sessions into one JSONL file per session. It includes tool calls, tool output, the model and token counts. Add `--dry-run` to see the list first. It asks before it writes. It removes the secrets it can recognize, such as API keys and private keys, but only on a best-effort basis. Read the files before you share them.

## Config and paths

Nothing is required. `annals paths` prints the paths in use.

| What | Where |
|---|---|
| Config (optional) | `$XDG_CONFIG_HOME/annals/config.toml`, else `~/.config/annals/config.toml` |
| Store | `$XDG_DATA_HOME/annals/store.db`, else `~/.local/share/annals/store.db` |
| Claude Code projects | `--root` (tree only), else `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects` |
| Codex sessions | `$CODEX_HOME/sessions`, else `~/.codex/sessions` |
| Pi sessions | `~/.pi/agent/sessions` |
| OpenCode database | `$XDG_DATA_HOME/opencode/opencode.db`, else `~/.local/share/opencode/opencode.db` |

The config takes `[providers.<name>]` (`claude`, `codex`, `pi`, `opencode`) with `enabled` and `paths`, and `[search]` with `default_limit` (25) and `prefer_current_repo` (true).

Other settings: `ANNALS_LOG` appends debug lines to the file it names. `TUI_THEME` (`dark` or `light`) skips the background detection. `EDITOR` is used by the menu's "open in `$EDITOR`" item.

The store is a cache. You can delete it at any time. It keeps sessions whose files are gone, so they stay searchable. Claude Code deletes old transcripts after 30 days by default. `annals reindex --full` rebuilds the store from the files on disk and drops the missing ones.

The format of the Claude Code files is internal and can change in any release. [FORMAT.md](FORMAT.md) records what annals reads and the version it was checked against. Transcripts can hold secrets from tool output. annals shows them on your screen only and sends nothing over the network.

## Build from source

Needs Rust 1.94 or later.

```sh
cargo build --release
cargo test
```

## Credits

annals grew out of [sessiongrep](https://github.com/braincompany/sessiongrep)
by Brain Co. (Nisarg Patel and contributors), which did the hard part first:
the first index, the session parsers, the ranking and the MCP server all came
from there. annals adds OpenCode support, a new query language, a new TUI, the
live view of running agents, and a shorter name. Both projects are licensed
under Apache 2.0; see [LICENSE](LICENSE). The syntax grammars and themes in
`assets/` keep their own licenses, next to the files.

## License

Apache 2.0. See [LICENSE](LICENSE).

<br>
<br>

<table align="center">
  <tr>
    <td valign="middle"><a href="https://github.com/betterslop"><img src=".github/assets/betterslop.png" alt="Better Slop Industries" width="60" align="left"></a></td>
    <td valign="middle"><small>Another quality project from <a href="https://github.com/betterslop">Better Slop Industries</a><br>
    See our other work on <a href="https://github.com/betterslop">GitHub</a></small></td>
  </tr>
</table>
