//! `seam` with no arguments: paste the resume command an agent printed, pick
//! the agent, model and effort to continue in, and open the session there.

use std::collections::HashMap;
use std::io::IsTerminal as _;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use inquire::{Select, Text};
use serde::Deserialize;
use txcript::HarnessId;
use txcript::harness::{claude_code, codex, cursor, opencode};

const TARGETS: [HarnessId; 4] = [
    HarnessId::ClaudeCode,
    HarnessId::Codex,
    HarnessId::OpenCode,
    HarnessId::Cursor,
];

const ACCEPTED: &str = "seam accepts the resume command an agent prints, or a bare session id:
  claude --resume <id>          claude -r <id>   (with any flags Claude printed)
  codex resume <id>
  opencode -s <id>              opencode --session <id>
  cursor-agent --resume <id>    cursor-agent --resume=<id>    (or `agent`)
  <id>";

#[derive(Debug, PartialEq)]
struct Pasted {
    from: Option<HarnessId>,
    id: String,
}

/// Sources: each agent's exit hint, and `claude`, `opencode` and
/// `cursor-agent --help`.
fn parse_paste(input: &str) -> Result<Pasted, String> {
    let words: Vec<&str> = input.split_whitespace().collect();
    let parsed = match words.as_slice() {
        [id] if !id.starts_with('-') => Some((None, *id)),
        ["claude", rest @ ..] => claude_resume_id(rest).map(|id| (Some(HarnessId::ClaudeCode), id)),
        ["codex", "resume", id] => Some((Some(HarnessId::Codex), *id)),
        ["opencode", "-s" | "--session", id] => Some((Some(HarnessId::OpenCode), *id)),
        ["cursor-agent" | "agent", "--resume", id] => Some((Some(HarnessId::Cursor), *id)),
        ["cursor-agent" | "agent", flag] => flag
            .strip_prefix("--resume=")
            .filter(|id| !id.is_empty())
            .map(|id| (Some(HarnessId::Cursor), id)),
        _ => None,
    };
    match parsed {
        Some((from, id)) => Ok(Pasted {
            from,
            id: id.to_string(),
        }),
        None => Err(format!(
            "`{}` is not a resume command seam knows.\n{ACCEPTED}",
            input.trim()
        )),
    }
}

/// The id in Claude Code's printed `--resume <id>`, which carries the
/// session's launch flags as `--flag value` pairs when it had any (`claude
/// --model m --effort e --resume <id>`).
fn claude_resume_id<'a>(words: &[&'a str]) -> Option<&'a str> {
    let mut id = None;
    for pair in words.chunks(2) {
        match pair {
            ["--resume" | "-r", value] if id.is_none() && !value.starts_with('-') => {
                id = Some(*value);
            }
            ["--resume" | "-r", _] => return None,
            [flag, value] if flag.starts_with("--") && !value.starts_with('-') => {}
            _ => return None,
        }
    }
    id
}

/// A model a target CLI can run, the effort levels it offers, and the one to
/// preselect.
#[derive(Debug, PartialEq)]
struct Model {
    id: String,
    label: String,
    efforts: Vec<String>,
    effort: Option<String>,
}

/// The models to offer for a target and which one is preselected.
#[derive(Debug, PartialEq)]
struct Catalog {
    models: Vec<Model>,
    default: usize,
}

impl Catalog {
    /// `models` with `configured` preselected, added when the list lacks it.
    fn with_default(mut models: Vec<Model>, configured: Option<Model>) -> Self {
        let default = match configured {
            Some(configured) => {
                if let Some(at) = models.iter().position(|m| m.id == configured.id) {
                    at
                } else {
                    models.insert(0, configured);
                    0
                }
            }
            None => 0,
        };
        Self { models, default }
    }
}

