//! `OpenCode`: a single `SQLite` database (`~/.local/share/opencode/opencode.db`).
//!
//! `OpenCode` 2.x keeps a session in `session_v2` and its flat, typed messages
//! in `session_message` (ordered by `seq`); 1.x used `session`, `message`, and
//! `part`. The native [`Body`](OpenCode) is [`Export`]: the 1.x export shape
//! `{info, messages: [{info, parts}]}` or the 2.x document `{info, messages}`
//! that `opencode session import` consumes. [`OpenCodeStore`] reads whichever
//! tables the database has (`session_v2` wins) read-only; `from_common` always
//! writes the 2.x document and `save` hands it to `opencode session import`.
//! The codec and native types are pure JSON and compile without the `opencode`
//! feature; only the store pulls in `rusqlite`.
//!
//! 1.x: a `part` of type `tool` splits into a [`Block::ToolUse`] on an
//! assistant message and a [`Block::ToolResult`] on the following user message,
//! matching the Anthropic shape. Synthetic text parts and internal bookkeeping
//! (step-start/finish, snapshot, patch, …) are dropped from the conversation
//! but preserved in the native body.
//!
//! 2.x: an `assistant` message carries its tool calls (result included) in
//! `content`; the same split applies. `idle`, `synthetic`, `system`,
//! `compaction`, and the `*-switched` messages are not conversation.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::common::{Block, ImageSource, Message, Meta, Role, StopReason, Tool, ToolOutput, Usage};
use crate::error::{Error, Result};
use crate::transcript::{Codec, Common, Harness, TextCodec, Transcript};

/// The `OpenCode` harness marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCode;

impl Harness for OpenCode {
    const NAME: &'static str = "opencode";
    type Body = Export;
}

/// `OpenCode`'s export document: a session header plus its messages, in the
/// 1.x or the 2.x shape. Only the 2.x shape is ever written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged, from = "Shape")]
pub enum Export {
    /// 1.x: each message carries its parts.
    V1 {
        info: Value,
        messages: Vec<MessageRecord>,
    },
    /// 2.x: flat messages tagged by `type` (user, assistant, idle, …).
    V2 { info: Value, messages: Vec<Value> },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Shape {
    V1 {
        info: Value,
        messages: Vec<MessageRecord>,
    },
    V2 {
        info: Value,
        messages: Vec<Value>,
    },
}

impl From<Shape> for Export {
    fn from(shape: Shape) -> Self {
        match shape {
            // With no messages both shapes match; the 2.x header has
            // `location` where the 1.x one has `directory`.
            Shape::V1 { info, messages }
                if messages.is_empty() && info.get("location").is_some() =>
            {
                Export::V2 {
                    info,
                    messages: Vec::new(),
                }
            }
            Shape::V1 { info, messages } => Export::V1 { info, messages },
            Shape::V2 { info, messages } => Export::V2 { info, messages },
        }
    }
}

impl Export {
    fn info(&self) -> &Value {
        match self {
            Export::V1 { info, .. } | Export::V2 { info, .. } => info,
        }
    }
}

/// One message and its parts, as `opencode export` emits them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageRecord {
    pub info: Value,
    pub parts: Vec<Value>,
}

/// A model as 2.x names it. The writer only knows the target model when it
/// saves, so `from_common` marks the source model with an `unknown` provider
/// and `save` stamps the real one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRef {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

fn unconvertible(detail: impl Into<String>) -> Error {
    Error::Unconvertible {
        harness: "opencode",
        detail: detail.into(),
    }
}

// ── codec: to_common ───────────────────────────────────────────────────

impl Codec for OpenCode {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let fallback = transcript.meta.timestamp;
        let mut messages = Vec::new();
        match &transcript.body {
            Export::V1 {
                messages: records, ..
            } => {
                for record in records {
                    let ts = msg_timestamp(&record.info, fallback);
                    match record.info.get("role").and_then(Value::as_str) {
                        Some("user") => build_user_message(&record.parts, ts, &mut messages),
                        Some("assistant") => {
                            build_assistant_messages(
                                &record.info,
                                &record.parts,
                                ts,
                                &mut messages,
                            );
                        }
                        // Any other role (or a missing one) carries no
                        // conversational turn.
                        _ => {}
                    }
                }
            }
            Export::V2 { messages: raw, .. } => {
                for value in raw {
                    build_v2_messages(value, &mut messages)?;
                }
            }
        }
        Ok(Transcript::new(transcript.meta.clone(), messages))
    }

    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        Ok(Transcript::new(
            transcript.meta.clone(),
            build_export(&transcript.meta, &transcript.body)?,
        ))
    }
}

impl TextCodec for OpenCode {
    /// The text form is the `OpenCode` export JSON document (1.x or 2.x).
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let export: Export = serde_json::from_str(text)?;
        let meta = meta_from_info(export.info());
        Ok(Transcript::new(meta, export))
    }

    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        Ok(serde_json::to_string(&transcript.body)?)
    }
}

