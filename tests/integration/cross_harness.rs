#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Cross-harness conversion preserves block-level conversation content while
//! allowing harness-specific grouping and metadata differences.

use chrono::{DateTime, Utc};
use txcript::common;
use txcript::harness::{
    amp, antigravity, campfire, claude_code, codex, cowork, cursor, cursor_desktop, fx, grok,
    grok_bot, hermes, opencode, pi, simple,
};
use txcript::{Codec, Common, Transcript, convert};

fn ts(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// A flat, grouping-independent fingerprint of the conversation: one line per
/// block, in order, role-tagged, with call ids numbered by first use. Stable
/// across harnesses that split, merge or re-mint ids. `blind_edit_results`
/// hides an edit's result text, which Codex replaces with the `{}` `apply_patch`
/// prints.
fn signature(t: &Transcript<Common>, blind_edit_results: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut ids = std::collections::HashMap::new();
    let mut edits = std::collections::HashSet::new();
    let mut renumber = |id: &str| {
        let next = ids.len() + 1;
        ids.entry(id.to_string()).or_insert(next).to_string()
    };
    for msg in &t.body {
        let role = match msg.role {
            common::Role::User => "user",
            common::Role::Assistant => "assistant",
        };
        for block in &msg.content {
            let desc = match block {
                common::Block::Text { text } => format!("text:{text}"),
                common::Block::Thinking { text, .. } => format!("thinking:{text}"),
                common::Block::ToolUse { id, tool } => {
                    if matches!(tool, common::Tool::Edit { .. }) {
                        edits.insert(id.clone());
                    }
                    let id = renumber(id);
                    match tool {
                        common::Tool::Edit {
                            file_path,
                            old_string,
                            new_string,
                            ..
                        } => {
                            format!("use:{id}:Edit:{file_path}:{old_string}->{new_string}")
                        }
                        common::Tool::Bash { command, .. } => format!("use:{id}:Bash:{command}"),
                        common::Tool::Raw { tool_name, .. } => format!("use:{id}:Raw:{tool_name}"),
                        other => format!("use:{id}:{other:?}"),
                    }
                }
                common::Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let text = match content {
                        _ if blind_edit_results && edits.contains(tool_use_id) => String::new(),
                        common::ToolOutput::Text(s) => s.clone(),
                        common::ToolOutput::Json(v) => v.to_string(),
                    };
                    format!("result:{}:{is_error}:{text}", renumber(tool_use_id))
                }
                common::Block::Image { source } => format!("image:{}", source.media_type),
                common::Block::Artifact { artifact } => {
                    format!("artifact:{}:{}", artifact.id, artifact.display_text())
                }
            };
            out.push(format!("{role}/{desc}"));
        }
    }
    out
}

/// Single-block-per-turn so every harness's grouping agrees: a user ask, an
/// assistant Edit, the tool result, and a closing line.
fn sample() -> Transcript<Common> {
    let meta = common::Meta {
        id: "x1".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: None,
        title: Some("Cross".into()),
        cli_version: None,
        model: Some("claude-opus-4-8".into()),
        lineage: None,
    };
    let model = || Some("claude-opus-4-8".to_string());
    let body = vec![
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::Text {
                text: "fix the bug".into(),
            }],
            timestamp: ts("2026-01-02T03:04:06.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::ToolUse {
                id: "call_0123456789abcdef01234567".into(),
                tool: common::Tool::Edit {
                    file_path: "/repo/a.rs".into(),
                    old_string: "i <= n".into(),
                    new_string: "i < n".into(),
                    replace_all: false,
                },
            }],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: model(),
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::ToolResult {
                tool_use_id: "call_0123456789abcdef01234567".into(),
                content: common::ToolOutput::Text("Edited a.rs (1 replacement)".into()),
                is_error: false,
            }],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Text {
                text: "done".into(),
            }],
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: model(),
            stop_reason: None,
            usage: None,
        },
    ];
    Transcript::new(meta, body)
}

fn sample_with_raw_tool(tool_name: &str) -> Transcript<Common> {
    let meta = common::Meta {
        id: "x2".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: None,
        title: Some("Cross Raw".into()),
        cli_version: None,
        model: Some("claude-opus-4-8".into()),
        lineage: None,
    };
    let model = || Some("claude-opus-4-8".to_string());
    let body = vec![
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::Text {
                text: "execute action".into(),
            }],
            timestamp: ts("2026-01-02T03:04:06.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::ToolUse {
                id: "call_0123456789abcdef01234567".into(),
                tool: common::Tool::Raw {
                    tool_name: tool_name.into(),
                    input: serde_json::json!({ "query": "txcript" }),
                },
            }],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::ToolUse),
            usage: None,
        },
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::ToolResult {
                tool_use_id: "call_0123456789abcdef01234567".into(),
                content: common::ToolOutput::Text("executed".into()),
                is_error: false,
            }],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Text {
                text: "done".into(),
            }],
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::EndTurn),
            usage: None,
        },
    ];
    Transcript::new(meta, body)
}

