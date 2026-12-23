<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg">
  <img src="docs/assets/wordmark-light.svg" alt="seam" width="300">
</picture>

<br>

**Continue your conversation in another coding agent, or hand it to a teammate.**

<img src="docs/assets/agents/claude.svg" width="40" height="40" alt="Claude Code" title="Claude Code"> &nbsp;&nbsp; <img src="docs/assets/agents/codex.svg" width="40" height="40" alt="Codex" title="Codex"> &nbsp;&nbsp; <img src="docs/assets/agents/gemini.svg" width="40" height="40" alt="Gemini (Antigravity)" title="Gemini (Antigravity)"> &nbsp;&nbsp; <img src="docs/assets/agents/opencode.svg" width="40" height="40" alt="OpenCode 2" title="OpenCode 2"> &nbsp;&nbsp; <img src="docs/assets/agents/cursor.svg" width="40" height="40" alt="Cursor" title="Cursor"> &nbsp;&nbsp; <img src="docs/assets/agents/grok.svg" width="40" height="40" alt="Grok CLI" title="Grok CLI"> &nbsp;&nbsp; [+ more](docs/formats/README.md)

<img src="docs/assets/demo.gif" alt="An OpenCode chat continued in Claude Code, then back in OpenCode" width="680">

</div>

## Start

Needs [Rust](https://rustup.rs) 1.96 or newer.

```bash
cargo install --git https://github.com/Wisammad/seam seam-cli --locked
seam list
```

## Use it when

<table>
<tr>
<td width="50%" valign="top">

**You ran out of usage**

<img src="docs/assets/continue.svg" width="360" alt="A chat moves from Claude Code to Codex">

```bash
seam continue <id> --with codex
```

</td>
<td width="50%" valign="top">

**A teammate should take over**

<img src="docs/assets/handoff.svg" width="360" alt="A chat and its code go from you to a teammate">

```bash
seam share <id>
seam take <share-id> --with codex
```

</td>
</tr>
<tr>
<td width="50%" valign="top">

**You fixed this before**

<img src="docs/assets/search.svg" width="360" alt="One search across the chats of every agent">

```bash
seam query "login bug"
```

</td>
<td width="50%" valign="top">

**The chat got too long**

<img src="docs/assets/crop.svg" width="360" alt="A long chat is cut down to the parts that matter">

```bash
seam crop <id>
```

</td>
</tr>
</table>

> [!WARNING]
> Anyone with access to the repo can read a shared chat. Check it for secrets first.

[Every command](docs/usage.md) · [For AI agents](AGENTS.md) · [Apache-2.0](LICENSE)
