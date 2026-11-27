# Claude Code transcript format

Notes on the files Claude Code writes under `~/.claude/projects/`. The format
has no public documentation and can change in any release. The parser must
skip what it does not know.

Checked against Claude Code `2.1.322` (the newest `version` value). Older
files from `2.1.293` to `2.1.319` were also read. Counts below come from
239 session files, 472 plain agent files and one workflow run.

## Layout

Under `<root>/<project>/`. The project folder name is the cwd with `/` and `.`
changed to `-`.

| Path | What |
|---|---|
| `<session>.jsonl` | The main session transcript |
| `<session>/subagents/agent-<id>.jsonl` | A plain `Agent` subagent |
| `<session>/subagents/agent-<id>.meta.json` | Meta of that agent |
| `<session>/subagents/workflows/<run>/journal.jsonl` | One workflow run |
| `<session>/subagents/workflows/<run>/agent-<id>.jsonl` and `.meta.json` | One workflow agent |
| `<session>/workflows/scripts/<name>-<run>.js` | The workflow script |

- `<id>` is `a` and 16 hex characters (17 characters).
- `<run>` looks like `wf_` and a short hex id. The script file name ends with
  `-<run>.js`.
- Other files exist (`tool-results/`, `*.output`). The tool does not read them.
- All `.jsonl` files are append-only. One JSON object per line.

## Transcript rows (agent and session files)

Rows with a message (`user`, `assistant`, `attachment`) have `type`,
`timestamp`, `uuid`, `parentUuid`, `sessionId`, `cwd`, `gitBranch`, `version`
and `isSidechain`. Agent rows also have `agentId`. The `api-request*` rows
have `type`, `sessionId`, `timestamp` and `version`, and no `uuid` or `cwd`.

Row types in agent files: `user`, `assistant`, `attachment`, `api-request`,
`api-request-blob`, `api-request-shape`.

| Field | Use |
|---|---|
| `assistant.message.model` | Model name |
| `assistant.message.usage` | `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`. The tool keeps the four apart |
| `assistant.message.usage.cache_creation` | `ephemeral_5m_input_tokens`, `ephemeral_1h_input_tokens`. A row with the first above 0 wrote a 5-minute cache entry, with the second above 0 a 1-hour entry. Both 0 is a cache read: the TTL stays what the last write used. The object can be missing |
| `assistant.timestamp` | Time of the API response. The tool uses the newest as `last_call` only when the file has no `api-request` rows |
| `api-request.timestamp` | Time the model request started. The tool keeps the newest as `last_call`. The cache lifetime counts from the start of the request that writes or reads the entry, and every hit refreshes it |
| `api-request.params.output_config.effort` | Effort of the request, for example `medium` or `xhigh`. The tool keeps the value of the newest `api-request` row. A newer row without it clears it (unknown). The meta `effort` is the launch request and is not used |
| `api-request.cacheControl[].value.ttl` | `1h` for a 1-hour cache entry, missing for the default 5-minute one. `cache_ttl` is 3600 s when any entry of the latest row with entries has `1h`, else 300 s. Without `cacheControl` the usage rule above applies |
| `assistant.message.id` | One row per content block shares the id and repeats the usage. Count usage once per id (last row) |
| speed (derived) | A message pairs with the newest `api-request` row before its first assistant row. Its sample is the final `usage.output_tokens` (last row of the id) over the time from that request to the last assistant row of the id. Pairs under 0.5 s or under 20 output tokens give no sample, and so does a message with no request before it. The tool keeps the last 20 samples per agent. The time includes the wait for the first token, so the value is a lower bound of the pure generation speed |
| `assistant.message.stop_reason` | `tool_use`, `end_turn` or null |
| `assistant.message.content[]` | Items: `text`, `thinking`, `tool_use` |
| `tool_use.name`, `.id`, `.input` | `input.file_path` for `Edit`, `Write`, `NotebookEdit`; `input.command` for `Bash` |
| `user.message.content[]` | `tool_result` items (`tool_use_id`, `is_error`, `content`: a string or `text` items). Can also be a plain string or `text` items (a prompt) |
| `user.toolEndsTurn` | `true` on the row that ends the agent (see "Done signal") |

