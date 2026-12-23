#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Integration tests for the `OpenCode` codec — the part→block transform
//! (synthetic/bookkeeping parts dropped, tool parts split into use+result,
//! turn usage/finish attached), the 2.x `session_message` reader and writer,
//! and the codec fixpoint through Common. The
//! `SQLite` store has its own feature-gated unit test in the module.

use chrono::{DateTime, Utc};
use seam_lib::common;
use seam_lib::harness::opencode;
use seam_lib::{Codec, Common, Transcript};
use serde_json::json;

fn ts(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn meta() -> common::Meta {
    common::Meta {
        id: "ses_1".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: None,
        title: Some("Demo".into()),
        cli_version: Some("1.15.0".into()),
        model: Some("claude-opus-4-7".into()),
        lineage: None,
    }
}

#[test]
fn an_empty_export_keeps_its_version_through_text() {
    for export in [
        opencode::Export::V2 {
            info: json!({"id": "ses_a", "location": {"directory": "/work"}}),
            messages: Vec::new(),
        },
        opencode::Export::V1 {
            info: json!({"id": "ses_a", "directory": "/work"}),
            messages: Vec::new(),
        },
    ] {
        let native = Transcript::<opencode::OpenCode>::new(meta(), export.clone());
        let text = seam_lib::TextCodec::to_text(&native).unwrap();
        let back: Transcript<opencode::OpenCode> = seam_lib::TextCodec::from_text(&text).unwrap();
        assert_eq!(back.body, export);
    }
}

#[test]
fn to_common_splits_parts_and_attaches_turn_usage() {
    // One user message and one assistant message whose parts mix reasoning,
    // text, a completed edit tool, and trailing text — plus bookkeeping parts
    // (step-start/finish) that must be ignored.
    let export: opencode::Export = serde_json::from_value(json!({
        "info": { "id": "ses_1", "directory": "/repo" },
        "messages": [
            {
                "info": { "role": "user", "time": { "created": 1_778_834_704_520_i64 } },
                "parts": [{ "type": "text", "text": "please edit the file" }],
            },
            {
                "info": {
                    "role": "assistant",
                    "modelID": "claude-opus-4-7",
                    "finish": "stop",
                    "tokens": { "input": 6, "output": 88, "cache": { "write": 21428, "read": 10 } },
                    "time": { "created": 1_778_834_704_540_i64 },
                },
                "parts": [
                    { "type": "step-start", "snapshot": "abc" },
                    { "type": "reasoning", "text": "thinking about it" },
                    { "type": "text", "text": "On it." },
                    { "type": "tool", "tool": "edit", "callID": "call-1", "state": {
                        "status": "completed",
                        "input": { "filePath": "/repo/a.rs", "oldString": "old", "newString": "new" },
                        "output": "done" } },
                    { "type": "text", "text": "Finished the edit." },
                    { "type": "step-finish", "reason": "stop" },
                ],
            },
        ],
    }))
    .unwrap();

    let common = opencode::OpenCode::to_common(&Transcript::new(meta(), export)).unwrap();
    let msgs = &common.body;

    // user | assistant(reasoning+text) | assistant(ToolUse) | user(ToolResult) | assistant(text)
    assert_eq!(msgs.len(), 5);

    assert!(
        matches!(&msgs[0].content[0], common::Block::Text { text } if text == "please edit the file")
    );

    assert!(
        matches!(&msgs[1].content[0], common::Block::Thinking { text, .. } if text == "thinking about it")
    );
    assert!(matches!(&msgs[1].content[1], common::Block::Text { text } if text == "On it."));

    // `edit` normalizes to a typed Edit with renamed keys.
    assert!(matches!(
        &msgs[2].content[0],
        common::Block::ToolUse { id, tool: common::Tool::Edit { file_path, old_string, new_string, .. } }
            if id == "call-1" && file_path == "/repo/a.rs" && old_string == "old" && new_string == "new"
    ));
    assert!(matches!(
        &msgs[3].content[0],
        common::Block::ToolResult { tool_use_id, content: common::ToolOutput::Text(t), is_error: false }
            if tool_use_id == "call-1" && t == "done"
    ));

    // Usage + finish land on the turn's last assistant message.
    let last = &msgs[4];
    assert!(
        matches!(&last.content[0], common::Block::Text { text } if text == "Finished the edit.")
    );
    assert_eq!(last.stop_reason, Some(common::StopReason::EndTurn));
    let usage = last.usage.unwrap();
    assert_eq!(usage.input_tokens, 6);
    assert_eq!(usage.output_tokens, 88);
    assert_eq!(usage.cache_creation_input_tokens, Some(21428));
    assert_eq!(usage.cache_read_input_tokens, Some(10));
}

#[test]
fn errored_tool_call_becomes_error_result() {
    let export: opencode::Export = serde_json::from_value(json!({
        "info": { "id": "ses_1" },
        "messages": [{
            "info": { "role": "assistant", "modelID": "m", "time": { "created": 1i64 } },
            "parts": [{ "type": "tool", "tool": "bash", "callID": "c9", "state": {
                "status": "error", "input": { "command": "false" }, "error": "exit code 1" } }],
        }],
    }))
    .unwrap();

    let msgs = opencode::OpenCode::to_common(&Transcript::new(meta(), export))
        .unwrap()
        .body;
    assert_eq!(msgs.len(), 2);
    assert!(matches!(
        &msgs[0].content[0],
        common::Block::ToolUse {
            tool: common::Tool::Bash { .. },
            ..
        }
    ));
    assert!(matches!(
        &msgs[1].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(t), is_error: true, .. } if t == "exit code 1"
    ));
}

