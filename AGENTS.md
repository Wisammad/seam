# seam, for agents

seam reads the chats coding agents save on this machine, converts them between agents' own formats, and hands them to teammates through git. The [README](README.md) is the short version for people.

## Using seam

| Command | What it does |
|---|---|
| `seam list` | Lists chats across agents, newest first |
| `seam view <id>` | Prints a chat; compact text when piped |
| `seam query "text"` | Searches past chats; add `--tool-output` to include tool results |
| `seam continue <id> --with <agent>` | Copies the chat into another agent's format and opens it there |
| `seam export <id> --out run.json` | Saves a chat as a file; `seam continue ./run.json --with <agent>` loads it |
| `seam share <id> --note "..."` | Pushes the chat and a snapshot of the code to a `seam/<id>` branch on `origin` |
| `seam shared` | Lists what has been shared in this repo |
| `seam take <share-id> --with <agent>` | Puts the shared code in a new worktree and continues the chat there |
| `seam mcp` | Read-only MCP server to list, search and read chats |

`seam` alone, `seam crop <id>` and `seam query` without text are interactive.

- Any unambiguous start of an id works. `seam continue --help` lists the agent names for `--with`.
- `continue` and `take` launch the target agent and take over the terminal. Pass `--no-resume` to only write the chat.
- The original chat is never changed. The target agent must be installed and signed in.
- `share` publishes to everyone who can read the repo. Gitignored files are left out, but secrets that appear in the chat are not. Ask the user before running it.

Every option: [docs/usage.md](docs/usage.md).

## Which agents

- **Read and continue**: Claude Code, Codex, OpenCode, Cursor (CLI and desktop), pi, Campfire, Cowork, Grok CLI, fx, Antigravity
- **Continue through a local gateway**: Grok Bot
- **Read only**: Hermes Agent, Amp, and the online chats of Claude, ChatGPT and Cloud Cowork

Gemini means Antigravity's `agy` CLI (`--with antigravity`). OpenCode 1 can be read; continuing in OpenCode needs version 2.

All 12 directions between Claude Code, Codex, Antigravity and OpenCode were run once in the real apps on 2026-12-23: each reopened the chat, remembered it and kept working. Asked whether they ran the earlier work themselves, some agents notice the chat was imported, most often Antigravity and Codex. What a copy leaves out: [docs/native.md](docs/native.md).

## Working on this repo

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

- `src/harness/<name>.rs` holds one agent's format, `cli/` the `seam` binary, `docs/formats/` a page per format. Update the page when a format changes.
- Saved chats contain markers that still say `txcript` (such as `$txcript_files`). Renaming them breaks chats seam already wrote.
- PR titles follow Conventional Commits (`fix: ...`); CI checks this.
- Adding an agent, releasing, or checking against real chats: follow the matching skill in `.claude/skills/`.

More: [CONTRIBUTING.md](CONTRIBUTING.md), [Rust and JavaScript use](docs/usage.md#rust-crate).