The item pane reads these shapes from the transcript file by id:

| Item | Rows |
|---|---|
| Tool call | `assistant` row whose `content[]` has `tool_use` with the id: `name`, `input`; `timestamp` is the call time |
| Tool result | `user` row whose `content[]` has `tool_result` with `tool_use_id` = the id: `content` (a string, or items with `text`; other items show as `[type]`), `is_error`, row `timestamp` (the duration is result minus call). A failed Bash starts with `Exit code N` |
| Read output | lines as `<spaces>N→text` or `N<TAB>text` |
| Prompt | `user` row with this `uuid`: `message.content` (string, or the first `text` item) |
| Reply | `assistant` row with this `uuid`: its `text` items |

Extra row types in the session file: `queue-operation`, `last-prompt`,
`ai-title`, `custom-title`, `agent-name`, `system`, `mode`,
`permission-mode`, `file-history-snapshot` and others. The tool ignores all of
them except those in the next table.

### Session file

| Row | Fields used |
|---|---|
| `user` with `origin.kind` = `human` | The prompt: `message.content`. The first one gives the title when there is no title row |
| `ai-title` | `aiTitle` |
| `custom-title` | `customTitle` (wins over `aiTitle`) |
| `assistant` with an `Agent` `tool_use` | `input`: `description`, `prompt`, `subagent_type`, `model`, `effort`, `run_in_background` |
| `user` with `toolUseResult` for a background `Agent` | `toolUseResult`: `agentId`, `description`, `status` (`async_launched`), `outputFile` |
| `queue-operation` with `operation` = `enqueue` | `content` is a `<task-notification>` text. See "Done signal" |

`user` rows with `origin.kind` = `task-notification` also hold a
notification text. They repeat what the `enqueue` row says (80 rows, 79
`completed`, 1 `failed`). `runId` in `origin` is a delivery id, not a
workflow run id.

The main session file is parsed like an agent transcript (same rows, usage
counted once per message id). It has no done mark. Its state comes from the
activity (see "Activity").

## Meta files

`agent-<id>.meta.json` is one JSON object.

| Field | Plain agent | Workflow agent |
|---|---|---|
| `agentType` | `build`, `general-purpose`, `Explore`, `review`, ... | `workflow-subagent` |
| `description` | Label | Label |
| `toolUseId` | The `Agent` call in the parent. Always set | Not set |
| `requestShape` | `background` (426) or `foreground` (46) | `foreground` |
| `workflowPhase` | Not set | Phase title |
| `spawnDepth` | `1`, or `2` for foreground agents. Not read | `1` |
| `model` | Set in 335 | Not set |
| `pickedEffortModel` | Set in 263 | Set |
| `effort`, `launchedWithDefaults`, `isBuiltIn`, `requestNonInteractive` | Sometimes | Sometimes |
| `parentAgentId` | Set on the 46 foreground agents. The id of the subagent that started it (17 characters, no `agent-` prefix). The tree shows the agent under that agent when it is an agent of the same session | Not set |
| `finished` | `true` when done. Absent while running | Not set |

## Workflow files

`journal.jsonl` rows:

| `type` | Fields |
|---|---|
| `launched` | none |
| `started` | `key`, `agentId`, `label`, `phase` |
| `result` | `key`, `agentId`, `result`, `toolsUsed`, `remoteControlDeviceReport` |

- `result` is the agent's return value. It is an object when the agent had a
  schema (in the sample).
- A `started` row with no `result` row means the agent is not done. Its state
  comes from the activity of its transcript (see "Activity").
- No row marks the end of a run.

The script starts with `export const meta = { name: '...', description:
'...', phases: [ { title: '...', detail: '...' }, ... ] }`. `title` of a phase
equals `phase` in the journal and `workflowPhase` in the agent meta.

## Activity

The tool reads the conversation rows of a transcript (`user` and `assistant`;
`attachment`, `api-request*`, `queue-operation` and the other types do not
count) and keeps the last state:

