#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Integration tests for Codex Store fidelity, `to_common` aggregation, and
//! Common codec fixpoints.

use chrono::{DateTime, Utc};
use seam_lib::common;
use seam_lib::harness::codex;
use seam_lib::{Codec, Common, Store, Transcript};

fn ts(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// Fixture covering image input, reasoning, shell, `apply_patch`, web search,
/// assistant text, usage, and model backfill.
fn exercise_rollout() -> String {
    [
        r#"{"timestamp":"2026-04-01T00:00:00Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.2-codex"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Please inspect this image"},{"type":"input_image","image_url":"data:image/png;base64,Zm9v"}]}}"#,
        r#"{"timestamp":"2026-04-01T00:00:02Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"Inspecting project files"}],"content":null,"encrypted_content":"secret"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:03Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls\"}","call_id":"call-shell"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:04Z","type":"event_msg","payload":{"type":"exec_command_end","call_id":"call-shell","aggregated_output":"file1\nfile2\n","stdout":"","stderr":"","exit_code":0}}"#,
        r#"{"timestamp":"2026-04-01T00:00:05Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call-shell","output":"mirror output"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:06Z","type":"response_item","payload":{"type":"custom_tool_call","status":"completed","call_id":"call-patch","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n+new\n*** End Patch"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:07Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call-patch","output":"{\"output\":\"Success. Updated the following files:\\nM src/main.rs\\n\",\"metadata\":{\"exit_code\":0,\"duration_seconds\":0.0}}"}}"#,
        r#"{"timestamp":"2026-04-01T00:00:08Z","type":"event_msg","payload":{"type":"web_search_end","call_id":"ws-1","query":"Next.js docs","action":{"type":"search","query":"Next.js docs","queries":["Next.js docs","Next.js cache docs"]}}}"#,
        r#"{"timestamp":"2026-04-01T00:00:09Z","type":"response_item","payload":{"type":"web_search_call","status":"completed","action":{"type":"search","query":"Next.js docs","queries":["Next.js docs","Next.js cache docs"]}}}"#,
        r#"{"timestamp":"2026-04-01T00:00:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}}"#,
        r#"{"timestamp":"2026-04-01T00:00:11Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":25,"output_tokens":40,"reasoning_output_tokens":5,"total_tokens":145}}}}"#,
        r#"{"timestamp":"2026-04-01T00:00:12Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}"#,
    ]
    .join("\n")
        + "\n"
}

#[test]
fn to_common_runs_the_full_aggregation() {
    let dir = tempfile::tempdir().unwrap();
    let store = codex::CodexStore::new(dir.path());
    let src = dir.path().join("rollout-x.jsonl");
    std::fs::write(&src, exercise_rollout()).unwrap();

    let msgs = codex::Codex::to_common(&store.load(&src).unwrap())
        .unwrap()
        .body;

    // The duplicate function_call_output for call-shell is deduped against the
    // canonical exec_command_end, leaving 9 messages.
    assert_eq!(msgs.len(), 9);

    // user: text + image
    assert!(
        matches!(&msgs[0].content[0], common::Block::Text { text } if text == "Please inspect this image")
    );
    assert!(matches!(&msgs[0].content[1], common::Block::Image { .. }));

    // reasoning summary -> thinking (encrypted_content dropped)
    assert!(
        matches!(&msgs[1].content[0], common::Block::Thinking { text, .. } if text == "Inspecting project files")
    );

    // exec_command -> typed Bash
    assert!(matches!(
        &msgs[2].content[0],
        common::Block::ToolUse { id, tool: common::Tool::Bash { command, .. } } if id == "call-shell" && command == "ls"
    ));
    // canonical exec result (from the event log), not the mirror fallback
    assert!(matches!(
        &msgs[3].content[0],
        common::Block::ToolResult { tool_use_id, content: common::ToolOutput::Text(t), is_error: false }
            if tool_use_id == "call-shell" && t == "file1\nfile2\n"
    ));

    // apply_patch single hunk -> typed Edit
    assert!(matches!(
        &msgs[4].content[0],
        common::Block::ToolUse { tool: common::Tool::Edit { file_path, old_string, new_string, .. }, .. }
            if file_path == "src/main.rs" && old_string == "old" && new_string == "new"
    ));
    assert!(matches!(
        &msgs[5].content[0],
        common::Block::ToolResult { tool_use_id, .. } if tool_use_id == "call-patch"
    ));

    // web-search result pairs back to the call via the action key.
    assert!(matches!(
        &msgs[6].content[0],
        common::Block::ToolResult { tool_use_id, content: common::ToolOutput::Text(t), .. }
            if tool_use_id == "ws-1" && t == "Next.js docs\nNext.js cache docs"
    ));
    assert!(matches!(
        &msgs[7].content[0],
        common::Block::ToolUse { id, tool: common::Tool::Raw { tool_name, .. } } if id == "ws-1" && tool_name == "WebSearch"
    ));

    // final assistant text, with model + usage backfilled from the turn.
    assert!(matches!(&msgs[8].content[0], common::Block::Text { text } if text == "Done."));
    assert_eq!(msgs[8].model.as_deref(), Some("gpt-5.2-codex"));
    let usage = msgs[8].usage.unwrap();
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 40);
    assert_eq!(usage.cache_read_input_tokens, Some(25));
}

#[test]
fn legacy_shell_array_command_normalizes_to_bash() {
    let dir = tempfile::tempdir().unwrap();
    let store = codex::CodexStore::new(dir.path());
    let src = dir.path().join("rollout-y.jsonl");
    std::fs::write(
        &src,
        [
            r#"{"timestamp":"2026-04-01T00:00:00Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"ls\"],\"workdir\":\"/repo\"}","call_id":"c1"}}"#,
            r#"{"timestamp":"2026-04-01T00:00:01Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"out"}}"#,
        ]
        .join("\n"),
    )
    .unwrap();

    let msgs = codex::Codex::to_common(&store.load(&src).unwrap())
        .unwrap()
        .body;
    assert!(matches!(
        &msgs[0].content[0],
        common::Block::ToolUse { tool: common::Tool::Bash { command, workdir: Some(w), .. }, .. }
            if command == "ls" && w == "/repo"
    ));
}

