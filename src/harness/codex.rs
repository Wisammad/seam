//! Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`.
//!
//! A rollout is two interleaved logs sharing the `{timestamp, type, payload}`
//! envelope: `response_item` (the protocol log the model sees) and `event_msg`
//! (the display log the TUI replays). `to_common` runs the same stateful
//! aggregation the CLI provider does — turn/model/usage backfill, web-search
//! call/result pairing, and dedup of the duplicate `function_call_output` that
//! shadows a canonical `exec_command_end`/`custom_tool_call_output`. Tool names
//! are normalized to canonical (`exec_command`/`shell` → Bash, `apply_patch` →
//! Edit/Write/ApplyPatch).
//!
//! `from_common` emits both `response_item` and `event_msg` logs so Codex can
//! resume and replay the session. It also emits `turn_context`, `token_count`,
//! and `task_complete` records for model and usage metadata.
//!
//! Codex compresses a rollout it hasn't written to for a week, in place, to
//! `rollout-<ts>-<id>.jsonl.zst`, and expands it again when the session is
//! resumed. The store reads both; it always writes the plain form.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::common::{
    Block, ImageSource, Lineage, Message, Meta, Relation, Role, Tool, ToolOutput, Usage,
};
use crate::error::{Error, Result};
use crate::harness::{codex_exec, jsonl};
use crate::transcript::{Codec, Common, Discovered, Harness, Saved, Store, TextCodec, Transcript};

/// The Codex harness marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codex;

impl Harness for Codex {
    const NAME: &'static str = "codex";
    type Body = Vec<Line>;
}

/// One rollout line. Every codex line shares this envelope; the `payload`
/// is kept as faithful JSON so native ↔ disk round-trips losslessly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// ── codec: to_common ───────────────────────────────────────────────────

#[derive(Clone)]
struct Queued {
    role: Role,
    content: Vec<Block>,
    timestamp: DateTime<Utc>,
    model: Option<String>,
    usage: Option<Usage>,
    result_key: Option<(String, usize)>,
    is_fallback_result: bool,
}

impl Codec for Codex {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        Ok(Transcript::new(
            transcript.meta.clone(),
            lines_to_messages(&transcript.body, transcript.meta.timestamp),
        ))
    }

    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        Ok(Transcript::new(
            transcript.meta.clone(),
            messages_to_lines(&transcript.meta, &transcript.body),
        ))
    }
}

impl TextCodec for Codex {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let lines: Vec<Line> = jsonl::parse(text);
        let meta = meta_from_lines(&lines);
        Ok(Transcript::new(meta, lines))
    }

    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        jsonl::render(&transcript.body)
    }
}

// One stateful pass mirroring the CLI provider's aggregation: turn context,
// usage backfill, web-search pairing, and result dedup all share the same
// running state, so splitting the match arms would scatter it.
#[allow(clippy::too_many_lines)]
fn lines_to_messages(lines: &[Line], fallback_ts: DateTime<Utc>) -> Vec<Message> {
    let mut queued: Vec<Queued> = Vec::new();
    let mut current_turn_id: Option<String> = None;
    let mut turn_models: HashMap<String, String> = HashMap::new();
    let mut turn_usage: HashMap<String, Usage> = HashMap::new();
    let mut last_assistant_text_by_turn: HashMap<String, usize> = HashMap::new();
    let mut canonical_results = HashSet::new();
    let mut call_occurrences = HashMap::new();
    let mut pending_web_search_ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut unresolved_web_search_indices: HashMap<String, Vec<usize>> = HashMap::new();
    // Code-mode `exec` calls awaiting their output: the queued call's index
    // and its script, so the output can split it into the calls it made.
    let mut exec_calls: HashMap<String, (usize, String)> = HashMap::new();

    let model_for = |turn: &Option<String>, models: &HashMap<String, String>| {
        turn.as_ref().and_then(|t| models.get(t)).cloned()
    };

    for line in lines {
        let ts = line
            .timestamp
            .as_deref()
            .and_then(parse_ts)
            .unwrap_or(fallback_ts);
        let payload = &line.payload;
        // Function/custom IDs may be reused after a call completes. Scope
        // mirror suppression to the latest occurrence, not the entire log.
        if line.kind == "response_item"
            && matches!(
                payload.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
            && let Some(id) = payload.get("call_id").and_then(Value::as_str)
        {
            call_occurrences.insert(id, queued.len() + 1);
        }
        let result_key = |id: &str| {
            (
                id.to_string(),
                call_occurrences.get(id).copied().unwrap_or(0),
            )
        };
        match line.kind.as_str() {
            "turn_context" => {
                current_turn_id = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(String::from);
                if let (Some(turn), Some(model)) = (
                    current_turn_id.as_ref(),
                    payload.get("model").and_then(Value::as_str),
                ) {
                    turn_models.insert(turn.clone(), model.to_string());
                }
            }
            "event_msg" => {
                let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ptype {
                    "task_started" => {
                        current_turn_id = payload
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .map(String::from);
                    }
                    "task_complete" => {
                        if let Some(turn) = payload.get("turn_id").and_then(Value::as_str)
                            && let Some(&idx) = last_assistant_text_by_turn.get(turn)
                        {
                            if let Some(model) = turn_models.get(turn) {
                                queued[idx].model = Some(model.clone());
                            }
                            if let Some(usage) = turn_usage.get(turn) {
                                queued[idx].usage = Some(*usage);
                            }
                        }
                    }
                    "token_count" => {
                        if let (Some(turn), Some(usage)) =
                            (current_turn_id.as_ref(), parse_last_token_usage(payload))
                        {
                            turn_usage.insert(turn.clone(), usage);
                        }
                    }
                    "exec_command_end" => {
                        // A result without a call_id cannot pair with its
                        // call.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            canonical_results.insert(result_key(&call_id));
                            queued.push(tool_result(
                                ts,
                                result_key(&call_id),
                                ToolOutput::Text(format_exec_output(payload)),
                                payload
                                    .get("exit_code")
                                    .and_then(Value::as_i64)
                                    .is_some_and(|c| c != 0),
                                false,
                            ));
                        }
                    }
                    "web_search_end" => {
                        // A result without a call_id cannot pair with its
                        // call.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            let action_key = payload
                                .get("action")
                                .and_then(|a| serde_json::to_string(a).ok())
                                .unwrap_or_default();
                            pending_web_search_ids
                                .entry(action_key.clone())
                                .or_default()
                                .push(call_id.clone());
                            if let Some(indices) =
                                unresolved_web_search_indices.get_mut(&action_key)
                                && let Some(index) = indices.pop()
                                && let Some(Block::ToolUse { id, .. }) =
                                    queued[index].content.get_mut(0)
                            {
                                id.clone_from(&call_id);
                            }
                            canonical_results.insert(result_key(&call_id));
                            queued.push(tool_result(
                                ts,
                                result_key(&call_id),
                                ToolOutput::Text(format_web_search_result(payload)),
                                false,
                                false,
                            ));
                        }
                    }
                    // Remaining display events mirror response_item data or
                    // carry no conversational content.
                    _ => {}
                }
            }
            "response_item" => {
                let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ptype {
                    "message" => {
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        // A message without content carries no turn.
                        if let Some(content) = payload.get("content") {
                            match role {
                                // Setup preludes (<environment_context> etc.)
                                // are harness scaffolding, not conversation.
                                "user" if is_setup_message(content) => {}
                                "user" => {
                                    let blocks = parse_content_blocks(content);
                                    // An empty parse carries no turn.
                                    if !blocks.is_empty() {
                                        queued.push(plain(Role::User, blocks, ts, None));
                                    }
                                }
                                "assistant" => {
                                    let blocks = parse_content_blocks(content);
                                    // An empty parse carries no turn.
                                    if !blocks.is_empty() {
                                        queued.push(plain(
                                            Role::Assistant,
                                            blocks,
                                            ts,
                                            model_for(&current_turn_id, &turn_models),
                                        ));
                                        if let Some(turn) = current_turn_id.as_ref() {
                                            last_assistant_text_by_turn
                                                .insert(turn.clone(), queued.len() - 1);
                                        }
                                    }
                                }
                                // Other roles (system/developer) are not
                                // conversational turns.
                                _ => {}
                            }
                        }
                    }
                    "reasoning" => {
                        // A reasoning item without summary text renders
                        // nothing.
                        if let Some(thinking) = parse_reasoning_summary(payload) {
                            queued.push(plain(
                                Role::Assistant,
                                vec![Block::Thinking {
                                    text: thinking,
                                    signature: None,
                                    encrypted: None,
                                }],
                                ts,
                                model_for(&current_turn_id, &turn_models),
                            ));
                        }
                    }
                    "function_call" => {
                        // A call without a call_id cannot pair with its
                        // result.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            let raw_name = payload
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let raw_input = parse_optional_json_string(
                                payload.get("arguments").and_then(Value::as_str),
                            );
                            let (name, input) = normalize_function_tool(&raw_name, raw_input);
                            queued.push(tool_use(
                                ts,
                                model_for(&current_turn_id, &turn_models),
                                call_id,
                                &name,
                                input,
                            ));
                        }
                    }
                    "function_call_output" => {
                        // A result without a call_id cannot pair with its
                        // call.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            let (content, is_error) = match payload.get("output") {
                                Some(Value::String(s)) => (ToolOutput::Text(s.clone()), false),
                                Some(Value::Array(items)) => parse_content_items_output(items),
                                _ => (ToolOutput::Text(String::new()), false),
                            };
                            queued.push(tool_result(
                                ts,
                                result_key(&call_id),
                                content,
                                is_error,
                                true,
                            ));
                        }
                    }
                    "custom_tool_call" => {
                        // A call without a call_id cannot pair with its
                        // result.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            let raw_name = payload
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("custom_tool")
                                .to_string();
                            let raw_input = match payload.get("input") {
                                Some(Value::String(raw)) => parse_json_string_or_raw(raw),
                                Some(other) => other.clone(),
                                None => Value::Object(Map::new()),
                            };
                            if raw_name == "exec"
                                && let Some(Value::String(script)) = payload.get("input")
                            {
                                exec_calls.insert(call_id.clone(), (queued.len(), script.clone()));
                            }
                            let (name, input) = normalize_custom_tool(&raw_name, raw_input);
                            queued.push(tool_use(
                                ts,
                                model_for(&current_turn_id, &turn_models),
                                call_id,
                                &name,
                                input,
                            ));
                        }
                    }
                    "custom_tool_call_output" => {
                        // A result without a call_id cannot pair with its
                        // call.
                        if let Some(call_id) = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                        {
                            if let (Some((index, script)), Some(Value::Array(items))) =
                                (exec_calls.remove(&call_id), payload.get("output"))
                                && let Some(decoded) = codex_exec::split(&script, items)
                            {
                                let (calls, results) = split_exec_call(&call_id, decoded);
                                queued[index].content = calls;
                                canonical_results.insert(result_key(&call_id));
                                let mut result = tool_result(
                                    ts,
                                    result_key(&call_id),
                                    ToolOutput::Text(String::new()),
                                    false,
                                    false,
                                );
                                result.content = results;
                                queued.push(result);
                                continue;
                            }
                            // Code mode (`exec`) writes the output as an
                            // array of `input_text` content items rather
                            // than a string; reading only strings dropped
                            // the whole result.
                            let (content, is_error) = match payload.get("output") {
                                Some(Value::String(raw)) => parse_custom_tool_output(raw),
                                Some(Value::Array(items)) => parse_content_items_output(items),
                                _ => parse_custom_tool_output(""),
                            };
                            canonical_results.insert(result_key(&call_id));
                            queued.push(tool_result(
                                ts,
                                result_key(&call_id),
                                content,
                                is_error,
                                false,
                            ));
                        }
                    }
                    "web_search_call" => {
                        let action = payload.get("action").cloned().unwrap_or(Value::Null);
                        let action_key = serde_json::to_string(&action).unwrap_or_default();
                        let seq = queued.len();
                        let call_id = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                            .or_else(|| {
                                pending_web_search_ids
                                    .get_mut(&action_key)
                                    .and_then(Vec::pop)
                            })
                            .unwrap_or_else(|| format!("web_search:{seq}"));
                        queued.push(tool_use(
                            ts,
                            model_for(&current_turn_id, &turn_models),
                            call_id.clone(),
                            "WebSearch",
                            action,
                        ));
                        if call_id.starts_with("web_search:") {
                            unresolved_web_search_indices
                                .entry(action_key)
                                .or_default()
                                .push(queued.len() - 1);
                        }
                    }
                    // Other protocol items have no Common representation.
                    _ => {}
                }
            }
            // Other envelope kinds carry no conversational content.
            _ => {}
        }
    }

    // Drop a fallback only when this call occurrence has a canonical result.
    queued
        .into_iter()
        .filter(|q| {
            !q.is_fallback_result
                || q.result_key
                    .as_ref()
                    .is_none_or(|c| !canonical_results.contains(c))
        })
        .map(|q| Message {
            role: q.role,
            content: q.content,
            timestamp: q.timestamp,
            model: q.model,
            stop_reason: None,
            usage: q.usage,
        })
        .collect()
}

