use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::common::{
    Artifact, ArtifactSource, Block, ImageSource, Lineage, Message, Meta, Relation, Role,
    StopReason, Tool, ToolOutput, Usage,
};
use crate::error::{Error, Result};
use crate::harness::jsonl;
use crate::transcript::{Codec, Common, Discovered, Harness, Saved, Store, TextCodec, Transcript};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaudeCode;

impl Harness for ClaudeCode {
    const NAME: &'static str = "claude_code";
    type Body = Vec<Record>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    Summary(SummaryLine),
    User(EntryLine),
    Assistant(EntryLine),
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryLine {
    #[serde(
        rename = "parentUuid",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_uuid: Option<String>,
    pub uuid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(rename = "sessionId", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(rename = "gitBranch", default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(rename = "teamName", default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    #[serde(rename = "agentName", default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub message: ApiMessage,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryLine {
    pub summary: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub content: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl From<Value> for Record {
    fn from(v: Value) -> Self {
        match v.get("type").and_then(Value::as_str) {
            Some("summary") => SummaryLine::deserialize(&v)
                .map(Record::Summary)
                .unwrap_or(Record::Other(v)),
            Some("user") => EntryLine::deserialize(&v)
                .map(Record::User)
                .unwrap_or(Record::Other(v)),
            Some("assistant") => EntryLine::deserialize(&v)
                .map(Record::Assistant)
                .unwrap_or(Record::Other(v)),
            _ => Record::Other(v),
        }
    }
}

impl From<Record> for Value {
    fn from(r: Record) -> Self {
        fn tagged(line: impl Serialize, ty: &str) -> Value {
            let mut v = serde_json::to_value(line).unwrap_or(Value::Null);
            if let Value::Object(obj) = &mut v {
                obj.insert("type".into(), Value::String(ty.into()));
            }
            v
        }
        match r {
            Record::Summary(s) => tagged(s, "summary"),
            Record::User(e) => tagged(e, "user"),
            Record::Assistant(e) => tagged(e, "assistant"),
            Record::Other(v) => v,
        }
    }
}

impl Serialize for Record {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        Value::from(self.clone()).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(Record::from(Value::deserialize(d)?))
    }
}

impl Codec for ClaudeCode {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        Ok(Transcript::new(
            transcript.meta.clone(),
            records_to_messages(&transcript.body, transcript.meta.timestamp),
        ))
    }

    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        Ok(Transcript::new(
            transcript.meta.clone(),
            messages_to_records(&transcript.meta, &transcript.body),
        ))
    }
}

pub(crate) fn records_to_messages(records: &[Record], fallback_ts: DateTime<Utc>) -> Vec<Message> {
    let mut messages = Vec::with_capacity(records.len());
    let mut open_command: Option<&str> = None;

    for record in records {
        let (role, entry) = match record {
            Record::User(e) if is_compact_summary(e) => continue,
            Record::User(e) => (Role::User, e),
            Record::Assistant(e) => (Role::Assistant, e),
            Record::Other(value) => {
                messages.extend(system_line_message(value, fallback_ts, &mut open_command));
                continue;
            }
            Record::Summary(_) => continue,
        };

        let content = match envelope_body(&entry.message.content).and_then(parse_envelope) {
            Some(envelope) => {
                envelope.into_blocks(&entry.uuid, entry.parent_uuid.as_deref(), &mut open_command)
            }
            None => parse_blocks(&entry.message.content),
        };

        if !content.is_empty() {
            messages.push(Message {
                role,
                content,
                timestamp: entry
                    .timestamp
                    .as_deref()
                    .and_then(parse_ts)
                    .unwrap_or(fallback_ts),
                model: entry.message.model.clone(),
                stop_reason: entry.message.stop_reason.as_deref().map(parse_stop_reason),
                usage: entry.message.usage.as_ref().and_then(parse_usage),
            });
        }
    }

    messages
}

fn is_compact_summary(entry: &EntryLine) -> bool {
    entry.extra.get("isCompactSummary") == Some(&Value::Bool(true))
}

pub(crate) fn messages_to_records(meta: &Meta, messages: &[Message]) -> Vec<Record> {
    let lowered = lower_artifact_messages(messages);
    let messages = lowered.as_slice();
    let session_id = if meta.id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        meta.id.clone()
    };
    let mut records = Vec::with_capacity(messages.len() + 1);

    let mut command_ids = std::collections::HashSet::new();
    let called: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|msg| &msg.content)
        .filter_map(|block| match block {
            Block::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let response_ids = response_message_ids(&session_id, messages);
    let mut parent_uuid: Option<String> = None;
    for (i, msg) in messages.iter().enumerate() {
        let uuid = entry_uuid(&session_id, i);

        if msg.role == Role::User
            && let Some(record) = local_command_record(
                msg,
                &mut command_ids,
                &called,
                &uuid,
                parent_uuid.as_deref(),
                &session_id,
                meta,
            )
        {
            records.push(record);
            parent_uuid = Some(uuid);
            continue;
        }

        let api = ApiMessage {
            role: Some(role_str(msg.role).to_string()),
            content: serialize_blocks(&msg.content),
            model: msg.model.clone(),
            stop_reason: msg.stop_reason.as_ref().map(stop_reason_str),
            usage: msg.usage.as_ref().map(serialize_usage),
            extra: response_ids[i]
                .as_ref()
                .map(|id| Map::from_iter([("id".to_string(), Value::String(id.clone()))]))
                .unwrap_or_default(),
        };
        let entry = EntryLine {
            parent_uuid: parent_uuid.clone(),
            uuid: uuid.clone(),
            timestamp: Some(msg.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)),
            session_id: Some(session_id.clone()),
            cwd: meta.cwd.clone(),
            git_branch: meta.git_branch.clone(),
            version: meta.cli_version.clone(),
            team_name: None,
            agent_name: None,
            message: api,
            extra: Map::new(),
        };
        records.push(match msg.role {
            Role::User => Record::User(entry),
            Role::Assistant => Record::Assistant(entry),
        });
        parent_uuid = Some(uuid);
    }

    if let Some(title) = meta.title.as_deref().filter(|t| !t.is_empty())
        && let Some(leaf) = records.iter().rev().find_map(|record| match record {
            Record::User(entry) | Record::Assistant(entry) => Some(entry.uuid.clone()),
            _ => None,
        })
    {
        records.insert(
            0,
            Record::Summary(SummaryLine {
                summary: title.to_string(),
                extra: Map::from_iter([("leafUuid".into(), Value::String(leaf))]),
            }),
        );
    }

    records
}

fn response_message_ids(session_id: &str, messages: &[Message]) -> Vec<Option<String>> {
    let mut ids = vec![None; messages.len()];
    let mut start = 0;
    while start < messages.len() {
        let mut end = start + 1;
        if messages[start].role == Role::Assistant {
            while end < messages.len() && messages[end].role == Role::Assistant {
                end += 1;
            }
            let calls_before_last = messages[start..end - 1]
                .iter()
                .any(|m| m.content.iter().any(|b| matches!(b, Block::ToolUse { .. })));
            if calls_before_last {
                let id = format!("msg_{}", entry_uuid(session_id, start).replace('-', ""));
                ids[start..end].fill(Some(id));
            }
        }
        start = end;
    }
    ids
}

pub fn adopt_foreign_calls(transcript: &mut Transcript<Common>) {
    let session = transcript.meta.id.clone();
    let cwd = transcript.meta.cwd.clone();
    let mut confirmations: HashMap<String, String> = HashMap::new();
    for message in &mut transcript.body {
        for block in &mut message.content {
            match block {
                Block::ToolUse { id, tool } => {
                    *id = claude_tool_id(&session, id);
                    let confirmation = match &*tool {
                        Tool::Edit { file_path, .. } | Tool::MultiEdit { file_path, .. } => {
                            Some(format!(
                                "The file {file_path} has been updated successfully. (file state is current in your context \u{2014} no need to Read it back)"
                            ))
                        }
                        Tool::Write { file_path, .. } => Some(format!(
                            "File created successfully at: {file_path} (file state is current in your context \u{2014} no need to Read it back)"
                        )),
                        _ => None,
                    };
                    match confirmation {
                        Some(text) => confirmations.insert(id.clone(), text),
                        None => confirmations.remove(id.as_str()),
                    };
                    *tool = shell_in_cwd(tool.clone(), cwd.as_deref());
                }
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    *tool_use_id = claude_tool_id(&session, tool_use_id);
                    if let Some(text) = confirmations
                        .remove(tool_use_id.as_str())
                        .filter(|_| !*is_error)
                    {
                        *content = ToolOutput::Text(text);
                    }
                }
                _ => {}
            }
        }
    }
}