#[test]
fn store_round_trip_is_lossless_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let store = codex::CodexStore::new(dir.path());
    let src = dir.path().join("rollout-z.jsonl");
    let body = format!(
        "{}\n{}\n",
        r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"sess-1","timestamp":"2026-01-02T03:04:05.000Z","cwd":"/repo","cli_version":"0.104.0","source":"cli","originator":"codex_cli_rs","model_provider":null,"base_instructions":null,"git":{"branch":"main"}}}"#,
        r#"{"timestamp":"2026-01-02T03:04:06.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
    );
    std::fs::write(&src, &body).unwrap();

    let loaded = store.load(&src).unwrap();
    let saved = store.save(&loaded).unwrap();
    let reloaded = store.load(&saved.reference).unwrap();

    assert_eq!(loaded.body, reloaded.body);
    // Landed under YYYY/MM/DD with a rollout-<ts>-<id> name. Compare path
    // components, not the string — separators differ on Windows.
    let components: Vec<_> = saved
        .reference
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    assert!(components.windows(3).any(|w| w == ["2026", "01", "02"]));
    assert!(saved.reference.to_string_lossy().contains("rollout-"));
    assert!(saved.reference.to_string_lossy().ends_with("sess-1.jsonl"));
}

#[test]
fn discover_extracts_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("2026").join("01").join("02");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join("rollout-2026-01-02T03-04-05-sess-1.jsonl"),
        format!(
            "{}\n{}\n",
            r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"sess-1","timestamp":"2026-01-02T03:04:05.000Z","cwd":"/repo","cli_version":"0.104.0","model":"gpt-5.2-codex","git":{"branch":"main"}}}"#,
            r#"{"timestamp":"2026-01-02T03:04:06.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
        ),
    )
    .unwrap();

    let found = codex::CodexStore::new(dir.path()).discover().unwrap();
    assert_eq!(found.len(), 1);
    let meta = &found[0].meta;
    assert_eq!(meta.id, "sess-1");
    assert_eq!(meta.cwd.as_deref(), Some("/repo"));
    assert_eq!(meta.git_branch.as_deref(), Some("main"));
    assert_eq!(meta.model.as_deref(), Some("gpt-5.2-codex"));
    assert_eq!(meta.cli_version.as_deref(), Some("0.104.0"));
}

/// Codex's own `/archive` (TUI) / `codex archive` (CLI) moves a rollout out
/// of the dated `sessions_dir` tree into a flat sibling `archived_sessions`
/// directory. Discovery must still find it there.
#[test]
fn discover_includes_archived_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let nested = sessions.join("2026").join("01").join("02");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join("rollout-2026-01-02T03-04-05-sess-active.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"sess-active"}}"#,
        ),
    )
    .unwrap();

    let archived = dir.path().join("archived_sessions");
    std::fs::create_dir_all(&archived).unwrap();
    std::fs::write(
        archived.join("rollout-2025-12-01T00-00-00-sess-archived.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2025-12-01T00:00:00.000Z","type":"session_meta","payload":{"id":"sess-archived"}}"#,
        ),
    )
    .unwrap();

    let store = codex::CodexStore::new(&sessions).with_archived_sessions_dir(&archived);
    let mut ids: Vec<_> = store
        .discover()
        .unwrap()
        .into_iter()
        .map(|d| d.meta.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["sess-active", "sess-archived"]);
}

/// A store with no known archived directory (the common case for a
/// hand-built `sessions_dir`) only discovers the active tree.
#[test]
fn discover_without_archived_dir_only_finds_active_sessions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("rollout-2026-01-02T03-04-05-sess-1.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"sess-1"}}"#,
        ),
    )
    .unwrap();

    let found = codex::CodexStore::new(dir.path()).discover().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].meta.id, "sess-1");
}

/// Codex reads the plain rollout when a compressed copy sits beside it, as
/// one does for a moment while Codex compresses or expands a session.
/// Discovery lists that one, so the session appears once.
#[cfg(feature = "codex_zstd")]
#[test]
fn discover_lists_a_rollout_once_when_both_forms_exist() {
    let dir = tempfile::tempdir().unwrap();
    let rollout = format!(
        "{}\n",
        r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"sess-1"}}"#,
    );
    let plain = dir.path().join("rollout-2026-01-02T03-04-05-sess-1.jsonl");
    std::fs::write(&plain, &rollout).unwrap();
    std::fs::write(
        dir.path()
            .join("rollout-2026-01-02T03-04-05-sess-1.jsonl.zst"),
        zstd::stream::encode_all(rollout.as_bytes(), 3).unwrap(),
    )
    .unwrap();

    let found = codex::CodexStore::new(dir.path()).discover().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].reference, plain);
}

/// A rollout with no id inside takes its file name's, and a compressed
/// rollout's name is the plain name with `.zst` after it: both forms of one
/// session must come out with the same id.
#[cfg(feature = "codex_zstd")]
#[test]
fn load_names_a_compressed_rollout_as_its_plain_form() {
    let dir = tempfile::tempdir().unwrap();
    let rollout = format!(
        "{}\n",
        r#"{"timestamp":"2026-01-02T03:04:06.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
    );
    let plain = dir.path().join("rollout-2026-01-02T03-04-05-sess-1.jsonl");
    let compressed = dir
        .path()
        .join("rollout-2026-01-02T03-04-05-sess-2.jsonl.zst");
    std::fs::write(&plain, &rollout).unwrap();
    std::fs::write(
        &compressed,
        zstd::stream::encode_all(rollout.as_bytes(), 3).unwrap(),
    )
    .unwrap();

    let store = codex::CodexStore::new(dir.path());
    assert_eq!(
        store.load(&plain).unwrap().meta.id,
        "rollout-2026-01-02T03-04-05-sess-1"
    );
    assert_eq!(
        store.load(&compressed).unwrap().meta.id,
        "rollout-2026-01-02T03-04-05-sess-2"
    );
}