#[test]
fn pending_tool_call_has_no_result() {
    let export: opencode::Export = serde_json::from_value(json!({
        "info": { "id": "ses_1" },
        "messages": [{
            "info": { "role": "assistant", "modelID": "m", "time": { "created": 1i64 } },
            "parts": [{ "type": "tool", "tool": "read", "callID": "c5", "state": {
                "status": "running", "input": { "filePath": "/repo/a.rs" } } }],
        }],
    }))
    .unwrap();

    let msgs = opencode::OpenCode::to_common(&Transcript::new(meta(), export))
        .unwrap()
        .body;
    assert_eq!(msgs.len(), 1);
    assert!(matches!(
        &msgs[0].content[0],
        common::Block::ToolUse {
            tool: common::Tool::Read { .. },
            ..
        }
    ));
}

/// Shaped to round-trip through `OpenCode`'s grouping (call ids already in its
/// `call_` + 24 hex shape, since the writer re-derives any other): each assistant turn is its
/// own message, every assistant carries a model and a `stop_reason` (`OpenCode`
/// requires a finish), and the tool turn's result folds into the tool part.
fn sample_common() -> Transcript<Common> {
    let model = || Some("claude-opus-4-7".to_string());
    let body = vec![
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::Text {
                text: "edit it".into(),
            }],
            timestamp: ts("2026-01-02T03:04:06.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![
                common::Block::Thinking {
                    text: "thinking".into(),
                    signature: None,
                    encrypted: None,
                },
                common::Block::Text {
                    text: "on it".into(),
                },
            ],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::EndTurn),
            usage: Some(common::Usage {
                input_tokens: 6,
                output_tokens: 88,
                cache_read_input_tokens: Some(10),
                cache_creation_input_tokens: Some(21428),
            }),
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::ToolUse {
                id: "call_0123456789abcdef01234567".into(),
                tool: common::Tool::Edit {
                    file_path: "/repo/a.rs".into(),
                    old_string: "old".into(),
                    new_string: "new".into(),
                    replace_all: false,
                },
            }],
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::ToolUse),
            usage: None,
        },
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::ToolResult {
                tool_use_id: "call_0123456789abcdef01234567".into(),
                content: common::ToolOutput::Text("Edited a.rs (1 replacement)".into()),
                is_error: false,
            }],
            // OpenCode folds the result into the tool part, so it shares the
            // tool turn's timestamp — reflect that for the fixpoint.
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Text {
                text: "finished".into(),
            }],
            timestamp: ts("2026-01-02T03:04:10.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::EndTurn),
            usage: Some(common::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
        },
    ];
    Transcript::new(meta(), body)
}