/// The canonical calls and results of one split `exec` call. A lone nested
/// call keeps the `exec` call's id; several get `<id>_<n>`.
fn split_exec_call(call_id: &str, decoded: Vec<codex_exec::Decoded>) -> (Vec<Block>, Vec<Block>) {
    let many = decoded.len() > 1;
    decoded
        .into_iter()
        .enumerate()
        .map(|(n, call)| {
            let id = if many {
                format!("{call_id}_{n}")
            } else {
                call_id.to_string()
            };
            let (name, input) = match call.name.as_str() {
                "exec_command" => normalize_shell_tool_input(call.args),
                "apply_patch" => normalize_apply_patch_input(call.args),
                _ => (call.name, call.args),
            };
            let (content, is_error) = match call.outcome {
                codex_exec::Outcome::Exited { code: 0, output }
                | codex_exec::Outcome::Text(output) => (output, false),
                // Claude's convention, which Common follows: a failed
                // command's result leads with its exit code.
                codex_exec::Outcome::Exited { code, output } => {
                    (format!("Exit code {code}\n{output}"), true)
                }
                codex_exec::Outcome::Failed(error) => (failure_reason(&error), true),
            };
            (
                Block::ToolUse {
                    id: id.clone(),
                    tool: Tool::from_canonical(&name, input),
                },
                Block::ToolResult {
                    tool_use_id: id,
                    content: ToolOutput::Text(content),
                    is_error,
                },
            )
        })
        .unzip()
}

const APPROVAL_REFUSAL: &str = "This command requires approval";

/// The reason a code-mode script failed, without the wrappers Codex puts
/// around it: `Script error:\n`, and for a command it did not start,
/// `exec_command failed: CreateProcess { message: "Rejected(\"…\")" }`
/// (two levels of Rust debug quoting). A command its policy refused
/// (`` `cmd` rejected: reason ``) never ran: canonically, that is the
/// refusal Claude Code reports for a command it was not allowed to run.
fn failure_reason(error: &str) -> String {
    let error = error.strip_prefix("Script error:\n").unwrap_or(error);
    let rejected = error
        .strip_prefix("exec_command failed: CreateProcess { message: ")
        .and_then(|rest| rest.strip_suffix(" }"))
        .and_then(debug_unquote)
        .and_then(|message| debug_unquote(message.strip_prefix("Rejected(")?.strip_suffix(')')?));
    match rejected {
        Some(text) if text.starts_with('`') && text.contains("` rejected: ") => {
            APPROVAL_REFUSAL.to_string()
        }
        Some(text) => text,
        None => error.to_string(),
    }
}

/// The text of a Rust `{:?}`-quoted string, or `None` if `quoted` is not one.
fn debug_unquote(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '0' => out.push('\0'),
            other @ ('"' | '\\' | '\'') => out.push(other),
            _ => return None,
        }
    }
    Some(out)
}

fn plain(role: Role, content: Vec<Block>, ts: DateTime<Utc>, model: Option<String>) -> Queued {
    Queued {
        role,
        content,
        timestamp: ts,
        model,
        usage: None,
        result_key: None,
        is_fallback_result: false,
    }
}

fn tool_use(
    ts: DateTime<Utc>,
    model: Option<String>,
    id: String,
    name: &str,
    input: Value,
) -> Queued {
    Queued {
        role: Role::Assistant,
        content: vec![Block::ToolUse {
            id,
            tool: Tool::from_canonical(name, input),
        }],
        timestamp: ts,
        model,
        usage: None,
        result_key: None,
        is_fallback_result: false,
    }
}

fn tool_result(
    ts: DateTime<Utc>,
    result_key: (String, usize),
    content: ToolOutput,
    is_error: bool,
    is_fallback: bool,
) -> Queued {
    Queued {
        role: Role::User,
        content: vec![Block::ToolResult {
            tool_use_id: result_key.0.clone(),
            content,
            is_error,
        }],
        timestamp: ts,
        model: None,
        usage: None,
        result_key: Some(result_key),
        is_fallback_result: is_fallback,
    }
}

// ── codec: from_common ─────────────────────────────────────────────────

/// Render a canonical conversation as a Codex 0.17x rollout: one turn
/// (`task_started`, `turn_context`, …, `task_complete`) per user prompt, and
/// every tool call as the code-mode `exec` call Codex itself makes, its
/// result as the list output `exec` returns (see [`codex_exec`]).
fn messages_to_lines(meta: &Meta, messages: &[Message]) -> Vec<Line> {
    let mut writer = Writer {
        meta,
        lines: Vec::new(),
        calls: HashMap::new(),
        turn: None,
        turns: 0,
        last_agent_message: None,
    };
    writer.session_meta();
    let finals = final_answers(messages);
    for (i, (msg, is_final)) in messages.iter().zip(finals).enumerate() {
        if is_prompt(msg) || writer.turn.is_none() {
            writer.end_turn(&msg.timestamp);
            // The reader gives a turn's model to its last reply.
            let model = messages[i..]
                .iter()
                .enumerate()
                .take_while(|(j, m)| *j == 0 || !is_prompt(m))
                .filter_map(|(_, m)| m.model.as_deref())
                .last();
            writer.start_turn(msg, model);
        }
        writer.message(msg, is_final);
    }
    if let Some(last) = messages.last() {
        writer.end_turn(&last.timestamp);
    }
    writer.lines
}