/// Session metadata from an export's `info` object (the WASM/text path; the
/// `SQLite` store derives the same fields from `session` columns).
fn meta_from_info(info: &Value) -> Meta {
    let string = |key: &str| {
        info.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let title = string("title").filter(|t| !t.starts_with("New session - "));
    let timestamp = info
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(Value::as_i64)
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or_else(Utc::now);
    let model = info
        .get("model")
        .and_then(|m| m.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    // 1.x keeps the directory on `info`, 2.x on `info.location`.
    let cwd = string("directory").or_else(|| {
        info.get("location")
            .and_then(|l| l.get("directory"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    });
    Meta {
        id: string("id").unwrap_or_default(),
        timestamp,
        cwd,
        git_branch: None,
        title,
        cli_version: string("version"),
        model,
        // OpenCode's parent-session signal is the SQLite `session.parent_id`
        // column, not a field in the export/import JSON this path reads.
        lineage: None,
    }
}

fn build_user_message(parts: &[Value], ts: DateTime<Utc>, out: &mut Vec<Message>) {
    let blocks: Vec<Block> = parts
        .iter()
        .filter_map(|part| match part.get("type").and_then(Value::as_str) {
            // Synthetic text is harness bookkeeping, not something the user
            // wrote.
            Some("text") if is_synthetic(part) => None,
            Some("text") => part
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(|text| Block::Text {
                    text: text.to_string(),
                }),
            Some("file") => parse_file_image(part).map(|source| Block::Image { source }),
            // Tool and bookkeeping parts don't occur on user messages.
            _ => None,
        })
        .collect();
    if !blocks.is_empty() {
        out.push(Message {
            role: Role::User,
            content: blocks,
            timestamp: ts,
            model: None,
            stop_reason: None,
            usage: None,
        });
    }
}

/// One step of an assistant turn: a content block, or a tool call with its
/// result (when it has one).
enum Piece {
    Block(Block),
    Tool(Block, Option<Block>),
}

fn build_assistant_messages(
    info: &Value,
    parts: &[Value],
    ts: DateTime<Utc>,
    out: &mut Vec<Message>,
) {
    let model = info
        .get("modelID")
        .and_then(Value::as_str)
        .map(String::from);
    let usage = parse_tokens(info.get("tokens"));
    let stop_reason = info.get("finish").and_then(Value::as_str).map(parse_finish);
    let pieces = parts
        .iter()
        .filter_map(|part| match part.get("type").and_then(Value::as_str) {
            // Synthetic text is harness bookkeeping, not model output.
            Some("text") if !is_synthetic(part) => {
                nonblank(part).map(|text| Piece::Block(Block::Text { text }))
            }
            Some("reasoning") => nonblank(part).map(|text| {
                Piece::Block(Block::Thinking {
                    text,
                    signature: None,
                    encrypted: None,
                })
            }),
            Some("file") => {
                parse_file_image(part).map(|source| Piece::Block(Block::Image { source }))
            }
            // A part without a `tool` name has nothing to convert.
            Some("tool") => parse_tool(part).map(|(call, result)| Piece::Tool(call, result)),
            // step-start/finish, snapshot, patch, … are bookkeeping, not
            // conversation content.
            _ => None,
        });
    assemble_assistant(pieces, ts, model.as_ref(), usage, stop_reason, out);
}

fn nonblank(part: &Value) -> Option<String> {
    part.get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(String::from)
}

/// Cut one assistant turn at each tool call: prose before it, the call, and
/// its result as the next user message.
fn assemble_assistant(
    pieces: impl Iterator<Item = Piece>,
    ts: DateTime<Utc>,
    model: Option<&String>,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
    out: &mut Vec<Message>,
) {
    let mut pending: Vec<Block> = Vec::new();
    let mut assistant_indices: Vec<usize> = Vec::new();

    for piece in pieces {
        match piece {
            Piece::Block(block) => pending.push(block),
            Piece::Tool(use_block, result_block) => {
                flush_assistant(&mut pending, out, &mut assistant_indices, ts, model);
                out.push(Message {
                    role: Role::Assistant,
                    content: vec![use_block],
                    timestamp: ts,
                    model: model.cloned(),
                    stop_reason: None,
                    usage: None,
                });
                assistant_indices.push(out.len() - 1);
                if let Some(result_block) = result_block {
                    out.push(Message {
                        role: Role::User,
                        content: vec![result_block],
                        timestamp: ts,
                        model: None,
                        stop_reason: None,
                        usage: None,
                    });
                }
            }
        }
    }
    flush_assistant(&mut pending, out, &mut assistant_indices, ts, model);

    // Usage and finish describe the whole turn; attach to its last assistant.
    if let Some(&last) = assistant_indices.last() {
        out[last].usage = usage;
        out[last].stop_reason = stop_reason;
    }
}

fn flush_assistant(
    pending: &mut Vec<Block>,
    out: &mut Vec<Message>,
    indices: &mut Vec<usize>,
    ts: DateTime<Utc>,
    model: Option<&String>,
) {
    if !pending.is_empty() {
        out.push(Message {
            role: Role::Assistant,
            content: std::mem::take(pending),
            timestamp: ts,
            model: model.cloned(),
            stop_reason: None,
            usage: None,
        });
        indices.push(out.len() - 1);
    }
}

fn parse_tool(part: &Value) -> Option<(Block, Option<Block>)> {
    let tool = part.get("tool").and_then(Value::as_str)?;
    let call_id = part
        .get("callID")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state = part.get("state");
    let status = state
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_input = state
        .and_then(|s| s.get("input"))
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let wrapped = state
        .and_then(|s| s.get("metadata"))
        .and_then(|m| m.get(WRAPPED_INPUT_KEY))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_input = unwrap_wrapped(raw_input, wrapped);
    let (name, input) = normalize_tool(tool, raw_input);
    let use_block = Block::ToolUse {
        id: call_id.clone(),
        tool: Tool::from_canonical(&name, input),
    };
    let result_block = match status {
        "completed" => {
            let output = state
                .and_then(|s| s.get("output"))
                .cloned()
                .unwrap_or(Value::String(String::new()));
            Some(Block::ToolResult {
                tool_use_id: call_id,
                content: value_to_output(output),
                is_error: false,
            })
        }
        "error" => {
            let message = state
                .and_then(|s| s.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("Tool call failed")
                .to_string();
            Some(Block::ToolResult {
                tool_use_id: call_id,
                content: ToolOutput::Text(message),
                is_error: true,
            })
        }
        // pending / running — still in flight; emit the call without a result.
        _ => None,
    };
    Some((use_block, result_block))
}

// ── codec: to_common (2.x) ─────────────────────────────────────────────

/// A 2.x message, by `type`. Only user and assistant turns are conversation;
/// an `idle` only says how the turn before it ended, and `synthetic`
/// (`OpenCode`'s own notes), `system`, `compaction`, and the `*-switched`
/// messages are not.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum MessageV2 {
    User {
        text: String,
        #[serde(default)]
        files: Vec<FileV2>,
        time: TimeV2,
    },
    Assistant {
        model: Option<ModelRef>,
        #[serde(default)]
        content: Vec<Value>,
        finish: Option<String>,
        tokens: Option<Value>,
        time: TimeV2,
    },
    Idle {
        outcome: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct TimeV2 {
    created: i64,
}

#[derive(Deserialize)]
struct FileV2 {
    data: String,
    mime: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ContentV2 {
    Text { text: String },
    Reasoning { text: String },
    Tool(ToolV2),
}

#[derive(Deserialize)]
struct ToolV2 {
    id: String,
    name: String,
    state: StateV2,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum StateV2 {
    Streaming,
    Running {
        input: Value,
    },
    Completed {
        input: Value,
        content: Vec<Value>,
        metadata: Option<StateMeta>,
    },
    Error {
        input: Value,
        error: ErrorV2,
        metadata: Option<StateMeta>,
    },
}

#[derive(Default, Deserialize)]
struct StateMeta {
    exit: Option<i64>,
    #[serde(default, rename = "txcriptWrappedInput")]
    wrapped: bool,
}

#[derive(Deserialize)]
struct ErrorV2 {
    message: String,
}

fn millis(ms: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms).ok_or_else(|| Error::Malformed {
        harness: "opencode",
        detail: format!("timestamp {ms} is out of range"),
    })
}

fn build_v2_messages(raw: &Value, out: &mut Vec<Message>) -> Result<()> {
    match MessageV2::deserialize(raw)? {
        MessageV2::User { text, files, time } => {
            let mut blocks = Vec::new();
            if !text.trim().is_empty() {
                blocks.push(Block::Text { text });
            }
            blocks.extend(
                files
                    .into_iter()
                    .filter(|file| file.mime.starts_with("image/"))
                    .map(|file| Block::Image {
                        source: ImageSource {
                            source_type: "base64".to_string(),
                            media_type: file.mime,
                            data: file.data,
                        },
                    }),
            );
            if !blocks.is_empty() {
                out.push(Message {
                    role: Role::User,
                    content: blocks,
                    timestamp: millis(time.created)?,
                    model: None,
                    stop_reason: None,
                    usage: None,
                });
            }
        }
        MessageV2::Assistant {
            model,
            content,
            finish,
            tokens,
            time,
        } => {
            // A part that does not parse is dropped; its message survives.
            let parts = content
                .into_iter()
                .filter_map(|part| serde_json::from_value::<ContentV2>(part).ok());
            let pieces = parts.filter_map(|part| match part {
                ContentV2::Text { text } => {
                    (!text.trim().is_empty()).then_some(Piece::Block(Block::Text { text }))
                }
                ContentV2::Reasoning { text } => {
                    (!text.trim().is_empty()).then_some(Piece::Block(Block::Thinking {
                        text,
                        signature: None,
                        encrypted: None,
                    }))
                }
                ContentV2::Tool(tool) => {
                    let (call, result) = parse_tool_v2(tool);
                    Some(Piece::Tool(call, result))
                }
            });
            assemble_assistant(
                pieces,
                millis(time.created)?,
                model.as_ref().map(|m| &m.id),
                parse_tokens(tokens.as_ref()),
                finish.as_deref().map(parse_finish),
                out,
            );
        }
        // A reply that stopped is `finish: "stop"`; the `idle` after it says
        // whether the user interrupted it.
        MessageV2::Idle { outcome } => {
            if let Some(reply) = out.last_mut()
                && outcome == "interrupted"
                && reply.role == Role::Assistant
                && reply.stop_reason == Some(StopReason::EndTurn)
            {
                reply.stop_reason = Some(StopReason::Aborted);
            }
        }
        MessageV2::Other => {}
    }
    Ok(())
}

fn parse_tool_v2(tool: ToolV2) -> (Block, Option<Block>) {
    let ToolV2 { id, name, state } = tool;
    let (input, result) = match state {
        StateV2::Streaming => (Value::Object(Map::new()), None),
        StateV2::Running { input } => (input, None),
        StateV2::Completed {
            input,
            content,
            metadata,
        } => {
            let metadata = metadata.unwrap_or_default();
            let texts: Option<Vec<&str>> = content.iter().map(text_item).collect();
            let result = match texts {
                Some(texts) => {
                    let (is_error, text) = shell_failure(&name, &texts, &metadata)
                        .unwrap_or_else(|| (false, tool_text(&name, &texts)));
                    (is_error, ToolOutput::Text(text))
                }
                // A `file` item (an image read) has no text: keep the items.
                None => (false, ToolOutput::Json(Value::Array(content))),
            };
            (unwrap_wrapped(input, metadata.wrapped), Some(result))
        }
        StateV2::Error {
            input,
            error,
            metadata,
        } => (
            unwrap_wrapped(input, metadata.is_some_and(|m| m.wrapped)),
            Some((true, ToolOutput::Text(error.message))),
        ),
    };
    let (name, input) = from_native(&name, input);
    let call = Block::ToolUse {
        id: id.clone(),
        tool: Tool::from_canonical(&name, input),
    };
    let result = result.map(|(is_error, content)| Block::ToolResult {
        tool_use_id: id,
        content,
        is_error,
    });
    (call, result)
}

/// The text of a `{"type":"text"}` result item.
fn text_item(item: &Value) -> Option<&str> {
    (item.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| item.get("text").and_then(Value::as_str))
        .flatten()
}

/// A result item in the shape `OpenCode` 2.x accepts (`text`, or `file` with
/// `uri` and `mime`); an Anthropic base64 `image` block becomes a `file`.
fn content_item(item: &Value) -> Option<Value> {
    let field = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(String::from);
    match item.get("type")?.as_str()? {
        "text" => Some(json!({ "type": "text", "text": field(item, "text")? })),
        "file" => {
            let mut file =
                json!({ "type": "file", "uri": field(item, "uri")?, "mime": field(item, "mime")? });
            if let Some(name) = field(item, "name") {
                file["name"] = Value::String(name);
            }
            Some(file)
        }
        "image" => {
            let source = item.get("source")?;
            (field(source, "type")? == "base64").then_some(())?;
            let mime = field(source, "media_type")?;
            let uri = format!("data:{mime};base64,{}", field(source, "data")?);
            Some(json!({ "type": "file", "uri": uri, "mime": mime }))
        }
        _ => None,
    }
}

/// Canonical text of a successful result: a `read` result is `N\tline` per
/// line, a shell's `(no output)` placeholder is empty. Anything else is
/// the text as `OpenCode` stored it.
fn tool_text(name: &str, texts: &[&str]) -> String {
    let text = texts.join("\n");
    match name {
        "read" => read_to_canonical(&text).unwrap_or(text),
        "shell" if text == NO_OUTPUT => String::new(),
        _ => text,
    }
}

/// A shell command that ran and exited non-zero is still a `completed` call
/// in 2.x (its content ends in an `Exited with code N` notice); canonically it
/// is an error result, `Exit code N` then the output.
fn shell_failure(name: &str, texts: &[&str], metadata: &StateMeta) -> Option<(bool, String)> {
    let exit = metadata
        .exit
        .filter(|&n| n != 0)
        .filter(|_| name == "shell")?;
    let notice = format!("Exited with code {exit}");
    let output = match texts.split_last() {
        Some((last, rest)) if *last == notice => rest.join("\n"),
        _ => texts.join("\n"),
    };
    let output = if output == NO_OUTPUT { "" } else { &output };
    Some((true, format!("Exit code {exit}\n{output}")))
}

/// `OpenCode`'s stand-in for a command that printed nothing.
const NO_OUTPUT: &str = "(no output)";

/// `Read file P, lines a-b` then `N: line` per line, as `N\tline` per line.
/// `None` when the text is not exactly that shape.
fn read_to_canonical(text: &str) -> Option<String> {
    let (header, body) = text.split_once('\n')?;
    let range = header
        .strip_prefix("Read file ")?
        .rsplit_once(", lines ")?
        .1;
    let (first, last) = range.split_once('-')?;
    let first: u64 = first.parse().ok()?;
    let last: u64 = last.parse().ok()?;
    let lines: Vec<&str> = body.split('\n').collect();
    if last.checked_sub(first)?.checked_add(1)? != u64::try_from(lines.len()).ok()? {
        return None;
    }
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in (0u64..).zip(lines) {
        let n = first.checked_add(i)?;
        let rest = line.strip_prefix(&format!("{n}: "))?;
        out.push(format!("{n}\t{rest}"));
    }
    Some(out.join("\n"))
}

/// The inverse of [`read_to_canonical`]; text that is not `N\tline` with
/// consecutive numbers is returned unchanged.
fn read_to_native(path: &str, text: &str) -> String {
    let numbered: Option<Vec<(u64, &str)>> = text
        .split('\n')
        .map(|line| {
            let (n, rest) = line.split_once('\t')?;
            Some((n.trim().parse().ok()?, rest))
        })
        .collect();
    let Some(numbered) = numbered else {
        return text.to_string();
    };
    let (Some(&(first, _)), Some(&(last, _))) = (numbered.first(), numbered.last()) else {
        return text.to_string();
    };
    let consecutive = (0u64..)
        .zip(&numbered)
        .all(|(i, (n, _))| first.checked_add(i) == Some(*n));
    if !consecutive {
        return text.to_string();
    }
    let mut out = vec![format!("Read file {path}, lines {first}-{last}")];
    out.extend(numbered.iter().map(|(n, rest)| format!("{n}: {rest}")));
    out.join("\n")
}

// ── codec: from_common ─────────────────────────────────────────────────

/// `OpenCode`'s identifier shape (`packages/schema/src/identifier.ts`): 12 hex
/// digits of time and counter, then 14 base62 characters. The tail is derived
/// from the source session id, so converting a session again yields the same
/// ids.
struct Ids<'a> {
    source: &'a str,
    counts: HashMap<i64, u64>,
    made: usize,
}

impl<'a> Ids<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            counts: HashMap::new(),
            made: 0,
        }
    }

    /// Session ids sort newest first, so they count down.
    fn session(&mut self, ms: i64) -> String {
        format!("ses_{}", self.make(ms, true, "session"))
    }

    fn message(&mut self, ms: i64) -> String {
        let salt = format!("message:{}", self.made);
        format!("msg_{}", self.make(ms, false, &salt))
    }

    fn make(&mut self, ms: i64, descending: bool, salt: &str) -> String {
        const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let count = self.counts.entry(ms).or_insert(0);
        *count += 1;
        let value = ms.unsigned_abs() * 0x1000 + *count;
        let value = if descending { !value } else { value };
        let mut id = format!("{:012x}", value & 0xffff_ffff_ffff);
        let tail = uuid5(&format!("txcript:{}:{salt}", self.source));
        id.extend(
            tail.as_bytes()
                .iter()
                .take(14)
                .map(|b| char::from(BASE62[usize::from(b % 62)])),
        );
        self.made += 1;
        id
    }
}

/// Deterministic uuid for a seed, so `from_common` is a pure function.
fn uuid5(seed: &str) -> Uuid {
    const NS: Uuid = Uuid::from_bytes([
        0x6f, 0x70, 0x65, 0x6e, 0x63, 0x6f, 0x64, 0x65, 0x2d, 0x69, 0x64, 0x2d, 0x6e, 0x73, 0x21,
        0x21,
    ]);
    Uuid::new_v5(&NS, seed.as_bytes())
}

/// `OpenCode`'s tool-call id shape, `call_` and 24 lowercase hex digits: kept
/// when the source id already has it, otherwise derived from the session and
/// the source id.
fn tool_id(session: &str, id: &str) -> String {
    let shaped = id.strip_prefix("call_").is_some_and(|hex| {
        hex.len() == 24 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if shaped {
        id.to_string()
    } else {
        let hex = uuid5(&format!("{session}:{id}")).simple().to_string();
        format!("call_{}", &hex[..24])
    }
}

/// `OpenCode`'s default primary agent.
const AGENT: &str = "build";

fn idle(ids: &mut Ids<'_>, outcome: &str, ms: i64) -> Value {
    json!({ "id": ids.message(ms), "type": "idle", "outcome": outcome, "time": { "created": ms } })
}

fn message_type(message: &Value) -> Option<&str> {
    message.get("type").and_then(Value::as_str)
}

/// Codex notes a user interrupt on a user message; `OpenCode` records it as an
/// interrupted `idle`.
fn is_aborted_note(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<turn_aborted>") && text.ends_with("</turn_aborted>")
}

/// The 2.x document: one assistant message per canonical assistant message,
/// each tool result folded into its call, and an `idle` where a turn ended (a
/// later user message, or the end).
fn build_export(meta: &Meta, messages: &[Message]) -> Result<Export> {
    let Some(last) = messages.last() else {
        return Err(unconvertible("the transcript has no messages"));
    };
    let created = meta.timestamp.timestamp_millis();
    // An id already in `OpenCode`'s shape is kept (so a second conversion
    // writes the same session); any other is derived from the source id.
    let session = if meta.id.starts_with("ses") {
        meta.id.clone()
    } else {
        Ids::new(&meta.id).session(created)
    };
    let mut ids = Ids::new(&session);
    let cwd = meta.cwd.as_deref();
    let model = |msg_model: Option<&str>| {
        msg_model
            .or(meta.model.as_deref())
            .map(|id| json!({ "id": id, "providerID": "unknown" }))
    };

    let mut out: Vec<Value> = Vec::new();
    let mut aborted = false;
    for (i, msg) in messages.iter().enumerate() {
        let t = msg.timestamp.timestamp_millis();
        match msg.role {
            Role::Assistant => {
                aborted = msg.stop_reason == Some(StopReason::Aborted);
                let content = msg
                    .content
                    .iter()
                    .map(|block| assistant_part(block, &session, cwd, messages, i, t))
                    .collect::<Result<Vec<_>>>()?;
                let calls = msg
                    .content
                    .iter()
                    .any(|block| matches!(block, Block::ToolUse { .. }));
                let mut message = json!({
                    "id": ids.message(t),
                    "type": "assistant",
                    "agent": AGENT,
                    "content": content,
                    "finish": finish_str(calls, msg.stop_reason.as_ref()),
                    "cost": 0,
                    "tokens": tokens_value(msg.usage.as_ref()),
                    "time": { "created": t, "completed": t },
                });
                if let (Some(model), Value::Object(obj)) =
                    (model(msg.model.as_deref()), &mut message)
                {
                    obj.insert("model".into(), model);
                }
                out.push(message);
            }
            Role::User => user_turn(&mut ids, msg, t, aborted, &mut out)?,
        }
    }
    if let Some(final_message) = out.last()
        && message_type(final_message) != Some("idle")
    {
        let ended = message_type(final_message) == Some("assistant")
            && final_message.get("finish").and_then(Value::as_str) == Some("stop")
            && last.stop_reason != Some(StopReason::Aborted);
        let end = last.timestamp.timestamp_millis();
        out.push(idle(
            &mut ids,
            if ended { "succeeded" } else { "interrupted" },
            end,
        ));
    }

    let mut info = json!({
        "id": session,
        "projectID": "global",
        "agent": AGENT,
        "cost": 0,
        "tokens": tokens_value(None),
        "time": {
            "created": created,
            "updated": last.timestamp.timestamp_millis().max(created),
        },
        // `opencode session import --directory` overrides the location.
        "location": { "directory": cwd.unwrap_or_default() },
    });
    if let Value::Object(obj) = &mut info {
        if let Some(title) = &meta.title {
            obj.insert("title".into(), json!(title));
        }
        if let Some(model) = model(None) {
            obj.insert("model".into(), model);
        }
    }
    Ok(Export::V2 {
        info,
        messages: out,
    })
}

/// A user turn: its text and images as one `user` message, behind an `idle`
/// that ends the turn before it (`interrupted` after an aborted reply). A
/// Codex interrupt note is an interrupted `idle` instead.
fn user_turn(
    ids: &mut Ids<'_>,
    msg: &Message,
    t: i64,
    aborted: bool,
    out: &mut Vec<Value>,
) -> Result<()> {
    let mut texts = Vec::new();
    let mut files = Vec::new();
    for block in &msg.content {
        match block {
            Block::Text { text } => texts.push(text.clone()),
            Block::Artifact { artifact } => texts.push(artifact.display_text()),
            Block::Image { source } if source.source_type == "base64" => files.push(
                json!({ "data": source.data, "mime": source.media_type, "source": { "type": "inline" } }),
            ),
            Block::Image { source } => {
                return Err(unconvertible(format!(
                    "a `{}` image on a user message (2.x stores base64 only)",
                    source.source_type
                )));
            }
            // Tool calls on a user turn are slash commands, and their
            // results belong to no assistant call: 2.x has no place
            // for either.
            Block::Thinking { .. } | Block::ToolUse { .. } | Block::ToolResult { .. } => {}
        }
    }
    if files.is_empty() && !texts.is_empty() && texts.iter().all(|text| is_aborted_note(text)) {
        out.push(idle(ids, "interrupted", t));
    } else if !texts.is_empty() || !files.is_empty() {
        if out.last().is_some_and(|m| message_type(m) != Some("idle")) {
            out.push(idle(
                ids,
                if aborted { "interrupted" } else { "succeeded" },
                t,
            ));
        }
        out.push(json!({
            "id": ids.message(t),
            "type": "user",
            "text": texts.join("\n\n"),
            "files": files,
            "time": { "created": t },
        }));
    }
    Ok(())
}

fn assistant_part(
    block: &Block,
    session: &str,
    cwd: Option<&str>,
    messages: &[Message],
    idx: usize,
    ms: i64,
) -> Result<Value> {
    Ok(match block {
        Block::Text { text } => json!({ "type": "text", "text": text }),
        Block::Thinking { text, .. } => {
            json!({ "type": "reasoning", "text": text, "time": { "created": ms, "completed": ms } })
        }
        Block::Artifact { artifact } => json!({ "type": "text", "text": artifact.display_text() }),
        Block::ToolUse { id, tool } => tool_part(
            session,
            cwd,
            id,
            tool,
            ms,
            following_result(messages, idx, id),
        ),
        Block::Image { .. } => {
            return Err(unconvertible(
                "an image in an assistant message (2.x has no place for it)",
            ));
        }
        Block::ToolResult { .. } => {
            return Err(unconvertible("a tool result inside an assistant message"));
        }
    })
}

/// A tool call as a 2.x `tool` content part. The result is folded into its
/// `state`; a call with no result is recorded as interrupted.
fn tool_part(
    session: &str,
    cwd: Option<&str>,
    id: &str,
    tool: &Tool,
    created: i64,
    result: Option<FoundResult<'_>>,
) -> Value {
    let (name, input) = tool.to_canonical();
    let (name, input) = to_native(&name, input);
    // 2.x only accepts an object as the input, and Codex freeform calls
    // (code-mode `exec`, `apply_patch`) carry a raw string. Keep the payload
    // inside an object, flagged in `state.metadata` so the reader can undo
    // exactly this wrap and never a genuine `{"input": ...}` input.
    let mut metadata = Map::new();
    let input = if input.is_object() {
        input
    } else {
        metadata.insert(WRAPPED_INPUT_KEY.into(), json!(true));
        json!({ "input": input })
    };
    let Some(FoundResult {
        output,
        is_error,
        at,
    }) = result
    else {
        return json!({
            "type": "tool", "id": tool_id(session, id), "name": name,
            "time": { "created": created },
            "state": {
                "status": "error", "input": input, "metadata": metadata,
                "error": { "type": "tool.interrupted", "message": "The tool call ended before it returned." },
            },
        });
    };
    let text = output_to_string(output);
    let failed = |message: &str, metadata: Map<String, Value>| {
        json!({
            "status": "error", "input": input, "metadata": metadata,
            "error": { "type": "tool.execution", "message": message },
        })
    };
    let completed = |texts: &[&str], metadata: Map<String, Value>| {
        let content: Vec<Value> = texts
            .iter()
            .map(|text| json!({ "type": "text", "text": text }))
            .collect();
        json!({ "status": "completed", "input": input, "content": content, "metadata": metadata })
    };
    let nonempty = |text: &str| {
        if text.is_empty() {
            NO_OUTPUT.to_string()
        } else {
            text.to_string()
        }
    };
    let state = match tool {
        _ if !is_error
            && let ToolOutput::Json(Value::Array(items)) = output
            && items.iter().any(|item| text_item(item).is_none())
            && let Some(content) = items.iter().map(content_item).collect::<Option<Vec<_>>>() =>
        {
            json!({ "status": "completed", "input": input, "content": content, "metadata": metadata })
        }
        Tool::Bash { .. } => match if is_error {
            crate::common::exit_header(&text)
        } else {
            Some((text.as_str(), 0))
        } {
            // The command never ran (refused): a tool failure, not an exit.
            None => failed(&text, metadata),
            Some((shown, exit)) => {
                metadata.insert("truncated".into(), json!(false));
                metadata.insert("exit".into(), json!(exit));
                let output = nonempty(shown);
                if exit == 0 {
                    completed(&[&output], metadata)
                } else {
                    completed(&[&output, &format!("Exited with code {exit}")], metadata)
                }
            }
        },
        _ if is_error => failed(&text, metadata),
        // Edit and write results are harness boilerplate; `OpenCode` names the
        // file relative to the session directory.
        Tool::Edit { file_path, .. } => completed(
            &[&format!(
                "Edited {} (1 replacement)",
                display_path(file_path, cwd)
            )],
            metadata,
        ),
        Tool::Write { file_path, .. } => completed(
            &[&format!(
                "Wrote file successfully: {}",
                display_path(file_path, cwd)
            )],
            metadata,
        ),
        Tool::Read { file_path, .. } => completed(&[&read_to_native(file_path, &text)], metadata),
        _ => completed(&[&text], metadata),
    };
    json!({
        "type": "tool", "id": tool_id(session, id), "name": name,
        "time": { "created": created, "completed": at },
        "state": state,
    })
}

/// `path` relative to the session directory when it is inside it.
fn display_path<'p>(path: &'p str, cwd: Option<&str>) -> &'p str {
    cwd.and_then(|cwd| Path::new(path).strip_prefix(cwd).ok())
        .and_then(Path::to_str)
        .filter(|relative| !relative.is_empty())
        .unwrap_or(path)
}

/// The result of a call, found after it.
#[derive(Clone, Copy)]
struct FoundResult<'m> {
    output: &'m ToolOutput,
    is_error: bool,
    /// The millisecond the result arrived.
    at: i64,
}

/// The result of call `id` made in `messages[idx]`: the first matching
/// `ToolResult` in the messages after it, up to the next user message that is
/// more than tool results (the next prompt). Parallel calls can be recorded one
/// per assistant message, with each result in its own later user message, so
/// the result is not always in the very next message.
fn following_result<'m>(messages: &'m [Message], idx: usize, id: &str) -> Option<FoundResult<'m>> {
    for message in messages.iter().skip(idx + 1) {
        if message.role != Role::User {
            continue;
        }
        let mut prompt = false;
        for block in &message.content {
            match block {
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if tool_use_id == id => {
                    return Some(FoundResult {
                        output: content,
                        is_error: *is_error,
                        at: message.timestamp.timestamp_millis(),
                    });
                }
                Block::ToolResult { .. } => {}
                _ => prompt = true,
            }
        }
        if prompt {
            return None;
        }
    }
    None
}

