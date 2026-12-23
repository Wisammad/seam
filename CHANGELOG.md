# Changelog

All notable changes to seam are recorded here, following
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Fixed

- Read the assistant's side of OpenCode 2.6 chats, which now store it in a `session_part` table. Conversions used to carry only the user's messages.
- Write text tool inputs, such as Codex scripts, as an object when converting to Antigravity. `agy` refused to resume the chat otherwise.
- Read and write the tool names of Antigravity 1.6 (`read_file`, `write_file`, `edit_file`), and read its shell commands whatever their wait time.
- Keep the results of parallel tool calls when converting to OpenCode. A source that records each call in its own assistant message, with each result in its own later user message, used to be written with every call's output empty, because the writer only looked for a result in the very next message; it now looks through the following user messages of the turn.
- Drop the compaction summary from `claude_code` conversions. The `user` line flagged `isCompactSummary` used to become a user prompt that repeated, condensed, the earlier history the file still holds before the `compact_boundary`. It now stays in the native body only.
- Resolve a session id that exists in several stores to the most recently modified copy. `view`, `export`, `continue` and `crop` used to load whichever copy the file system listed first; discovery now breaks start-time ties by file mtime.

### Added

- Add read-side session lineage (`Meta::lineage`): fork/continue/spawn relationships read from
  Codex's `session_meta` (subagent spawns, guardian review, `/fork`), pi/Campfire's
  `parentSession` (`/fork`, `/clone`), OpenCode's `session.parent_id`, and Claude Code
  teammates' `teamName`/`agentName`. Filled at discovery time, not only on load. Writing
  lineage into native formats is not implemented yet.