fn is_prompt(msg: &Message) -> bool {
    msg.role == Role::User
        && msg
            .content
            .iter()
            .any(|b| !matches!(b, Block::ToolResult { .. }))
}

/// Whether each message's text is the turn's final answer: an assistant
/// message with no tool call after it before the next prompt.
fn final_answers(messages: &[Message]) -> Vec<bool> {
    let mut out = vec![false; messages.len()];
    let mut tool_after = false;
    for (i, msg) in messages.iter().enumerate().rev() {
        let calls = msg
            .content
            .iter()
            .any(|b| matches!(b, Block::ToolUse { .. }));
        match msg.role {
            Role::Assistant => {
                out[i] = !tool_after && !calls;
                tool_after |= calls;
            }
            Role::User => {
                if is_prompt(msg) {
                    tool_after = false;
                }
            }
        }
    }
    out
}

struct Writer<'a> {
    meta: &'a Meta,
    lines: Vec<Line>,
    /// Calls awaiting their result, by canonical tool id.
    calls: HashMap<String, Pending>,
    turn: Option<String>,
    turns: usize,
    last_agent_message: Option<String>,
}

/// An `exec` call written, waiting for the result to render.
struct Pending {
    call_id: String,
    kind: Nested,
    /// The shell command an `exec_command` call runs.
    cmd: Option<String>,
    at: DateTime<Utc>,
}

/// How a nested call's result renders in the `exec` output.
#[derive(Clone, Copy)]
enum Nested {
    /// `exec_command`: an exit-code chunk.
    Shell,
    /// `exec_command` running `nl -ba`: Claude's `N\tline` re-numbered.
    Read { limit: Option<u64> },
    /// `exec_command` running `rg`: Claude's `Found N files` header, which
    /// only a Grep file list has, dropped.
    Search { file_list: bool },
    /// `apply_patch`: `{}` on success.
    Patch,
    /// Any other nested tool: its text.
    Plain,
    /// An `exec` script kept whole: its own output items.
    Script,
}

impl Writer<'_> {
    fn id(&self, salt: &str) -> uuid::Uuid {
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("{}:{salt}", self.meta.id).as_bytes(),
        )
    }

    fn push(&mut self, ts: &DateTime<Utc>, kind: &str, payload: Value) {
        self.lines.push(meta_line(ts, kind, payload));
    }

    /// `session_meta`. Codex requires `model_provider` to name a real
    /// provider, or resume fails with an empty "Model provider not found";
    /// `base_instructions` may be null (Codex substitutes its own). The
    /// account-bound keys native rollouts carry (`creator_*`,
    /// `account_scoped`) are not written: they are not ours to claim.
    fn session_meta(&mut self) {
        let meta = self.meta;
        let cwd = meta.cwd.clone().unwrap_or_default();
        let mut payload = json!({
            "id": meta.id,
            "session_id": meta.id,
            "timestamp": meta.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
            "cwd": cwd,
            "runtime_workspace_roots": [cwd],
            "originator": "codex_cli_rs",
            "cli_version": meta.cli_version.clone().unwrap_or_default(),
            "source": "cli",
            "thread_source": "user",
            "model_provider": "openai",
            "base_instructions": Value::Null,
        });
        if let Some(branch) = meta.git_branch.as_deref()
            && let Value::Object(obj) = &mut payload
        {
            obj.insert("git".into(), json!({ "branch": branch }));
        }
        self.push(&meta.timestamp, "session_meta", payload);
    }

    fn start_turn(&mut self, msg: &Message, model: Option<&str>) {
        let turn_id = self.id(&format!("turn:{}", self.turns)).to_string();
        self.turns += 1;
        self.push(
            &msg.timestamp,
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": turn_id,
                "started_at": msg.timestamp.timestamp(),
                "collaboration_mode_kind": "default",
            }),
        );
        let mut context = json!({
            "turn_id": turn_id,
            "cwd": self.meta.cwd.clone().unwrap_or_default(),
        });
        if let Some(model) = model.or(self.meta.model.as_deref())
            && let Value::Object(obj) = &mut context
        {
            obj.insert("model".into(), Value::String(model.into()));
        }
        self.push(&msg.timestamp, "turn_context", context);
        self.turn = Some(turn_id);
    }

    fn end_turn(&mut self, ts: &DateTime<Utc>) {
        if let Some(turn_id) = self.turn.take() {
            let last = self.last_agent_message.take();
            self.push(
                ts,
                "event_msg",
                json!({ "type": "task_complete", "turn_id": turn_id, "last_agent_message": last }),
            );
        }
    }

    fn message(&mut self, msg: &Message, is_final: bool) {
        let mut content: Vec<Value> = Vec::new();
        for block in &msg.content {
            match block {
                Block::Text { text } => content.push(text_item(msg.role, text)),
                Block::Artifact { artifact } => {
                    content.push(text_item(msg.role, &artifact.display_text()));
                }
                Block::Image { source } => content.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:{};{},{}", source.media_type, source.source_type, source.data),
                })),
                Block::Thinking {
                    text, encrypted, ..
                } => {
                    self.flush(msg, &mut content, is_final);
                    let summary: Vec<Value> = if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![json!({ "type": "summary_text", "text": text })]
                    };
                    self.push(
                        &msg.timestamp,
                        "response_item",
                        json!({ "type": "reasoning", "summary": summary, "encrypted_content": encrypted }),
                    );
                }
                Block::ToolUse { id, tool } => {
                    self.flush(msg, &mut content, is_final);
                    self.call(&msg.timestamp, id, tool);
                }
                Block::ToolResult {
                    tool_use_id,
                    content: output,
                    is_error,
                } => {
                    self.flush(msg, &mut content, is_final);
                    self.result(&msg.timestamp, tool_use_id, output, *is_error);
                }
            }
        }
        self.flush(msg, &mut content, is_final);
        if msg.role == Role::Assistant
            && let Some(usage) = msg.usage.as_ref()
        {
            self.push(
                &msg.timestamp,
                "event_msg",
                json!({
                    "type": "token_count",
                    "info": { "last_token_usage": {
                        "input_tokens": usage.input_tokens,
                        "output_tokens": usage.output_tokens,
                        "cached_input_tokens": usage.cache_read_input_tokens.unwrap_or(0),
                    }},
                }),
            );
        }
    }

    /// Write the message items gathered so far, and the `item_completed`
    /// event Codex logs beside each.
    fn flush(&mut self, msg: &Message, content: &mut Vec<Value>, is_final: bool) {
        if content.is_empty() {
            return;
        }
        let items = std::mem::take(content);
        let text: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        let text = text.join("\n\n");
        let seq = self.lines.len();
        let (payload, item) = match msg.role {
            Role::User => (
                json!({ "type": "message", "role": "user", "content": items }),
                json!({
                    "type": "UserMessage",
                    "id": self.id(&format!("item:{seq}")).to_string(),
                    "content": [{ "type": "text", "text": text, "text_elements": [] }],
                }),
            ),
            Role::Assistant => {
                let phase = if is_final {
                    "final_answer"
                } else {
                    "commentary"
                };
                self.last_agent_message = Some(text.clone());
                (
                    json!({ "type": "message", "role": "assistant", "content": items, "phase": phase }),
                    json!({
                        "type": "AgentMessage",
                        "id": format!("msg_{}", self.id(&format!("item:{seq}")).simple()),
                        "content": [{ "type": "Text", "text": text }],
                        "phase": phase,
                    }),
                )
            }
        };
        let millis = msg.timestamp.timestamp_millis();
        self.push(
            &msg.timestamp,
            "event_msg",
            json!({
                "type": "item_completed",
                "thread_id": self.meta.id,
                "turn_id": self.turn,
                "item": item,
                "started_at_ms": millis,
                "completed_at_ms": millis,
            }),
        );
        self.push(&msg.timestamp, "response_item", payload);
    }

    fn call(&mut self, ts: &DateTime<Utc>, id: &str, tool: &Tool) {
        let call_id = self.call_id(id);
        let Some((name, args, kind)) = nested_call(tool) else {
            // A user's slash command is no model call: keep its record.
            let (name, input) = tool.to_canonical();
            self.push(
                ts,
                "response_item",
                json!({
                    "type": "function_call",
                    "name": openai_tool_name(&name),
                    "arguments": input.to_string(),
                    "call_id": call_id,
                }),
            );
            return;
        };
        let cmd = (name == "exec_command")
            .then(|| args.get("cmd").and_then(Value::as_str).map(str::to_string))
            .flatten();
        let input = match (&kind, &args) {
            (Nested::Script, Value::String(script)) => script.clone(),
            _ => codex_exec::script(&[(name.as_str(), &args)]),
        };
        self.push(
            ts,
            "response_item",
            json!({
                "type": "custom_tool_call",
                "status": "completed",
                "call_id": call_id,
                "name": "exec",
                "input": input,
            }),
        );
        self.calls.insert(
            id.to_string(),
            Pending {
                call_id,
                kind,
                cmd,
                at: *ts,
            },
        );
    }

    fn result(&mut self, ts: &DateTime<Utc>, id: &str, output: &ToolOutput, is_error: bool) {
        let Some(pending) = self.calls.remove(id) else {
            let call_id = self.call_id(id);
            self.push(
                ts,
                "response_item",
                json!({ "type": "function_call_output", "call_id": call_id, "output": tool_output_text(output) }),
            );
            return;
        };
        let millis = (*ts - pending.at).num_milliseconds().max(0);
        let wall = f64::from(u32::try_from(millis).unwrap_or(u32::MAX)) / 1000.0;
        let chunk_id = self.id(&format!("chunk:{id}")).simple().to_string();
        let items = exec_output(
            pending.kind,
            pending.cmd.as_deref(),
            output,
            is_error,
            wall,
            &chunk_id[..6],
        );
        self.push(
            ts,
            "response_item",
            json!({ "type": "custom_tool_call_output", "call_id": pending.call_id, "output": items }),
        );
    }

    /// Codex's call id shape, `call_<32 hex>`; a foreign id maps to one
    /// derived from it, so the same session converts to the same ids.
    fn call_id(&self, id: &str) -> String {
        let native = id.strip_prefix("call_").is_some_and(|hex| {
            hex.len() == 32 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
        });
        if native {
            id.to_string()
        } else {
            format!("call_{}", self.id(&format!("call:{id}")).simple())
        }
    }
}