#[test]
fn codec_fixpoint_through_common_loses_nothing() {
    let common = sample_common();
    let native = opencode::OpenCode::from_common(&common).unwrap();
    let back = opencode::OpenCode::to_common(&native).unwrap();
    assert_eq!(common, back);
}

fn sample_parallel_common() -> Transcript<Common> {
    let meta = common::Meta {
        id: "ses_parallel".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: None,
        title: Some("Parallel".into()),
        cli_version: Some("1.15.0".into()),
        model: Some("claude-opus-4-7".into()),
        lineage: None,
    };
    let model = || Some("claude-opus-4-7".to_string());
    let body = vec![
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::Text {
                text: "read and edit files".into(),
            }],
            timestamp: ts("2026-01-02T03:04:06.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![
                common::Block::ToolUse {
                    id: "call-1".into(),
                    tool: common::Tool::Read {
                        file_path: "/repo/a.rs".into(),
                        offset: None,
                        limit: None,
                    },
                },
                common::Block::ToolUse {
                    id: "call-2".into(),
                    tool: common::Tool::Edit {
                        file_path: "/repo/b.rs".into(),
                        old_string: "foo".into(),
                        new_string: "bar".into(),
                        replace_all: false,
                    },
                },
            ],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::ToolUse),
            usage: None,
        },
        common::Message {
            role: common::Role::User,
            content: vec![
                common::Block::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: common::ToolOutput::Text("file content a".into()),
                    is_error: false,
                },
                common::Block::ToolResult {
                    tool_use_id: "call-2".into(),
                    content: common::ToolOutput::Text("edited b".into()),
                    is_error: false,
                },
            ],
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Text {
                text: "all changes finished".into(),
            }],
            timestamp: ts("2026-01-02T03:04:09.000Z"),
            model: model(),
            stop_reason: Some(common::StopReason::EndTurn),
            usage: Some(common::Usage {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
        },
    ];
    Transcript::new(meta, body)
}

