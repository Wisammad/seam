<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg">
  <img src="docs/assets/wordmark-light.svg" alt="seam" width="300">
</picture>

**Continue your conversation in another coding agent, or hand it to a teammate.**

<img src="docs/assets/demo.gif" alt="An OpenCode chat continued in Claude Code, then back in OpenCode" width="680">

## Start

Needs [Rust](https://rustup.rs) 1.96 or newer.

```bash
cargo install --git https://github.com/Wisammad/seam seam-cli --locked
seam list
```

## Use it when

**You ran out of usage.** Carry on in another agent:

```bash
seam continue <id> --with codex
```

**A teammate should take over.** They get the chat and your code, unfinished changes included:

```bash
seam share <id>                           # you
seam take <share-id> --with claude_code   # them
```

Anyone with access to the repo can read a shared chat, so check it for secrets first.

**You fixed this before.** Search every agent's chats:

```bash
seam query "login bug"
```

**The chat got too long.** Cut what you don't need:

```bash
seam crop <id>
```

## Works with

Claude Code, Codex, Gemini (Antigravity), OpenCode 2, Cursor, Grok CLI and [more](docs/formats/README.md).

Every command: [docs/usage.md](docs/usage.md). For AI agents: [AGENTS.md](AGENTS.md).

Apache-2.0, see [LICENSE](LICENSE).