fn text_item(role: Role, text: &str) -> Value {
    let kind = match role {
        Role::Assistant => "output_text",
        Role::User => "input_text",
    };
    json!({ "type": kind, "text": text })
}

/// The nested tool a canonical call is made with in code mode, its
/// argument, and how its result renders. `None` for a user's slash command.
fn nested_call(tool: &Tool) -> Option<(String, Value, Nested)> {
    let shell = |cmd: String, kind| Some(("exec_command".to_string(), json!({ "cmd": cmd }), kind));
    let patch = |patch: String| {
        Some((
            "apply_patch".to_string(),
            Value::String(patch),
            Nested::Patch,
        ))
    };
    match tool {
        Tool::Command { .. } => None,
        Tool::Bash {
            command, workdir, ..
        } => {
            // `exec_command` takes `cmd`/`workdir`; Bash's timeout,
            // description and background flag have no slot there.
            let mut args = Map::new();
            args.insert("cmd".into(), Value::String(command.clone()));
            if let Some(dir) = workdir {
                args.insert("workdir".into(), Value::String(dir.clone()));
            }
            Some((
                "exec_command".to_string(),
                Value::Object(args),
                Nested::Shell,
            ))
        }
        Tool::Read {
            file_path,
            offset,
            limit,
        } => shell(
            read_command(file_path, *offset, *limit),
            Nested::Read { limit: *limit },
        ),
        Tool::Write { file_path, content } => patch(apply_patch_add(file_path, content)),
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            ..
        } => patch(apply_patch_update(file_path, &[(old_string, new_string)])),
        Tool::MultiEdit { file_path, edits } => patch(apply_patch_update(
            file_path,
            &edits
                .iter()
                .map(|e| (e.old_string.as_str(), e.new_string.as_str()))
                .collect::<Vec<_>>(),
        )),
        Tool::Raw { tool_name, input } => match tool_name.as_str() {
            "ApplyPatch" => patch(match input.get("patch").and_then(Value::as_str) {
                Some(text) => text.to_string(),
                None => match input {
                    Value::String(text) => text.clone(),
                    // Even a malformed historical call must satisfy Codex's
                    // string input type. The reader decodes JSON strings.
                    other => other.to_string(),
                },
            }),
            "exec" => Some(("exec".to_string(), input.clone(), Nested::Script)),
            "write_stdin" => Some(("write_stdin".to_string(), input.clone(), Nested::Shell)),
            "Glob" => {
                glob_command(input).and_then(|cmd| shell(cmd, Nested::Search { file_list: false }))
            }
            "Grep" => {
                let file_list = matches!(
                    input.get("output_mode").and_then(Value::as_str),
                    None | Some("files_with_matches")
                );
                grep_command(input).and_then(|cmd| shell(cmd, Nested::Search { file_list }))
            }
            name => Some((script_tool_name(name), input.clone(), Nested::Plain)),
        }
        .or_else(|| Some((script_tool_name(tool_name), input.clone(), Nested::Plain))),
    }
}

/// A foreign tool's name as a property of the script's `tools` object:
/// [`openai_tool_name`] keeps `-` and leading digits, which `tools.<name>`
/// cannot spell.
fn script_tool_name(name: &str) -> String {
    let name = openai_tool_name(name).replace('-', "_");
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{name}")
    } else {
        name
    }
}

/// `nl -ba` prints a file the way Claude's Read shows it: every line
/// numbered.
fn read_command(path: &str, offset: Option<u64>, limit: Option<u64>) -> String {
    let path = super::shell_quote(path);
    match (offset, limit) {
        (None, None) => format!("nl -ba {path}"),
        (start, limit) => {
            let start = start.unwrap_or(1).max(1);
            let end = limit.map_or_else(
                || "$".to_string(),
                |n| start.saturating_add(n.max(1) - 1).to_string(),
            );
            format!("nl -ba {path} | sed -n '{start},{end}p'")
        }
    }
}

fn glob_command(input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "pattern" | "path"))
    {
        return None;
    }
    let pattern = super::shell_quote(obj.get("pattern")?.as_str()?);
    Some(match obj.get("path").and_then(Value::as_str) {
        Some(path) => format!("rg --files -g {pattern} {}", super::shell_quote(path)),
        None => format!("rg --files -g {pattern}"),
    })
}

/// Claude's Grep is ripgrep underneath: its arguments are rg's flags.
fn grep_command(input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    let mut cmd = vec!["rg".to_string()];
    let mut head = None;
    match obj.get("output_mode").and_then(Value::as_str) {
        None | Some("files_with_matches") => cmd.push("-l".into()),
        Some("count") => cmd.push("-c".into()),
        Some("content") => {
            if obj.get("-n").and_then(Value::as_bool) != Some(false) {
                cmd.push("-n".into());
            }
        }
        Some(_) => return None,
    }
    for (key, value) in obj {
        match (key.as_str(), value) {
            ("pattern" | "path" | "output_mode" | "-n", _)
            | ("-i" | "multiline", Value::Bool(false)) => {}
            ("-i", Value::Bool(true)) => cmd.push("-i".into()),
            ("multiline", Value::Bool(true)) => cmd.push("-U --multiline-dotall".into()),
            ("-A" | "-B" | "-C", Value::Number(n)) => cmd.push(format!("{key} {n}")),
            ("glob", Value::String(g)) => cmd.push(format!("-g {}", super::shell_quote(g))),
            ("type", Value::String(t)) => cmd.push(format!("-t {}", super::shell_quote(t))),
            ("head_limit", Value::Number(n)) => head = Some(n.to_string()),
            _ => return None,
        }
    }
    let pattern = obj.get("pattern")?.as_str()?;
    // rg would read a leading `-` as an option.
    if pattern.starts_with('-') {
        cmd.push("-e".into());
    }
    cmd.push(super::shell_quote(pattern));
    if let Some(path) = obj.get("path").and_then(Value::as_str) {
        cmd.push(super::shell_quote(path));
    }
    let cmd = cmd.join(" ");
    Some(match head {
        Some(n) => format!("{cmd} | head -n {n}"),
        None => cmd,
    })
}