/// `seam` with no arguments.
pub(crate) fn run() -> Result<ExitCode, String> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(format!(
            "`{0}` with no arguments asks its questions in a terminal, and there is none here; \
             run `{0} continue <id> --with <harness>` instead",
            crate::program()
        ));
    }
    let pasted = Text::new("Session to continue (paste its resume command or id):")
        .prompt()
        .map_err(|e| e.to_string())?;
    let Pasted { from, id } = parse_paste(&pasted)?;
    let sessions = crate::discover_with_spinner(from)?;
    let found = crate::find_session(&sessions, from, &id)?.ok_or_else(|| match from {
        Some(h) => format!("no {h} session matches `{id}` on this machine"),
        None => format!("no session matches `{id}` on this machine"),
    })?;

    let start = TARGETS
        .iter()
        .position(|&h| h == found.harness)
        .unwrap_or(0);
    let target = TARGETS[Select::new(
        &format!("Continue this {} session in:", found.harness),
        TARGETS.iter().map(|h| agent_name(*h)).collect(),
    )
    .with_starting_cursor(start)
    .raw_prompt()
    .map_err(|e| e.to_string())?
    .index];

    let dir = found.meta.cwd.as_deref().filter(|d| Path::new(d).is_dir());
    let catalog = catalog(target, dir)?;
    let model = &catalog.models[Select::new(
        "Model:",
        catalog.models.iter().map(|m| m.label.as_str()).collect(),
    )
    .with_starting_cursor(catalog.default)
    .raw_prompt()
    .map_err(|e| e.to_string())?
    .index];
    let effort = if target == HarnessId::Cursor {
        eprintln!(
            "Cursor models carry their effort in the model id; seam sets no separate effort."
        );
        None
    } else if let (HarnessId::ClaudeCode, Ok(level)) =
        (target, std::env::var("CLAUDE_CODE_EFFORT_LEVEL"))
    {
        // It outranks `--effort` (https://code.claude.com/docs/en/model-config).
        eprintln!("CLAUDE_CODE_EFFORT_LEVEL={level} is set, so Claude Code runs at {level}.");
        None
    } else if model.efforts.is_empty() {
        eprintln!(
            "seam has no effort levels for {1}, so it passes none and {0} uses its own setting.",
            agent_name(target),
            model.label
        );
        None
    } else {
        let start = model
            .effort
            .as_ref()
            .and_then(|e| model.efforts.iter().position(|x| x == e))
            .unwrap_or(0);
        let picked = Select::new("Effort:", model.efforts.iter().collect())
            .with_starting_cursor(start)
            .raw_prompt()
            .map_err(|e| e.to_string())?
            .index;
        Some(model.efforts[picked].as_str())
    };

    let picked = (target == HarnessId::OpenCode)
        .then(|| opencode_model(&model.id, effort))
        .transpose()?;
    let metadata = picked.as_ref().map(|m| serde_json::json!({ "model": m }));
    let resume_id = crate::prepared_resume_id(found, Some(target), None, None, metadata.as_ref())?;
    let extra = launch_args(target, &model.id, effort);
    // A copy already carries the picked model from its import.
    if let Some(picked) = picked.as_ref().filter(|_| found.harness == target) {
        output(&cli(target), &opencode_switch_args(dir, &resume_id, picked))?;
    }
    crate::launch_via(
        target,
        &resume_id,
        found.meta.cwd.as_deref(),
        true,
        false,
        &extra,
    )
}

fn agent_name(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "Claude Code",
        HarnessId::Codex => "Codex",
        HarnessId::OpenCode => "OpenCode",
        HarnessId::Cursor => "Cursor",
        other => other.as_str(),
    }
}

/// The flags each CLI documents in its `--help` for one launch: `claude
/// --model --effort`, `codex resume -m -c model_reasoning_effort=`,
/// `cursor-agent --model`. `OpenCode`'s interactive command has none; its
/// session model is switched through its API instead.
fn launch_args(target: HarnessId, model: &str, effort: Option<&str>) -> Vec<String> {
    let mut args = match target {
        HarnessId::ClaudeCode | HarnessId::Cursor => vec!["--model".into(), model.into()],
        HarnessId::Codex => vec!["-m".into(), model.into()],
        _ => Vec::new(),
    };
    match (target, effort) {
        (HarnessId::ClaudeCode, Some(effort)) => args.extend(["--effort".into(), effort.into()]),
        (HarnessId::Codex, Some(effort)) => {
            args.extend(["-c".into(), format!("model_reasoning_effort=\"{effort}\"")]);
        }
        _ => {}
    }
    args
}