/// Message `type`s of a 2.x document, in order.
fn v2_types(export: &opencode::Export) -> Vec<String> {
    let opencode::Export::V2 { messages, .. } = export else {
        panic!("from_common must write the 2.x document");
    };
    messages
        .iter()
        .map(|m| m["type"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn parallel_tool_calls_fold_their_results_into_one_assistant_message() {
    let export = opencode::OpenCode::from_common(&sample_parallel_common())
        .unwrap()
        .body;
    assert_eq!(
        v2_types(&export),
        ["user", "assistant", "assistant", "idle"]
    );
    let opencode::Export::V2 { messages, .. } = &export else {
        panic!("not 2.x");
    };
    let calls = messages[1]["content"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["name"], "read");
    assert_eq!(calls[0]["state"]["status"], "completed");
    // `read` input is renamed to `path`; the result is not `N\tline`, so it
    // stays as it was.
    assert_eq!(calls[0]["state"]["input"], json!({ "path": "/repo/a.rs" }));
    assert_eq!(calls[0]["state"]["content"][0]["text"], "file content a");
    // An edit's result is OpenCode's own boilerplate, path relative to cwd.
    assert_eq!(calls[1]["name"], "edit");
    assert_eq!(
        calls[1]["state"]["content"][0]["text"],
        "Edited b.rs (1 replacement)"
    );
    assert_eq!(messages[1]["finish"], "tool-calls");
    assert_eq!(messages[2]["finish"], "stop");
    assert_eq!(messages[3]["outcome"], "succeeded");
}

#[test]
fn v2_ids_are_deterministic_and_opencode_shaped() {
    let mut common = sample_parallel_common();
    common.meta.id = "6c1f0e52-source".into();
    let a = opencode::OpenCode::from_common(&common).unwrap().body;
    let b = opencode::OpenCode::from_common(&common).unwrap().body;
    assert_eq!(a, b);
    let opencode::Export::V2 { info, messages } = &a else {
        panic!("not 2.x");
    };
    let session = info["id"].as_str().unwrap();
    assert!(
        session.starts_with("ses_") && session.len() == 30,
        "{session}"
    );
    for m in messages {
        let id = m["id"].as_str().unwrap();
        assert!(id.starts_with("msg_") && id.len() == 30, "{id}");
    }
    // `id` is the `session_message` primary key, even within one millisecond.
    let mut same_ms = common.clone();
    let first = same_ms.body[0].timestamp;
    for m in &mut same_ms.body {
        m.timestamp = first;
    }
    let opencode::Export::V2 {
        messages: same_ms, ..
    } = opencode::OpenCode::from_common(&same_ms).unwrap().body
    else {
        panic!("not 2.x");
    };
    let ids: std::collections::HashSet<&str> =
        same_ms.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), same_ms.len());
    // An id already shaped `ses…` is kept.
    common.meta.id = session.to_string();
    let again = opencode::OpenCode::from_common(&common).unwrap().body;
    let opencode::Export::V2 { info: kept, .. } = &again else {
        panic!("not 2.x");
    };
    assert_eq!(kept["id"], session);
    assert_eq!(again, a);
    // Source ids that are not `call_` + 24 hex are re-derived.
    let tool = messages[1]["content"][0]["id"].as_str().unwrap();
    assert!(tool.starts_with("call_") && tool.len() == 29, "{tool}");
    assert_ne!(tool, "call-1");
}

/// A session of shell and read calls: a failed command, a read, an empty
/// output, a refused command, a second prompt, and a call that never returned.
fn shell_session() -> Transcript<Common> {
    let user = |text: &str, t: &str| common::Message {
        role: common::Role::User,
        content: vec![common::Block::Text { text: text.into() }],
        timestamp: ts(t),
        model: None,
        stop_reason: None,
        usage: None,
    };
    let assistant = |id: &str, tool: common::Tool, t: &str| common::Message {
        role: common::Role::Assistant,
        content: vec![common::Block::ToolUse {
            id: id.into(),
            tool,
        }],
        timestamp: ts(t),
        model: Some("m".into()),
        stop_reason: Some(common::StopReason::ToolUse),
        usage: None,
    };
    let result = |id: &str, text: &str, is_error: bool, t: &str| common::Message {
        role: common::Role::User,
        content: vec![common::Block::ToolResult {
            tool_use_id: id.into(),
            content: common::ToolOutput::Text(text.into()),
            is_error,
        }],
        timestamp: ts(t),
        model: None,
        stop_reason: None,
        usage: None,
    };
    let bash = |command: &str| common::Tool::Bash {
        command: command.into(),
        workdir: Some("/repo".into()),
        timeout_ms: Some(5000),
        description: Some("dropped".into()),
        run_in_background: false,
    };
    let body = vec![
        user("go", "2026-01-02T03:04:06.000Z"),
        assistant("a", bash("false"), "2026-01-02T03:04:07.000Z"),
        result("a", "Exit code 3\nboom", true, "2026-01-02T03:04:08.000Z"),
        assistant(
            "b",
            common::Tool::Read {
                file_path: "/repo/x.txt".into(),
                offset: None,
                limit: None,
            },
            "2026-01-02T03:04:09.000Z",
        ),
        result("b", "1\tone\n2\ttwo", false, "2026-01-02T03:04:10.000Z"),
        assistant("c", bash("echo"), "2026-01-02T03:04:11.000Z"),
        result("c", "", false, "2026-01-02T03:04:12.000Z"),
        assistant("d", bash("rm -rf /"), "2026-01-02T03:04:13.000Z"),
        result("d", "refused", true, "2026-01-02T03:04:14.000Z"),
        user("again", "2026-01-02T03:04:15.000Z"),
        assistant("e", bash("sleep 1"), "2026-01-02T03:04:16.000Z"),
    ];
    Transcript::new(meta(), body)
}

#[test]
fn v2_write_maps_shell_read_idle_and_exit_codes() {
    let common = shell_session();
    let export = opencode::OpenCode::from_common(&common).unwrap().body;
    assert_eq!(
        v2_types(&export),
        [
            "user",
            "assistant",
            "assistant",
            "assistant",
            "assistant",
            "idle",
            "user",
            "assistant",
            "idle"
        ]
    );
    let opencode::Export::V2 { messages, .. } = &export else {
        panic!("not 2.x");
    };
    let part = |i: usize| &messages[i]["content"][0];
    // Non-zero exit: still `completed`, with the exit notice and code.
    assert_eq!(part(1)["name"], "shell");
    assert_eq!(
        part(1)["state"]["input"],
        json!({ "command": "false", "workdir": "/repo", "timeout": 5000 })
    );
    assert_eq!(part(1)["state"]["status"], "completed");
    assert_eq!(
        part(1)["state"]["content"],
        json!([{ "type": "text", "text": "boom" }, { "type": "text", "text": "Exited with code 3" }])
    );
    assert_eq!(
        part(1)["state"]["metadata"],
        json!({ "truncated": false, "exit": 3 })
    );
    // Read results get OpenCode's header and `N: line`.
    assert_eq!(part(2)["name"], "read");
    assert_eq!(
        part(2)["state"]["content"][0]["text"],
        "Read file /repo/x.txt, lines 1-2\n1: one\n2: two"
    );
    // Empty output is `(no output)`; a refused command is a tool error.
    assert_eq!(part(3)["state"]["content"][0]["text"], "(no output)");
    assert_eq!(part(3)["state"]["metadata"]["exit"], 0);
    assert_eq!(part(4)["state"]["status"], "error");
    assert_eq!(part(4)["state"]["error"]["message"], "refused");
    // A call with no result ends the session interrupted.
    assert_eq!(part(7)["state"]["error"]["type"], "tool.interrupted");
    assert_eq!(messages[8]["outcome"], "interrupted");
    assert_eq!(messages[5]["outcome"], "succeeded");

    // And back: the exit code is the canonical `Exit code N` error again.
    let back = opencode::OpenCode::to_common(&Transcript::new(meta(), export)).unwrap();
    assert!(matches!(
        &back.body[2].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(t), is_error: true, .. }
            if t == "Exit code 3\nboom"
    ));
    assert!(matches!(
        &back.body[4].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(t), is_error: false, .. }
            if t == "1\tone\n2\ttwo"
    ));
    assert!(matches!(
        &back.body[6].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(t), .. } if t.is_empty()
    ));
}