/// The `exec` output list for one nested call's result.
fn exec_output(
    kind: Nested,
    cmd: Option<&str>,
    output: &ToolOutput,
    is_error: bool,
    wall: f64,
    chunk_id: &str,
) -> Vec<Value> {
    let text = tool_output_text(output);
    match kind {
        Nested::Script => match output {
            ToolOutput::Json(Value::Array(items)) => items.clone(),
            // The reader joined the status header to the output; Codex reads
            // a failure from the header standing alone as the first item.
            _ => match script_header_end(&text) {
                Some(end) if end < text.len() => vec![
                    codex_exec::text_item(&text[..end]),
                    codex_exec::text_item(&text[end..]),
                ],
                _ => vec![codex_exec::text_item(&text)],
            },
        },
        Nested::Shell | Nested::Read { .. } | Nested::Search { .. } => {
            let (code, out) = exit_and_output(&text, is_error);
            match code {
                // A failure with no exit code never ran: the script raised,
                // for a refused command in Codex's own refusal shape.
                None => vec![
                    codex_exec::header(true, wall),
                    codex_exec::text_item(&format!(
                        "Script error:\n{}",
                        cmd.filter(|_| out == APPROVAL_REFUSAL)
                            .map_or(out.clone(), |cmd| refusal(cmd, &out))
                    )),
                ],
                Some(code) => {
                    let out = match kind {
                        Nested::Read { limit } if code == 0 => {
                            numbered_lines(&out, limit).unwrap_or(out)
                        }
                        Nested::Search { file_list } => search_output(&out, file_list),
                        _ => out,
                    };
                    let code = if matches!(kind, Nested::Search { .. }) && out.is_empty() {
                        1
                    } else {
                        code
                    };
                    vec![
                        codex_exec::header(false, wall),
                        codex_exec::chunk(chunk_id, wall, code, &out),
                    ]
                }
            }
        }
        Nested::Patch if !is_error => {
            vec![codex_exec::header(false, wall), codex_exec::text_item("{}")]
        }
        Nested::Patch | Nested::Plain if is_error => vec![
            codex_exec::header(true, wall),
            codex_exec::text_item(&format!("Script error:\n{text}")),
        ],
        Nested::Patch | Nested::Plain => {
            vec![
                codex_exec::header(false, wall),
                codex_exec::text_item(&text),
            ]
        }
    }
}

/// How Codex reports a command it refused to start: the reason inside two
/// levels of Rust debug quoting, after the command as `bash -lc` ran it.
fn refusal(cmd: &str, reason: &str) -> String {
    let quoted = format!("'{}'", cmd.replace('\'', "'\"'\"'"));
    let rejected = format!(
        "Rejected({:?})",
        format!("`/bin/bash -lc {quoted}` rejected: {reason}")
    );
    format!("exec_command failed: CreateProcess {{ message: {rejected:?} }}")
}

/// The exit code and output of a canonical shell result: Claude's
/// `Exit code N\n` lead on a failure, 0 on success, and none for a failure
/// that carries no code (the command was refused or never ran).
fn exit_and_output(text: &str, is_error: bool) -> (Option<i64>, String) {
    if !is_error {
        return (Some(0), text.to_string());
    }
    match crate::common::exit_header(text) {
        Some((output, code)) => (Some(code), output.to_string()),
        None => (None, text.to_string()),
    }
}

/// Claude's Read text (`N\tline`) as `nl -ba` prints it. The empty line
/// Claude numbers after a file's last newline is not a line to `nl`; a page
/// that filled its limit ended before the file did, so its blank last line is
/// real.
fn numbered_lines(text: &str, limit: Option<u64>) -> Option<String> {
    let mut lines: Vec<(u64, &str)> = text
        .split('\n')
        .map(|line| {
            let (n, rest) = line.split_once('\t')?;
            Some((n.trim_start().parse().ok()?, rest))
        })
        .collect::<Option<_>>()?;
    let full_page = limit.is_some_and(|limit| u64::try_from(lines.len()) == Ok(limit));
    if lines.len() > 1 && !full_page && lines.last().is_some_and(|(_, l)| l.is_empty()) {
        lines.pop();
    }
    Some(lines.iter().fold(String::new(), |mut out, (n, l)| {
        let _ = writeln!(out, "{n:>6}\t{l}");
        out
    }))
}

/// Claude's Grep/Glob text as rg prints it: no `Found N files` lead, and
/// nothing at all for no match.
fn search_output(text: &str, file_list: bool) -> String {
    if matches!(text.trim(), "No files found" | "No matches found") {
        return String::new();
    }
    let first = text.lines().next().unwrap_or_default();
    let found = file_list
        && first
            .strip_prefix("Found ")
            .and_then(|rest| rest.split_once(' '))
            .is_some_and(|(n, rest)| {
                n.parse::<u64>().is_ok()
                    && ["files", "file"].iter().any(|unit| {
                        rest.strip_prefix(unit)
                            .is_some_and(|tail| tail.is_empty() || tail.starts_with(" limit: "))
                    })
            });
    if found {
        text.split_once('\n')
            .map_or_else(String::new, |(_, rest)| rest.to_string())
    } else {
        text.to_string()
    }
}

/// The `*** Update File` envelope the inbound parser folds back into Edit
/// (one hunk) or keeps as `ApplyPatch` (several). `replace_all` has no
/// envelope equivalent; each hunk applies once.
fn apply_patch_update(file_path: &str, hunks: &[(&str, &str)]) -> String {
    let mut patch = vec![
        "*** Begin Patch".to_string(),
        format!("*** Update File: {file_path}"),
    ];
    for (old, new) in hunks {
        patch.push("@@".to_string());
        patch.extend(old.lines().map(|l| format!("-{l}")));
        patch.extend(new.lines().map(|l| format!("+{l}")));
    }
    patch.push("*** End Patch".to_string());
    patch.join("\n")
}

/// Rebuild the `*** Add File` envelope the inbound parser folds into `Write`.
fn apply_patch_add(file_path: &str, content: &str) -> String {
    let mut patch = vec![
        "*** Begin Patch".to_string(),
        format!("*** Add File: {file_path}"),
    ];
    patch.extend(content.lines().map(|l| format!("+{l}")));
    patch.push("*** End Patch".to_string());
    patch.join("\n")
}

/// The `OpenAI` API validates replayed function-call names with `[A-Za-z0-9_-]+`.
/// Foreign harnesses permit broader names, so replace unsupported characters
/// at the Codex boundary and give an empty historical name a stable fallback.
fn openai_tool_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "tool".to_string()
    } else {
        safe
    }
}

fn meta_line(ts: &DateTime<Utc>, kind: &str, payload: Value) -> Line {
    meta_line_str(
        &ts.to_rfc3339_opts(SecondsFormat::Millis, true),
        kind,
        payload,
    )
}

fn meta_line_str(ts: &str, kind: &str, payload: Value) -> Line {
    Line {
        timestamp: Some(ts.to_string()),
        kind: kind.to_string(),
        payload,
        extra: Map::new(),
    }
}

// ── store ──────────────────────────────────────────────────────────────

/// Reads and writes Codex rollouts under a sessions root (default
/// `~/.codex/sessions`).
#[derive(Debug, Clone)]
pub struct CodexStore {
    pub sessions_dir: PathBuf,
    /// Codex's own `/archive` (TUI) and `codex archive`/`codex unarchive`
    /// (CLI) move a rollout out of the dated `sessions_dir` tree into this
    /// flat sibling directory, `archived_sessions`. `None` when unknown, as
    /// for a `sessions_dir` built by hand that isn't under a Codex home.
    pub archived_sessions_dir: Option<PathBuf>,
}

impl CodexStore {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
            archived_sessions_dir: None,
        }
    }

    /// Also discover and delete rollouts Codex has archived into `dir`.
    /// New sessions are always written to `sessions_dir`.
    #[must_use]
    pub fn with_archived_sessions_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.archived_sessions_dir = Some(dir.into());
        self
    }

    /// The default sessions root: `$CODEX_HOME/sessions` when set (Codex
    /// honors that override before its home lookup), else `~/.codex/sessions`.
    /// `archived_sessions_dir` is set to the matching sibling
    /// `archived_sessions` directory.
    #[must_use]
    pub fn default_root() -> Option<Self> {
        std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".codex")))
            .map(|codex_home| {
                Self::new(codex_home.join("sessions"))
                    .with_archived_sessions_dir(codex_home.join("archived_sessions"))
            })
    }
}

impl Store for CodexStore {
    type H = Codex;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<PathBuf>>> {
        let mut files = Vec::new();
        if self.sessions_dir.is_dir() {
            collect_rollouts(&self.sessions_dir, &mut files);
        }
        // A missing sessions root or archived directory means no sessions
        // there, not an error; `files` is simply left short.
        if let Some(archived) = self.archived_sessions_dir.as_deref()
            && archived.is_dir()
        {
            collect_rollouts(archived, &mut files);
        }
        Ok(super::filter_map_parallel(&files, |path| {
            // A rollout that fails to read, or lacks a session_meta with
            // an id, is not a resumable session. Only session_meta lines
            // are parsed — message payloads are skipped whole — and the
            // read stops at the first session_meta carrying the id, which
            // is line one of a well-formed rollout. Reading the rest would
            // mean pulling every byte of every rollout on the machine
            // through a JSON probe to learn nothing more.
            let has_id = |l: &Line| l.payload.get("id").and_then(Value::as_str).is_some();
            let rollout = open_rollout(path).ok()?;
            let mut first: Option<Line> = None;
            let mut found_id = false;
            for line in rollout.lines().map_while(io::Result::ok) {
                if line.trim().is_empty() || !is_session_meta(&line) {
                    continue;
                }
                let Ok(parsed) = serde_json::from_str::<Line>(&line) else {
                    continue;
                };
                found_id = has_id(&parsed);
                if first.is_none() {
                    first = Some(parsed);
                }
                if found_id {
                    break;
                }
            }
            let first = first?;
            found_id.then(|| {
                let mut meta = meta_from_lines(std::slice::from_ref(&first));
                if meta.id.is_empty() {
                    meta.id = file_id(path);
                }
                Discovered {
                    meta,
                    reference: path.clone(),
                }
            })
        }))
    }