fn catalog(target: HarnessId, dir: Option<&str>) -> Result<Catalog, String> {
    match target {
        HarnessId::ClaudeCode => claude_catalog(),
        HarnessId::Codex => codex_catalog(),
        HarnessId::OpenCode => opencode_catalog(dir),
        HarnessId::Cursor => cursor_catalog(),
        other => Err(format!("the picker cannot continue in {other}")),
    }
}

/// The binary the session is resumed with.
fn cli(target: HarnessId) -> String {
    crate::local::resume_command(target, "").0
}

/// Run `bin args` and return its stdout, or why it failed.
fn output<S: AsRef<str>>(bin: &str, args: &[S]) -> Result<String, String> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let shown = format!("{bin} {}", args.join(" "));
    let out = txcript::harness::with_cmd_shim(bin, |program| {
        Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .output()
    })
    .map_err(|e| format!("running `{shown}`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`{shown}` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("`{shown}` printed invalid UTF-8: {e}"))
}

/// A config file's text, or `None` when the file does not exist (the CLI
/// then runs with its built-in defaults).
fn read_optional(path: &std::path::Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Claude Code has no command that lists models. These are the models and
/// effort levels in <https://code.claude.com/docs/en/model-config> ("Model
/// aliases" and "Adjust effort level"), checked for Claude Code 2.1.351.
const CLAUDE_MODELS: [(&str, &str); 5] = [
    ("default", "Account default (default)"),
    ("claude-fable-5-2", "Fable 5.2"),
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-haiku-5-5", "Haiku 5.5"),
];
const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The documented default effort of every model in [`CLAUDE_MODELS`].
const CLAUDE_DEFAULT_EFFORT: &str = "medium";

#[derive(Deserialize, Default)]
struct ClaudeSettings {
    model: Option<String>,
    #[serde(rename = "modelSettings", default)]
    model_settings: HashMap<String, ClaudeModelSettings>,
}

#[derive(Deserialize)]
struct ClaudeModelSettings {
    #[serde(rename = "effortLevel")]
    effort_level: Option<String>,
}

fn claude_catalog() -> Result<Catalog, String> {
    let store = claude_code::ClaudeStore::default_root()
        .ok_or("cannot find the Claude Code config directory (no home directory)")?;
    let path = store
        .root
        .parent()
        .ok_or("the Claude Code projects directory has no parent")?
        .join("settings.json");
    let settings = match read_optional(&path)? {
        Some(text) => claude_settings(&text).map_err(|e| format!("{}: {e}", path.display()))?,
        None => ClaudeSettings::default(),
    };
    Ok(claude_models(&settings))
}

fn claude_settings(text: &str) -> Result<ClaudeSettings, serde_json::Error> {
    serde_json::from_str(text)
}

/// The documented models, with the user's `model` setting preselected and
/// each model's saved `modelSettings` effort (the user file's top-level
/// `effortLevel` does not apply to these models, per the docs). The account
/// default and a configured alias name no model seam can key that effort by,
/// so they offer no effort and Claude Code applies its own.
fn claude_models(settings: &ClaudeSettings) -> Catalog {
    let unresolved = |id: &str, label: &str| Model {
        id: id.to_string(),
        label: label.to_string(),
        efforts: Vec::new(),
        effort: None,
    };
    let models = CLAUDE_MODELS
        .iter()
        .map(|&(id, label)| {
            if id == "default" {
                return unresolved(id, label);
            }
            Model {
                id: id.to_string(),
                label: label.to_string(),
                efforts: CLAUDE_EFFORTS.map(String::from).to_vec(),
                effort: Some(
                    settings
                        .model_settings
                        .get(id)
                        .and_then(|s| s.effort_level.clone())
                        .unwrap_or_else(|| CLAUDE_DEFAULT_EFFORT.to_string()),
                ),
            }
        })
        .collect();
    let configured = settings
        .model
        .as_deref()
        .map(|id| unresolved(id, &format!("{id} (your setting)")));
    Catalog::with_default(models, configured)
}

#[derive(Deserialize)]
struct CodexModels {
    models: Vec<CodexModel>,
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    display_name: String,
    visibility: String,
    priority: i64,
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<CodexLevel>,
}

#[derive(Deserialize)]
struct CodexLevel {
    effort: String,
}

#[derive(Deserialize, Default)]
struct CodexConfig {
    model: Option<String>,
    model_reasoning_effort: Option<String>,
}

/// Models from `codex debug models` (the catalog Codex's own `/model` picker
/// lists: `visibility` "list", in `priority` order), defaults from
/// `$CODEX_HOME/config.toml`.
fn codex_catalog() -> Result<Catalog, String> {
    let store = codex::CodexStore::default_root()
        .ok_or("cannot find the Codex home directory (no home directory)")?;
    let path = store
        .sessions_dir
        .parent()
        .ok_or("the Codex sessions directory has no parent")?
        .join("config.toml");
    let config = match read_optional(&path)? {
        Some(text) => {
            toml::from_str::<CodexConfig>(&text).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => CodexConfig::default(),
    };
    let listed: CodexModels =
        serde_json::from_str(&output(&cli(HarnessId::Codex), &["debug", "models"])?)
            .map_err(|e| format!("reading `codex debug models`: {e}"))?;
    Ok(codex_models(listed, &config))
}

fn codex_models(listed: CodexModels, config: &CodexConfig) -> Catalog {
    let mut shown: Vec<CodexModel> = listed
        .models
        .into_iter()
        .filter(|m| m.visibility == "list" || config.model.as_deref() == Some(&m.slug))
        .collect();
    shown.sort_by_key(|m| m.priority);
    let models = shown
        .into_iter()
        .map(|m| {
            let efforts: Vec<String> = m
                .supported_reasoning_levels
                .into_iter()
                .map(|l| l.effort)
                .collect();
            // Codex sends the configured effort with any model.
            let configured = config
                .model_reasoning_effort
                .clone()
                .filter(|e| efforts.contains(e));
            Model {
                label: m.display_name,
                effort: configured.or(m.default_reasoning_level),
                id: m.slug,
                efforts,
            }
        })
        .collect();
    let configured = config.model.as_deref().map(|id| Model {
        id: id.to_string(),
        label: format!("{id} (your setting)"),
        efforts: Vec::new(),
        effort: None,
    });
    Catalog::with_default(models, configured)
}

#[derive(Deserialize)]
struct OpenCodeModels {
    data: Vec<OpenCodeModel>,
}

#[derive(Deserialize)]
struct OpenCodeDefault {
    data: OpenCodeModel,
}

#[derive(Deserialize)]
struct OpenCodeModel {
    id: String,
    #[serde(rename = "providerID")]
    provider_id: String,
    name: String,
    #[serde(default)]
    variants: Vec<OpenCodeVariant>,
}

#[derive(Deserialize)]
struct OpenCodeVariant {
    id: String,
}

/// `OpenCode`'s name for a model's own default: the TUI records it as the
/// variant `default`, and the API takes it as no variant at all.
const OPENCODE_DEFAULT_VARIANT: &str = "default";

/// Models and their variants from `opencode api model.list` (the same models
/// `opencode models` prints), preselecting `opencode api model.default`, the
/// model `OpenCode` uses when a session has none of its own.
fn opencode_catalog(dir: Option<&str>) -> Result<Catalog, String> {
    let bin = cli(HarnessId::OpenCode);
    let listed: OpenCodeModels =
        serde_json::from_str(&output(&bin, &opencode_api(dir, &["model.list"]))?)
            .map_err(|e| format!("reading `opencode api model.list`: {e}"))?;
    let default: OpenCodeDefault =
        serde_json::from_str(&output(&bin, &opencode_api(dir, &["model.default"]))?)
            .map_err(|e| format!("reading `opencode api model.default`: {e}"))?;
    Ok(opencode_models(listed, default.data))
}

fn opencode_models(listed: OpenCodeModels, default: OpenCodeModel) -> Catalog {
    let model = |m: OpenCodeModel| {
        let id = format!("{}/{}", m.provider_id, m.id);
        Model {
            label: format!("{} ({id})", m.name),
            id,
            efforts: std::iter::once(OPENCODE_DEFAULT_VARIANT.to_string())
                .chain(m.variants.into_iter().map(|v| v.id))
                .collect(),
            effort: Some(OPENCODE_DEFAULT_VARIANT.to_string()),
        }
    };
    Catalog::with_default(
        listed.data.into_iter().map(model).collect(),
        Some(model(default)),
    )
}

fn opencode_model(model: &str, effort: Option<&str>) -> Result<opencode::ModelRef, String> {
    let (provider, id) = model
        .split_once('/')
        .ok_or_else(|| format!("OpenCode model `{model}` is not `provider/model`"))?;
    Ok(opencode::ModelRef {
        id: id.to_string(),
        provider_id: provider.to_string(),
        variant: effort
            .filter(|v| *v != OPENCODE_DEFAULT_VARIANT)
            .map(String::from),
    })
}

/// `opencode api` in the session's project: the background service it calls
/// takes the project from `location[directory]`, not the caller's folder.
fn opencode_api(dir: Option<&str>, args: &[&str]) -> Vec<String> {
    let mut all = vec!["api".to_string()];
    all.extend(args.iter().map(ToString::to_string));
    if let Some(dir) = dir {
        all.extend(["--param".to_string(), format!("location[directory]={dir}")]);
    }
    all
}

/// `OpenCode`'s own `session.switchModel` API, as its TUI calls it when the
/// model is changed.
fn opencode_switch_args(
    dir: Option<&str>,
    session: &str,
    model: &opencode::ModelRef,
) -> Vec<String> {
    opencode_api(
        dir,
        &[
            "session.switchModel",
            "--param",
            &format!("sessionID={session}"),
            "--data",
            &serde_json::json!({ "model": model }).to_string(),
        ],
    )
}

#[derive(Deserialize, Default)]
struct CursorConfig {
    model: Option<CursorConfigModel>,
}

#[derive(Deserialize)]
struct CursorConfigModel {
    #[serde(rename = "modelId")]
    model_id: String,
}

/// Models from `cursor-agent models` (`<id> - <name>` lines), preselecting
/// the `model` in `~/.cursor/cli-config.json`, else the one the listing
/// marks `(default)`.
fn cursor_catalog() -> Result<Catalog, String> {
    let store = cursor::CursorStore::default_root()
        .ok_or("cannot find the Cursor directory (no home directory)")?;
    let path = store
        .chats_dir
        .parent()
        .ok_or("the Cursor chats directory has no parent")?
        .join("cli-config.json");
    let config = match read_optional(&path)? {
        Some(text) => serde_json::from_str::<CursorConfig>(&text)
            .map_err(|e| format!("{}: {e}", path.display()))?,
        None => CursorConfig::default(),
    };
    let listed = output(&cli(HarnessId::Cursor), &["models"])?;
    Ok(cursor_models(&listed, &config))
}

fn cursor_models(listed: &str, config: &CursorConfig) -> Catalog {
    let mut marked = 0;
    let models: Vec<Model> = listed
        .lines()
        .filter_map(|line| line.split_once(" - "))
        .enumerate()
        .map(|(at, (id, name))| {
            if name.ends_with("(default)") {
                marked = at;
            }
            Model {
                id: id.trim().to_string(),
                label: format!("{} ({})", name.trim(), id.trim()),
                efforts: Vec::new(),
                effort: None,
            }
        })
        .collect();
    let configured = config
        .model
        .as_ref()
        .and_then(|c| models.iter().position(|m| m.id == c.model_id));
    Catalog {
        default: configured.unwrap_or(marked),
        models,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pastes_every_printed_resume_form() {
        let cases = [
            ("claude --resume abc", Some(HarnessId::ClaudeCode)),
            ("claude -r abc", Some(HarnessId::ClaudeCode)),
            (
                "claude --model claude-opus-5-5 --effort medium --resume abc",
                Some(HarnessId::ClaudeCode),
            ),
            ("  codex resume abc\n", Some(HarnessId::Codex)),
            ("opencode -s abc", Some(HarnessId::OpenCode)),
            ("opencode --session abc", Some(HarnessId::OpenCode)),
            ("cursor-agent --resume abc", Some(HarnessId::Cursor)),
            ("cursor-agent --resume=abc", Some(HarnessId::Cursor)),
            ("agent --resume=abc", Some(HarnessId::Cursor)),
            ("abc", None),
        ];
        for (input, from) in cases {
            assert_eq!(
                parse_paste(input),
                Ok(Pasted {
                    from,
                    id: "abc".into()
                }),
                "{input}"
            );
        }
    }

    #[test]
    fn refuses_other_input_and_lists_the_forms() {
        for input in [
            "",
            "claude abc",
            "codex abc",
            "codex resume",
            "--resume",
            "agent --resume=",
            "opencode -s a b",
            "claude --model m",
            "claude --resume a --resume b",
            "claude --resume a extra",
        ] {
            let error = parse_paste(input).unwrap_err();
            assert!(error.contains("codex resume <id>"), "{input}: {error}");
        }
    }

    #[test]
    fn claude_preselects_the_setting_and_its_saved_effort() {
        let settings = claude_settings(
            r#"{"effortLevel":"xhigh","modelSettings":{"claude-opus-5-5":{"effortLevel":"high"}}}"#,
        )
        .unwrap();
        let catalog = claude_models(&settings);
        assert_eq!(catalog.models[catalog.default].id, "default");
        assert_eq!(
            catalog.models[catalog.default].efforts,
            Vec::<String>::new()
        );
        let opus = catalog
            .models
            .iter()
            .find(|m| m.id == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.effort.as_deref(), Some("high"));
        let sonnet = catalog
            .models
            .iter()
            .find(|m| m.id == "claude-sonnet-5-5")
            .unwrap();
        assert_eq!(sonnet.effort.as_deref(), Some("medium"));

        let pinned = claude_models(&claude_settings(r#"{"model":"opus"}"#).unwrap());
        assert_eq!(pinned.models[pinned.default].id, "opus");
        assert_eq!(pinned.models.len(), CLAUDE_MODELS.len() + 1);
    }

    #[test]
    fn codex_lists_visible_models_by_priority_with_the_configured_effort() {
        let listed: CodexModels = serde_json::from_str(
            r#"{"models":[
                {"slug":"b","display_name":"B","visibility":"list","priority":2,"default_reasoning_level":"low",
                 "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"hidden","display_name":"H","visibility":"hide","priority":0},
                {"slug":"a","display_name":"A","visibility":"list","priority":1,"default_reasoning_level":"medium",
                 "supported_reasoning_levels":[{"effort":"medium"}]}
            ]}"#,
        )
        .unwrap();
        let config: CodexConfig =
            toml::from_str("model = \"b\"\nmodel_reasoning_effort = \"high\"\n[tui]\nx = 1\n")
                .unwrap();
        let catalog = codex_models(listed, &config);
        let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(catalog.default, 1);
        assert_eq!(catalog.models[1].effort.as_deref(), Some("high"));
        assert_eq!(catalog.models[0].effort.as_deref(), Some("medium"));
    }

    #[test]
    fn codex_preselects_the_configured_effort_without_a_configured_model() {
        let listed: CodexModels = serde_json::from_str(
            r#"{"models":[{"slug":"b","display_name":"B","visibility":"list","priority":1,
                "default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]}]}"#,
        )
        .unwrap();
        let config: CodexConfig = toml::from_str("model_reasoning_effort = \"high\"\n").unwrap();
        let catalog = codex_models(listed, &config);
        assert_eq!(catalog.models[0].effort.as_deref(), Some("high"));
    }

    #[test]
    fn codex_keeps_a_configured_hidden_model_with_its_efforts() {
        let listed: CodexModels = serde_json::from_str(
            r#"{"models":[
                {"slug":"a","display_name":"A","visibility":"list","priority":1,"supported_reasoning_levels":[]},
                {"slug":"h","display_name":"H","visibility":"hide","priority":2,"default_reasoning_level":"low",
                 "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"other","display_name":"O","visibility":"hide","priority":3}
            ]}"#,
        )
        .unwrap();
        let config: CodexConfig = toml::from_str("model = \"h\"\n").unwrap();
        let catalog = codex_models(listed, &config);
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[catalog.default].id, "h");
        assert_eq!(catalog.models[catalog.default].efforts, ["low", "high"]);
    }

    #[test]
    fn opencode_offers_the_model_default_then_its_variants() {
        let listed: OpenCodeModels = serde_json::from_str(
            r#"{"location":"x","data":[
                {"id":"m1","providerID":"p","name":"M1","variants":[{"id":"low"},{"id":"high"}]},
                {"id":"m2","providerID":"p","name":"M2"}
            ]}"#,
        )
        .unwrap();
        let default: OpenCodeDefault =
            serde_json::from_str(r#"{"data":{"id":"m2","providerID":"p","name":"M2"}}"#).unwrap();
        let catalog = opencode_models(listed, default.data);
        assert_eq!(catalog.default, 1);
        assert_eq!(catalog.models[0].id, "p/m1");
        assert_eq!(catalog.models[0].efforts, ["default", "low", "high"]);
    }

    #[test]
    fn cursor_reads_the_listing_and_prefers_the_configured_model() {
        let listed = "Available models\n\ngpt-x - GPT X\nauto - Auto (default)\ngpt-y - GPT Y\n";
        let none = cursor_models(listed, &CursorConfig::default());
        assert_eq!(none.models.len(), 3);
        assert_eq!(none.default, 1);
        let config: CursorConfig =
            serde_json::from_str(r#"{"model":{"modelId":"gpt-y"},"other":1}"#).unwrap();
        assert_eq!(cursor_models(listed, &config).default, 2);
    }

    #[test]
    fn opencode_switches_the_session_to_the_picked_model_and_variant() {
        let picked = opencode_model("p/m", Some("high")).unwrap();
        assert_eq!(
            opencode_switch_args(Some("/a b"), "ses_1", &picked),
            [
                "api",
                "session.switchModel",
                "--param",
                "sessionID=ses_1",
                "--data",
                r#"{"model":{"id":"m","providerID":"p","variant":"high"}}"#,
                "--param",
                "location[directory]=/a b",
            ]
        );
        assert_eq!(opencode_api(None, &["model.list"]), ["api", "model.list"]);
        let plain = opencode_model("p/m", Some(OPENCODE_DEFAULT_VARIANT)).unwrap();
        assert_eq!(plain.variant, None);
        assert!(opencode_model("m", None).is_err());
    }

    #[test]
    fn models_are_listed_with_the_binary_the_session_resumes_with() {
        assert_eq!(cli(HarnessId::Cursor), "agent");
    }

    #[test]
    fn launch_flags_follow_each_cli() {
        assert_eq!(
            launch_args(HarnessId::ClaudeCode, "claude-opus-5-5", Some("medium")),
            ["--model", "claude-opus-5-5", "--effort", "medium"]
        );
        assert_eq!(
            launch_args(HarnessId::Codex, "gpt-6-sol", Some("high")),
            ["-m", "gpt-6-sol", "-c", "model_reasoning_effort=\"high\""]
        );
        assert_eq!(
            launch_args(HarnessId::OpenCode, "p/m", Some("low")),
            Vec::<String>::new()
        );
        assert_eq!(
            launch_args(HarnessId::Cursor, "gpt-x", None),
            ["--model", "gpt-x"]
        );
    }
}
