# OpenCode

OpenCode is an open-source terminal coding agent built by the SST team
([github.com/sst/opencode](https://github.com/sst/opencode)). There is no
published transcript spec; the open-source storage and export code serves as
the spec. This document is grounded in that source (permalinks below), in
seam's parser (`src/harness/opencode.rs`), and in inspection of real local
sessions.

OpenCode 2.x (current) keeps sessions in new tables; the 1.x tables below
are still read for old databases. A database is treated as 2.x when
`session_v2` exists (checked in `sqlite_master`; the old `session` table may
linger beside it and is then ignored):

```
~/.local/share/opencode/opencode.db
│
├─ session_v2       1 row ─ id "ses_…", project_id, parent_id, directory,
│                           title, version, agent, model (JSON {id,
│                           providerID, variant}), cost/tokens, time_created,
│                           time_updated, time_archived
└─ session_message  n rows ─ session_id, type, seq, time_created,
                             time_updated, data (JSON; `id` and `type` live in
                             their columns, not in `data`)
```

Newer 2.x databases (seen in 2.6.7) keep an assistant's `content` in
`session_part` rows (`message_id`, `ordinal`, `data`) and leave the message's
own `content` empty. Parts are read in `ordinal` order, then any inline content.

`type` is `user`, `assistant`, `idle`, `agent-switched`, `model-switched`,
`location-switched`, `synthetic`, `system`, `skill`, `shell`, `compaction`.
Messages are read in `seq` order. Only `user` (`text`, `files`) and
`assistant` (`content`: `text`, `reasoning`, and `tool` parts that carry their
own `state`) are conversation; the rest is dropped (`synthetic` is OpenCode's
own "continue" note, not the user's words), except that an `interrupted`
`idle` after a reply that finished `stop` makes that reply aborted. A `shell` message (a command the
user ran, with its output) is dropped too: Common has no place for a command
the user ran. `load` puts `id` and `type` back, so the native body is the
2.x import document `{info, messages}`.

Tool names and arguments (canonical Claude name first): `Bash` is `shell`
(`command`, `workdir`, `timeout` ms, `background`), `Read` is `read` (`path`),
`Write` is `write`, `Edit` is `edit` (`path`, `oldString`, `newString`,
`replaceAll`), `Grep` is `grep` (`include` is `glob`), plus `glob`,
`webfetch`, `todowrite`. A call whose arguments do not all fit keeps its own
name and arguments. Results: a `read` result `Read file P, lines a-b` then
`N: line` is canonical `N\tline`; a shell command that exits non-zero is still
`completed` in 2.x (content ends in `Exited with code N`, `metadata.exit` is
N) and is canonically an `is_error` result `Exit code N\n<output>`; `status:
error` is a failed tool.

1.x layout:

```
~/.local/share/opencode/opencode.db          (one SQLite DB for everything)
│
├─ session   1 row  ─ id "ses_…", directory, title, version,
│                     time_created, time_archived, model (JSON)
├─ message   n rows ─ session_id, time_created, data (JSON: role, modelID,
│                     finish, tokens, …)
└─ part      m rows ─ message_id, session_id, data (JSON: one typed part)

session ──< message ──< part      reassembled as the `opencode export` shape:
                                  { info, messages: [ { info, parts: […] } ] }
```

## On disk

Everything lives in one SQLite database, managed by Drizzle ORM inside
OpenCode: `$XDG_DATA_HOME/opencode/opencode.db`, defaulting to
`~/.local/share/opencode/opencode.db`. seam resolves the path as
`OPENCODE_DB` env var, then `$XDG_DATA_HOME/opencode/opencode.db`, then the
`~/.local/share` fallback (`OpenCodeStore::default_db`). A sibling `storage/`
directory of per-record JSON files is the pre-SQLite layout; OpenCode migrates
it into the DB on upgrade and seam reads only the DB.

The DB holds more than transcripts (`project`, `todo`, cost/token rollups on
`session`); seam reads three tables. `message.data` and `part.data` are
JSON text columns — the schema is relational only down to the message/part
grain, opaque JSON below that.

Discovery is one query: `session_v2` rows (2.x) or `session` rows (1.x)
where `time_archived IS NULL`, newest first. Since all sessions share the one
file, a store `Ref` is just the session id. Loading a 2.x session reads its
`session_v2` row and its `session_message` rows in `seq` order, as described
above. Loading a 1.x session selects its `message` rows (ordered by
`time_created`, then id) and `part` rows (grouped by message, ordered by id),
and assembles the same `{info, messages: [{info, parts}]}` document that
`opencode export` emits — that export shape, not the raw rows, is seam's
native `Body` for this harness.

## Dissection of a transcript

| Their name | What it is | Maps to |
|---|---|---|
| session | Header row: id (`ses_…`), directory, title, version, created time, model, `parent_id` | `Meta` — id, timestamp, cwd, title, cli_version, model, lineage (`git_branch` is never available) |
| message | One turn: `data` JSON with `role`, plus `modelID`, `finish`, `tokens` on assistant turns | One or more Common `Message`s, `Role::User` / `Role::Assistant` |
| part `text` | Prose; `"synthetic": true` marks harness-injected text | `Block::Text` (synthetic dropped) |
| part `reasoning` | Model thinking | `Block::Thinking` (no signature) |
| part `file` | Attachment as a `data:` URL with a `mime` | `Block::Image` when the mime is `image/*` |
| part `tool` | Whole call lifecycle in one record: `tool`, `callID`, `state {status, input, output/error}` | `Block::ToolUse` + `Block::ToolResult`, paired by `callID` |
| part `step-start` / `step-finish` / `snapshot` / `patch` … | Agent-loop bookkeeping | Dropped from the conversation (kept in the native body) |

Two structural translations do most of the work. First, OpenCode keeps a tool
call and its result in a single `tool` part; seam splits it Anthropic-style
into a `ToolUse` on an assistant message and a `ToolResult` on a following
user message (an error status becomes `is_error: true`; a still
pending/running call emits the use with no result). Second, one OpenCode
assistant message becomes several Common messages, cut at each tool part;
the turn-level `tokens` and `finish` attach to the turn's last assistant
message as `Usage` and `StopReason` (`stop` → `EndTurn`, `length` →
`MaxTokens`, etc.). Lowercase tool names normalize to canonical ones —
`edit` → `Edit` with `filePath`/`oldString`/`newString` renamed to snake_case
— and unknown tools pass through as `Tool::Raw`. Placeholder titles
(`New session - …`) are treated as absent.

A synthetic message record, shaped like the real thing:

```json
{
  "info": {
    "id": "msg_0123abcd", "sessionID": "ses_0123abcd", "role": "assistant",
    "modelID": "claude-opus-4-7", "providerID": "anthropic",
    "finish": "stop", "cost": 0,
    "tokens": { "input": 6, "output": 88, "cache": { "read": 10, "write": 21428 } },
    "time": { "created": 1778834704540, "completed": 1778834704999 }
  },
  "parts": [
    { "type": "step-start" },
    { "type": "reasoning", "text": "The rename is mechanical." },
    { "type": "tool", "tool": "edit", "callID": "call_1",
      "state": { "status": "completed",
                 "input": { "filePath": "/repo/a.rs", "oldString": "old", "newString": "new" },
                 "output": "done" } },
    { "type": "text", "text": "Renamed it." }
  ]
}
```

## Lineage

`session.parent_id` names the session that spawned this one — OpenCode's subagent/task tool
starts a child session with its own row. A non-empty value always becomes a Spawn
`Meta.lineage`; it's a bare column read, so `discover` (one extra `SELECT` column) and `load`
both fill it with no added query. OpenCode has no fork or continue relation that reuses this
column. `from_common` never writes it.

## Caveats

- **Writes go through the CLI, not the DB.** seam opens the database
  read-only. `from_common` always writes the 2.x document: one assistant
  message per canonical assistant message with each tool result folded into
  its tool part (a `completed` state, or `error` when the tool itself failed
  or never returned), `idle` markers (`succeeded` before each later prompt and
  at the end; `interrupted` after an aborted reply, or when the transcript
  ends on a call or a Codex `<turn_aborted>` note), agent `build`, and deterministic `ses_`/`msg_`/
  `call_` ids in OpenCode's shape seeded from the source session id. Edit and
  write results are rendered as OpenCode's own boilerplate (`Edited <path>
  (1 replacement)`, `Wrote file successfully: <path>`, relative to the session
  directory). seam's write path (`local::write`) stamps the target model on
  `info` and every assistant message; `OpenCodeStore::save` writes the
  document as given, so a direct caller supplies the model. `save` writes the
  document to a private temp file and runs `opencode
  session import --standalone [--directory <cwd>] FILE`, which prints
  `Imported session: <id>`; any failure, including `Session already exists`
  (stderr, exit 0), is an error. The target model is the `model` import option
  (`--metadata '{"model":{"id":…,"providerID":…,"variant":…}}'`; the picker passes
  the model you pick) when given, else what OpenCode would use:
  the last document in `opencode debug config` with a `model` (a
  `provider/model` string, or the `{providerID, model, variant}` object
  2.1.4 prints), else the first `recent` entry of `$XDG_STATE_HOME/opencode/
  model.json` (default `~/.local/state`) with its variant; with neither,
  the write fails. Only OpenCode 2.x is written: before any of this, `opencode
  --version` must print `opencode v<version>` (2.x; 1.x prints a bare `1.19.6`),
  else the write fails saying 2.x is needed. 1.x has no `session import` (1.19.6
  offers only `session list` and `session delete`), and its `debug config` prints
  one object, not 2.x's list of documents. The 1.x `opencode import` command is
  not used. 2.x has no slot for images in assistant messages, so those fail the
  conversion.
- **Delete is archive.** `delete` sets `time_archived`; rows remain and the
  session is recoverable from OpenCode's UI. Discovery filters archived rows.
- **Schema drift.** The schema is Drizzle-migrated and moves quickly. seam
  touches only the stable core: `session(id, directory, title, version,
  time_created, time_archived, model, parent_id)`, `message(id, session_id,
  time_created, data)`, `part(id, message_id, session_id, data)` for 1.x, and
  `session_v2` (the same columns plus `project_id`, `agent`, `cost`,
  `tokens_*`, `time_updated`) with `session_message(id, session_id, type, seq,
  time_updated, data)` for 2.x. Channel builds may write
  `opencode-<channel>.db`; only `opencode.db` is discovered.
- **Lossiness in Common.** Bookkeeping and synthetic parts are dropped;
  per-part timestamps collapse to the message's; a tool result shares its
  call's timestamp after a round-trip; `EndTurn`, `StopSequence`, `Aborted`,
  and `Other` stop reasons all re-export as `"stop"` (OpenCode requires a
  finish and has no spelling for the rest). Same-harness round-trips through
  Common are fixpoint-tested, not byte-identical.
- **Hostile input.** A `part` row whose JSON doesn't parse is dropped and the
  message survives; unknown or missing roles are skipped; an absent DB means
  "no sessions", not an error. The import staging file is created
  `create_new` + mode 0600 under a randomized name.

## References

- Drizzle tables `session` / `message` / `part`:
  <https://github.com/sst/opencode/blob/3a90639cb57619a21e59f544b3e8d23ffed56f48/packages/core/src/session/sql.ts>
- Export shape `{info, messages: [{info, parts}]}`:
  <https://github.com/sst/opencode/blob/3a90639cb57619a21e59f544b3e8d23ffed56f48/packages/opencode/src/cli/cmd/export.ts>
- DB filename and channel-suffix logic:
  <https://github.com/sst/opencode/blob/3a90639cb57619a21e59f544b3e8d23ffed56f48/packages/core/src/database/database.ts>
- XDG data-dir resolution:
  <https://github.com/sst/opencode/blob/3a90639cb57619a21e59f544b3e8d23ffed56f48/packages/core/src/global.ts>
- 2.x message and session schema, and the `session import` handler (tag v2.1.4):
  <https://github.com/sst/opencode/blob/68bc26b7da1990ce10ffecfbc1e09eb13aa5d824/packages/schema/src/session-message.ts>
  <https://github.com/sst/opencode/blob/68bc26b7da1990ce10ffecfbc1e09eb13aa5d824/packages/schema/src/session.ts>
  <https://github.com/sst/opencode/blob/68bc26b7da1990ce10ffecfbc1e09eb13aa5d824/packages/cli/src/commands/handlers/session/import.ts>
- Legacy JSON `storage/` tree and its migration:
  <https://github.com/sst/opencode/blob/3a90639cb57619a21e59f544b3e8d23ffed56f48/packages/opencode/src/storage/storage.ts>

Last verified: 2026-12-23 (OpenCode 2.6.7), against src/harness/opencode.rs and real local
sessions. The authoritative mapping is `src/harness/opencode.rs` (codec,
tool-name normalization, SQLite store) with `tests/integration/opencode.rs`
as executable shape examples.