    fn load(&self, reference: &PathBuf) -> Result<Transcript<Codex>> {
        let mut transcript = Codex::from_text(&read_rollout(reference)?)?;
        if transcript.meta.id.is_empty() {
            transcript.meta.id = file_id(reference);
        }
        Ok(transcript)
    }

    fn save(&self, transcript: &Transcript<Codex>) -> Result<Saved<PathBuf>> {
        let id = transcript.meta.id.clone();
        super::checked_id_component(Codex::NAME, &id)?;
        let t = &transcript.meta.timestamp;
        let dir = self
            .sessions_dir
            .join(format!("{:04}", t.year()))
            .join(format!("{:02}", t.month()))
            .join(format!("{:02}", t.day()));
        fs::create_dir_all(&dir)?;
        let compact = t.format("%Y-%m-%dT%H-%M-%S").to_string();
        let path = dir.join(format!("rollout-{compact}-{id}.jsonl"));
        fs::write(&path, Codex::to_text(transcript)?)?;
        Ok(Saved {
            id,
            reference: path,
        })
    }

    /// Removes a Codex rollout log. Guarded on shape and containment:
    /// the reference must be a `.jsonl` or `.jsonl.zst` file resolving within
    /// `sessions_dir` or the configured `archived_sessions_dir`. Neither root
    /// itself is deletable.
    fn delete(&self, reference: &PathBuf) -> Result<()> {
        if reference.extension().is_none_or(|ext| ext != "jsonl") && !is_compressed(reference) {
            return Err(Error::Malformed {
                harness: Codex::NAME,
                detail: format!("not a codex session file: {}", reference.display()),
            });
        }
        let canon = reference.canonicalize()?;
        // Either directory can be absent, including the active tree when
        // every session has been archived. Only an existing, resolved root
        // can authorize deletion; symlink escapes fail this same check.
        let contained = std::iter::once(&self.sessions_dir)
            .chain(self.archived_sessions_dir.iter())
            .any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| canon.starts_with(&root) && canon != root)
            });
        if !contained {
            return Err(Error::Malformed {
                harness: Codex::NAME,
                detail: format!(
                    "refusing to delete outside the configured sessions roots: {}",
                    reference.display()
                ),
            });
        }
        Ok(fs::remove_file(canon)?)
    }

    fn fingerprints(&self, refs: &[PathBuf]) -> Result<HashMap<String, String>> {
        Ok(refs
            .iter()
            .map(|p| (p.to_string_lossy().into_owned(), file_fingerprint(p)))
            .collect())
    }
}

/// The `type` tag alone — the cheapest classification of a line. `kind` is
/// required, as on [`Line`], so a line the full parse would skip fails the
/// probe too.
#[derive(Deserialize)]
struct KindProbe {
    #[serde(rename = "type")]
    kind: String,
}

fn is_session_meta(line: &str) -> bool {
    serde_json::from_str::<KindProbe>(line).is_ok_and(|p| p.kind == "session_meta")
}

fn meta_from_lines(lines: &[Line]) -> Meta {
    let mut meta = Meta {
        id: String::new(),
        timestamp: Utc::now(),
        cwd: None,
        git_branch: None,
        title: None,
        cli_version: None,
        model: None,
        lineage: None,
    };
    // Only the first session_meta names the session.
    if let Some(p) = lines
        .iter()
        .find(|l| l.kind == "session_meta")
        .map(|l| &l.payload)
    {
        meta.id = p
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        meta.cwd = p.get("cwd").and_then(Value::as_str).map(String::from);
        meta.git_branch = p
            .get("git")
            .and_then(|g| g.get("branch"))
            .and_then(Value::as_str)
            .map(String::from);
        meta.cli_version = p
            .get("cli_version")
            .and_then(Value::as_str)
            .map(String::from);
        meta.model = p
            .get("model")
            .or_else(|| p.get("model_name"))
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(ts) = p
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts)
        {
            meta.timestamp = ts;
        }
        meta.lineage = lineage_from_session_meta(p);
    }
    meta
}

/// Codex's `session_meta.payload` names its parent two ways, per
/// `codex-rs/protocol.rs`'s `SessionMeta`/`SubAgentSource`:
///
/// - `source.subagent` present → this thread was spawned. The parent lives
///   in `source.subagent.thread_spawn.parent_thread_id` when that shape is
///   present; the guardian-review shape (`source.subagent.other == "guardian"`,
///   often paired with `thread_source == "guardian_review"`) and any other
///   subagent shape instead carry it in the top-level `parent_thread_id`.
/// - No `source.subagent`, but a top-level `parent_thread_id` → also a spawn
///   (reserved for a shape this file hasn't seen yet on this machine).
/// - Otherwise, `forked_from_id` → a fork (`/fork`, resume-from-point).
///
/// Spawn wins when both `source.subagent` and `forked_from_id` are present:
/// a subagent thread forked from the parent's history at spawn time carries
/// both, and the relationship that matters is that it was spawned.
fn lineage_from_session_meta(payload: &Value) -> Option<Lineage> {
    let top_level_parent = || {
        payload
            .get("parent_thread_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if let Some(subagent) = payload.get("source").and_then(|s| s.get("subagent")) {
        let parent = subagent
            .get("thread_spawn")
            .and_then(|spawn| spawn.get("parent_thread_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(top_level_parent)?;
        return Some(Lineage {
            parent,
            relation: Relation::Spawn,
        });
    }
    if let Some(parent) = top_level_parent() {
        return Some(Lineage {
            parent,
            relation: Relation::Spawn,
        });
    }
    payload
        .get("forked_from_id")
        .and_then(Value::as_str)
        .map(|parent| Lineage {
            parent: parent.to_string(),
            relation: Relation::Fork,
        })
}

fn collect_rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    // An unreadable directory contributes no rollouts.
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            // `file_type` doesn't follow symlinks: a link pointing back at an
            // ancestor would otherwise recurse forever. Symlinked directories
            // are skipped; symlinked rollout files still list.
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                collect_rollouts(&path, out);
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.starts_with("rollout-")
                && (has_extension(&path, "jsonl") || lists_compressed(&path))
            {
                out.push(path);
            }
        }
    }
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
}

/// Whether `path` names a rollout Codex has compressed: `….jsonl.zst`, per
/// upstream `codex-rs/rollout/src/compression.rs`.
fn is_compressed(path: &Path) -> bool {
    has_extension(path, "zst")
        && path
            .file_stem()
            .is_some_and(|stem| has_extension(Path::new(stem), "jsonl"))
}

/// Whether discovery lists a compressed rollout. Codex reads the plain file
/// when both forms are on disk, which they are for a moment while it
/// compresses or expands one, so only that one lists and the session doesn't
/// appear twice. Without the feature nothing could read it, so it isn't a
/// session.
fn lists_compressed(path: &Path) -> bool {
    cfg!(feature = "codex_zstd") && is_compressed(path) && !path.with_extension("").exists()
}

/// A rollout's lines, decoded as they're read when Codex has compressed it.
fn open_rollout(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let file = fs::File::open(path)?;
    if is_compressed(path) {
        decoded(file)
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

#[cfg(feature = "codex_zstd")]
fn decoded(file: fs::File) -> io::Result<Box<dyn BufRead>> {
    Ok(Box::new(BufReader::new(zstd::stream::read::Decoder::new(
        file,
    )?)))
}

#[cfg(not(feature = "codex_zstd"))]
fn decoded(_: fs::File) -> io::Result<Box<dyn BufRead>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a compressed rollout needs txcript's `codex_zstd` feature",
    ))
}