fn claude_tool_id(session: &str, id: &str) -> String {
    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    if id.starts_with("toolu_") {
        return id.to_string();
    }
    let seed = |salt: &str| {
        Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!("{session}:{id}:{salt}").as_bytes(),
        )
        .into_bytes()
    };
    let tail: String = seed("a")
        .into_iter()
        .chain(seed("b"))
        .take(22)
        .map(|byte| char::from(B62[usize::from(byte) % B62.len()]))
        .collect();
    format!("toolu_01{tail}")
}

fn shell_in_cwd(tool: Tool, cwd: Option<&str>) -> Tool {
    match tool {
        Tool::Bash {
            command,
            workdir: Some(dir),
            timeout_ms,
            description,
            run_in_background,
        } => {
            let command = if cwd == Some(dir.as_str()) {
                command
            } else {
                format!("cd {} && {{ {command}\n}}", super::shell_path(&dir))
            };
            Tool::Bash {
                command,
                workdir: None,
                timeout_ms,
                description,
                run_in_background,
            }
        }
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instructions {
    path: PathBuf,
    kind: InstructionsKind,
    content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstructionsKind {
    User,
    Project,
}

impl InstructionsKind {
    const fn name(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Project => "Project",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::User => "user's private global instructions for all projects",
            Self::Project => "project instructions, checked into the codebase",
        }
    }
}

/// # Errors
/// When a file cannot be read, or a directory holds a `CLAUDE.local.md` or
/// `.claude/rules`, which Claude Code also loads but seam does not
/// reproduce yet.
pub fn startup_instructions(config_dir: &Path, cwd: &Path) -> Result<Vec<Instructions>> {
    let mut out = Vec::new();
    let user = config_dir.join("CLAUDE.md");
    if user.is_file() {
        load_instructions(&user, InstructionsKind::User, cwd, 0, &mut out)?;
    }
    let mut dirs: Vec<&Path> = cwd.ancestors().filter(|d| d.parent().is_some()).collect();
    dirs.reverse();
    for dir in dirs {
        for unsupported in [
            dir.join("CLAUDE.local.md"),
            dir.join(".claude").join("rules"),
        ] {
            if unsupported.exists() {
                return Err(unconvertible(format!(
                    "{} is loaded by Claude Code at session start, and seam cannot yet write it into a converted session",
                    unsupported.display()
                )));
            }
        }
        for file in [dir.join("CLAUDE.md"), dir.join(".claude").join("CLAUDE.md")] {
            if file.is_file() {
                load_instructions(&file, InstructionsKind::Project, cwd, 0, &mut out)?;
            }
        }
    }
    Ok(out)
}

fn load_instructions(
    path: &Path,
    kind: InstructionsKind,
    cwd: &Path,
    depth: usize,
    out: &mut Vec<Instructions>,
) -> Result<()> {
    if out.iter().any(|loaded| loaded.path == path) {
        return Ok(());
    }
    let content = strip_html_comments(&fs::read_to_string(path)?)
        .trim()
        .to_string();
    let imports = if depth < 4 {
        imported_paths(path, &content)
    } else {
        Vec::new()
    };
    out.push(Instructions {
        path: path.to_path_buf(),
        kind,
        content,
    });
    for import in imports {
        if kind == InstructionsKind::Project
            && !import.canonicalize()?.starts_with(cwd.canonicalize()?)
        {
            return Err(unconvertible(format!(
                "{} imports {}, outside the project: Claude Code asks before loading it, and seam cannot carry that answer",
                path.display(),
                import.display()
            )));
        }
        load_instructions(&import, kind, cwd, depth + 1, out)?;
    }
    Ok(())
}

fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let Some(len) = rest[start..].find("-->") else {
            rest = &rest[start..];
            break;
        };
        rest = &rest[start + len + 3..];
        if out.is_empty() || out.ends_with('\n') {
            rest = rest.strip_prefix('\n').unwrap_or(rest);
        }
    }
    out.push_str(rest);
    out
}