#[test]
fn a_v2_part_that_does_not_parse_is_dropped_and_its_message_kept() {
    let export: opencode::Export = serde_json::from_value(json!({
        "info": { "id": "ses_2", "location": { "directory": "/repo" } },
        "messages": [
            { "id": "msg_1", "type": "user", "text": "look", "files": [], "time": { "created": 1_778_834_704_520_i64 } },
            { "id": "msg_2", "type": "assistant", "finish": "stop", "time": { "created": 1_778_834_704_540_i64 },
              "content": [
                { "type": "tool", "id": "call_1", "name": "read", "state": { "status": "bogus" } },
                { "type": "text", "text": "done" } ] },
        ],
    }))
    .unwrap();
    let t = opencode::OpenCode::to_common(&Transcript::new(meta(), export)).unwrap();
    assert_eq!(t.body.len(), 2, "{:?}", t.body);
    assert!(matches!(&t.body[1].content[..], [common::Block::Text { text }] if text == "done"));
}

#[test]
fn v2_messages_read_to_common() {
    let export: opencode::Export = serde_json::from_value(json!({
        "info": { "id": "ses_2", "location": { "directory": "/repo" } },
        "messages": [
            { "id": "msg_1", "type": "user", "text": "look", "files": [], "time": { "created": 1_778_834_704_520_i64 } },
            { "id": "msg_2", "type": "synthetic", "text": "continue", "time": { "created": 1_778_834_704_525_i64 } },
            { "id": "msg_3", "type": "agent-switched", "agent": "build", "time": { "created": 1_778_834_704_526_i64 } },
            { "id": "msg_4", "type": "assistant", "agent": "build",
              "model": { "id": "m", "providerID": "p" }, "finish": "tool-calls",
              "tokens": { "input": 5, "output": 6, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
              "time": { "created": 1_778_834_704_540_i64 },
              "content": [
                { "type": "reasoning", "text": "hm", "time": { "created": 1 } },
                { "type": "tool", "id": "call_1", "name": "read", "time": { "created": 1 },
                  "state": { "status": "completed", "input": { "path": "/repo/a.txt" },
                    "content": [{ "type": "text", "text": "Read file /repo/a.txt, lines 1-2\n1: one\n2: " }] } },
                { "type": "tool", "id": "call_2", "name": "shell", "time": { "created": 1 },
                  "state": { "status": "completed", "input": { "command": "false", "timeout": 10 },
                    "content": [{ "type": "text", "text": "boom" }, { "type": "text", "text": "Exited with code 3" }],
                    "metadata": { "truncated": false, "exit": 3 } } },
                { "type": "tool", "id": "call_3", "name": "grep", "time": { "created": 1 },
                  "state": { "status": "completed", "input": { "pattern": "x", "include": "*.rs" },
                    "content": [{ "type": "text", "text": "none" }] } },
                { "type": "text", "text": "done" } ] },
            { "id": "msg_5", "type": "idle", "outcome": "succeeded", "time": { "created": 1_778_834_704_600_i64 } },
        ],
    }))
    .unwrap();
    let t = opencode::OpenCode::to_common(&Transcript::new(meta(), export)).unwrap();
    // user | reasoning | read | result | shell | result | grep | result | text
    assert_eq!(t.body.len(), 9);
    assert!(matches!(&t.body[0].content[0], common::Block::Text { text } if text == "look"));
    assert!(matches!(
        &t.body[2].content[0],
        common::Block::ToolUse { tool: common::Tool::Read { file_path, .. }, .. } if file_path == "/repo/a.txt"
    ));
    assert!(matches!(
        &t.body[3].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(x), is_error: false, .. }
            if x == "1\tone\n2\t"
    ));
    assert!(matches!(
        &t.body[4].content[0],
        common::Block::ToolUse { tool: common::Tool::Bash { command, timeout_ms: Some(10), .. }, .. }
            if command == "false"
    ));
    assert!(matches!(
        &t.body[5].content[0],
        common::Block::ToolResult { content: common::ToolOutput::Text(x), is_error: true, .. }
            if x == "Exit code 3\nboom"
    ));
    assert!(matches!(
        &t.body[6].content[0],
        common::Block::ToolUse { tool: common::Tool::Raw { tool_name, input }, .. }
            if tool_name == "Grep" && input == &json!({ "pattern": "x", "glob": "*.rs" })
    ));
    let last = &t.body[8];
    assert!(matches!(&last.content[0], common::Block::Text { text } if text == "done"));
    assert_eq!(last.stop_reason, Some(common::StopReason::ToolUse));
    assert_eq!(last.usage.unwrap().input_tokens, 5);
    assert_eq!(last.model.as_deref(), Some("m"));
}