/// A whole rollout as text.
fn read_rollout(path: &Path) -> io::Result<String> {
    if !is_compressed(path) {
        return fs::read_to_string(path);
    }
    let mut text = String::new();
    open_rollout(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// The id a rollout's file name carries, in either form.
fn file_id(path: &Path) -> String {
    if is_compressed(path) {
        jsonl::file_id(&path.with_extension(""))
    } else {
        jsonl::file_id(path)
    }
}

// ── tool normalization (codex native → canonical) ──────────────────────

fn normalize_function_tool(name: &str, input: Value) -> (String, Value) {
    match name {
        "exec_command" | "shell" => normalize_shell_tool_input(input),
        _ => (name.to_string(), input),
    }
}

fn normalize_custom_tool(name: &str, input: Value) -> (String, Value) {
    match name {
        "apply_patch" => normalize_apply_patch_input(input),
        _ => (name.to_string(), input),
    }
}

fn normalize_shell_tool_input(input: Value) -> (String, Value) {
    match input {
        Value::Object(obj) => {
            let mut normalized = Map::new();
            if let Some(command) = obj
                .get("cmd")
                .and_then(command_value_to_display)
                .or_else(|| obj.get("command").and_then(command_value_to_display))
            {
                normalized.insert("command".to_string(), Value::String(command));
            }
            if let Some(workdir) = obj
                .get("workdir")
                .or_else(|| obj.get("cwd"))
                .and_then(Value::as_str)
            {
                normalized.insert("workdir".to_string(), Value::String(workdir.to_string()));
            }
            if normalized.is_empty() {
                ("Bash".to_string(), Value::Object(obj))
            } else {
                ("Bash".to_string(), Value::Object(normalized))
            }
        }
        // A non-object input has no fields to normalize; pass it through.
        other => ("Bash".to_string(), other),
    }
}

fn command_value_to_display(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let strings: Vec<String> = parts
                .iter()
                .filter_map(|part| match part {
                    Value::String(t) => Some(t.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(b.to_string()),
                    // Nulls and nested containers have no argv rendering.
                    Value::Null | Value::Array(_) | Value::Object(_) => None,
                })
                .collect();
            if strings.is_empty() {
                None
            } else if strings.len() >= 3
                && matches!(strings[0].as_str(), "bash" | "sh" | "zsh")
                && matches!(strings[1].as_str(), "-lc" | "-c")
            {
                Some(strings[2].clone())
            } else {
                Some(strings.join(" "))
            }
        }
        // Nulls, scalars, and objects are not command encodings.
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
    }
}

// Parser for the apply_patch envelope grammar.
#[allow(clippy::too_many_lines)]
fn normalize_apply_patch_input(input: Value) -> (String, Value) {
    enum Op {
        Add {
            file_path: String,
            content: String,
        },
        Update {
            file_path: String,
            old: String,
            new: String,
        },
    }
    struct Hunk {
        old: Vec<String>,
        new: Vec<String>,
    }
    enum Pending {
        Add {
            file_path: String,
            lines: Vec<String>,
        },
        Update {
            file_path: String,
            hunks: Vec<Hunk>,
            current: Option<Hunk>,
        },
    }
    impl Pending {
        fn finish(self) -> Option<Op> {
            match self {
                Pending::Add { file_path, lines } => Some(Op::Add {
                    file_path,
                    content: lines.join("\n"),
                }),
                Pending::Update {
                    file_path,
                    mut hunks,
                    current,
                } => {
                    if let Some(h) = current {
                        hunks.push(h);
                    }
                    // Only a single-hunk update maps onto one Edit.
                    <[Hunk; 1]>::try_from(hunks).ok().map(|[h]| Op::Update {
                        file_path,
                        old: h.old.join("\n"),
                        new: h.new.join("\n"),
                    })
                }
            }
        }
    }
    struct Parser {
        ops: Vec<Op>,
        current: Option<Pending>,
    }
    impl Parser {
        /// Fold one patch line into the state; `None` means the patch does
        /// not normalize and the caller keeps the raw envelope.
        fn feed(&mut self, line: &str) -> Option<()> {
            if line == "*** Begin Patch" || line == "*** End Patch" || line == "*** End of File" {
                // Envelope framing carries no file content.
                Some(())
            } else if let Some(fp) = line.strip_prefix("*** Add File: ") {
                self.flush()?;
                self.current = Some(Pending::Add {
                    file_path: fp.to_string(),
                    lines: Vec::new(),
                });
                Some(())
            } else if let Some(fp) = line.strip_prefix("*** Update File: ") {
                self.flush()?;
                self.current = Some(Pending::Update {
                    file_path: fp.to_string(),
                    hunks: Vec::new(),
                    current: None,
                });
                Some(())
            } else if line.starts_with("*** Delete File: ") || line.starts_with("*** Move to: ") {
                // Deletes and moves have no Write/Edit equivalent.
                None
            } else {
                match self.current.as_mut() {
                    Some(Pending::Add { lines, .. }) => {
                        if let Some(c) = line.strip_prefix('+') {
                            lines.push(c.to_string());
                        }
                    }
                    Some(Pending::Update { hunks, current, .. }) => {
                        if line.starts_with("@@") {
                            if let Some(h) = current.take() {
                                hunks.push(h);
                            }
                            *current = Some(Hunk {
                                old: Vec::new(),
                                new: Vec::new(),
                            });
                        } else if let Some(h) = current.as_mut() {
                            if let Some(c) = line.strip_prefix(' ') {
                                h.old.push(c.to_string());
                                h.new.push(c.to_string());
                            } else if let Some(c) = line.strip_prefix('-') {
                                h.old.push(c.to_string());
                            } else if let Some(c) = line.strip_prefix('+') {
                                h.new.push(c.to_string());
                            }
                        }
                        // Update lines before the first @@ have no hunk to
                        // join; they are envelope noise.
                    }
                    // Content before any file header has no home.
                    None => {}
                }
                Some(())
            }
        }

        fn flush(&mut self) -> Option<()> {
            match self.current.take() {
                // Nothing pending is trivially flushed.
                None => Some(()),
                Some(p) => {
                    self.ops.push(p.finish()?);
                    Some(())
                }
            }
        }

        fn finish(mut self) -> Option<Vec<Op>> {
            self.flush()?;
            Some(self.ops)
        }
    }

    match input {
        Value::String(patch) => {
            let mut parser = Parser {
                ops: Vec::new(),
                current: None,
            };
            let single = patch
                .lines()
                .try_for_each(|line| parser.feed(line))
                .and_then(|()| parser.finish())
                // Only a lone Add/Update maps onto Write/Edit.
                .and_then(|ops| <[Op; 1]>::try_from(ops).ok());
            match single {
                Some([Op::Add { file_path, content }]) => (
                    "Write".to_string(),
                    json!({ "file_path": file_path, "content": content }),
                ),
                Some(
                    [
                        Op::Update {
                            file_path,
                            old,
                            new,
                        },
                    ],
                ) => (
                    "Edit".to_string(),
                    json!({ "file_path": file_path, "old_string": old, "new_string": new }),
                ),
                // Multi-op, delete/move, or malformed patches keep the raw
                // envelope with the touched paths listed.
                None => {
                    let files = apply_patch_file_paths(&patch);
                    (
                        "ApplyPatch".to_string(),
                        json!({ "patch": patch, "files": files }),
                    )
                }
            }
        }
        // A non-string input is not a patch envelope; pass it through.
        other => ("ApplyPatch".to_string(), other),
    }
}

fn apply_patch_file_paths(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|line| {
            line.strip_prefix("*** Update File: ")
                .or_else(|| line.strip_prefix("*** Add File: "))
                .or_else(|| line.strip_prefix("*** Delete File: "))
                .map(String::from)
        })
        .collect()
}

// ── payload parsing ────────────────────────────────────────────────────

fn parse_content_blocks(content: &Value) -> Vec<Block> {
    // Non-array content has no blocks.
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry.get("type").and_then(Value::as_str)? {
            "input_text" | "output_text" => {
                let text = entry.get("text")?.as_str()?.to_string();
                (!text.is_empty()).then_some(Block::Text { text })
            }
            "input_image" => {
                let url = entry.get("image_url")?.as_str()?;
                parse_data_url_image(url).map(|source| Block::Image { source })
            }
            // Other content kinds have no Common representation.
            _ => None,
        })
        .collect()
}

fn parse_data_url_image(image_url: &str) -> Option<ImageSource> {
    let (header, data) = image_url.split_once(',')?;
    let media_type = header
        .strip_prefix("data:")?
        .strip_suffix(";base64")?
        .to_string();
    Some(ImageSource {
        source_type: "base64".to_string(),
        media_type,
        data: data.to_string(),
    })
}

fn is_setup_message(content: &Value) -> bool {
    // A setup message is a non-empty block array in which every block is a
    // text block whose text is setup scaffolding.
    content.as_array().is_some_and(|arr| {
        !arr.is_empty()
            && arr.iter().all(|entry| {
                matches!(
                    entry.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text")
                ) && entry
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(is_setup_text)
            })
    })
}

/// `# AGENTS.md instructions[ for <dir>]\n\n<INSTRUCTIONS>\n…</INSTRUCTIONS>`,
/// the whole message, so a prompt that only quotes the heading stays.
fn is_agents_md(text: &str) -> bool {
    text.split_once('\n').is_some_and(|(first, rest)| {
        (first == "# AGENTS.md instructions" || first.starts_with("# AGENTS.md instructions for "))
            && rest.starts_with("\n<INSTRUCTIONS>\n")
            && rest.trim_end().ends_with("</INSTRUCTIONS>")
    })
}

fn is_setup_text(text: &str) -> bool {
    let t = text.trim_start();
    // Codex injects the project's AGENTS.md as a user message of its own.
    is_agents_md(t)
        || t.starts_with("<environment_context>")
        || t.starts_with("<permissions instructions>")
        || t.starts_with("<collaboration_mode>")
        || t.starts_with("<sandbox_mode>")
        || t.starts_with("<approval_policy>")
}