fn imported_paths(file: &Path, content: &str) -> Vec<PathBuf> {
    let base = file.parent().unwrap_or(Path::new("/"));
    let mut fenced = false;
    let mut out = Vec::new();
    for line in content.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        for (n, segment) in line.split('`').enumerate() {
            if n % 2 == 1 {
                continue;
            }
            for word in segment.split_whitespace() {
                let Some(target) = word.strip_prefix('@').filter(|t| !t.is_empty()) else {
                    continue;
                };
                let path = match target.strip_prefix("~/") {
                    Some(rest) => match dirs_home() {
                        Some(home) => home.join(rest),
                        None => continue,
                    },
                    None => base.join(target),
                };
                if path.is_file() {
                    out.push(path);
                }
            }
        }
    }
    out
}

pub fn insert_startup_instructions(records: &mut Vec<Record>, files: &[Instructions]) {
    if files.is_empty() {
        return;
    }
    let Some(index) = records.iter().position(|r| matches!(r, Record::User(_))) else {
        return;
    };
    let Record::User(first) = &records[index] else {
        return;
    };
    let session = first.session_id.clone().unwrap_or_default();
    let uuid = Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("{session}:startup-instructions").as_bytes(),
    )
    .to_string();
    let rendered = files
        .iter()
        .map(|f| {
            format!(
                "Contents of {} ({}):\n\n{}",
                f.path.display(),
                f.kind.label(),
                f.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut record = serde_json::json!({
        "parentUuid": first.uuid,
        "isSidechain": false,
        "attachment": {
            "type": "instructions",
            "files": files.iter().map(|f| serde_json::json!({
                "path": f.path.display().to_string(),
                "type": f.kind.name(),
                "content": f.content,
            })).collect::<Vec<_>>(),
        },
        "type": "attachment",
        "uuid": uuid,
        "timestamp": first.timestamp,
        "rendered": [{"content": format!("<system-reminder>\nCodebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.\n\n{rendered}\n</system-reminder>")}],
        "renderedRole": "user",
        "userType": "external",
        "sessionId": session,
    });
    for (key, value) in [
        ("cwd", &first.cwd),
        ("version", &first.version),
        ("gitBranch", &first.git_branch),
    ] {
        if let Some(value) = value {
            record[key] = Value::String(value.clone());
        }
    }
    let first_uuid = first.uuid.clone();
    for later in &mut records[index + 1..] {
        match later {
            Record::User(entry) | Record::Assistant(entry)
                if entry.parent_uuid.as_deref() == Some(first_uuid.as_str()) =>
            {
                entry.parent_uuid = Some(uuid.clone());
            }
            Record::Other(value)
                if value.get("parentUuid").and_then(Value::as_str) == Some(first_uuid.as_str()) =>
            {
                value["parentUuid"] = Value::String(uuid.clone());
            }
            _ => {}
        }
    }
    records.insert(index + 1, Record::Other(record));
}

fn lower_artifact_messages(messages: &[Message]) -> Vec<Message> {
    let mut lowered = Vec::with_capacity(messages.len());
    for message in messages {
        let mut message = message.clone();
        let mut results = Vec::new();
        if message.role == Role::Assistant {
            for block in &mut message.content {
                let Block::Artifact { artifact } = block else {
                    continue;
                };
                let ArtifactSource::Path { path, .. } = &artifact.source else {
                    continue;
                };
                let path = path.clone();
                let id = artifact.id.clone();
                let name = artifact.name.clone();
                let input = serde_json::json!({
                    "file_path": path,
                    "description": name,
                });
                *block = Block::ToolUse {
                    id: id.clone(),
                    tool: Tool::Raw {
                        tool_name: "Artifact".to_string(),
                        input,
                    },
                };
                results.push(Block::ToolResult {
                    tool_use_id: id,
                    content: ToolOutput::Text(format!("Artifact available locally at {path}")),
                    is_error: false,
                });
            }
        }
        let timestamp = message.timestamp;
        if !results.is_empty() {
            message.stop_reason = Some(StopReason::ToolUse);
        }
        lowered.push(message);
        if !results.is_empty() {
            lowered.push(Message {
                role: Role::User,
                content: results,
                timestamp,
                model: None,
                stop_reason: None,
                usage: None,
            });
        }
    }
    lowered
}

impl TextCodec for ClaudeCode {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let records: Vec<Record> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(record_from_line)
            .collect();
        let meta = meta_from_records(&records);
        Ok(Transcript::new(meta, records))
    }

    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        jsonl::render(&transcript.body)
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeStore {
    pub root: PathBuf,
}

impl ClaudeStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn default_root() -> Option<Self> {
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(|dir| Self::new(PathBuf::from(dir).join("projects")))
            .or_else(|| dirs_home().map(|h| Self::new(h.join(".claude").join("projects"))))
    }

    fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name != "subagents" && name != "tool-results" {
                    Self::collect_jsonl(&path, out);
                }
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                out.push(path);
            }
        }
    }

    fn resolve_team_lead(&self, prefix: &str, exclude_id: &str) -> Option<String> {
        let mut files = Vec::new();
        Self::collect_jsonl(&self.root, &mut files);
        let mut found: Option<String> = None;
        for path in &files {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.len() < 8 || stem == exclude_id || !stem[..8].eq_ignore_ascii_case(prefix) {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some(stem.to_string());
        }
        found
    }
}

impl Store for ClaudeStore {
    type H = ClaudeCode;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<PathBuf>>> {
        if self.root.is_dir() {
            let mut files = Vec::new();
            Self::collect_jsonl(&self.root, &mut files);
            let scanned: Vec<(Discovered<PathBuf>, Option<String>)> =
                super::filter_map_parallel(&files, |path| {
                    fs::read_to_string(path).ok().map(|text| {
                        let records = scan_records(&text);
                        let mut meta = meta_from_records(&records);
                        if meta.id.is_empty() {
                            meta.id = jsonl::file_id(path);
                        }
                        let hint = team_lead_prefix(&records);
                        (
                            Discovered {
                                meta,
                                reference: path.clone(),
                            },
                            hint,
                        )
                    })
                });
            let mut out = Vec::with_capacity(scanned.len());
            let mut hints = Vec::with_capacity(scanned.len());
            for (discovered, hint) in scanned {
                out.push(discovered);
                hints.push(hint);
            }
            resolve_team_lineage(&mut out, &hints);
            Ok(out)
        } else {
            Ok(Vec::new())
        }
    }