// ── tool normalization ─────────────────────────────────────────────────

fn normalize_tool(tool: &str, input: Value) -> (String, Value) {
    match tool {
        "bash" => ("Bash".to_string(), input),
        "edit" => (
            "Edit".to_string(),
            rename_keys(
                input,
                &[
                    ("filePath", "file_path"),
                    ("oldString", "old_string"),
                    ("newString", "new_string"),
                    ("replaceAll", "replace_all"),
                ],
            ),
        ),
        "write" => (
            "Write".to_string(),
            rename_keys(input, &[("filePath", "file_path")]),
        ),
        "read" => (
            "Read".to_string(),
            rename_keys(input, &[("filePath", "file_path")]),
        ),
        "glob" => ("Glob".to_string(), input),
        "grep" => ("Grep".to_string(), input),
        "list" => ("LS".to_string(), input),
        "todowrite" => ("TodoWrite".to_string(), input),
        "todoread" => ("TodoRead".to_string(), input),
        "webfetch" => ("WebFetch".to_string(), input),
        "task" => ("Task".to_string(), input),
        "question" => ("Question".to_string(), input),
        other => (other.to_string(), input),
    }
}

type ToolRow = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// Canonical (Claude) tool name, 2.x tool name, and the canonical-to-2.x
/// argument names. An empty 2.x name drops the argument (2.x has no slot).
const TOOLS: &[ToolRow] = &[
    (
        "Bash",
        "shell",
        &[
            ("command", "command"),
            ("workdir", "workdir"),
            ("timeout_ms", "timeout"),
            ("run_in_background", "background"),
            ("description", ""),
        ],
    ),
    (
        "Read",
        "read",
        &[
            ("file_path", "path"),
            ("offset", "offset"),
            ("limit", "limit"),
        ],
    ),
    (
        "Write",
        "write",
        &[("file_path", "path"), ("content", "content")],
    ),
    (
        "Edit",
        "edit",
        &[
            ("file_path", "path"),
            ("old_string", "oldString"),
            ("new_string", "newString"),
            ("replace_all", "replaceAll"),
        ],
    ),
    ("Glob", "glob", &[("pattern", "pattern"), ("path", "path")]),
    (
        "Grep",
        "grep",
        &[
            ("pattern", "pattern"),
            ("path", "path"),
            ("glob", "include"),
        ],
    ),
    (
        "WebFetch",
        "webfetch",
        &[("url", "url"), ("format", "format"), ("timeout", "timeout")],
    ),
    ("TodoWrite", "todowrite", &[("todos", "todos")]),
];