#[allow(clippy::too_many_lines)]
fn assert_cycle(common: &Transcript<Common>, context: &str) {
    let expected = signature(common, false);

    // Land it in Claude, then walk it across every harness via the hub.
    let claude = claude_code::ClaudeCode::from_common(common).unwrap();
    assert_eq!(
        signature(&claude_code::ClaudeCode::to_common(&claude).unwrap(), false),
        expected,
        "{context}: claude"
    );

    let codex = convert::<claude_code::ClaudeCode, codex::Codex>(&claude).unwrap();
    let from_codex = codex::Codex::to_common(&codex).unwrap();
    assert_eq!(
        signature(&from_codex, true),
        signature(common, true),
        "{context}: codex"
    );
    // Codex rewrote the edit result and OpenCode then writes its own, so edit
    // results are blind from here on.
    let expected = signature(&from_codex, true);

    let opencode = convert::<codex::Codex, opencode::OpenCode>(&codex).unwrap();
    assert_eq!(
        signature(&opencode::OpenCode::to_common(&opencode).unwrap(), true),
        expected,
        "{context}: opencode"
    );

    let pi = convert::<opencode::OpenCode, pi::Pi>(&opencode).unwrap();
    assert_eq!(
        signature(&pi::Pi::to_common(&pi).unwrap(), true),
        expected,
        "{context}: pi"
    );

    let campfire = convert::<pi::Pi, campfire::Campfire>(&pi).unwrap();
    assert_eq!(
        signature(&campfire::Campfire::to_common(&campfire).unwrap(), true),
        expected,
        "{context}: campfire"
    );

    let cursor = convert::<campfire::Campfire, cursor::Cursor>(&campfire).unwrap();
    assert_eq!(
        signature(&cursor::Cursor::to_common(&cursor).unwrap(), true),
        expected,
        "{context}: cursor"
    );

    let cursor_desktop = convert::<cursor::Cursor, cursor_desktop::CursorDesktop>(&cursor).unwrap();
    assert_eq!(
        signature(
            &cursor_desktop::CursorDesktop::to_common(&cursor_desktop).unwrap(),
            true
        ),
        expected,
        "{context}: cursor_desktop"
    );

    let grok = convert::<cursor_desktop::CursorDesktop, grok::Grok>(&cursor_desktop).unwrap();
    assert_eq!(
        signature(&grok::Grok::to_common(&grok).unwrap(), true),
        expected,
        "{context}: grok"
    );

    let grok_bot = convert::<grok::Grok, grok_bot::GrokBot>(&grok).unwrap();
    assert_eq!(
        signature(&grok_bot::GrokBot::to_common(&grok_bot).unwrap(), true),
        expected,
        "{context}: grok_bot"
    );

    let fx = convert::<grok_bot::GrokBot, fx::Fx>(&grok_bot).unwrap();
    assert_eq!(
        signature(&fx::Fx::to_common(&fx).unwrap(), true),
        expected,
        "{context}: fx"
    );

    let hermes = convert::<fx::Fx, hermes::Hermes>(&fx).unwrap();
    assert_eq!(
        signature(&hermes::Hermes::to_common(&hermes).unwrap(), true),
        expected,
        "{context}: hermes"
    );

    let amp = convert::<hermes::Hermes, amp::Amp>(&hermes).unwrap();
    assert_eq!(
        signature(&amp::Amp::to_common(&amp).unwrap(), true),
        expected,
        "{context}: amp"
    );

    let antigravity = convert::<amp::Amp, antigravity::Antigravity>(&amp).unwrap();
    assert_eq!(
        signature(
            &antigravity::Antigravity::to_common(&antigravity).unwrap(),
            true
        ),
        expected,
        "{context}: antigravity"
    );

    let simple = convert::<antigravity::Antigravity, simple::Simple>(&antigravity).unwrap();
    assert_eq!(
        signature(&simple::Simple::to_common(&simple).unwrap(), true),
        expected,
        "{context}: simple"
    );

    let cowork = convert::<simple::Simple, cowork::Cowork>(&simple).unwrap();
    assert_eq!(
        signature(&cowork::Cowork::to_common(&cowork).unwrap(), true),
        expected,
        "{context}: cowork"
    );

    // And all the way back to Claude.
    let round = convert::<cowork::Cowork, claude_code::ClaudeCode>(&cowork).unwrap();
    assert_eq!(
        signature(&claude_code::ClaudeCode::to_common(&round).unwrap(), true),
        expected,
        "{context}: claude (round)"
    );
}

#[test]
fn conversation_survives_every_hop() {
    assert_cycle(&sample(), "edit");
}

#[test]
fn custom_tool_casing_survives_every_hop() {
    for tool_name in [
        "mcp__github__create_issue",
        "custom_analyzer",
        "WebSearch",
        "myCustomTool",
    ] {
        assert_cycle(&sample_with_raw_tool(tool_name), tool_name);
    }
}

#[test]
fn claude_tools_become_openai_safe_when_moved_to_codex() {
    for (source, expected) in [("mcp.server/tool", "mcp_server_tool"), ("", "tool")] {
        let common = sample_with_raw_tool(source);
        let claude = claude_code::ClaudeCode::from_common(&common).unwrap();
        let codex = convert::<claude_code::ClaudeCode, codex::Codex>(&claude).unwrap();
        let script = codex
            .body
            .iter()
            .find(|line| line.payload["type"] == "custom_tool_call")
            .and_then(|line| line.payload["input"].as_str());

        assert_eq!(
            script,
            Some(format!("text(await tools.{expected}({{query:\"txcript\"}}))\n").as_str()),
            "source name: {source:?}"
        );
    }
}