    fn load(&self, reference: &PathBuf) -> Result<Transcript<ClaudeCode>> {
        let mut transcript = ClaudeCode::from_text(&fs::read_to_string(reference)?)?;
        if transcript.meta.id.is_empty() {
            transcript.meta.id = jsonl::file_id(reference);
        }
        if transcript.meta.lineage.is_none()
            && let Some(prefix) = team_lead_prefix(&transcript.body)
            && let Some(parent) = self.resolve_team_lead(&prefix, &transcript.meta.id)
        {
            transcript.meta.lineage = Some(Lineage {
                parent,
                relation: Relation::Spawn,
            });
        }
        Ok(transcript)
    }

    fn save(&self, transcript: &Transcript<ClaudeCode>) -> Result<Saved<PathBuf>> {
        let id = transcript.meta.id.clone();
        super::checked_id_component(ClaudeCode::NAME, &id)?;
        let cwd = transcript.meta.cwd.as_deref().unwrap_or_default();
        let dir = self.root.join(encode_project_dir(cwd));
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, ClaudeCode::to_text(transcript)?)?;
        Ok(Saved {
            id,
            reference: path,
        })
    }

    fn delete(&self, reference: &PathBuf) -> Result<()> {
        if reference.extension().is_none_or(|ext| ext != "jsonl") {
            return Err(Error::Malformed {
                harness: ClaudeCode::NAME,
                detail: format!("not a claude code session file: {}", reference.display()),
            });
        }
        let canon = reference.canonicalize()?;
        let root = self.root.canonicalize()?;
        if canon.strip_prefix(&root).is_err() || canon == root {
            return Err(Error::Malformed {
                harness: ClaudeCode::NAME,
                detail: format!(
                    "refusing to delete outside the projects root: {}",
                    reference.display()
                ),
            });
        }
        Ok(fs::remove_file(canon)?)
    }

    fn fingerprints(&self, refs: &[PathBuf]) -> Result<HashMap<String, String>> {
        let mut out = HashMap::with_capacity(refs.len());
        for path in refs {
            out.insert(path.to_string_lossy().into_owned(), file_fingerprint(path));
        }
        Ok(out)
    }
}

enum Envelope {
    Command {
        command: String,
        args: Option<String>,
    },
    Stdout(String),
    Caveat,
}

impl Envelope {
    fn into_blocks<'a>(
        self,
        uuid: &'a str,
        parent: Option<&str>,
        open_command: &mut Option<&'a str>,
    ) -> Vec<Block> {
        match self {
            Envelope::Command { command, args } => {
                *open_command = Some(uuid);
                vec![Block::ToolUse {
                    id: uuid.to_string(),
                    tool: Tool::Command { command, args },
                }]
            }
            Envelope::Stdout(text) => {
                let paired = parent.filter(|p| Some(*p) == *open_command);
                *open_command = None;
                vec![Block::ToolResult {
                    tool_use_id: paired.unwrap_or(uuid).to_string(),
                    content: ToolOutput::Text(text),
                    is_error: false,
                }]
            }
            Envelope::Caveat => Vec::new(),
        }
    }
}

fn envelope_body(content: &Value) -> Option<&str> {
    match content {
        Value::String(text) => Some(text),
        Value::Array(blocks) => match blocks.as_slice() {
            [block] if block.get("type").and_then(Value::as_str) == Some("text") => {
                block.get("text")?.as_str()
            }
            _ => None,
        },
        _ => None,
    }
}

fn parse_envelope(text: &str) -> Option<Envelope> {
    let tags = envelope_tags(text)?;
    let tag = |name: &str| tags.iter().find(|(t, _)| *t == name).map(|(_, body)| *body);

    if let Some(name) = tag("command-name") {
        if !tags
            .iter()
            .all(|(t, _)| matches!(*t, "command-name" | "command-message" | "command-args"))
        {
            return None;
        }
        let name = unescape_envelope(name.trim());
        if name.is_empty() {
            return None;
        }
        return Some(Envelope::Command {
            command: if name.starts_with('/') {
                name
            } else {
                format!("/{name}")
            },
            args: tag("command-args")
                .map(str::trim)
                .filter(|args| !args.is_empty())
                .map(unescape_envelope),
        });
    }

    match tags.as_slice() {
        [("local-command-stdout", body)] => {
            Some(Envelope::Stdout(strip_ansi(&unescape_envelope(body))))
        }
        [("local-command-caveat", _)] => Some(Envelope::Caveat),
        _ => None,
    }
}

const ENVELOPE_TAGS: &[&str] = &[
    "command-name",
    "command-message",
    "command-args",
    "local-command-stdout",
    "local-command-caveat",
];

fn escape_envelope(text: &str) -> String {
    shift_envelope_escapes(text, true)
}

fn unescape_envelope(text: &str) -> String {
    shift_envelope_escapes(text, false)
}

fn shift_envelope_escapes(text: &str, add: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..=pos]);
        rest = &rest[pos + 1..];
        let backslashes = rest.len() - rest.trim_start_matches('\\').len();
        let after = &rest[backslashes..];
        let close_len = ENVELOPE_TAGS.iter().find_map(|tag| {
            after
                .strip_prefix('/')
                .and_then(|r| r.strip_prefix(*tag))
                .and_then(|r| r.strip_prefix('>'))
                .map(|_| tag.len() + 2)
        });
        if let Some(close_len) = close_len {
            let shifted = if add {
                backslashes + 1
            } else {
                backslashes.saturating_sub(1)
            };
            for _ in 0..shifted {
                out.push('\\');
            }
            out.push_str(&after[..close_len]);
            rest = &after[close_len..];
        }
    }
    out.push_str(rest);
    out
}