#[test]
fn text_codec_accepts_both_shapes() {
    use seam_lib::TextCodec;
    let v1 = r#"{"info":{"id":"ses_1"},"messages":[{"info":{"role":"user"},"parts":[]}]}"#;
    let v2 = r#"{"info":{"id":"ses_2","location":{"directory":"/d"}},"messages":[{"id":"msg_1","type":"idle","outcome":"succeeded","time":{"created":1}}]}"#;
    let a = opencode::OpenCode::from_text(v1).unwrap();
    assert!(matches!(a.body, opencode::Export::V1 { .. }));
    let b = opencode::OpenCode::from_text(v2).unwrap();
    assert!(matches!(b.body, opencode::Export::V2 { .. }));
    assert_eq!(b.meta.cwd.as_deref(), Some("/d"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&opencode::OpenCode::to_text(&b).unwrap())
            .unwrap(),
        serde_json::from_str::<serde_json::Value>(v2).unwrap()
    );
}

#[test]
fn custom_and_mcp_tool_names_preserve_exact_casing() {
    let cases = [
        "WebSearch",
        "custom_linter",
        "mcp__calc__add",
        "camelCaseTool",
    ];
    for tool_name in cases {
        let common = Transcript::new(
            meta(),
            vec![
                common::Message {
                    role: common::Role::User,
                    content: vec![common::Block::Text {
                        text: "run it".into(),
                    }],
                    timestamp: ts("2026-01-02T03:04:05.000Z"),
                    model: None,
                    stop_reason: None,
                    usage: None,
                },
                common::Message {
                    role: common::Role::Assistant,
                    content: vec![common::Block::ToolUse {
                        id: "call-1".into(),
                        tool: common::Tool::Raw {
                            tool_name: tool_name.into(),
                            input: json!({ "query": "test" }),
                        },
                    }],
                    timestamp: ts("2026-01-02T03:04:06.000Z"),
                    model: Some("claude-opus-4-7".into()),
                    stop_reason: Some(common::StopReason::ToolUse),
                    usage: None,
                },
                common::Message {
                    role: common::Role::User,
                    content: vec![common::Block::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: common::ToolOutput::Text("ok".into()),
                        is_error: false,
                    }],
                    timestamp: ts("2026-01-02T03:04:06.000Z"),
                    model: None,
                    stop_reason: None,
                    usage: None,
                },
            ],
        );
        let native = opencode::OpenCode::from_common(&common).unwrap();
        let back = opencode::OpenCode::to_common(&native).unwrap();
        match &back.body[1].content[0] {
            common::Block::ToolUse {
                tool:
                    common::Tool::Raw {
                        tool_name: back_name,
                        ..
                    },
                ..
            } => {
                assert_eq!(back_name, tool_name, "tool name casing must be preserved");
            }
            other => panic!("expected Tool::Raw, got {other:?}"),
        }
    }
}