/// A canonical call as 2.x names it. A call whose arguments don't all fit its
/// row keeps its own name and arguments.
fn to_native(name: &str, input: Value) -> (String, Value) {
    let Some(&(_, native, keys)) = TOOLS.iter().find(|(canonical, ..)| *canonical == name) else {
        return (name.to_string(), input);
    };
    match input {
        Value::Object(mut obj)
            if obj
                .keys()
                .all(|k| keys.iter().any(|(from, _)| *from == k.as_str())) =>
        {
            let mut renamed = Map::new();
            for (from, to) in keys {
                if let Some(value) = obj.remove(*from)
                    && !to.is_empty()
                {
                    renamed.insert((*to).to_string(), value);
                }
            }
            (native.to_string(), Value::Object(renamed))
        }
        other => (name.to_string(), other),
    }
}

/// The inverse of [`to_native`].
fn from_native(name: &str, input: Value) -> (String, Value) {
    let Some(&(canonical, _, keys)) = TOOLS.iter().find(|(_, native, _)| *native == name) else {
        return (name.to_string(), input);
    };
    match input {
        Value::Object(mut obj)
            if obj
                .keys()
                .all(|k| keys.iter().any(|(_, to)| *to == k.as_str())) =>
        {
            let mut renamed = Map::new();
            for (from, to) in keys {
                if let Some(value) = obj.remove(*to) {
                    renamed.insert((*from).to_string(), value);
                }
            }
            (canonical.to_string(), Value::Object(renamed))
        }
        other => (name.to_string(), other),
    }
}

/// `state.metadata` flag set when the writer wrapped a non-object tool input
/// (for example a Codex code-mode script) as `{"input": <value>}`, since
/// 2.x only accepts object inputs.
const WRAPPED_INPUT_KEY: &str = "txcriptWrappedInput";

/// Undo the writer's `{"input": <value>}` wrap. Only parts that carry the
/// metadata flag are unwrapped, and only when the input is still exactly
/// that one-key object: a real tool whose input happens to be
/// `{"input": ...}` has no flag and passes through untouched.
fn unwrap_wrapped(input: Value, flagged: bool) -> Value {
    match input {
        Value::Object(mut obj) if flagged && obj.len() == 1 && obj.contains_key("input") => {
            obj.remove("input").unwrap_or(Value::Null)
        }
        other => other,
    }
}

// ── small helpers ──────────────────────────────────────────────────────

