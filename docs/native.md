# What a continued session cannot carry natively

`seam continue <id> --with <harness>` writes the earlier conversation the way the target agent writes its own sessions: its tool names and call shapes, its id formats, its result wording, and the records it keeps around a turn. This page lists what cannot be made native, what seam does instead, and what a resumed agent can still notice. Versions checked: Claude Code 2.1.351, Codex CLI 0.172.0, OpenCode 2.1.4. A copy into OpenCode needs OpenCode 2.x; with 1.x installed it fails and says so.

## Dropped when another agent's session is written

When `continue` or `crop` writes another agent's session into Claude Code, Codex or OpenCode (other targets keep what they can hold):

- **Reasoning**, including reasoning kept in the crop editor. Claude's thinking is signed for Claude, Codex's reasoning is encrypted for OpenAI models, and OpenCode's plain reasoning was written by its own model. No other agent would have produced any of them, so they are dropped, even where the target has a place for plain reasoning text (Codex's reasoning summary).
- **Per-message models, token usage and the source CLI version.** A Claude Code or Codex session written into the agent's own store carries the installed version of the target CLI instead (`claude --version`, `codex --version`), and conversion fails if that CLI cannot be run or answers in another shape (the first word of `TRANSCRIPT_<HARNESS>_RESUME_CMD` is asked, so a wrapper such as `env` fails). With `--out`, no version is written.

## Calls with no exact counterpart

- **Codex code-mode scripts.** Codex 0.172 makes every call through one `exec` tool that runs JavaScript. seam splits a script back into the calls it made (`exec_command`, `apply_patch`) only when the script's arguments are plain literals and its output pairs with them exactly. Anything else (computed arguments, loops, template strings) stays one `exec` call, under that name.
- **Codex tools other agents lack** (`write_stdin`, `web__run`, image and goal tools) keep their own names and results. seam never invents a result for a closer-looking tool.
- **`apply_patch`.** For Claude Code and OpenCode, a patch that only adds files or edits them by hunks found by their text becomes the `Write` and `Edit` calls that make the same change. Deletes, moves, insert-only hunks and hunks placed by a named `@@` anchor stay `apply_patch`.
- **OpenCode directory reads.** Claude Code's and Codex's read tools take files only. A complete listing becomes `ls -1Ap <dir>` with the same entries in `ls` order. A paged or truncated listing stays a read.
- **Refused commands.** A command Codex's policy refused becomes Claude Code's own refusal, `This command requires approval`; Codex's reason text is not kept. That refusal appears in Codex in Codex's refusal shape (`exec_command failed: CreateProcess { message: "Rejected(...)" }`). Any other command that never started (no exit code) is a Codex script error with its text unchanged.
- **Calls on a user turn.** A tool call inside a user message (Claude Code records slash commands that way), and a result there that answers no model call, has no place in OpenCode 2.x or Codex, so a copy into either leaves it out.
- **Claude's Bash `description`.** Claude fills in a short description on almost every Bash call. Calls from other agents have none, and seam does not invent one.

## Session records the target writes for itself

- **Claude Code** records the instruction files it loaded when the session started. seam writes that record from the same files Claude Code would load for the session's directory: the user's `CLAUDE.md`, each `CLAUDE.md` and `.claude/CLAUDE.md` from the outermost directory down, and files they import with `@path` (at most four hops). A project file that imports a file outside the session's directory is refused: Claude Code asks before loading such an import, and seam cannot carry that answer. Claude Code also loads `CLAUDE.local.md` and `.claude/rules`. seam cannot reproduce how it labels those yet, so it refuses to continue into a directory that has them rather than leave them out. Other start-of-session records (environment, git status, skill and MCP listings) are not written. Claude Code adds its own at the resumed turn, so a git status described as taken "at the start of the conversation" shows the current state.
- **Codex** keeps a `world_state` snapshot built from hashes of its internal prompt pieces, and diffs against it on resume. seam cannot compute those hashes. On resume, Codex therefore sends its full setup (base instructions, `AGENTS.md`, environment) at the new turn, as it does for any session it has no snapshot of.

## What a resumed agent can still notice

These came up when real sessions were resumed and asked whether anything looked inconsistent:

- **The other agent's habits.** The earlier turns were written by a different model. It may have skipped steps the target's own instructions require, or retried after a refusal. Agents notice this and call it their own mistake.
- **Tool output from the source agent's environment.** For example, Codex sandbox mount points show up in a recorded `ls -la`. Output is kept as recorded.
- **Codex after resume.** Codex receives its instructions after the earlier turns (see `world_state` above). It reports the earlier calls but says it cannot verify that the same model instance made them. A native Codex session resumed the same way also says it has no recollection beyond the history, but less strongly.