#[test]
fn a_session_ending_on_an_aborted_reply_ends_interrupted() {
    let mut common = sample_parallel_common();
    common.body.last_mut().unwrap().stop_reason = Some(common::StopReason::Aborted);
    let export = opencode::OpenCode::from_common(&common).unwrap().body;
    let opencode::Export::V2 { messages, .. } = &export else {
        panic!("not 2.x");
    };
    assert_eq!(messages.last().unwrap()["outcome"], "interrupted");
}

#[test]
fn an_aborted_reply_stays_aborted_through_opencode() {
    let mut common = sample_parallel_common();
    let last = common.body.len() - 1;
    common.body[last].stop_reason = Some(common::StopReason::Aborted);
    let mut later = common.body[0].clone();
    later.timestamp = ts("2026-01-02T03:04:10.000Z");
    let mut answer = common.body[last].clone();
    answer.timestamp = ts("2026-01-02T03:04:11.000Z");
    common.body.extend([later, answer]);
    let native = opencode::OpenCode::from_common(&common).unwrap();
    let opencode::Export::V2 { messages, .. } = &native.body else {
        panic!("not 2.x");
    };
    let outcomes: Vec<_> = messages
        .iter()
        .filter(|m| m["type"] == "idle")
        .map(|m| m["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["interrupted", "interrupted"]);
    let back = opencode::OpenCode::to_common(&native).unwrap();
    let reasons: Vec<_> = back
        .body
        .iter()
        .filter(|m| m.role == common::Role::Assistant)
        .filter_map(|m| m.stop_reason.clone())
        .filter(|r| *r != common::StopReason::ToolUse)
        .collect();
    assert_eq!(
        reasons,
        [common::StopReason::Aborted, common::StopReason::Aborted]
    );
}

#[test]
fn an_image_read_keeps_its_file_item_both_ways() {
    let items = json!([
        {"type": "text", "text": "Image read successfully"},
        {"type": "file", "uri": "data:image/png;base64,iVBORw0KGgo=", "mime": "image/png"},
    ]);
    let mut common = sample_parallel_common();
    let common::Block::ToolResult { content, .. } = common
        .body
        .iter_mut()
        .flat_map(|m| m.content.iter_mut())
        .find(|b| matches!(b, common::Block::ToolResult { .. }))
        .unwrap()
    else {
        panic!("no tool result");
    };
    *content = common::ToolOutput::Json(items.clone());
    let native = opencode::OpenCode::from_common(&common).unwrap();
    let opencode::Export::V2 { messages, .. } = &native.body else {
        panic!("not 2.x");
    };
    assert_eq!(messages[1]["content"][0]["state"]["content"], items);
    let back = opencode::OpenCode::to_common(&native).unwrap();
    assert!(back.body.iter().flat_map(|m| &m.content).any(|b| matches!(
        b,
        common::Block::ToolResult { content: common::ToolOutput::Json(v), .. } if *v == items
    )));
}

/// `sample_parallel_common` with its first result replaced by `output`,
/// written as 2.x: that call's `state.content`.
fn written_result_items(output: serde_json::Value) -> serde_json::Value {
    let mut common = sample_parallel_common();
    let common::Block::ToolResult { content, .. } = common
        .body
        .iter_mut()
        .flat_map(|m| m.content.iter_mut())
        .find(|b| matches!(b, common::Block::ToolResult { .. }))
        .unwrap()
    else {
        panic!("no tool result");
    };
    *content = common::ToolOutput::Json(output);
    let native = opencode::OpenCode::from_common(&common).unwrap();
    let opencode::Export::V2 { messages, .. } = &native.body else {
        panic!("not 2.x");
    };
    messages[1]["content"][0]["state"]["content"].clone()
}

#[test]
fn a_claude_image_result_becomes_an_opencode_file_item() {
    let items = written_result_items(json!([
        {"type": "text", "text": "Image read"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
    ]));
    assert_eq!(
        items,
        json!([
            {"type": "text", "text": "Image read"},
            {"type": "file", "uri": "data:image/png;base64,iVBORw0KGgo=", "mime": "image/png"},
        ])
    );
}

#[test]
fn a_result_item_opencode_has_no_shape_for_is_written_as_text() {
    let output = json!([{"type": "tool_reference", "tool_name": "x"}]);
    let items = written_result_items(output.clone());
    assert_eq!(items, json!([{"type": "text", "text": output.to_string()}]));
}

#[test]
fn a_reply_with_calls_that_ran_out_of_tokens_keeps_its_reason() {
    let mut common = sample_parallel_common();
    let replies: Vec<usize> = (0..common.body.len())
        .filter(|&i| {
            common.body[i]
                .content
                .iter()
                .any(|b| matches!(b, common::Block::ToolUse { .. }))
        })
        .collect();
    for &i in &replies {
        common.body[i].stop_reason = Some(common::StopReason::MaxTokens);
    }
    let back =
        opencode::OpenCode::to_common(&opencode::OpenCode::from_common(&common).unwrap()).unwrap();
    let reasons: Vec<_> = back
        .body
        .iter()
        .filter(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, common::Block::ToolUse { .. }))
        })
        .map(|m| m.stop_reason.clone())
        .collect();
    assert_eq!(reasons.last(), Some(&Some(common::StopReason::MaxTokens)));
}

#[test]
fn an_interrupt_note_with_an_image_stays_a_user_message() {
    let mut common = sample_parallel_common();
    common.body.push(common::Message {
        role: common::Role::User,
        content: vec![
            common::Block::Text {
                text: "<turn_aborted>\nstopped\n</turn_aborted>".into(),
            },
            common::Block::Image {
                source: common::ImageSource {
                    source_type: "base64".into(),
                    media_type: "image/png".into(),
                    data: "iVBORw0KGgo=".into(),
                },
            },
        ],
        timestamp: common.meta.timestamp,
        model: None,
        stop_reason: None,
        usage: None,
    });
    let opencode::Export::V2 { messages, .. } =
        opencode::OpenCode::from_common(&common).unwrap().body
    else {
        panic!("not 2.x");
    };
    let user = messages.iter().rev().find(|m| m["type"] == "user").unwrap();
    assert_eq!(user["files"][0]["data"], "iVBORw0KGgo=");
}