fn envelope_tags(text: &str) -> Option<Vec<(&str, &str)>> {
    let mut tags = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let open_end = rest.strip_prefix('<')?.find('>')? + 1;
        let name = &rest[1..open_end];
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
            return None;
        }
        let body_start = open_end + 1;
        let close = format!("</{name}>");
        let body_len = rest[body_start..].find(&close)?;
        tags.push((name, &rest[body_start..body_start + body_len]));
        rest = rest[body_start + body_len + close.len()..].trim_start();
    }
    (!tags.is_empty()).then_some(tags)
}

fn system_line_message<'a>(
    value: &'a Value,
    fallback_ts: DateTime<Utc>,
    open_command: &mut Option<&'a str>,
) -> Option<Message> {
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return None;
    }
    let uuid = value.get("uuid").and_then(Value::as_str)?;
    let envelope = parse_envelope(value.get("content")?.as_str()?)?;
    let parent = value.get("parentUuid").and_then(Value::as_str);
    let content = envelope.into_blocks(uuid, parent, open_command);
    (!content.is_empty()).then(|| Message {
        role: Role::User,
        content,
        timestamp: value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts)
            .unwrap_or(fallback_ts),
        model: None,
        stop_reason: None,
        usage: None,
    })
}

fn local_command_record<'a>(
    msg: &'a Message,
    command_ids: &mut std::collections::HashSet<&'a str>,
    called: &std::collections::HashSet<&str>,
    uuid: &str,
    parent_uuid: Option<&str>,
    session_id: &str,
    meta: &Meta,
) -> Option<Record> {
    let timestamp = msg.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
    match msg.content.as_slice() {
        [
            Block::ToolUse {
                id,
                tool: Tool::Command { command, args },
            },
        ] => {
            command_ids.insert(id.as_str());
            let name = escape_envelope(command);
            let message = escape_envelope(command.trim_start_matches('/'));
            let body = match args {
                Some(args) => format!(
                    "<command-name>{name}</command-name>\n\
                     <command-message>{message}</command-message>\n\
                     <command-args>{args}</command-args>",
                    args = escape_envelope(args),
                ),
                None => format!(
                    "<command-name>{name}</command-name>\n\
                     <command-message>{message}</command-message>"
                ),
            };
            Some(Record::User(EntryLine {
                parent_uuid: parent_uuid.map(String::from),
                uuid: uuid.to_string(),
                timestamp: Some(timestamp),
                session_id: Some(session_id.to_string()),
                cwd: meta.cwd.clone(),
                git_branch: meta.git_branch.clone(),
                version: meta.cli_version.clone(),
                team_name: None,
                agent_name: None,
                message: ApiMessage {
                    role: Some("user".to_string()),
                    content: Value::String(body),
                    model: None,
                    stop_reason: None,
                    usage: None,
                    extra: Map::new(),
                },
                extra: Map::new(),
            }))
        }
        [
            Block::ToolResult {
                tool_use_id,
                content,
                ..
            },
        ] if command_ids.contains(tool_use_id.as_str())
            || !called.contains(tool_use_id.as_str()) =>
        {
            let text = match content {
                ToolOutput::Text(text) => text.clone(),
                ToolOutput::Json(value) => value.to_string(),
            };
            let mut line = Map::new();
            let mut put = |key: &str, value: Value| {
                line.insert(key.to_string(), value);
            };
            put("type", Value::String("system".into()));
            put("subtype", Value::String("local_command".into()));
            put(
                "content",
                Value::String(format!(
                    "<local-command-stdout>{}</local-command-stdout>",
                    escape_envelope(&text)
                )),
            );
            put("level", Value::String("info".into()));
            put("isMeta", Value::Bool(false));
            put("uuid", Value::String(uuid.to_string()));
            put("timestamp", Value::String(timestamp));
            put("sessionId", Value::String(session_id.to_string()));
            for (key, value) in [
                ("parentUuid", parent_uuid.map(String::from)),
                ("cwd", meta.cwd.clone()),
                ("gitBranch", meta.git_branch.clone()),
                ("version", meta.cli_version.clone()),
            ] {
                if let Some(value) = value {
                    put(key, Value::String(value));
                }
            }
            Some(Record::Other(Value::Object(line)))
        }
        _ => None,
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if matches!(c, '\u{40}'..='\u{7e}') {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut escaped = false;
                for c in chars.by_ref() {
                    if c == '\u{7}' || (escaped && c == '\\') {
                        break;
                    }
                    escaped = c == '\u{1b}';
                }
            }
            Some(_) | None => {}
        }
    }
    out
}

fn parse_blocks(content: &Value) -> Vec<Block> {
    match content {
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![Block::Text { text: s.clone() }]
            }
        }
        Value::Array(arr) => arr.iter().filter_map(parse_block).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => Vec::new(),
    }
}

fn parse_block(v: &Value) -> Option<Block> {
    match v.get("type").and_then(Value::as_str)? {
        "text" => Some(Block::Text {
            text: v.get("text")?.as_str()?.to_string(),
        }),
        "thinking" => Some(Block::Thinking {
            text: v.get("thinking")?.as_str()?.to_string(),
            signature: v.get("signature").and_then(Value::as_str).map(String::from),
            encrypted: None,
        }),
        "tool_use" => {
            let id = v.get("id")?.as_str()?.to_string();
            let name = v.get("name")?.as_str()?;
            let input = v.get("input").cloned().unwrap_or(Value::Object(Map::new()));
            if name == "Artifact" {
                let path = input.get("file_path")?.as_str()?.to_string();
                let artifact_name = input
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .map_or_else(
                        || {
                            path.rsplit(['/', '\\'])
                                .next()
                                .unwrap_or("artifact")
                                .to_string()
                        },
                        String::from,
                    );
                return Some(Block::Artifact {
                    artifact: Artifact {
                        id,
                        name: artifact_name,
                        source: ArtifactSource::Path {
                            path,
                            media_type: None,
                        },
                    },
                });
            }
            Some(Block::ToolUse {
                id,
                tool: Tool::from_canonical(name, input),
            })
        }
        "tool_result" => Some(Block::ToolResult {
            tool_use_id: v.get("tool_use_id")?.as_str()?.to_string(),
            content: parse_tool_output(v.get("content")),
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        }),
        "image" => {
            let source = v.get("source")?;
            Some(Block::Image {
                source: ImageSource {
                    source_type: source
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("base64")
                        .to_string(),
                    media_type: source.get("media_type")?.as_str()?.to_string(),
                    data: source.get("data")?.as_str()?.to_string(),
                },
            })
        }
        "document" => {
            let source = v.get("source")?;
            let source_type = source.get("type").and_then(Value::as_str)?;
            let data = source.get("data")?.as_str()?.to_string();
            let media_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .map(String::from);
            let artifact_source = if source_type == "text" {
                ArtifactSource::Text {
                    text: data,
                    media_type,
                }
            } else {
                ArtifactSource::Base64 { data, media_type }
            };
            Some(Block::Artifact {
                artifact: Artifact {
                    id: v
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: v
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("document")
                        .to_string(),
                    source: artifact_source,
                },
            })
        }
        _ => None,
    }
}