/// Shaped at codex's granularity: each assistant block is its own message
/// (codex stores one `response_item` per line), every assistant turn carries a
/// model, only the final text turn carries usage, and `stop_reason` is None
/// (codex has no stop reason). This is exactly what `to_common` produces, so
/// `from_common`/`to_common` is a clean fixpoint.
fn sample_common() -> Transcript<Common> {
    let meta = common::Meta {
        id: "sess-1".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: Some("main".into()),
        title: None,
        cli_version: Some("0.104.0".into()),
        model: Some("gpt-5.2-codex".into()),
        lineage: None,
    };
    let model = || Some("gpt-5.2-codex".to_string());
    let body = vec![
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::Text {
                text: "inspect".into(),
            }],
            timestamp: ts("2026-01-02T03:04:06.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Thinking {
                text: "reasoning".into(),
                signature: None,
                encrypted: None,
            }],
            timestamp: ts("2026-01-02T03:04:07.000Z"),
            model: model(),
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::ToolUse {
                id: "call-x".into(),
                tool: common::Tool::Bash {
                    command: "ls".into(),
                    workdir: None,
                    timeout_ms: None,
                    description: None,
                    run_in_background: false,
                },
            }],
            timestamp: ts("2026-01-02T03:04:08.000Z"),
            model: model(),
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::User,
            content: vec![common::Block::ToolResult {
                tool_use_id: "call-x".into(),
                content: common::ToolOutput::Text("file1\nfile2\n".into()),
                is_error: false,
            }],
            timestamp: ts("2026-01-02T03:04:09.000Z"),
            model: None,
            stop_reason: None,
            usage: None,
        },
        common::Message {
            role: common::Role::Assistant,
            content: vec![common::Block::Text {
                text: "Done.".into(),
            }],
            timestamp: ts("2026-01-02T03:04:10.000Z"),
            model: model(),
            stop_reason: None,
            usage: Some(common::Usage {
                input_tokens: 100,
                output_tokens: 40,
                cache_read_input_tokens: Some(25),
                cache_creation_input_tokens: None,
            }),
        },
    ];
    Transcript::new(meta, body)
}

/// Codex call ids are `call_<32 hex>`, so a round trip renames them; number
/// them by first use to compare the rest.
fn renumber_ids(mut t: Transcript<Common>) -> Transcript<Common> {
    let mut ids = std::collections::HashMap::new();
    let mut number = |id: &mut String| {
        let next = ids.len() + 1;
        *id = format!("call-{}", ids.entry(id.clone()).or_insert(next));
    };
    for block in t.body.iter_mut().flat_map(|m| m.content.iter_mut()) {
        match block {
            common::Block::ToolUse { id, .. } => number(id),
            common::Block::ToolResult { tool_use_id, .. } => number(tool_use_id),
            _ => {}
        }
    }
    t
}

/// The JavaScript of every code-mode `exec` call, in order.
fn exec_scripts(native: &Transcript<codex::Codex>) -> Vec<&str> {
    native
        .body
        .iter()
        .filter(|line| line.kind == "response_item" && line.payload["type"] == "custom_tool_call")
        .filter(|line| line.payload["name"] == "exec")
        .filter_map(|line| line.payload["input"].as_str())
        .collect()
}

#[test]
fn codec_fixpoint_through_common_loses_nothing() {
    let common = sample_common();
    let native = codex::Codex::from_common(&common).unwrap();
    let back = codex::Codex::to_common(&native).unwrap();
    assert_eq!(renumber_ids(common), renumber_ids(back));
}

