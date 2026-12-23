<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg">
  <img src="docs/assets/wordmark-light.svg" alt="seam" width="300">
</picture>

**Continue your conversation in another coding agent, or hand it to a teammate.**

seam reads the chats your coding agents save on your machine and lets you pick them up somewhere else.

- Move a chat between Claude Code, Codex, Gemini (Antigravity), OpenCode and others, in any direction. The original chat is kept.
- Hand a teammate the chat and the exact state of the code. It only needs git, no server.
- Search, read and trim past chats from every agent in one place.

<img src="docs/assets/demo.gif" alt="An OpenCode chat continued in Claude Code and then back in OpenCode; both agents are asked whether they ran the work themselves" width="680">

## Start

Needs Rust 1.96 or newer.

```bash
cargo install --git https://github.com/Wisammad/seam seam-cli --locked
seam list
seam continue <session-id> --with codex
```

Any unambiguous start of the id works. The agent you continue in must be installed and signed in. `seam continue --help` lists every agent's name for `--with`.

## What it does

| Command | What it does |
|---|---|
| `seam` | Paste the resume command an agent printed, then pick the agent, model and effort to continue in |
| `seam list` | Lists your chats across agents, newest first |
| `seam continue <id> --with <agent>` | Copies the chat into another agent's own format and opens it there |
| `seam query "text"` | Searches past chats; without text, opens a picker |
| `seam view <id>` | Reads a chat in the terminal |
| `seam crop <id>` | Removes or edits messages and saves the result as a new chat |
| `seam export <id> --out run.json` | Saves a chat as a file you can move to another machine |
| `seam share <id>` | Pushes the chat and a snapshot of your code to a `seam/<id>` branch on `origin` |
| `seam shared` | Lists what has been shared in this repo |
| `seam take <id> --with <agent>` | Puts the shared code in a new folder and continues the chat there |
| `seam mcp` | Lets an AI agent list, search and read your past chats (read-only) |

## Use cases

**Out of usage halfway through a task.** Continue the same chat in another agent:

```bash
seam continue <session-id> --with codex
```

**Hand unfinished work to a teammate.** Uncommitted and new files go along, and your own files are left alone:

```bash
seam share <session-id> --note "login bug"   # you
seam take <share-id> --with claude_code      # them, inside their clone of the repo
```

Anyone who can read the repo can read the shared chat. Gitignored files such as `.env` are not copied, but anything secret that appears in the chat is.

**Find how you fixed something.** Search every agent's chats at once, then read the one you want:

```bash
seam query "relay bug"
seam view <session-id>
```

**A chat got too long.** Cut the parts that no longer matter and continue from the shorter copy:

```bash
seam crop <session-id>
```

**Move a chat to another machine.** Bring the project files separately:

```bash
seam export <session-id> --out run.json
seam continue ./run.json --with claude_code   # on the other machine
```

## Works with

- **Read and continue**: Claude Code, Codex, OpenCode, Cursor (CLI and desktop), pi, Campfire, Cowork, Grok CLI, fx, Antigravity
- **Continue through a local gateway**: Grok Bot
- **Read only**: Hermes Agent, Amp, and the online chats of Claude, ChatGPT and Cloud Cowork

All 12 directions between Claude Code, Codex, Gemini (through Antigravity's `agy`) and OpenCode were tested in the real apps: each one reopened the chat, remembered it and kept working. Continuing in OpenCode needs version 2.

Ask the new agent "were you spoofed or did you run it all yourself?", as in the recording. Most say they ran it; some notice the chat was imported, most often in Gemini and Codex.

The messages and tool calls carry over. Some things can't, such as the first model's private reasoning: see [what a copy leaves out](docs/native.md).

## More

- [Every command and option](docs/usage.md#cli)
- [Each agent's format and limits](docs/formats/README.md)
- Use it in your own code: [Rust](docs/usage.md#rust-crate) or [JavaScript](docs/usage.md#npm-package)
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

Apache-2.0, see [LICENSE](LICENSE).