fn serialize_blocks(blocks: &[Block]) -> Value {
    Value::Array(blocks.iter().map(serialize_block).collect())
}

fn serialize_block(block: &Block) -> Value {
    match block {
        Block::Text { text } => serde_json::json!({"type": "text", "text": text}),
        Block::Thinking {
            text, signature, ..
        } => {
            let mut obj = serde_json::json!({"type": "thinking", "thinking": text});
            if let Some(sig) = signature {
                obj["signature"] = Value::String(sig.clone());
            }
            obj
        }
        Block::ToolUse { id, tool } => {
            let (name, input) = tool.to_canonical();
            let input = if input.is_object() {
                input
            } else {
                serde_json::json!({"input": input})
            };
            serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut obj = serde_json::json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": serialize_tool_output(content),
            });
            if *is_error {
                obj["is_error"] = Value::Bool(true);
            }
            obj
        }
        Block::Image { source } => serde_json::json!({
            "type": "image",
            "source": {
                "type": source.source_type,
                "media_type": source.media_type,
                "data": source.data,
            },
        }),
        Block::Artifact { artifact } => match &artifact.source {
            ArtifactSource::Path { path, .. } => serde_json::json!({
                "type": "tool_use",
                "id": artifact.id,
                "name": "Artifact",
                "input": {
                    "file_path": path,
                    "description": artifact.name,
                },
            }),
            ArtifactSource::Text { text, media_type } => serde_json::json!({
                "type": "document",
                "source": {
                    "type": "text",
                    "media_type": media_type.as_deref().unwrap_or("text/plain"),
                    "data": text,
                },
            }),
            ArtifactSource::Base64 { data, media_type } => serde_json::json!({
                "type": "document",
                "source": {
                    "type": "base64",
                    "media_type": media_type.as_deref().unwrap_or("application/octet-stream"),
                    "data": data,
                },
            }),
        },
    }
}

fn parse_tool_output(content: Option<&Value>) -> ToolOutput {
    match content {
        Some(Value::String(s)) => ToolOutput::Text(s.clone()),
        Some(other) => ToolOutput::Json(other.clone()),
        None => ToolOutput::Text(String::new()),
    }
}

fn serialize_tool_output(out: &ToolOutput) -> Value {
    match out {
        ToolOutput::Text(s) => Value::String(s.clone()),
        ToolOutput::Json(v) if is_block_array(v) => {
            let mut blocks = v.clone();
            strip_tool_result_block_uuids(&mut blocks);
            blocks
        }
        ToolOutput::Json(v) => Value::String(v.to_string()),
    }
}

fn strip_tool_result_block_uuids(value: &mut Value) {
    let Some(blocks) = value.as_array_mut() else {
        return;
    };
    for block in blocks {
        let Some(object) = block.as_object_mut() else {
            continue;
        };
        object.remove("uuid");
        if let Some(content) = object.get_mut("content")
            && is_block_array(content)
        {
            strip_tool_result_block_uuids(content);
        }
        if object.get("type").and_then(Value::as_str) == Some("document")
            && let Some(source) = object.get_mut("source")
            && source.get("type").and_then(Value::as_str) == Some("content")
            && let Some(content) = source.get_mut("content")
            && is_block_array(content)
        {
            strip_tool_result_block_uuids(content);
        }
    }
}

const TOOL_RESULT_BLOCK_TAGS: [&str; 6] = [
    "browser_state",
    "document",
    "image",
    "search_result",
    "text",
    "tool_reference",
];

fn is_block_array(v: &Value) -> bool {
    v.as_array().is_some_and(|arr| {
        arr.iter().all(|b| {
            b.get("type")
                .and_then(Value::as_str)
                .is_some_and(|tag| TOOL_RESULT_BLOCK_TAGS.contains(&tag))
        })
    })
}

fn parse_usage(v: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: v.get("input_tokens")?.as_u64()?,
        output_tokens: v.get("output_tokens")?.as_u64()?,
        cache_read_input_tokens: v.get("cache_read_input_tokens").and_then(Value::as_u64),
        cache_creation_input_tokens: v.get("cache_creation_input_tokens").and_then(Value::as_u64),
    })
}

fn serialize_usage(u: &Usage) -> Value {
    let mut obj = serde_json::json!({
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
    });
    if let Some(read) = u.cache_read_input_tokens {
        obj["cache_read_input_tokens"] = read.into();
    }
    if let Some(write) = u.cache_creation_input_tokens {
        obj["cache_creation_input_tokens"] = write.into();
    }
    obj
}

fn parse_stop_reason(s: &str) -> StopReason {
    match s {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        other => StopReason::Other(other.to_string()),
    }
}

fn stop_reason_str(r: &StopReason) -> String {
    match r {
        StopReason::EndTurn => "end_turn".into(),
        StopReason::ToolUse => "tool_use".into(),
        StopReason::MaxTokens => "max_tokens".into(),
        StopReason::StopSequence => "stop_sequence".into(),
        StopReason::Aborted => "aborted".into(),
        StopReason::Error => "error".into(),
        StopReason::Other(s) => s.clone(),
    }
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    s.parse::<DateTime<Utc>>().ok()
}