fn is_synthetic(part: &Value) -> bool {
    part.get("synthetic")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn parse_file_image(part: &Value) -> Option<ImageSource> {
    let mime = part
        .get("mime")
        .and_then(Value::as_str)
        .filter(|mime| mime.starts_with("image/"))?;
    let (_, data) = part
        .get("url")
        .and_then(Value::as_str)?
        .split_once(',')
        .filter(|(header, _)| header.starts_with("data:"))?;
    Some(ImageSource {
        source_type: "base64".to_string(),
        media_type: mime.to_string(),
        data: data.to_string(),
    })
}

fn parse_tokens(tokens: Option<&Value>) -> Option<Usage> {
    let tokens = tokens?;
    let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache = tokens.get("cache");
    // A zero cache count means "no cache activity", which is the same fact
    // `None` records; collapsing them keeps the codec a fixpoint now that
    // `tokens_value` must always write the cache object out.
    let cache_read = cache
        .and_then(|c| c.get("read"))
        .and_then(Value::as_u64)
        .filter(|&n| n != 0);
    let cache_write = cache
        .and_then(|c| c.get("write"))
        .and_then(Value::as_u64)
        .filter(|&n| n != 0);
    // An all-zero token object means no usage was recorded.
    (input != 0 || output != 0 || cache_read.is_some() || cache_write.is_some()).then_some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: cache_read,
        cache_creation_input_tokens: cache_write,
    })
}

fn tokens_value(usage: Option<&Usage>) -> Value {
    // `opencode session import` requires the full tokens object, cache included;
    // absent counts are written as 0 (and read back as `Some(0)`).
    json!({
        "input": usage.map_or(0, |u| u.input_tokens),
        "output": usage.map_or(0, |u| u.output_tokens),
        "reasoning": 0,
        "cache": {
            "read": usage.and_then(|u| u.cache_read_input_tokens).unwrap_or(0),
            "write": usage.and_then(|u| u.cache_creation_input_tokens).unwrap_or(0),
        },
    })
}

fn parse_finish(s: &str) -> StopReason {
    match s {
        "stop" => StopReason::EndTurn,
        "length" => StopReason::MaxTokens,
        "tool_use" | "tool-calls" | "tool_calls" => StopReason::ToolUse,
        "error" => StopReason::Error,
        other => StopReason::Other(other.to_string()),
    }
}

fn finish_str(calls: bool, r: Option<&StopReason>) -> &'static str {
    match r {
        Some(StopReason::MaxTokens) => "length",
        Some(StopReason::Error) => "error",
        _ if calls => "tool-calls",
        // OpenCode has no spelling for the other reasons; they all collapse to
        // "stop".
        Some(
            StopReason::EndTurn
            | StopReason::ToolUse
            | StopReason::StopSequence
            | StopReason::Aborted
            | StopReason::Other(_),
        )
        | None => "stop",
    }
}

fn value_to_output(v: Value) -> ToolOutput {
    match v {
        Value::String(s) => ToolOutput::Text(s),
        other => ToolOutput::Json(other),
    }
}

fn output_to_string(out: &ToolOutput) -> String {
    match out {
        ToolOutput::Text(s) => s.clone(),
        ToolOutput::Json(v) => v.to_string(),
    }
}

fn rename_keys(input: Value, renames: &[(&str, &str)]) -> Value {
    match input {
        Value::Object(mut obj) => {
            for (from, to) in renames {
                if from != to
                    && let Some(value) = obj.remove(*from)
                {
                    obj.insert((*to).to_string(), value);
                }
            }
            Value::Object(obj)
        }
        // A non-object input has no keys to rename; pass it through untouched.
        other => other,
    }
}

fn msg_timestamp(info: &Value, fallback: DateTime<Utc>) -> DateTime<Utc> {
    info.get("time")
        .and_then(|t| t.get("created"))
        .and_then(Value::as_i64)
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or(fallback)
}

// ── store (SQLite) ─────────────────────────────────────────────────────

#[cfg(feature = "opencode")]
pub use store::{OpenCodeStore, import_model, stamp_import_model};

#[cfg(feature = "opencode")]
mod store {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use rusqlite::{Connection, OpenFlags};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{Export, MessageRecord, ModelRef, OpenCode, unconvertible};
    use crate::common::{Lineage, Meta, Relation};
    use crate::error::{Error, Result};
    use crate::transcript::{Discovered, Saved, Store, Transcript};
    use chrono::{DateTime, Utc};

    /// Reads and writes `OpenCode` sessions in a `SQLite` database. A [`Ref`] is a
    /// session id, since every session shares the one database file.
    ///
    /// [`Ref`]: Store::Ref
    #[derive(Debug, Clone)]
    pub struct OpenCodeStore {
        pub db_path: PathBuf,
    }

    impl OpenCodeStore {
        pub fn new(db_path: impl Into<PathBuf>) -> Self {
            Self {
                db_path: db_path.into(),
            }
        }