fn parse_reasoning_summary(payload: &Value) -> Option<String> {
    let summary = payload.get("summary")?.as_array()?;
    let parts: Vec<&str> = summary
        .iter()
        .filter_map(|e| {
            (e.get("type").and_then(Value::as_str) == Some("summary_text"))
                .then(|| e.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn parse_last_token_usage(payload: &Value) -> Option<Usage> {
    let usage = payload
        .get("info")
        .and_then(|i| i.get("last_token_usage"))?;
    Some(Usage {
        input_tokens: usage.get("input_tokens")?.as_u64()?,
        output_tokens: usage.get("output_tokens")?.as_u64()?,
        cache_read_input_tokens: usage.get("cached_input_tokens").and_then(Value::as_u64),
        cache_creation_input_tokens: None,
    })
}

fn format_exec_output(payload: &Value) -> String {
    // aggregated_output already interleaves both streams.
    if let Some(output) = payload.get("aggregated_output").and_then(Value::as_str) {
        output.to_string()
    } else {
        let stdout = payload
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let stderr = payload
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => format!("{stdout}\n{stderr}"),
            (false, true) => stdout.to_string(),
            (true, false) => stderr.to_string(),
            (true, true) => String::new(),
        }
    }
}

/// A tool output written as a list of content items (`input_text`,
/// `output_text`, `input_image`, ...). All-text lists collapse to their text,
/// one item per line; anything else is kept verbatim as JSON so no part of the
/// result is lost.
/// Read a content-item list output together with its error bit.
///
/// Codex keeps a call's `success` flag as internal metadata and never writes
/// it to the rollout: a content-item list serializes as the bare array. The
/// only on-disk failure signal is the status header code mode inserts as the
/// first item, `"{status}\nWall time ...\nOutput:\n"`, where `status` is
/// `Script failed` exactly when the script raised (`error_text` is set, so
/// `success` is false). `Script completed`, `Script terminated`, and
/// `Script running with cell ID ...` all carry `success: true`. Lists without
/// that header (MCP results, images) have no error signal and stay
/// non-errors, as string `function_call_output`s do.
fn parse_content_items_output(items: &[Value]) -> (ToolOutput, bool) {
    let is_error = items.first().is_some_and(|first| {
        first.get("type").and_then(Value::as_str) == Some("input_text")
            && first
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(is_failed_script_header)
    });
    (content_items_output(items), is_error)
}

/// Where a leading `Script completed|failed\nWall time …\nOutput:\n`
/// status header ends in `text`.
fn script_header_end(text: &str) -> Option<usize> {
    if !text.starts_with("Script completed\n") && !text.starts_with("Script failed\n") {
        return None;
    }
    let end = text.find("\nOutput:\n")? + "\nOutput:\n".len();
    (text[..end].lines().count() == 3).then_some(end)
}

/// `Script failed\nWall time <timing> seconds[ (...)]\nOutput:\n`, the
/// whole item and nothing else, so script output that merely starts with
/// those words is not mistaken for the header.
fn is_failed_script_header(text: &str) -> bool {
    text.strip_prefix("Script failed\nWall time ")
        .and_then(|rest| rest.strip_suffix("\nOutput:\n"))
        .is_some_and(|timing| !timing.contains('\n') && timing.contains(" seconds"))
}

fn content_items_output(items: &[Value]) -> ToolOutput {
    let texts: Option<Vec<&str>> = items
        .iter()
        .map(|item| match item.get("type").and_then(Value::as_str) {
            Some("input_text" | "output_text" | "text") => item.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    match texts {
        Some(texts) => {
            let mut out = String::new();
            for text in texts {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ToolOutput::Text(out)
        }
        None => ToolOutput::Json(Value::Array(items.to_vec())),
    }
}

fn parse_custom_tool_output(raw: &str) -> (ToolOutput, bool) {
    match parse_json_string_or_raw(raw) {
        Value::Object(ref obj) => {
            let content = match obj.get("output") {
                Some(Value::String(s)) => ToolOutput::Text(s.clone()),
                Some(other) => ToolOutput::Json(other.clone()),
                None => ToolOutput::Text(raw.to_string()),
            };
            let is_error = obj
                .get("metadata")
                .and_then(|m| m.get("exit_code"))
                .and_then(Value::as_i64)
                .is_some_and(|c| c != 0);
            (content, is_error)
        }
        Value::String(s) => (ToolOutput::Text(s), false),
        other => (ToolOutput::Json(other), false),
    }
}

fn format_web_search_result(payload: &Value) -> String {
    let action = payload.get("action").cloned().unwrap_or(Value::Null);
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    match action.get("type").and_then(Value::as_str) {
        Some("search") => action
            .get("queries")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|q| !q.is_empty())
            .unwrap_or_else(|| query.to_string()),
        Some("open_page") => action
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or(query)
            .to_string(),
        Some("find_in_page") => {
            let pattern = action.get("pattern").and_then(Value::as_str).unwrap_or("");
            let url = action.get("url").and_then(Value::as_str).unwrap_or(query);
            if pattern.is_empty() {
                url.to_string()
            } else if url.is_empty() {
                pattern.to_string()
            } else {
                format!("Find `{pattern}` in {url}")
            }
        }
        _ => serde_json::to_string(&action).unwrap_or_default(),
    }
}

fn parse_json_string_or_raw(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn parse_optional_json_string(raw: Option<&str>) -> Value {
    raw.map_or(Value::Object(Map::new()), parse_json_string_or_raw)
}

fn tool_output_text(out: &ToolOutput) -> String {
    match out {
        ToolOutput::Text(s) => s.clone(),
        ToolOutput::Json(v) => v.to_string(),
    }
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    s.parse::<DateTime<Utc>>().ok()
}

fn file_fingerprint(path: &Path) -> String {
    fs::metadata(path)
        .ok()
        .and_then(|m| {
            let len = m.len();
            m.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| format!("{}:{len}", d.as_nanos()))
        })
        .unwrap_or_default()
}

fn home() -> Option<PathBuf> {
    super::home_dir()
}

#[cfg(test)]
mod lineage_tests {
    #![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

    use super::lineage_from_session_meta;
    use crate::common::Relation;
    use serde_json::json;

    /// A plain session carries neither field: no lineage.
    #[test]
    fn no_field_means_no_lineage() {
        let payload = json!({"id": "s1"});
        assert!(lineage_from_session_meta(&payload).is_none());
    }

    /// `thread_spawn`'s nested `parent_thread_id` names the parent of a
    /// spawned subagent thread.
    #[test]
    fn thread_spawn_is_a_spawn() {
        let payload = json!({
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent-1"}}}
        });
        let lineage = lineage_from_session_meta(&payload).expect("spawn lineage");
        assert_eq!(lineage.parent, "parent-1");
        assert_eq!(lineage.relation, Relation::Spawn);
    }

    /// The guardian-review subagent shape carries its parent at the
    /// top level, not under `thread_spawn`.
    #[test]
    fn guardian_review_subagent_is_a_spawn_via_top_level_parent() {
        let payload = json!({
            "parent_thread_id": "parent-2",
            "source": {"subagent": {"other": "guardian"}},
            "thread_source": "guardian_review",
        });
        let lineage = lineage_from_session_meta(&payload).expect("spawn lineage");
        assert_eq!(lineage.parent, "parent-2");
        assert_eq!(lineage.relation, Relation::Spawn);
    }

    /// Any other `source.subagent` shape still falls back to the top-level
    /// `parent_thread_id` — the subagent signal alone means spawn.
    #[test]
    fn unrecognized_subagent_shape_still_falls_back_to_top_level_parent() {
        let payload = json!({
            "parent_thread_id": "parent-3",
            "source": {"subagent": {"something_new": true}},
        });
        let lineage = lineage_from_session_meta(&payload).expect("spawn lineage");
        assert_eq!(lineage.parent, "parent-3");
        assert_eq!(lineage.relation, Relation::Spawn);
    }

    /// A top-level `parent_thread_id` with no `source.subagent` at all is
    /// still a spawn (the design reserves this for a shape not yet seen).
    #[test]
    fn top_level_parent_without_subagent_is_a_spawn() {
        let payload = json!({"parent_thread_id": "parent-4"});
        let lineage = lineage_from_session_meta(&payload).expect("spawn lineage");
        assert_eq!(lineage.parent, "parent-4");
        assert_eq!(lineage.relation, Relation::Spawn);
    }

    /// No subagent signal, but `forked_from_id`: a fork.
    #[test]
    fn forked_from_id_alone_is_a_fork() {
        let payload = json!({"forked_from_id": "parent-5"});
        let lineage = lineage_from_session_meta(&payload).expect("fork lineage");
        assert_eq!(lineage.parent, "parent-5");
        assert_eq!(lineage.relation, Relation::Fork);
    }

    /// A subagent thread spawned from the parent's history carries both
    /// `source.subagent` and `forked_from_id`; spawn wins.
    #[test]
    fn spawn_wins_over_fork_when_both_present() {
        let payload = json!({
            "forked_from_id": "parent-6",
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent-6"}}},
        });
        let lineage = lineage_from_session_meta(&payload).expect("spawn lineage");
        assert_eq!(lineage.relation, Relation::Spawn);
    }
}