fn entry_uuid(session_id: &str, index: usize) -> String {
    const NS: Uuid = Uuid::from_bytes([
        0x9f, 0x0d, 0x98, 0x36, 0x9e, 0xe7, 0x4c, 0x62, 0x83, 0xb4, 0xfb, 0x8e, 0x01, 0x36, 0x5c,
        0x9f,
    ]);
    Uuid::new_v5(&NS, format!("{session_id}:{index}").as_bytes()).to_string()
}

pub(crate) fn meta_from_records(records: &[Record]) -> Meta {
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
    let mut summary: Option<String> = None;
    let mut custom_title: Option<String> = None;
    let mut earliest: Option<DateTime<Utc>> = None;

    for record in records {
        match record {
            Record::User(e) => {
                if let Some(id) = &e.session_id
                    && meta.id.is_empty()
                {
                    meta.id.clone_from(id);
                }
                meta.cwd = meta.cwd.take().or_else(|| e.cwd.clone());
                meta.git_branch = meta.git_branch.take().or_else(|| e.git_branch.clone());
                meta.cli_version = meta.cli_version.take().or_else(|| e.version.clone());
                note_ts(&mut earliest, e.timestamp.as_deref());
            }
            Record::Assistant(e) => {
                if meta.model.is_none() {
                    meta.model.clone_from(&e.message.model);
                }
                note_ts(&mut earliest, e.timestamp.as_deref());
            }
            Record::Summary(s) => {
                if summary.is_none() {
                    summary = Some(s.summary.clone());
                }
            }
            Record::Other(v) => match v.get("type").and_then(Value::as_str) {
                Some("custom-title") => {
                    custom_title = v
                        .get("customTitle")
                        .and_then(Value::as_str)
                        .map(String::from);
                }
                Some("agent-name") if custom_title.is_none() => {
                    custom_title = v.get("agentName").and_then(Value::as_str).map(String::from);
                }
                _ => {}
            },
        }
    }

    if let Some(ts) = earliest {
        meta.timestamp = ts;
    }
    meta.title = custom_title.or(summary);
    meta
}

fn note_ts(earliest: &mut Option<DateTime<Utc>>, ts: Option<&str>) {
    if let Some(parsed) = ts.and_then(parse_ts)
        && earliest.is_none_or(|e| parsed < e)
    {
        *earliest = Some(parsed);
    }
}

#[derive(Deserialize)]
struct MetaEntryLine {
    #[serde(rename = "parentUuid", default)]
    parent_uuid: Option<String>,
    uuid: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(rename = "teamName", default)]
    team_name: Option<String>,
    #[serde(rename = "agentName", default)]
    agent_name: Option<String>,
    message: MetaApiMessage,
}

#[derive(Deserialize)]
struct MetaApiMessage {
    #[serde(default)]
    role: Option<String>,
    #[allow(dead_code)]
    content: serde::de::IgnoredAny,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
}

impl From<MetaEntryLine> for EntryLine {
    fn from(m: MetaEntryLine) -> EntryLine {
        EntryLine {
            parent_uuid: m.parent_uuid,
            uuid: m.uuid,
            timestamp: m.timestamp,
            session_id: m.session_id,
            cwd: m.cwd,
            git_branch: m.git_branch,
            version: m.version,
            team_name: m.team_name,
            agent_name: m.agent_name,
            message: ApiMessage {
                role: m.message.role,
                content: Value::Null,
                model: m.message.model,
                stop_reason: m.message.stop_reason,
                usage: None,
                extra: Map::new(),
            },
            extra: Map::new(),
        }
    }
}

pub(crate) fn record_from_line(line: &str) -> Option<Record> {
    let other = || serde_json::from_str::<Value>(line).ok().map(Record::Other);
    match serde_json::from_str::<jsonl::TypeProbe>(line) {
        Err(_) => other(),
        Ok(probe) => match probe.kind.as_deref() {
            Some("summary") => serde_json::from_str(line)
                .ok()
                .map(Record::Summary)
                .or_else(other),
            Some("user") => serde_json::from_str(line)
                .ok()
                .map(Record::User)
                .or_else(other),
            Some("assistant") => serde_json::from_str(line)
                .ok()
                .map(Record::Assistant)
                .or_else(other),
            Some(_) | None => other(),
        },
    }
}

fn scan_line(line: &str) -> Option<Record> {
    let probe: jsonl::TypeProbe = serde_json::from_str(line).ok()?;
    match probe.kind.as_deref() {
        Some("user") => serde_json::from_str::<MetaEntryLine>(line)
            .ok()
            .map(|m| Record::User(m.into())),
        Some("assistant") => serde_json::from_str::<MetaEntryLine>(line)
            .ok()
            .map(|m| Record::Assistant(m.into())),
        Some("summary") => serde_json::from_str::<SummaryLine>(line)
            .ok()
            .map(Record::Summary),
        Some("custom-title" | "agent-name") => serde_json::from_str(line).ok().map(Record::Other),
        Some(_) | None => None,
    }
}

fn scan_records(text: &str) -> Vec<Record> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(scan_line)
        .collect()
}

pub(crate) fn meta_from_text(text: &str) -> Meta {
    meta_from_records(&scan_records(text))
}

pub(crate) fn team_lead_prefix(records: &[Record]) -> Option<String> {
    records.iter().find_map(|record| {
        let entry = match record {
            Record::User(e) | Record::Assistant(e) => Some(e),
            Record::Summary(_) | Record::Other(_) => None,
        }?;
        let team_name = entry.team_name.as_deref()?;
        entry.agent_name.as_deref()?;
        let hex = team_name.strip_prefix("session-")?;
        (hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hex.to_ascii_lowercase())
    })
}

fn resolve_team_lineage(out: &mut [Discovered<PathBuf>], hints: &[Option<String>]) {
    let mut by_prefix: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, discovered) in out.iter().enumerate() {
        if discovered.meta.id.len() >= 8 {
            by_prefix
                .entry(discovered.meta.id[..8].to_ascii_lowercase())
                .or_default()
                .push(index);
        }
    }
    for (index, hint) in hints.iter().enumerate() {
        let Some(prefix) = hint else { continue };
        let Some(candidates) = by_prefix.get(prefix) else {
            continue;
        };
        let mut others = candidates.iter().filter(|&&j| j != index);
        let Some(&lead) = others.next() else { continue };
        if others.next().is_some() {
            continue;
        }
        out[index].meta.lineage = Some(Lineage {
            parent: out[lead].meta.id.clone(),
            relation: Relation::Spawn,
        });
    }
}