#[test]
fn from_common_preserves_interleaved_block_ordering() {
    let meta = common::Meta {
        id: "interleave-1".into(),
        timestamp: ts("2026-01-02T03:04:05.000Z"),
        cwd: Some("/repo".into()),
        git_branch: Some("main".into()),
        title: None,
        cli_version: Some("0.104.0".into()),
        model: Some("gpt-5.2-codex".into()),
        lineage: None,
    };
    let body = vec![common::Message {
        role: common::Role::Assistant,
        content: vec![
            common::Block::Text {
                text: "Checking the directory first.".into(),
            },
            common::Block::ToolUse {
                id: "call-ls".into(),
                tool: common::Tool::Bash {
                    command: "ls".into(),
                    workdir: None,
                    timeout_ms: None,
                    description: None,
                    run_in_background: false,
                },
            },
            common::Block::Text {
                text: "Directory check completed.".into(),
            },
        ],
        timestamp: ts("2026-01-02T03:04:06.000Z"),
        model: Some("gpt-5.2-codex".into()),
        stop_reason: None,
        usage: None,
    }];
    let transcript = Transcript::new(meta, body);
    let native = codex::Codex::from_common(&transcript).unwrap();

    let kinds: Vec<(&str, Option<&str>)> = native
        .body
        .iter()
        .map(|line| {
            let line_type = line.kind.as_str();
            let payload_type = line.payload.get("type").and_then(serde_json::Value::as_str);
            (line_type, payload_type)
        })
        .collect();

    assert_eq!(
        kinds,
        vec![
            ("session_meta", None),
            ("event_msg", Some("task_started")),
            ("turn_context", None),
            ("event_msg", Some("agent_message")),
            ("response_item", Some("message")),
            ("response_item", Some("custom_tool_call")),
            ("event_msg", Some("agent_message")),
            ("response_item", Some("message")),
            ("event_msg", Some("task_complete")),
        ]
    );

    // Verify first message text came before the tool call
    let first_text = native.body[4].payload["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_eq!(first_text, "Checking the directory first.");

    assert_eq!(native.body[5].payload["name"], "exec");
    assert_eq!(
        native.body[5].payload["input"],
        "text(await tools.exec_command({cmd:\"ls\"}))\n"
    );

    let second_text = native.body[7].payload["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_eq!(second_text, "Directory check completed.");

    for (at, text) in [
        (3, "Checking the directory first."),
        (6, "Directory check completed."),
    ] {
        assert_eq!(native.body[at].payload["message"], text);
        assert_eq!(native.body[at].payload["phase"], "commentary");
        assert_eq!(native.body[at + 1].payload["phase"], "commentary");
    }
}

#[test]
fn a_reply_after_its_tool_results_is_the_final_answer() {
    let native = codex::Codex::from_common(&sample_common()).unwrap();
    let at = native
        .body
        .iter()
        .position(|line| {
            line.payload["type"] == "agent_message" && line.payload["message"] == "Done."
        })
        .unwrap();
    assert_eq!(native.body[at].payload["phase"], "final_answer");
    assert_eq!(native.body[at + 1].payload["type"], "message");
    assert_eq!(native.body[at + 1].payload["phase"], "final_answer");
}

#[test]
fn from_common_denormalizes_bash_to_exec_command() {
    let mut common = sample_common();
    if let common::Block::ToolUse {
        tool: common::Tool::Bash { workdir, .. },
        ..
    } = &mut common.body[2].content[0]
    {
        *workdir = Some("/repo with spaces".into());
    }
    let native = codex::Codex::from_common(&common).unwrap();
    // Code mode has one tool, `exec`; no top-level `exec_command` function
    // call and no generic Bash name may appear.
    assert!(
        !native.body.iter().any(|line| {
            line.payload["type"] == "function_call" || line.payload["name"] == "Bash"
        })
    );
    assert_eq!(
        exec_scripts(&native),
        ["text(await tools.exec_command({cmd:\"ls\",workdir:\"/repo with spaces\"}))\n"]
    );
    let call = native
        .body
        .iter()
        .find(|line| line.payload["type"] == "custom_tool_call")
        .unwrap();
    let result = native
        .body
        .iter()
        .find(|line| line.payload["type"] == "custom_tool_call_output")
        .unwrap();
    assert_eq!(call.payload["call_id"], result.payload["call_id"]);
}

#[test]
fn from_common_denormalizes_edit_to_apply_patch_with_error_result() {
    let mut common = sample_common();
    common.body.push(common::Message {
        role: common::Role::Assistant,
        content: vec![common::Block::ToolUse {
            id: "call-patch".into(),
            tool: common::Tool::Edit {
                file_path: "src/main.rs".into(),
                old_string: "old".into(),
                new_string: "new".into(),
                replace_all: false,
            },
        }],
        timestamp: ts("2026-01-02T03:04:11.000Z"),
        model: Some("gpt-5.2-codex".into()),
        stop_reason: None,
        usage: None,
    });
    common.body.push(common::Message {
        role: common::Role::User,
        content: vec![common::Block::ToolResult {
            tool_use_id: "call-patch".into(),
            content: common::ToolOutput::Text("Success.".into()),
            is_error: true,
        }],
        timestamp: ts("2026-01-02T03:04:12.000Z"),
        model: None,
        stop_reason: None,
        usage: None,
    });
    common.body.push(common::Message {
        role: common::Role::Assistant,
        content: vec![common::Block::ToolUse {
            id: "call-patch-json".into(),
            tool: common::Tool::Write {
                file_path: "src/new.rs".into(),
                content: "fn main() {}".into(),
            },
        }],
        timestamp: ts("2026-01-02T03:04:13.000Z"),
        model: Some("gpt-5.2-codex".into()),
        stop_reason: None,
        usage: None,
    });
    common.body.push(common::Message {
        role: common::Role::User,
        content: vec![common::Block::ToolResult {
            tool_use_id: "call-patch-json".into(),
            content: common::ToolOutput::Json(serde_json::json!({"files": ["src/new.rs"]})),
            is_error: false,
        }],
        timestamp: ts("2026-01-02T03:04:14.000Z"),
        model: None,
        stop_reason: None,
        usage: None,
    });
    let native = codex::Codex::from_common(&common).unwrap();
    assert!(
        native.body.iter().any(|line| {
            line.kind == "response_item"
                && line.payload.get("type").and_then(serde_json::Value::as_str)
                    == Some("custom_tool_call")
                && line.payload["input"]
                    .as_str()
                    .is_some_and(|s| s.contains("tools.apply_patch("))
        }),
        "from_common must emit apply_patch through exec instead of generic Edit"
    );
    // The error bit survives; a successful patch result comes back as the
    // `{}` apply_patch prints, and an error's structured output as its text.
    let back = codex::Codex::to_common(&native).unwrap();
    let mut expected = common;
    let n = expected.body.len();
    expected.body[n - 1].content = vec![common::Block::ToolResult {
        tool_use_id: "call-patch-json".into(),
        content: common::ToolOutput::Text("{}".into()),
        is_error: false,
    }];
    assert_eq!(renumber_ids(expected), renumber_ids(back));
}

#[test]
fn from_common_patch_envelopes_encode_multiline_and_empty_files() {
    for (tool, expected_input) in [
        (
            common::Tool::Edit {
                file_path: "src/main.rs".into(),
                old_string: "old\n\n".into(),
                new_string: "new\n\n".into(),
                replace_all: false,
            },
            "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n-\n+new\n+\n*** End Patch",
        ),
        (
            common::Tool::Write {
                file_path: "notes.md".into(),
                content: "first\nsecond\n\n".into(),
            },
            "*** Begin Patch\n*** Add File: notes.md\n+first\n+second\n+\n*** End Patch",
        ),
        (
            common::Tool::Write {
                file_path: "empty.txt".into(),
                content: String::new(),
            },
            "*** Begin Patch\n*** Add File: empty.txt\n*** End Patch",
        ),
    ] {
        let mut common = sample_common();
        common.body[2].content = vec![common::Block::ToolUse {
            id: "call-x".into(),
            tool,
        }];
        let native = codex::Codex::from_common(&common).unwrap();
        let call = native
            .body
            .iter()
            .find(|line| line.kind == "response_item" && line.payload["type"] == "custom_tool_call")
            .unwrap();
        let script = format!(
            "text(await tools.apply_patch({}))\n",
            serde_json::Value::from(expected_input)
        );
        assert_eq!(call.payload["input"], script);
    }
}

#[test]
fn from_common_raw_patch_inputs_are_always_strings() {
    let patch =
        "*** Begin Patch\n*** Delete File: old.rs\n*** Add File: new.rs\n+hello\n*** End Patch";
    let wrapped =
        |input: serde_json::Value| serde_json::json!({"patch": input.to_string(), "files": []});
    for (input, back_input) in [
        (
            serde_json::json!({"patch": patch, "files": ["old.rs", "new.rs"]}),
            serde_json::json!({"patch": patch, "files": ["old.rs", "new.rs"]}),
        ),
        // Failed native calls can carry malformed arguments. Their history
        // still needs a string input, as required by Codex's CustomToolCall,
        // so they come back as that JSON text in `patch`.
        (
            serde_json::json!({"unexpected": "argument"}),
            wrapped(serde_json::json!({"unexpected": "argument"})),
        ),
        (
            serde_json::json!(["unexpected", "array"]),
            wrapped(serde_json::json!(["unexpected", "array"])),
        ),
        (serde_json::Value::Null, wrapped(serde_json::Value::Null)),
    ] {
        let mut common = sample_common();
        common.body[2].content = vec![common::Block::ToolUse {
            id: "call-x".into(),
            tool: common::Tool::Raw {
                tool_name: "ApplyPatch".into(),
                input,
            },
        }];
        let native = codex::Codex::from_common(&common).unwrap();
        let call = native
            .body
            .iter()
            .find(|line| line.kind == "response_item" && line.payload["type"] == "custom_tool_call")
            .unwrap();
        assert!(call.payload["input"].is_string(), "{call:?}");
        let result = native
            .body
            .iter()
            .find(|line| {
                line.kind == "response_item" && line.payload["type"] == "custom_tool_call_output"
            })
            .unwrap();
        assert_eq!(call.payload["call_id"], result.payload["call_id"]);
        let back = codex::Codex::to_common(&native).unwrap();
        // apply_patch prints `{}` whatever the result was.
        let mut expected = common;
        expected.body[2].content = vec![common::Block::ToolUse {
            id: "call-x".into(),
            tool: common::Tool::Raw {
                tool_name: "ApplyPatch".into(),
                input: back_input,
            },
        }];
        expected.body[3].content = vec![common::Block::ToolResult {
            tool_use_id: "call-x".into(),
            content: common::ToolOutput::Text("{}".into()),
            is_error: false,
        }];
        assert_eq!(renumber_ids(expected), renumber_ids(back));
    }
}

#[test]
fn from_common_keeps_foreign_web_search_paired_with_its_function_result() {
    let mut common = sample_common();
    common.body[2].content = vec![common::Block::ToolUse {
        id: "call-x".into(),
        tool: common::Tool::Raw {
            tool_name: "WebSearch".into(),
            input: serde_json::json!({"query": "rust lang"}),
        },
    }];
    let native = codex::Codex::from_common(&common).unwrap();
    // A foreign search input has no native WebSearchAction type tag, so it
    // becomes a nested tool call whose result stays paired with it.
    assert!(
        !native.body.iter().any(|line| {
            line.kind == "response_item" && line.payload["type"] == "web_search_call"
        })
    );
    assert_eq!(
        exec_scripts(&native),
        ["text(await tools.WebSearch({query:\"rust lang\"}))\n"]
    );
    assert_eq!(
        renumber_ids(common),
        renumber_ids(codex::Codex::to_common(&native).unwrap())
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn interleaved_tool_calls_keep_their_results_through_disk() {
    use common::{Block, Tool, ToolOutput};

    let call = |id: &str, tool| Block::ToolUse {
        id: id.into(),
        tool,
    };
    let result = |id: &str, content, is_error| Block::ToolResult {
        tool_use_id: id.into(),
        content,
        is_error,
    };
    let shell = Tool::Bash {
        command: "ls".into(),
        workdir: Some("/repo with spaces".into()),
        timeout_ms: None,
        description: None,
        run_in_background: false,
    };
    let mut common = sample_common();
    let mut calls = common.body[2].clone();
    calls.content = vec![
        call(
            "a",
            Tool::Edit {
                file_path: "main.rs".into(),
                old_string: "old".into(),
                new_string: "new".into(),
                replace_all: false,
            },
        ),
        call(
            "b",
            Tool::Write {
                file_path: "new.rs".into(),
                content: "new".into(),
            },
        ),
        call("c", shell.clone()),
    ];
    // Finish c and b first, then reuse b while a is still pending.
    let mut results = common.body[3].clone();
    results.content = vec![
        result("c", ToolOutput::Text("shell c".into()), false),
        result("b", ToolOutput::Text("write b".into()), false),
    ];
    let mut reused = calls.clone();
    reused.content = vec![call("b", shell)];
    let mut remaining = results.clone();
    remaining.content = vec![
        result(
            "a",
            ToolOutput::Json(serde_json::json!({"error": "conflict"})),
            true,
        ),
        result("b", ToolOutput::Text("shell b".into()), false),
    ];
    common.body = vec![calls, results, reused, remaining];

    let dir = tempfile::tempdir().unwrap();
    let store = codex::CodexStore::new(dir.path());
    let native = codex::Codex::from_common(&common).unwrap();
    let saved = store.save(&native).unwrap();
    let reloaded = store.load(&saved.reference).unwrap();
    // Codex ids are minted, so name them a, b, c by first appearance.
    let mut seen: Vec<&str> = Vec::new();
    let kinds: Vec<_> = reloaded
        .body
        .iter()
        .filter(|line| line.kind == "response_item")
        .map(|line| {
            let id = line.payload["call_id"].as_str().unwrap();
            let index = seen.iter().position(|s| *s == id).unwrap_or_else(|| {
                seen.push(id);
                seen.len() - 1
            });
            (
                ["a", "b", "c"][index],
                line.payload["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("a", "custom_tool_call"),
            ("b", "custom_tool_call"),
            ("c", "custom_tool_call"),
            ("c", "custom_tool_call_output"),
            ("b", "custom_tool_call_output"),
            ("b", "custom_tool_call"),
            ("a", "custom_tool_call_output"),
            ("b", "custom_tool_call_output"),
        ]
    );
    let back = codex::Codex::to_common(&reloaded).unwrap();
    // Codex stores one response item per block, splitting multi-block messages.
    let blocks = |transcript: Transcript<Common>| {
        transcript
            .body
            .into_iter()
            .flat_map(|msg| msg.content)
            .collect::<Vec<_>>()
    };
    // A patch result comes back as the `{}` apply_patch prints; an error's
    // structured output as its text.
    let mut expected = common;
    expected.body[1].content[1] = result("b", ToolOutput::Text("{}".into()), false);
    expected.body[3].content[0] = result(
        "a",
        ToolOutput::Text(r#"{"error":"conflict"}"#.into()),
        true,
    );
    let renumbered = |t| blocks(renumber_ids(t));
    assert_eq!(renumbered(expected), renumbered(back));
}

/// `discover` resolves lineage straight from `session_meta` — no `load` or
/// full parse needed. Covers a `thread_spawn` subagent (spawn) and a plain
/// `forked_from_id` session (fork) side by side.
#[test]
fn discover_resolves_lineage_from_session_meta() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("rollout-2026-01-02T03-04-05-spawned.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2026-01-02T03:04:05.000Z","type":"session_meta","payload":{"id":"spawned","source":{"subagent":{"thread_spawn":{"parent_thread_id":"lead"}}}}}"#,
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("rollout-2026-01-02T03-04-06-forked.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2026-01-02T03:04:06.000Z","type":"session_meta","payload":{"id":"forked","forked_from_id":"origin"}}"#,
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("rollout-2026-01-02T03-04-07-plain.jsonl"),
        format!(
            "{}\n",
            r#"{"timestamp":"2026-01-02T03:04:07.000Z","type":"session_meta","payload":{"id":"plain"}}"#,
        ),
    )
    .unwrap();

    let found = codex::CodexStore::new(dir.path()).discover().unwrap();
    let by_id = |id: &str| found.iter().find(|d| d.meta.id == id).unwrap();

    let spawned = by_id("spawned").meta.lineage.as_ref().unwrap();
    assert_eq!(spawned.parent, "lead");
    assert_eq!(spawned.relation, common::Relation::Spawn);

    let forked = by_id("forked").meta.lineage.as_ref().unwrap();
    assert_eq!(forked.parent, "origin");
    assert_eq!(forked.relation, common::Relation::Fork);

    assert!(by_id("plain").meta.lineage.is_none());
}

/// `sample_common` with its one call replaced by `tool`, answered by
/// `output`, written as Codex: the call's script and its output items.
fn written_call(tool: common::Tool, output: &str) -> (String, Vec<String>) {
    let mut common = sample_common();
    common.body[2].content = vec![common::Block::ToolUse {
        id: "call-x".into(),
        tool,
    }];
    common.body[3].content = vec![common::Block::ToolResult {
        tool_use_id: "call-x".into(),
        content: common::ToolOutput::Text(output.into()),
        is_error: false,
    }];
    let native = codex::Codex::from_common(&common).unwrap();
    let script = exec_scripts(&native)[0].to_string();
    let items = native
        .body
        .iter()
        .find(|line| line.payload["type"] == "custom_tool_call_output")
        .unwrap()
        .payload["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap().to_string())
        .collect();
    (script, items)
}

#[test]
fn a_content_search_keeps_a_matched_line_that_reads_like_a_count() {
    let (_, items) = written_call(
        common::Tool::Raw {
            tool_name: "Grep".into(),
            input: serde_json::json!({"pattern": "Found", "output_mode": "content", "-n": false}),
        },
        "Found 2 files\n",
    );
    assert!(items[1].contains(r#""exit_code":0"#), "{items:?}");
    assert!(items[1].contains("Found 2 files"), "{items:?}");
}

#[test]
fn a_read_with_an_unbounded_limit_does_not_overflow() {
    let (script, _) = written_call(
        common::Tool::Read {
            file_path: "/repo/a.txt".into(),
            offset: Some(1),
            limit: Some(u64::MAX),
        },
        "1\tx\n",
    );
    assert!(
        script.contains(&format!("sed -n '1,{}p'", u64::MAX)),
        "{script}"
    );
}

#[test]
fn a_search_pattern_that_starts_with_a_dash_is_not_an_option() {
    let (script, _) = written_call(
        common::Tool::Raw {
            tool_name: "Grep".into(),
            input: serde_json::json!({"pattern": "--version", "output_mode": "content"}),
        },
        "a:1:--version\n",
    );
    assert!(script.contains("rg -n -e --version"), "{script}");
}

#[test]
fn a_foreign_tool_name_with_a_dash_reads_back_as_a_call() {
    let (script, _) = written_call(
        common::Tool::Raw {
            tool_name: "file-search".into(),
            input: serde_json::json!({"q": "x"}),
        },
        "found",
    );
    assert_eq!(script, "text(await tools.file_search({q:\"x\"}))\n");

    let mut common = sample_common();
    common.body[2].content = vec![common::Block::ToolUse {
        id: "call-x".into(),
        tool: common::Tool::Raw {
            tool_name: "file-search".into(),
            input: serde_json::json!({"q": "x"}),
        },
    }];
    let back = codex::Codex::to_common(&codex::Codex::from_common(&common).unwrap()).unwrap();
    let (
        common::Block::ToolUse { id, tool },
        common::Block::ToolResult {
            tool_use_id,
            content,
            ..
        },
    ) = (&back.body[2].content[0], &back.body[3].content[0])
    else {
        panic!("not a call and its result");
    };
    assert!(matches!(tool, common::Tool::Raw { tool_name, .. } if tool_name == "file_search"));
    assert_eq!(
        (tool_use_id, content),
        (id, &common::ToolOutput::Text("file1\nfile2\n".into()))
    );
}

#[test]
fn a_prompt_that_quotes_the_agents_md_heading_is_kept() {
    let prompt = "# AGENTS.md instructions\nWhat does this heading mean?";
    let rollout = [
        r#"{"timestamp":"2026-04-01T00:00:00Z","type":"session_meta","payload":{"id":"s","cwd":"/repo"}}"#.to_string(),
        serde_json::json!({"timestamp":"2026-04-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}}).to_string(),
    ]
    .join("\n");
    let common =
        codex::Codex::to_common(&seam_lib::TextCodec::from_text(&rollout).unwrap()).unwrap();
    assert_eq!(
        common.body[0].content,
        [common::Block::Text {
            text: prompt.into()
        }]
    );
}

#[test]
fn a_written_image_prompt_shows_its_image_on_redraw() {
    let mut common = sample_common();
    common.body[0].content = vec![common::Block::Image {
        source: common::ImageSource {
            source_type: "base64".into(),
            media_type: "image/png".into(),
            data: "iVBORw0K".into(),
        },
    }];
    let native = codex::Codex::from_common(&common).unwrap();
    let event = native
        .body
        .iter()
        .find(|line| line.payload["type"] == "user_message")
        .unwrap();
    assert_eq!(
        event.payload["images"],
        serde_json::json!(["data:image/png;base64,iVBORw0K"])
    );
    let back = codex::Codex::to_common(&native).unwrap();
    assert_eq!(back.body[0].content, common.body[0].content);
}

#[test]
fn a_written_prompt_is_followed_by_its_event_and_reads_back() {
    let block = "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nbe brief\n</INSTRUCTIONS>";
    let mut common = sample_common();
    common.body[0].content = vec![common::Block::Text { text: block.into() }];
    let native = codex::Codex::from_common(&common).unwrap();
    let text = seam_lib::TextCodec::to_text(&native).unwrap();
    let kinds: Vec<String> = text
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            format!(
                "{}/{}",
                v["type"].as_str().unwrap(),
                v["payload"]["type"].as_str().unwrap_or("")
            )
        })
        .collect();
    let prompt = kinds
        .iter()
        .position(|k| k == "response_item/message")
        .unwrap();
    assert_eq!(kinds[prompt + 1], "event_msg/user_message", "{kinds:?}");
    let event: serde_json::Value =
        serde_json::from_str(text.lines().nth(prompt + 1).unwrap()).unwrap();
    assert_eq!(event["payload"]["message"], block);
    let back = codex::Codex::to_common(&native).unwrap();
    assert_eq!(back.body[0].content, common.body[0].content);
}

#[test]
fn a_typed_agents_md_block_is_a_prompt_and_an_injected_one_is_not() {
    let block = "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nbe brief\n</INSTRUCTIONS>";
    let message = |ts: &str| {
        serde_json::json!({"timestamp": ts, "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": block}]}}).to_string()
    };
    let typed = |ts: &str, event: serde_json::Value| {
        serde_json::json!({"timestamp": ts, "type": "event_msg", "payload": event}).to_string()
    };
    for event in [
        serde_json::json!({"type": "user_message", "message": block}),
        serde_json::json!({"type": "item_completed", "item": {"type": "UserMessage", "id": "u", "content": [{"type": "text", "text": block}]}}),
    ] {
        let rollout = [
            r#"{"timestamp":"2026-04-01T00:00:00Z","type":"session_meta","payload":{"id":"s","cwd":"/repo"}}"#.to_string(),
            message("2026-04-01T00:00:01Z"),
            message("2026-04-01T00:00:02Z"),
            typed("2026-04-01T00:00:02Z", event),
        ]
        .join("\n");
        let common =
            codex::Codex::to_common(&seam_lib::TextCodec::from_text(&rollout).unwrap()).unwrap();
        assert_eq!(common.body.len(), 1, "{:?}", common.body);
        assert_eq!(common.body[0].timestamp, ts("2026-04-01T00:00:02Z"));
    }
}

#[test]
fn a_model_switch_between_turns_survives_a_round_trip() {
    let mut common = sample_common();
    let mut second_prompt = common.body[0].clone();
    second_prompt.timestamp = ts("2026-01-02T03:04:11.000Z");
    let mut second_reply = common.body[4].clone();
    second_reply.timestamp = ts("2026-01-02T03:04:12.000Z");
    second_reply.model = Some("gpt-5.5".into());
    second_reply.usage = None;
    common.body.extend([second_prompt, second_reply]);
    let back = codex::Codex::to_common(&codex::Codex::from_common(&common).unwrap()).unwrap();
    let models: Vec<Option<&str>> = back.body.iter().map(|m| m.model.as_deref()).collect();
    assert_eq!(models[4], Some("gpt-5.2-codex"));
    assert_eq!(models.last(), Some(&Some("gpt-5.5")));
}

#[test]
fn a_command_that_never_started_keeps_its_reason() {
    for reason in [
        "working directory does not exist",
        "This command requires approval",
    ] {
        let mut common = sample_common();
        common.body[2].content = vec![common::Block::ToolUse {
            id: "call-x".into(),
            tool: common::Tool::Bash {
                command: "ls".into(),
                workdir: None,
                timeout_ms: None,
                description: None,
                run_in_background: false,
            },
        }];
        common.body[3].content = vec![common::Block::ToolResult {
            tool_use_id: "call-x".into(),
            content: common::ToolOutput::Text(reason.into()),
            is_error: true,
        }];
        let back = codex::Codex::to_common(&codex::Codex::from_common(&common).unwrap()).unwrap();
        let common::Block::ToolResult {
            content, is_error, ..
        } = &back.body[3].content[0]
        else {
            panic!("not a result");
        };
        assert_eq!(
            (content, *is_error),
            (&common::ToolOutput::Text(reason.into()), true)
        );
    }
}

#[test]
fn a_finished_write_stdin_reads_back_as_itself() {
    for (output, is_error) in [("done\n", false), ("Exit code 2\nboom\n", true)] {
        let mut common = sample_common();
        let call = common::Tool::Raw {
            tool_name: "write_stdin".into(),
            input: serde_json::json!({"session_id": 7, "chars": "y\n"}),
        };
        common.body[2].content = vec![common::Block::ToolUse {
            id: "call-x".into(),
            tool: call.clone(),
        }];
        common.body[3].content = vec![common::Block::ToolResult {
            tool_use_id: "call-x".into(),
            content: common::ToolOutput::Text(output.into()),
            is_error,
        }];
        let back = codex::Codex::to_common(&codex::Codex::from_common(&common).unwrap()).unwrap();
        let (
            common::Block::ToolUse { tool, .. },
            common::Block::ToolResult {
                content,
                is_error: back_error,
                ..
            },
        ) = (&back.body[2].content[0], &back.body[3].content[0])
        else {
            panic!("not a call and its result");
        };
        assert_eq!(tool, &call);
        assert_eq!(
            (content, *back_error),
            (&common::ToolOutput::Text(output.into()), is_error)
        );
    }
}

#[test]
fn a_full_page_keeps_its_blank_last_line() {
    let read = |limit| common::Tool::Read {
        file_path: "/repo/a.txt".into(),
        offset: Some(1),
        limit,
    };
    let (_, page) = written_call(read(Some(2)), "1\tone\n2\t");
    assert!(page[1].contains(r#"1\tone\n     2\t\n""#), "{page:?}");
    let (_, whole) = written_call(read(None), "1\tone\n2\t");
    assert!(whole[1].contains(r#"1\tone\n""#), "{whole:?}");
}

/// The fixture rollout with its `apply_patch` input replaced by `patch`
/// (JSON-escaped), read to Common: that call.
fn read_patch_call(patch: &str) -> common::Tool {
    let fixture = r"*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n+new\n*** End Patch";
    let rollout = exercise_rollout().replace(fixture, patch);
    assert!(patch == fixture || rollout != exercise_rollout());
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rollout-x.jsonl");
    std::fs::write(&src, rollout).unwrap();
    let native = codex::CodexStore::new(dir.path()).load(&src).unwrap();
    codex::Codex::to_common(&native)
        .unwrap()
        .body
        .into_iter()
        .flat_map(|m| m.content)
        .find_map(|b| match b {
            common::Block::ToolUse { id, tool } if id == "call-patch" => Some(tool),
            _ => None,
        })
        .unwrap()
}

#[test]
fn a_patch_placed_by_a_named_anchor_keeps_its_anchor() {
    let tool = read_patch_call(
        r"*** Begin Patch\n*** Update File: src/main.rs\n@@ fn main()\n-old\n+new\n*** End Patch",
    );
    let common::Tool::Raw { tool_name, input } = tool else {
        panic!("an anchored hunk read as {tool:?}");
    };
    assert_eq!(tool_name, "ApplyPatch");
    assert!(input["patch"].as_str().unwrap().contains("@@ fn main()"));
}

#[test]
fn a_blank_context_line_stays_in_the_edit() {
    let tool = read_patch_call(
        r"*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n\n+new\n*** End Patch",
    );
    let common::Tool::Edit {
        old_string,
        new_string,
        ..
    } = tool
    else {
        panic!("read as {tool:?}");
    };
    assert_eq!(
        (old_string.as_str(), new_string.as_str()),
        ("old\n", "\nnew")
    );
}

#[test]
fn a_script_that_is_a_json_literal_is_written_back_unchanged() {
    let script = r#"\"x\""#;
    let exec = format!(
        r#"{{"timestamp":"2026-04-01T00:00:06Z","type":"response_item","payload":{{"type":"custom_tool_call","status":"completed","call_id":"call-exec","name":"exec","input":"{script}"}}}}"#
    );
    let output = r#"{"timestamp":"2026-04-01T00:00:07Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call-exec","output":[{"type":"input_text","text":"Script completed\nWall time 0.1 seconds\nOutput:\n"}]}}"#;
    let mut lines: Vec<String> = exercise_rollout().lines().map(String::from).collect();
    lines.splice(6..8, [exec, output.to_string()]);
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rollout-x.jsonl");
    std::fs::write(&src, lines.join("\n")).unwrap();
    let common =
        codex::Codex::to_common(&codex::CodexStore::new(dir.path()).load(&src).unwrap()).unwrap();
    let native = codex::Codex::from_common(&common).unwrap();
    assert_eq!(exec_scripts(&native)[1], "\"x\"");
}

#[test]
fn a_path_that_starts_with_a_dash_is_not_an_option() {
    let read = common::Tool::Read {
        file_path: "-report".into(),
        offset: None,
        limit: None,
    };
    let glob = common::Tool::Raw {
        tool_name: "Glob".into(),
        input: serde_json::json!({"pattern": "*.rs", "path": "-src"}),
    };
    let grep = common::Tool::Raw {
        tool_name: "Grep".into(),
        input: serde_json::json!({"pattern": "x", "path": "-src"}),
    };
    for (tool, path) in [(read, "./-report"), (glob, "./-src"), (grep, "./-src")] {
        let (script, _) = written_call(tool, "");
        assert!(script.contains(&format!(" {path}")), "{script}");
    }
}