| Last conversation row | Activity |
|---|---|
| `assistant` with a `tool_use` | `Tool`: the tool runs until a `tool_result` has its id |
| `user` with a `tool_result` for the last pending id, or a prompt (text) | `Thinking`: the reply is due |
| `assistant` with `stop_reason: end_turn`, or with `text` and no `tool_use` | `Waiting` |
| `assistant` with only `thinking` items | `Thinking` |

Rules, best first:

1. A done signal (see below) or a journal `result` row: `done`. A parent
   notification with `killed` or `failed`: `error`.
2. `Waiting` on the main session: `waiting`. A plain or workflow agent never
   waits: its text-only reply counts as work.
3. `Tool` or `Thinking` (or no row yet): `working`, or `stalled` when the file
   did not change for 10 minutes. A `working` agent is checked again every 10
   seconds, so the stall shows with no file event.

The row shows the spinner while `working`, `thinking` as the action for
`Thinking`, and the time since the last row as `ago`.

## Done signal for a plain agent

Evidence, 472 plain agents:

| Signal | Result |
|---|---|
| `meta.finished` is `true` | 433 agents. All 433 also have a `toolEndsTurn` row. Never set on a running agent |
| A `user` row with `toolEndsTurn: true`, the last row of the file | 455 agents (453 as the last row). The row holds the `tool_result` of a `SubagentHandback` call |
| Parent `queue-operation` `enqueue` with `<task-id>` = agent id | 424 of 426 background agents. `<status>` is `completed` (420) or `killed` (4) |
| Last `assistant` `stop_reason` = `end_turn` | 11 agents with no `toolEndsTurn` row, all `completed` in the parent |
| Last `assistant` `stop_reason` = `tool_use` | Not a signal. 356 finished agents end with it |

A background agent can be resumed after it stops: the parent sends it a
message and Claude Code continues the same `agent-<id>.jsonl`. The file can
then hold several `toolEndsTurn` rows, and `meta.finished` and the parent
notification can be older than the last work. A done signal counts only when
no newer conversation row (`user` or `assistant`) follows it. A `toolEndsTurn`
row ends a run, and the next conversation row starts the next one.

Rules, best first:

1. `meta.finished == true`: done, unless the transcript has a conversation
   row newer than the mtime of the meta file.
2. Else the last conversation row is a `user` row with `toolEndsTurn: true`:
   done. This covers files from
   `2.1.293` and some from `2.1.302`, `2.1.319` and `2.1.322` that lack
   `finished`.
3. Else the last conversation row is an `assistant` row with
   `stop_reason: end_turn`: done.
4. Else a parent `enqueue` notification with this agent id and `status`
   `killed` or `failed`: stopped (not done). `completed` also means done.
   The notification counts only when its `timestamp` is not older than the
   last conversation row.
5. Else the agent is `working`, or `stalled` after 10 minutes with no file
   change (see "Activity").

Notification text in `enqueue.content`:

```
<task-notification>
<task-id>AGENT_ID</task-id>
<tool-use-id>TOOL_USE_ID</tool-use-id>
<output-file>PATH</output-file>
<status>completed</status>
<summary>...</summary>
<result>...</result>
<usage>...</usage>
</task-notification>
```

- `task-id` has 17 characters for an agent and 9 for a shell task. Match on
  17 characters or on a known agent id.
- `task-id` matches an agent id in all 506 agent notifications. `tool-use-id`
  equals `meta.toolUseId` in 479 of them.
- Foreground agents (46) have no parent row, no notification and no
  `async_launched` result. Their `toolUseId` is in no session file. They are
  spawned by another agent (`parentAgentId`). Only the file and `meta.json`
  tell their state.

## Unknowns

- No workflow end signal. Only one workflow run exists, and its journal ends
  while the last agent runs. Use "no agent runs" as the end.
- `meta.finished` and `SubagentHandback` are internal. `SubagentHandback` is
  the handback tool of these agent types. An agent without it may end with
  `end_turn` only.
- A `killed` agent has no `finished` and no `toolEndsTurn` row. 2 background
  agents have no notification, and their state is unknown (probably still
  running when read).
- `journal.jsonl` `result` can be any JSON value. Only objects were seen.
- The `version` field is missing on `api-request-blob` rows.