pub(crate) fn encode_project_dir(path: &str) -> String {
    path.chars()
        .map(|c| {
            if matches!(c, '/' | '.' | '\\' | ':') {
                '-'
            } else {
                c
            }
        })
        .collect()
}

pub(crate) fn file_fingerprint(path: &Path) -> String {
    match fs::metadata(path) {
        Err(_) => String::new(),
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{mtime}:{}", meta.len())
        }
    }
}

fn dirs_home() -> Option<PathBuf> {
    super::home_dir()
}

#[allow(dead_code)]
fn unconvertible(detail: impl Into<String>) -> Error {
    Error::Unconvertible {
        harness: ClaudeCode::NAME,
        detail: detail.into(),
    }
}

#[cfg(test)]
mod team_lead_prefix_tests {
    #![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

    use super::{ApiMessage, EntryLine, Record, team_lead_prefix};
    use serde_json::{Map, Value, json};

    fn entry(team_name: Option<&str>, agent_name: Option<&str>) -> EntryLine {
        EntryLine {
            parent_uuid: None,
            uuid: "u1".into(),
            timestamp: None,
            session_id: Some("session-under-test".into()),
            cwd: None,
            git_branch: None,
            version: None,
            team_name: team_name.map(String::from),
            agent_name: agent_name.map(String::from),
            message: ApiMessage {
                role: Some("user".into()),
                content: Value::String("hi".into()),
                model: None,
                stop_reason: None,
                usage: None,
                extra: Map::new(),
            },
            extra: Map::new(),
        }
    }

    #[test]
    fn no_field_means_no_hint() {
        let records = vec![Record::User(entry(None, None))];
        assert!(team_lead_prefix(&records).is_none());
    }

    #[test]
    fn team_name_without_agent_name_is_ignored() {
        let records = vec![Record::User(entry(Some("session-35838766"), None))];
        assert!(team_lead_prefix(&records).is_none());
    }

    #[test]
    fn team_name_with_agent_name_yields_the_prefix() {
        let records = vec![Record::User(entry(Some("session-35838766"), Some("tr-ru")))];
        assert_eq!(team_lead_prefix(&records).as_deref(), Some("35838766"));
    }

    #[test]
    fn malformed_team_name_is_ignored() {
        let records = vec![Record::User(entry(Some("session-not-hex!"), Some("a")))];
        assert!(team_lead_prefix(&records).is_none());
        let records = vec![Record::User(entry(Some("not-a-session-name"), Some("a")))];
        assert!(team_lead_prefix(&records).is_none());
    }

    #[test]
    fn assistant_record_carries_the_hint_and_hex_is_lowercased() {
        let records = vec![Record::Assistant(entry(
            Some("session-35838ABC"),
            Some("a"),
        ))];
        assert_eq!(team_lead_prefix(&records).as_deref(), Some("35838abc"));
    }

    #[test]
    fn team_fields_round_trip_through_json() {
        let value = json!({
            "type": "user",
            "uuid": "u1",
            "sessionId": "s1",
            "teamName": "session-35838766",
            "agentName": "tr-ru",
            "message": {"role": "user", "content": "hi"},
        });
        let record = Record::from(value.clone());
        assert!(
            matches!(&record, Record::User(e) if e.team_name.as_deref() == Some("session-35838766") && e.agent_name.as_deref() == Some("tr-ru"))
        );
        assert_eq!(Value::from(record), value);
    }
}

#[cfg(test)]
mod shell_in_cwd_tests {
    #![allow(clippy::panic)]

    use super::{Tool, shell_in_cwd};

    #[test]
    fn every_branch_of_the_command_runs_only_inside_its_directory() {
        let tool = Tool::Bash {
            command: "a || b # note".into(),
            workdir: Some("/work".into()),
            timeout_ms: None,
            description: None,
            run_in_background: false,
        };
        let Tool::Bash { command, .. } = shell_in_cwd(tool, Some("/repo")) else {
            panic!("not a shell call");
        };
        assert_eq!(command, "cd /work && { a || b # note\n}");
    }

    #[test]
    fn a_directory_that_starts_with_a_dash_is_not_an_option() {
        let tool = Tool::Bash {
            command: "ls".into(),
            workdir: Some("-work".into()),
            timeout_ms: None,
            description: None,
            run_in_background: false,
        };
        let Tool::Bash { command, .. } = shell_in_cwd(tool, Some("/repo")) else {
            panic!("not a shell call");
        };
        assert_eq!(command, "cd ./-work && { ls\n}");
    }
}

#[cfg(test)]
mod startup_instructions_tests {
    #![allow(clippy::unwrap_used)]

    use super::startup_instructions;
    use std::fs;

    #[test]
    fn imports_follow_four_hops_and_stay_inside_the_project() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude");
        let project = home.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&project).unwrap();
        for n in 1..=5 {
            fs::write(
                project.join(format!("{n}.md")),
                format!("hop {n} @{}.md", n + 1),
            )
            .unwrap();
        }
        fs::write(project.join("6.md"), "hop 6").unwrap();
        fs::write(project.join("CLAUDE.md"), "root @1.md").unwrap();
        let loaded = startup_instructions(&config, &project).unwrap();
        let contents: Vec<&str> = loaded.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(
            contents,
            [
                "root @1.md",
                "hop 1 @2.md",
                "hop 2 @3.md",
                "hop 3 @4.md",
                "hop 4 @5.md"
            ]
        );

        fs::write(home.path().join("secret.md"), "SECRET").unwrap();
        fs::write(project.join("CLAUDE.md"), "root @../secret.md").unwrap();
        assert!(startup_instructions(&config, &project).is_err());
    }

    #[test]
    fn a_comment_after_text_keeps_its_line_break() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude");
        let project = home.path().join("project");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("rules.md"), "RULES").unwrap();
        fs::write(
            project.join("CLAUDE.md"),
            "<!-- own line -->\nfoo<!-- after text -->\n@rules.md\n",
        )
        .unwrap();
        let loaded = startup_instructions(&config, &project).unwrap();
        let contents: Vec<&str> = loaded.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, ["foo\n@rules.md", "RULES"]);
    }
}