        /// The default database, honoring `OPENCODE_DB` / `XDG_DATA_HOME`,
        /// falling back to `~/.local/share/opencode/opencode.db`.
        pub fn default_db() -> Option<Self> {
            std::env::var_os("OPENCODE_DB")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("XDG_DATA_HOME")
                        .filter(|v| !v.is_empty())
                        .map(|xdg| PathBuf::from(xdg).join("opencode").join("opencode.db"))
                })
                .or_else(|| {
                    crate::harness::home_dir().map(|home| {
                        home.join(".local")
                            .join("share")
                            .join("opencode")
                            .join("opencode.db")
                    })
                })
                .map(Self::new)
        }

        fn open(&self) -> Result<Connection> {
            Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(sqlite_err)
        }
    }

    impl Store for OpenCodeStore {
        type H = OpenCode;
        type Ref = String;

        fn discover(&self) -> Result<Vec<Discovered<String>>> {
            if self.db_path.is_file() {
                let conn = self.open()?;
                let table = session_table(has_v2(&conn)?);
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT id, directory, title, version, time_created, model, parent_id \
                         FROM {table} WHERE time_archived IS NULL ORDER BY time_created DESC"
                    ))
                    .map_err(sqlite_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    })
                    .map_err(sqlite_err)?;
                let raw: Vec<_> = rows.collect::<rusqlite::Result<_>>().map_err(sqlite_err)?;
                Ok(raw
                    .into_iter()
                    .map(
                        |(id, directory, title, version, time_created, model_json, parent_id)| {
                            Discovered {
                                meta: session_meta(
                                    &id,
                                    directory,
                                    title,
                                    version,
                                    time_created,
                                    model_json.as_deref(),
                                    parent_id,
                                ),
                                reference: id,
                            }
                        },
                    )
                    .collect())
            } else {
                // No database means OpenCode has no sessions yet, not an error.
                Ok(Vec::new())
            }
        }

        fn load(&self, reference: &String) -> Result<Transcript<OpenCode>> {
            let conn = self.open()?;
            if has_v2(&conn)? {
                return load_v2(&conn, reference);
            }

            let (meta, info) = session_row(&conn, reference)?;

            let mut msg_stmt = conn
                .prepare(
                    "SELECT id, data, time_created FROM message \
                     WHERE session_id = ?1 ORDER BY time_created, id",
                )
                .map_err(sqlite_err)?;
            let message_rows: Vec<(String, String, i64)> = msg_stmt
                .query_map([reference], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(sqlite_err)?
                .collect::<rusqlite::Result<_>>()
                .map_err(sqlite_err)?;
            drop(msg_stmt);

            let mut part_stmt = conn
                .prepare(
                    "SELECT message_id, data FROM part \
                     WHERE session_id = ?1 ORDER BY message_id, id",
                )
                .map_err(sqlite_err)?;
            let part_rows = part_stmt
                .query_map([reference], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(sqlite_err)?;
            let mut parts_by_message: HashMap<String, Vec<Value>> = HashMap::new();
            for row in part_rows {
                let (message_id, data) = row.map_err(sqlite_err)?;
                // A part row whose JSON doesn't parse is dropped; the message
                // survives without it.
                if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    parts_by_message.entry(message_id).or_default().push(value);
                }
            }
            drop(part_stmt);

            let mut messages = Vec::with_capacity(message_rows.len());
            for (message_id, data, time_created) in message_rows {
                let mut msg_info: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                // The export shape carries time on the message; the DB keeps it
                // in a column. Inject it so the codec reads a uniform shape.
                if let Value::Object(obj) = &mut msg_info {
                    obj.entry("time")
                        .or_insert_with(|| serde_json::json!({ "created": time_created, "completed": time_created }));
                }
                messages.push(MessageRecord {
                    info: msg_info,
                    parts: parts_by_message.remove(&message_id).unwrap_or_default(),
                });
            }

            Ok(Transcript::new(meta, Export::V1 { info, messages }))
        }

        fn save(&self, transcript: &Transcript<OpenCode>) -> Result<Saved<String>> {
            // OpenCode owns its schema; hand it the 2.x document and let
            // `opencode session import` persist it. Requires the `opencode`
            // binary.
            use std::io::Write;
            use std::process::{Command, Stdio};

            let Export::V2 { .. } = &transcript.body else {
                return Err(unconvertible(
                    "OpenCode 2.x cannot import a 1.x export; convert it through Common first",
                ));
            };
            require_v2()?;
            let export = serde_json::to_string(&transcript.body)?;
            // A randomized name plus `create_new` keeps the staging file off
            // any predictable, pre-plantable path (and never follows a
            // symlink); 0600 keeps the exported transcript private in a
            // world-shared temp dir.
            let tmp =
                std::env::temp_dir().join(format!("opencode-import-{}.json", uuid::Uuid::new_v4()));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(export.as_bytes())?;
            drop(file);

            let output = crate::harness::with_cmd_shim("opencode", |program| {
                let mut command = Command::new(program);
                command.args(["session", "import", "--standalone"]);
                if let Some(directory) = &transcript.meta.cwd {
                    command.arg("--directory").arg(directory);
                }
                command
                    .arg(&tmp)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
            })
            .map_err(|e| {
                unconvertible(format!(
                    "running `opencode session import`: {e} (is OpenCode on PATH?)"
                ))
            })?;
            // The import file is left behind on failure, on purpose, for
            // debugging.
            let stdout = String::from_utf8_lossy(&output.stdout);
            let imported = output
                .status
                .success()
                .then(|| {
                    stdout
                        .lines()
                        .find_map(|l| l.strip_prefix("Imported session: ").map(str::trim))
                })
                .flatten();
            if let Some(id) = imported {
                let _ = std::fs::remove_file(&tmp);
                Ok(Saved {
                    reference: id.to_string(),
                    id: id.to_string(),
                })
            } else {
                // A session that already exists is reported on stderr with a
                // zero exit, so a missing `Imported session:` line is a
                // failure too.
                Err(unconvertible(format!(
                    "`opencode session import` failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                )))
            }
        }

        /// Archives the session in place — `OpenCode`'s own notion of
        /// deletion. `discover` (here and in `OpenCode`'s UI) filters
        /// archived sessions out; the rows stay, reversible from `OpenCode`.
        fn delete(&self, reference: &String) -> Result<()> {
            let conn = Connection::open(&self.db_path).map_err(sqlite_err)?;
            let table = session_table(has_v2(&conn)?);
            let now = chrono::Utc::now().timestamp_millis();
            let updated = conn
                .execute(
                    &format!(
                        "UPDATE {table} SET time_archived = ?1 \
                         WHERE id = ?2 AND time_archived IS NULL"
                    ),
                    rusqlite::params![now, reference],
                )
                .map_err(sqlite_err)?;
            if updated == 0 {
                Err(Error::Malformed {
                    harness: "opencode",
                    detail: format!("no active session `{reference}` to archive"),
                })
            } else {
                Ok(())
            }
        }

        fn fingerprints(&self, refs: &[String]) -> Result<HashMap<String, String>> {
            if self.db_path.is_file() {
                let conn = self.open()?;
                // 2.x updates a message in place as it streams, so its
                // `time_updated` moves where `time_created` does not.
                let query = if has_table(&conn, "session_part")? {
                    "SELECT session_id, MAX(time_updated) FROM \
                     (SELECT session_id, time_updated FROM session_message \
                      UNION ALL SELECT session_id, time_updated FROM session_part) \
                     GROUP BY session_id"
                } else if has_v2(&conn)? {
                    "SELECT session_id, MAX(time_updated) FROM session_message GROUP BY session_id"
                } else {
                    "SELECT session_id, MAX(time_created) FROM message GROUP BY session_id"
                };
                let mut stmt = conn.prepare(query).map_err(sqlite_err)?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        ))
                    })
                    .map_err(sqlite_err)?;
                let max_by: HashMap<String, i64> = rows
                    .map(|row| row.map_err(sqlite_err))
                    .collect::<Result<_>>()?;
                Ok(refs
                    .iter()
                    .map(|s| (s.clone(), max_by.get(s).copied().unwrap_or(0).to_string()))
                    .collect())
            } else {
                // No database yet: sessions have no fingerprints to report.
                Ok(HashMap::new())
            }
        }
    }

    fn session_row(conn: &Connection, id: &str) -> Result<(Meta, Value)> {
        let mut stmt = conn
            .prepare(
                "SELECT directory, title, version, time_created, model, slug, time_updated, \
                        parent_id \
                 FROM session WHERE id = ?1",
            )
            .map_err(sqlite_err)?;
        let row = stmt
            .query_row([id], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(sqlite_err)?;
        let (directory, title, version, time_created, model_json, slug, time_updated, parent_id) =
            row;
        let meta = session_meta(
            id,
            directory.clone(),
            title.clone(),
            version.clone(),
            time_created,
            model_json.as_deref(),
            parent_id,
        );
        let info = serde_json::json!({
            "id": id,
            "slug": slug.unwrap_or_default(),
            "directory": directory.unwrap_or_default(),
            "title": title.unwrap_or_default(),
            "version": version.unwrap_or_default(),
            "time": {
                "created": time_created.unwrap_or(0),
                "updated": time_updated.or(time_created).unwrap_or(0),
            },
        });
        Ok((meta, info))
    }

    /// Whether the database has the 2.x tables (it may still hold a 1.x
    /// `session` table alongside, so this is the dispatch).
    fn has_v2(conn: &Connection) -> Result<bool> {
        has_table(conn, "session_v2")
    }

    fn has_table(conn: &Connection, name: &str) -> Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
        .map_err(sqlite_err)
    }

    fn session_table(v2: bool) -> &'static str {
        if v2 { "session_v2" } else { "session" }
    }

    fn session_meta(
        id: &str,
        directory: Option<String>,
        title: Option<String>,
        version: Option<String>,
        time_created: Option<i64>,
        model_json: Option<&str>,
        parent_id: Option<String>,
    ) -> Meta {
        Meta {
            id: id.to_string(),
            timestamp: time_created
                .and_then(DateTime::from_timestamp_millis)
                .unwrap_or_else(Utc::now),
            cwd: directory,
            git_branch: None,
            title: title.filter(|t| !is_placeholder_title(t)),
            cli_version: version,
            model: model_json.and_then(model_id),
            lineage: lineage_from_parent_id(parent_id),
        }
    }

    /// A 2.x session: the `session_v2` row as the document's `info`, then its
    /// `session_message` rows in `seq` order with `id` and `type` put back (the
    /// table keeps them out of `data`). Newer 2.x databases keep an assistant's
    /// content in `session_part`; those parts come before any inline content.
    fn load_v2(conn: &Connection, id: &str) -> Result<Transcript<OpenCode>> {
        let (meta, mut info, model_json) = conn
            .query_row(
                "SELECT directory, title, version, time_created, model, time_updated, parent_id, \
                        project_id, agent, cost, tokens_input, tokens_output, tokens_reasoning, \
                        tokens_cache_read, tokens_cache_write \
                 FROM session_v2 WHERE id = ?1",
                [id],
                |row| {
                    let directory: Option<String> = row.get(0)?;
                    let title: Option<String> = row.get(1)?;
                    let model_json: Option<String> = row.get(4)?;
                    let time_created: Option<i64> = row.get(3)?;
                    let meta = session_meta(
                        id,
                        directory.clone(),
                        title.clone(),
                        row.get(2)?,
                        time_created,
                        model_json.as_deref(),
                        row.get(6)?,
                    );
                    let mut info = json!({
                        "id": id,
                        "projectID": row.get::<_, String>(7)?,
                        "cost": row.get::<_, f64>(9)?,
                        "tokens": {
                            "input": row.get::<_, i64>(10)?,
                            "output": row.get::<_, i64>(11)?,
                            "reasoning": row.get::<_, i64>(12)?,
                            "cache": { "read": row.get::<_, i64>(13)?, "write": row.get::<_, i64>(14)? },
                        },
                        "time": {
                            "created": time_created.unwrap_or(0),
                            "updated": row.get::<_, Option<i64>>(5)?.or(time_created).unwrap_or(0),
                        },
                        "location": { "directory": directory.unwrap_or_default() },
                    });
                    if let Value::Object(obj) = &mut info {
                        if let Some(title) = title {
                            obj.insert("title".into(), json!(title));
                        }
                        if let Some(agent) = row.get::<_, Option<String>>(8)? {
                            obj.insert("agent".into(), json!(agent));
                        }
                        if let Some(parent) = row.get::<_, Option<String>>(6)? {
                            obj.insert("parentID".into(), json!(parent));
                        }
                    }
                    Ok((meta, info, model_json))
                },
            )
            .map_err(sqlite_err)?;
        if let (Some(model), Value::Object(obj)) = (model_json, &mut info) {
            obj.insert("model".into(), serde_json::from_str(&model)?);
        }

        let mut parts = load_parts(conn, id)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, type, data FROM session_message WHERE session_id = ?1 ORDER BY seq",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sqlite_err)?;
        let mut messages = Vec::new();
        for row in rows {
            let (message_id, kind, data) = row.map_err(sqlite_err)?;
            let Value::Object(mut message) = serde_json::from_str(&data)? else {
                return Err(Error::Malformed {
                    harness: "opencode",
                    detail: format!("message `{message_id}` is not a JSON object"),
                });
            };
            if let Some(mut content) = parts.remove(&message_id) {
                if let Some(Value::Array(inline)) = message.remove("content") {
                    content.extend(inline);
                }
                message.insert("content".into(), Value::Array(content));
            }
            message.insert("id".into(), json!(message_id));
            message.insert("type".into(), json!(kind));
            messages.push(Value::Object(message));
        }
        Ok(Transcript::new(meta, Export::V2 { info, messages }))
    }

    /// The session's `session_part` rows by message, in `ordinal` order.
    fn load_parts(conn: &Connection, id: &str) -> Result<HashMap<String, Vec<Value>>> {
        let mut parts: HashMap<String, Vec<Value>> = HashMap::new();
        if !has_table(conn, "session_part")? {
            return Ok(parts);
        }
        let mut stmt = conn
            .prepare("SELECT message_id, data FROM session_part WHERE session_id = ?1 ORDER BY message_id, ordinal")
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sqlite_err)?;
        for row in rows {
            let (message_id, data) = row.map_err(sqlite_err)?;
            parts
                .entry(message_id)
                .or_default()
                .push(serde_json::from_str(&data)?);
        }
        Ok(parts)
    }

    fn is_placeholder_title(title: &str) -> bool {
        title.trim().is_empty() || title.starts_with("New session - ")
    }

    /// `session.parent_id` names the session that spawned this one (`OpenCode`'s
    /// subagent/task tool starts a child session with its own row). A non-empty
    /// value is always a spawn — `OpenCode` has no fork/continue relation that
    /// reuses this column.
    fn lineage_from_parent_id(parent_id: Option<String>) -> Option<Lineage> {
        parent_id.filter(|id| !id.is_empty()).map(|parent| Lineage {
            parent,
            relation: Relation::Spawn,
        })
    }

    fn model_id(model_json: &str) -> Option<String> {
        serde_json::from_str::<Value>(model_json)
            .ok()?
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
    }

    /// The model to import a session from `directory` with: `picked`, else
    /// the one this machine's `OpenCode` would use there (`session import`
    /// needs one it can run).
    ///
    /// # Errors
    ///
    /// When the installed `OpenCode` is not 2.x, or with nothing picked,
    /// `opencode debug config` cannot run or fails or no model is configured.
    pub fn import_model(directory: Option<&str>, picked: Option<ModelRef>) -> Result<ModelRef> {
        require_v2()?;
        picked.map_or_else(|| target_model(directory), Ok)
    }

    /// Give a converted session `model`.
    ///
    /// # Errors
    ///
    /// When the document is not a 2.x export.
    pub fn stamp_import_model(
        transcript: &mut Transcript<OpenCode>,
        model: &ModelRef,
    ) -> Result<()> {
        stamp_model(&mut transcript.body, model)
    }

    /// seam writes 2.x only: 1.x has no `session import`, and its config is
    /// one object. 2.1.4 prints `opencode v2.1.4`; 1.19.6 a bare `1.19.6`.
    fn require_v2() -> Result<()> {
        let output = crate::harness::with_cmd_shim("opencode", |program| {
            std::process::Command::new(program)
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .output()
        })
        .map_err(|e| {
            unconvertible(format!(
                "running `opencode --version`: {e} (is OpenCode on PATH?)"
            ))
        })?;
        let printed = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && printed.starts_with("opencode ") {
            return Ok(());
        }
        Err(unconvertible(format!(
            "writing an OpenCode session needs OpenCode 2.x; `opencode --version` printed `{}` ({})",
            printed.trim(),
            output.status
        )))
    }

    /// The model a converted session is stamped with: what `OpenCode` itself would
    /// use. Its own config wins (`opencode debug config`, the last document
    /// with a `model`, read in the directory the session is imported into),
    /// then the model picked last in the UI.
    fn target_model(directory: Option<&str>) -> Result<ModelRef> {
        let output = crate::harness::with_cmd_shim("opencode", |program| {
            let mut command = std::process::Command::new(program);
            if let Some(directory) = directory {
                command.current_dir(directory);
            }
            command
                .args(["debug", "config"])
                .stdin(std::process::Stdio::null())
                .output()
        })
        .map_err(|e| {
            unconvertible(format!(
                "running `opencode debug config`: {e} (is OpenCode on PATH?)"
            ))
        })?;
        if !output.status.success() {
            return Err(unconvertible(format!(
                "`opencode debug config` failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        if let Some(model) = model_from_config(&String::from_utf8_lossy(&output.stdout))? {
            return Ok(model);
        }
        let state_dir = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| crate::harness::home_dir().map(|home| home.join(".local").join("state")));
        if let Some(dir) = state_dir {
            match std::fs::read_to_string(dir.join("opencode").join("model.json")) {
                Ok(text) => {
                    if let Some(model) = model_from_state(&text)? {
                        return Ok(model);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(unconvertible(
            "no model to import with: set `model` in the OpenCode config, or pick one in OpenCode once",
        ))
    }

    #[derive(Deserialize)]
    struct ConfigEntry {
        info: Option<ConfigInfo>,
    }

    #[derive(Deserialize)]
    struct ConfigInfo {
        model: Option<Value>,
    }

    /// The `model` of the last config document that sets one as a
    /// `provider/model` string (`opencode debug config`'s output order is
    /// lowest to highest precedence).
    fn model_from_config(json: &str) -> Result<Option<ModelRef>> {
        let entries: Vec<ConfigEntry> = serde_json::from_str(json)?;
        entries
            .into_iter()
            .rev()
            .find_map(|entry| entry.info?.model)
            .map(|model| match model {
                Value::String(text) => parse_model_ref(&text),
                // `OpenCode` 2.1.4 prints the parsed reference.
                Value::Object(_) => {
                    let parsed: ConfigModel = serde_json::from_value(model)?;
                    Ok(ModelRef {
                        id: parsed.model,
                        provider_id: parsed.provider_id,
                        variant: parsed.variant,
                    })
                }
                other => Err(unconvertible(format!(
                    "unrecognized model `{other}` in the OpenCode config"
                ))),
            })
            .transpose()
    }

    #[derive(Deserialize)]
    struct ConfigModel {
        #[serde(rename = "providerID")]
        provider_id: String,
        model: String,
        variant: Option<String>,
    }

    /// `provider/model` or `provider/model#variant`, as `OpenCode` parses it.
    fn parse_model_ref(text: &str) -> Result<ModelRef> {
        let invalid = || {
            unconvertible(format!(
                "invalid model reference `{text}` in the OpenCode config"
            ))
        };
        let (provider, rest) = text.split_once('/').ok_or_else(invalid)?;
        let (id, variant) = match rest.split_once('#') {
            Some((id, variant)) => (id, Some(variant)),
            None => (rest, None),
        };
        if provider.is_empty()
            || provider.contains('#')
            || id.is_empty()
            || variant.is_some_and(|v| v.is_empty() || v.contains('#'))
        {
            return Err(invalid());
        }
        Ok(ModelRef {
            id: id.to_string(),
            provider_id: provider.to_string(),
            variant: variant.map(String::from),
        })
    }

    #[derive(Deserialize)]
    struct ModelState {
        #[serde(default)]
        recent: Vec<RecentModel>,
        #[serde(default)]
        variant: HashMap<String, String>,
    }

    #[derive(Deserialize)]
    struct RecentModel {
        #[serde(rename = "providerID")]
        provider_id: String,
        #[serde(rename = "modelID")]
        model_id: String,
    }

    /// The most recent pick in `OpenCode`'s `model.json`, with its variant.
    fn model_from_state(json: &str) -> Result<Option<ModelRef>> {
        let state: ModelState = serde_json::from_str(json)?;
        Ok(state.recent.into_iter().next().map(|recent| ModelRef {
            variant: state
                .variant
                .get(&format!("{}/{}", recent.provider_id, recent.model_id))
                .cloned(),
            id: recent.model_id,
            provider_id: recent.provider_id,
        }))
    }

    /// Stamp the target model on the document and on every assistant message
    /// (2.x requires one on each).
    fn stamp_model(export: &mut Export, model: &ModelRef) -> Result<()> {
        let Export::V2 { info, messages } = export else {
            return Err(unconvertible(
                "OpenCode 2.x cannot import a 1.x export; convert it through Common first",
            ));
        };
        let model = serde_json::to_value(model)?;
        let Value::Object(info) = info else {
            return Err(Error::Malformed {
                harness: "opencode",
                detail: "the session `info` is not a JSON object".into(),
            });
        };
        info.insert("model".into(), model.clone());
        for message in messages {
            if let Value::Object(message) = message
                && message.get("type").and_then(Value::as_str) == Some("assistant")
            {
                message.insert("model".into(), model.clone());
            }
        }
        Ok(())
    }

    // Passed point-free to `map_err`, which hands over the error by value.
    #[allow(clippy::needless_pass_by_value)]
    fn sqlite_err(e: rusqlite::Error) -> Error {
        Error::Malformed {
            harness: "opencode",
            detail: e.to_string(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::OpenCode;
        use super::OpenCodeStore;
        use crate::common::{Block, Relation, Role, Tool};
        use crate::transcript::{Codec, Store};
        use rusqlite::{Connection, params};

        /// Build a minimal `OpenCode` database: a session with one user message
        /// and one assistant message whose parts cover reasoning, text, a
        /// completed edit tool, and trailing text.
        fn make_db() -> std::path::PathBuf {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("transcript-oc-test-{n}-{:?}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("opencode.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, \
                   version TEXT, time_created INTEGER, time_archived INTEGER, model TEXT, \
                   slug TEXT, time_updated INTEGER, parent_id TEXT);\
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);\
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, data TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_1','/repo','Demo','1.15.0',1778834704515,NULL,'{\"id\":\"claude-opus-4-7\"}','clever-engine',1778834704516,NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('m_u','ses_1',1778834704520,'{\"role\":\"user\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part VALUES ('p_u','m_u','ses_1','{\"type\":\"text\",\"text\":\"edit it\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('m_a','ses_1',1778834704540,?1)",
                params![r#"{"role":"assistant","modelID":"claude-opus-4-7","finish":"stop","tokens":{"input":6,"output":88,"cache":{"write":21428,"read":10}}}"#],
            )
            .unwrap();
            for (id, data) in [
                ("p_a1", r#"{"type":"reasoning","text":"thinking"}"#),
                ("p_a2", r#"{"type":"text","text":"On it."}"#),
                (
                    "p_a3",
                    r#"{"type":"tool","tool":"edit","callID":"c1","state":{"status":"completed","input":{"filePath":"/repo/a.rs","oldString":"old","newString":"new"},"output":"done"}}"#,
                ),
                ("p_a4", r#"{"type":"text","text":"Finished."}"#),
            ] {
                conn.execute(
                    "INSERT INTO part VALUES (?1,'m_a','ses_1',?2)",
                    params![id, data],
                )
                .unwrap();
            }
            path
        }

        #[test]
        fn discover_and_load_from_sqlite() {
            let path = make_db();
            let store = OpenCodeStore::new(&path);

            let found = store.discover().unwrap();
            assert_eq!(found.len(), 1);
            let d = &found[0];
            assert_eq!(d.reference, "ses_1");
            assert_eq!(d.meta.title.as_deref(), Some("Demo"));
            assert_eq!(d.meta.model.as_deref(), Some("claude-opus-4-7"));
            assert_eq!(d.meta.cwd.as_deref(), Some("/repo"));
            assert!(d.meta.lineage.is_none(), "no parent_id, no lineage");

            let native = store.load(&d.reference).unwrap();
            let msgs = OpenCode::to_common(&native).unwrap().body;
            // user | assistant(reasoning+text) | assistant(tool) | user(result) | assistant(text)
            assert_eq!(msgs.len(), 5);
            assert_eq!(msgs[0].role, Role::User);
            assert!(matches!(
                &msgs[2].content[0],
                Block::ToolUse { id, tool: Tool::Edit { file_path, .. } }
                    if id == "c1" && file_path == "/repo/a.rs"
            ));
            assert!(
                matches!(&msgs[3].content[0], Block::ToolResult { tool_use_id, .. } if tool_use_id == "c1")
            );
            let usage = msgs[4].usage.unwrap();
            assert_eq!(usage.input_tokens, 6);
            assert_eq!(usage.cache_creation_input_tokens, Some(21428));
        }

        #[test]
        fn discover_skips_archived_sessions() {
            let path = make_db();
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_2','/repo','Archived','1.15.0',1778834704600,1778834704999,NULL,'quiet-harbor',1778834704601,NULL)",
                [],
            )
            .unwrap();
            drop(conn);
            let found = OpenCodeStore::new(&path).discover().unwrap();
            assert!(found.iter().all(|d| d.reference != "ses_2"));
        }

        /// `session.parent_id` names a spawning session; the signal is a
        /// bare column read, so both `discover` and `load` surface it
        /// without any extra query.
        #[test]
        fn parent_id_column_becomes_spawn_lineage() {
            let path = make_db();
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_child','/repo','Task','1.15.0',1778834704700,NULL,NULL,'quiet-owl',1778834704701,'ses_1')",
                [],
            )
            .unwrap();
            drop(conn);

            let store = OpenCodeStore::new(&path);
            let found = store.discover().unwrap();
            let child = found
                .iter()
                .find(|d| d.reference == "ses_child")
                .expect("child session discovered");
            let lineage = child.meta.lineage.as_ref().expect("spawn lineage");
            assert_eq!(lineage.parent, "ses_1");
            assert_eq!(lineage.relation, Relation::Spawn);

            let loaded = store.load(&child.reference).unwrap();
            let lineage = loaded.meta.lineage.as_ref().expect("spawn lineage on load");
            assert_eq!(lineage.parent, "ses_1");
            assert_eq!(lineage.relation, Relation::Spawn);
        }

        /// A 2.x database: `session_v2` and `session_message`, next to the
        /// 1.x `session` table `OpenCode` leaves behind, which must be ignored.
        fn make_db_v2() -> std::path::PathBuf {
            let path = make_db();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, \
                   directory TEXT NOT NULL, title TEXT, version TEXT NOT NULL, cost REAL NOT NULL DEFAULT 0, \
                   tokens_input INTEGER NOT NULL DEFAULT 0, tokens_output INTEGER NOT NULL DEFAULT 0, \
                   tokens_reasoning INTEGER NOT NULL DEFAULT 0, tokens_cache_read INTEGER NOT NULL DEFAULT 0, \
                   tokens_cache_write INTEGER NOT NULL DEFAULT 0, agent TEXT, model TEXT, \
                   time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);\
                 CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, \
                   seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);\
                 INSERT INTO session_v2 VALUES ('ses_v2','proj','ses_1','/work','Two','2.1.4',0.5,7,8,1,2,3,'build',\
                   '{\"id\":\"deepseek\",\"providerID\":\"opencode-go\"}',1778834704515,1778834704999,NULL);\
                 INSERT INTO session_v2 VALUES ('ses_old','proj',NULL,'/work','Gone','2.1.4',0,0,0,0,0,0,NULL,NULL,\
                   1778834704600,1778834704600,1778834704700);",
            )
            .unwrap();
            // Neither insertion order nor id order is `seq` order.
            for (id, kind, seq, data) in [
                (
                    "msg_a",
                    "assistant",
                    2,
                    r#"{"agent":"build","model":{"id":"deepseek","providerID":"opencode-go"},"finish":"stop","content":[{"type":"text","text":"hi there"}],"time":{"created":1778834704540}}"#,
                ),
                (
                    "msg_c",
                    "user",
                    1,
                    r#"{"text":"hello","files":[],"time":{"created":1778834704520}}"#,
                ),
                (
                    "msg_b",
                    "idle",
                    3,
                    r#"{"outcome":"succeeded","time":{"created":1778834704600}}"#,
                ),
            ] {
                conn.execute(
                    "INSERT INTO session_message VALUES (?1,'ses_v2',?2,?3,1778834704520,1778834704800,?4)",
                    params![id, kind, seq, data],
                )
                .unwrap();
            }
            path
        }

        #[test]
        fn v2_tables_win_and_load_in_seq_order() {
            let path = make_db_v2();
            let store = OpenCodeStore::new(&path);

            let found = store.discover().unwrap();
            assert_eq!(
                found.len(),
                1,
                "the archived v2 row and the v1 row are not listed"
            );
            let d = &found[0];
            assert_eq!(d.reference, "ses_v2");
            assert_eq!(d.meta.cwd.as_deref(), Some("/work"));
            assert_eq!(d.meta.cli_version.as_deref(), Some("2.1.4"));
            assert_eq!(d.meta.model.as_deref(), Some("deepseek"));
            assert_eq!(d.meta.lineage.as_ref().unwrap().parent, "ses_1");

            let native = store.load(&d.reference).unwrap();
            let super::super::Export::V2 { info, messages } = &native.body else {
                panic!("a 2.x database loads as the 2.x document");
            };
            assert_eq!(info["projectID"], "proj");
            assert_eq!(info["tokens"]["cache"]["write"], 3);
            assert_eq!(info["model"]["providerID"], "opencode-go");
            assert_eq!(info["location"]["directory"], "/work");
            let ids: Vec<_> = messages.iter().map(|m| m["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["msg_c", "msg_a", "msg_b"]);
            assert_eq!(messages[0]["type"], "user");

            let msgs = OpenCode::to_common(&native).unwrap().body;
            assert_eq!(msgs.len(), 2);
            assert_eq!(msgs[0].role, Role::User);
            assert!(matches!(&msgs[1].content[0], Block::Text { text } if text == "hi there"));

            let prints = store.fingerprints(&["ses_v2".to_string()]).unwrap();
            assert_eq!(prints["ses_v2"], "1778834704800");

            store.delete(&"ses_v2".to_string()).unwrap();
            assert!(store.discover().unwrap().is_empty());
            assert!(store.delete(&"ses_v2".to_string()).is_err());
        }

        #[test]
        fn v2_parts_table_fills_assistant_content_in_order() {
            let path = make_db_v2();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                     type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                     data TEXT NOT NULL, PRIMARY KEY(message_id, ordinal));
                   INSERT INTO session_part VALUES ('msg_a','ses_v2',1,'tool','c1',1778834704530,1778834704900,
                     '{"type":"tool","id":"c1","name":"shell","state":{"status":"completed","input":{"command":"ls"},"content":[{"type":"text","text":"a.txt"}],"metadata":{"exit":0}}}');
                   INSERT INTO session_part VALUES ('msg_a','ses_v2',0,'text',NULL,1778834704530,1778834704530,
                     '{"type":"text","text":"looking"}');"#,
            )
            .unwrap();
            let store = OpenCodeStore::new(&path);
            let body = OpenCode::to_common(&store.load(&"ses_v2".to_string()).unwrap())
                .unwrap()
                .body;
            let blocks: Vec<&Block> = body.iter().skip(1).flat_map(|m| &m.content).collect();
            assert!(matches!(blocks[0], Block::Text { text } if text == "looking"));
            assert!(matches!(blocks[1], Block::ToolUse { id, .. } if id == "c1"));
            assert!(
                blocks
                    .iter()
                    .any(|b| matches!(b, Block::Text { text } if text == "hi there"))
            );
            assert!(blocks.iter().any(
                |b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "c1")
            ));
            let prints = store.fingerprints(&["ses_v2".to_string()]).unwrap();
            assert_eq!(prints["ses_v2"], "1778834704900");
        }

        #[test]
        fn target_model_comes_from_config_then_state() {
            use super::{model_from_config, model_from_state};
            let config = r#"[
                {"type":"document","path":"a","info":{"model":"p1/m1"}},
                {"type":"directory","path":"b"},
                {"type":"document","path":"c","info":{"model":"p2/m2#fast"}},
                {"type":"document","path":"d","info":{"theme":"x"}}
            ]"#;
            let model = model_from_config(config).unwrap().unwrap();
            assert_eq!(
                (model.provider_id.as_str(), model.id.as_str()),
                ("p2", "m2")
            );
            assert_eq!(model.variant.as_deref(), Some("fast"));
            assert!(
                model_from_config(r#"[{"type":"directory","path":"b"}]"#)
                    .unwrap()
                    .is_none()
            );
            assert!(model_from_config(r#"[{"type":"document","info":{"model":"nope"}}]"#).is_err());
            let printed = r#"[{"type":"document","path":"a","info":{"model":{"providerID":"opencode-go","model":"deepseek-v4.1-flash","variant":"fast"}}}]"#;
            let model = model_from_config(printed).unwrap().unwrap();
            assert_eq!(
                (
                    model.provider_id.as_str(),
                    model.id.as_str(),
                    model.variant.as_deref()
                ),
                ("opencode-go", "deepseek-v4.1-flash", Some("fast"))
            );

            let state = r#"{"recent":[{"providerID":"opencode-go","modelID":"deepseek-v4.1-flash"}],"favorite":[],
                "variant":{"opencode-go/deepseek-v4.1-flash":"default"}}"#;
            let model = model_from_state(state).unwrap().unwrap();
            assert_eq!(model.provider_id, "opencode-go");
            assert_eq!(model.variant.as_deref(), Some("default"));
            assert!(model_from_state(r#"{"recent":[]}"#).unwrap().is_none());
        }

        #[test]
        fn stamp_model_covers_info_and_every_assistant_message() {
            use super::super::{Export, ModelRef};
            use super::stamp_model;
            let mut export = Export::V2 {
                info: serde_json::json!({ "id": "ses_x" }),
                messages: vec![
                    serde_json::json!({ "type": "user", "text": "a" }),
                    serde_json::json!({ "type": "assistant", "model": { "id": "old", "providerID": "unknown" } }),
                ],
            };
            let model = ModelRef {
                id: "m".into(),
                provider_id: "p".into(),
                variant: None,
            };
            stamp_model(&mut export, &model).unwrap();
            let Export::V2 { info, messages } = &export else {
                panic!()
            };
            assert_eq!(
                info["model"],
                serde_json::json!({ "id": "m", "providerID": "p" })
            );
            assert!(messages[0].get("model").is_none());
            assert_eq!(messages[1]["model"]["id"], "m");
            let mut v1 = Export::V1 {
                info: serde_json::json!({}),
                messages: vec![],
            };
            assert!(stamp_model(&mut v1, &model).is_err());
        }
    }
}
