use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use seam_lib::harness::{amp, chatgpt, claude_chat, claude_code, cowork_remote, simple};
use seam_lib::{Codec, Common, HarnessId, Store, TextCodec, Transcript, local};

pub mod cache;
mod draft;
mod editpane;
mod export;
pub mod fragment;
mod graphics;
#[cfg(feature = "mcp")]
pub mod mcp;
mod pager;
mod picker;
mod team;
mod view;

pub const HARNESSES: &str = "harnesses: claude_code, claude_chat, chatgpt, codex, opencode, pi, campfire, cursor, cursor_desktop, grok, fx, hermes, \
     amp, antigravity, simple, cowork, cowork_remote";

#[derive(Parser)]
#[command(
    name = "seam",
    version,
    about = "List, search, and continue local AI coding sessions in any harness",
    after_help = HARNESSES
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// Keep a persistent search cache at this path, so `query` (and the MCP
    /// search tool) re-read only the sessions that changed since the last
    /// run. Without it every run parses every session afresh.
    #[arg(
        long,
        global = true,
        env = "SEAM_CACHE",
        value_name = "PATH",
        value_hint = clap::ValueHint::FilePath
    )]
    pub cache: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Session(SessionCommand),
    /// Serve the Model Context Protocol over stdin/stdout
    #[cfg(feature = "mcp")]
    Mcp,
    /// Print a completion script for a shell (add it to your shell config)
    Completion {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// List local sessions across every harness, newest first
    List {
        /// List only this harness's sessions
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Only sessions recorded in or under this working directory
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        /// Show at most this many sessions
        #[arg(long, short = 'n', value_name = "N")]
        limit: Option<usize>,
        /// Only sessions started at or after this time (RFC3339 or
        /// YYYY-MM-DD, a bare date meaning that local midnight)
        #[arg(long, value_name = "WHEN", value_parser = parse_since)]
        since: Option<chrono::DateTime<chrono::Utc>>,
        /// Only sessions started at or before this time (RFC3339 or
        /// YYYY-MM-DD, a bare date meaning the end of that local day)
        #[arg(long, value_name = "WHEN", value_parser = parse_until)]
        until: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Continue a session, then launch its harness
    ///
    /// Same-harness continues resume the original in place; --with
    /// re-synthesizes into another harness's native, resumable format first.
    /// A `#range` suffix continues just those messages (as a new session);
    /// ranges that cut a tool call away from its result are refused.
    ///
    /// The argument may also be a Simple interchange document — a file
    /// path, or `-` for stdin — instead of a local session: any agent's
    /// transcript in the format of docs/formats/simple.md continues into
    /// the harness named by --with (required for documents).
    ///
    /// `--with grok_bot` is write/mint only: it never launches a CLI resume
    /// (`--no-resume` is implied). Use `--metadata` for mint options such as
    /// `name` / `description`.
    ///
    /// Anything that writes a copy writes a *new* session, with its own id and
    /// today's timestamp — the source is never modified. The printed resume
    /// command carries the new id.
    #[command(alias = "resume")]
    Continue {
        /// Session id (any unambiguous prefix) or its exact title; or a
        /// Simple document (a file path, `-` for stdin). Takes an optional
        /// `#range` of 1-based inclusive message numbers (`abc#5-12`, `#7`,
        /// `#5-`, `#-10`)
        #[arg(value_hint = clap::ValueHint::Other)]
        id: String,
        /// Continue in this harness instead of the session's own
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        with: Option<HarnessId>,
        /// Only look for the session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Write under this directory instead of the harness's live root
        /// (implies --no-resume: the harness wouldn't see the copy). Exports
        /// keep the source's id and timestamp; copies into a live store get
        /// their own.
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        out: Option<PathBuf>,
        /// Write the session but don't launch the harness
        #[arg(long)]
        no_resume: bool,
        /// Harness-specific mint / import options (repeatable). Each value is
        /// either `key=value` or a JSON object. Merged left-to-right; unknown
        /// keys are ignored by harnesses that do not consume them. `grok_bot`
        /// recognizes `name` and `description` for the minted agent profile.
        #[arg(long, value_name = "SPEC")]
        metadata: Vec<String>,
    },
    /// Interactively crop a session into a new, resumable session
    ///
    /// Every message starts out kept; remove the ones you don't want from
    /// anywhere in the session and press Enter to save the rest as a copy.
    /// The optional `#range` uses the same 1-based message numbers as `view`
    /// and opens the editor with only that range kept.
    /// The source is never modified. By default the cropped copy is written
    /// to the source harness; --with converts it to another harness instead.
    Crop {
        /// Session id (any unambiguous prefix) or exact title, optionally with
        /// an initial message range (`abc#5-12`, `abc#7`, `abc#5-`, `abc#-10`)
        #[arg(value_hint = clap::ValueHint::Other)]
        source: String,
        /// Write the cropped copy in this harness instead of the source harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        with: Option<HarnessId>,
        /// Only look for the source session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
    },
    /// View a session in the terminal or print compact text to a pipe
    ///
    /// A terminal gets a readable, colored presentation in a pager with
    /// controls: `u`, `a`, `t`, `r` hide or show user messages, assistant
    /// messages, tool calls, and reasoning; `]` and `[` jump between
    /// messages; `/` searches what is shown. Set `SEAM_PAGER` to use an
    /// external pager command instead. A pipe or redirect gets the same
    /// compact, colorless text projection the MCP server serves. Both
    /// number messages so a printed ordinal can be fed straight back as a
    /// `#range`.
    View {
        /// Session id (any unambiguous prefix) or its exact title, with an
        /// optional `#range` of 1-based inclusive message numbers
        /// (`abc#5-12`, `#7`, `#5-`, `#-10`)
        #[arg(value_hint = clap::ValueHint::Other)]
        source: String,
        /// Only look for the session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Print the human-facing view directly instead of opening a pager
        #[arg(long)]
        no_pager: bool,
    },
    /// Write a session as a Simple interchange document
    ///
    /// The document is the full-fidelity Simple rendering of the canonical
    /// model (docs/formats/simple.md), detached from any harness's store.
    /// Move it to another machine and `continue <file> --with <harness>`
    /// picks the session up there; a `#range` exports just those messages.
    Export {
        /// Session id (any unambiguous prefix) or its exact title, with an
        /// optional `#range` of 1-based inclusive message numbers
        /// (`abc#5-12`, `#7`, `#5-`, `#-10`)
        #[arg(value_hint = clap::ValueHint::Other)]
        source: String,
        /// Only look for the session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Write the document to this file instead of stdout
        #[arg(long, value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
        out: Option<PathBuf>,
    },
    /// Share a session and its git work tree state with teammates
    ///
    /// Pushes a `seam/<id>` branch to `origin`: a snapshot of the work tree
    /// (uncommitted and untracked files included, gitignored files not) plus
    /// the chat. Your index, working tree and branches are left untouched.
    Share {
        /// Session id or exact title (optional `#range`)
        #[arg(value_hint = clap::ValueHint::Other)]
        source: String,
        /// Only look for the session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Commit subject shown in `shared` (default: the session title)
        #[arg(long)]
        note: Option<String>,
    },
    /// List the chats shared on this repository's origin
    Shared,
    /// Take a shared chat: a new git worktree with its code, and the chat continued there
    Take {
        /// Id printed by `share` or listed by `shared`
        id: String,
        /// Continue in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        with: HarnessId,
        /// Worktree location (default: ~/seam/<repo>-<id>)
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        dir: Option<PathBuf>,
        /// Write the session but don't launch the harness
        #[arg(long)]
        no_resume: bool,
    },
    /// Search session content; without a pattern, open an interactive picker
    ///
    /// Matching is literal and case-insensitive: the pattern must appear in a
    /// line exactly as typed, spaces included. A pattern prints ranked hits,
    /// labeled by what matched (user text, assistant text, thinking, tool use,
    /// session metadata). Tool output is searched only with `--tool-output`.
    /// The picker filters per keystroke; Enter continues the selection, Esc
    /// cancels.
    Query {
        /// Text to find, matched literally; omit to pick interactively
        #[arg(value_hint = clap::ValueHint::Other)]
        pattern: Option<String>,
        /// Also search tool output: command output, file contents read, and
        /// other tool responses
        #[arg(long)]
        tool_output: bool,
        /// Continue the picked session in this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        with: Option<HarnessId>,
        /// Search only this harness
        #[arg(long, value_name = "HARNESS", value_parser = HarnessParser)]
        from: Option<HarnessId>,
        /// Only sessions recorded in or under this working directory
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
        /// Only sessions on this git branch (exact match)
        #[arg(long, value_name = "BRANCH")]
        git_branch: Option<String>,
        /// Only sessions that used this model (case-insensitive substring)
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Only sessions started at or after this time (RFC3339 or
        /// YYYY-MM-DD, a bare date meaning that local midnight)
        #[arg(long, value_name = "WHEN", value_parser = parse_since)]
        since: Option<chrono::DateTime<chrono::Utc>>,
        /// Only sessions started at or before this time (RFC3339 or
        /// YYYY-MM-DD, a bare date meaning the end of that local day)
        #[arg(long, value_name = "WHEN", value_parser = parse_until)]
        until: Option<chrono::DateTime<chrono::Utc>>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub program: Option<String>,
    pub cache: Option<PathBuf>,
}

static PROGRAM: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub(crate) fn program() -> &'static str {
    PROGRAM.get().map_or("seam", String::as_str)
}

fn harness(s: &str) -> Result<HarnessId, seam_lib::Error> {
    s.parse()
}

#[derive(Clone)]
struct HarnessParser;

impl clap::builder::TypedValueParser for HarnessParser {
    type Value = HarnessId;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<HarnessId, clap::Error> {
        (harness as fn(&str) -> Result<HarnessId, seam_lib::Error>).parse_ref(cmd, arg, value)
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(
            HarnessId::ALL
                .into_iter()
                .map(|h| clap::builder::PossibleValue::new(h.as_str())),
        ))
    }
}

#[must_use = "return this from main, or the exit status is lost"]
pub fn run(cli: Cli) -> ExitCode {
    let options = Options {
        program: None,
        cache: cli.cache,
    };
    let result = match cli.command {
        Command::Session(command) => run_session(command, &options),
        #[cfg(feature = "mcp")]
        Command::Mcp => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("starting the async runtime: {e}"))
            .and_then(|runtime| runtime.block_on(mcp::serve(options.cache))),
        Command::Completion { shell } => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "seam", &mut script);
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &script);
            Ok(ExitCode::SUCCESS)
        }
    };
    result.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

#[must_use = "return this from main, or the exit status is lost"]
pub fn pick() -> ExitCode {
    picker::run().unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

/// # Errors
/// A message for the user when the command fails: no such session, an
/// ambiguous prefix, a harness that can't be written or launched.
pub fn run_session(command: SessionCommand, options: &Options) -> Result<ExitCode, String> {
    if let Some(program) = &options.program {
        let _ = PROGRAM.set(program.clone());
    }
    let cache = options.cache.as_deref();
    match command {
        SessionCommand::List {
            from,
            cwd,
            limit,
            since,
            until,
        } => {
            cmd_list(from, cwd.as_deref(), limit, since, until)?;
            Ok(ExitCode::SUCCESS)
        }
        SessionCommand::Continue {
            id,
            with,
            from,
            out,
            no_resume,
            metadata,
        } => cmd_continue(&id, with, from, out.as_ref(), no_resume, &metadata),
        SessionCommand::Crop { source, with, from } => cmd_crop(&source, with, from),
        SessionCommand::View {
            source,
            from,
            no_pager,
        } => view::cmd_view(&source, from, no_pager),
        SessionCommand::Export { source, from, out } => {
            export::cmd_export(&source, from, out.as_deref())
        }
        SessionCommand::Share { source, from, note } => {
            team::cmd_share(&source, from, note.as_deref())
        }
        SessionCommand::Shared => team::cmd_shared(),
        SessionCommand::Take {
            id,
            with,
            dir,
            no_resume,
        } => team::cmd_take(&id, with, dir.as_deref(), no_resume),
        SessionCommand::Query {
            pattern,
            tool_output,
            with,
            from,
            cwd,
            git_branch,
            model,
            since,
            until,
        } => query::cmd_query(
            pattern,
            tool_output,
            with,
            from,
            cwd.as_deref(),
            git_branch.as_deref(),
            model.as_deref(),
            since,
            until,
            cache,
        ),
    }
}

#[cfg(windows)]
const VERBATIM_PREFIX: &[u16] = &[0x5C, 0x5C, 0x3F, 0x5C];
#[cfg(windows)]
const UNC_PREFIX: &[u16] = &[0x5C, 0x5C, 0x3F, 0x5C, 0x55, 0x4E, 0x43, 0x5C];

#[cfg(windows)]
fn strip_verbatim_prefix(path: &std::path::Path) -> std::path::PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if let Some(rest) = wide.strip_prefix(UNC_PREFIX) {
        let mut full = vec![0x5C, 0x5C];
        full.extend_from_slice(rest);
        std::ffi::OsString::from_wide(&full).into()
    } else if let Some(rest) = wide.strip_prefix(VERBATIM_PREFIX) {
        std::ffi::OsString::from_wide(rest).into()
    } else {
        path.to_path_buf()
    }
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: &std::path::Path) -> std::path::PathBuf {
    path.to_path_buf()
}

fn path_starts_with(child: &std::path::Path, parent: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        let mut child_comps = child.components();
        let mut parent_comps = parent.components();
        loop {
            match (parent_comps.next(), child_comps.next()) {
                (None, _) => return true,
                (Some(_), None) => return false,
                (Some(p), Some(c)) => {
                    if p.as_os_str().to_string_lossy().to_lowercase()
                        != c.as_os_str().to_string_lossy().to_lowercase()
                    {
                        return false;
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

fn canonicalize_lenient(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(base) = current.canonicalize() {
            let mut out = strip_verbatim_prefix(&base);
            for component in tail.iter().rev() {
                out.push(component);
            }
            return out;
        }
        let mut components = current.components();
        match components.next_back() {
            None | Some(Component::Prefix(_) | Component::RootDir) => {
                return strip_verbatim_prefix(path);
            }
            Some(last) => {
                tail.push(last.as_os_str().to_os_string());
                current = components.as_path();
            }
        }
    }
}

#[must_use]
pub fn under_dir(session_cwd: &str, dir: &std::path::Path) -> bool {
    path_starts_with(
        &canonicalize_lenient(std::path::Path::new(session_cwd)),
        &canonicalize_lenient(dir),
    )
}

fn selected(
    session: &local::Session,
    from: Option<HarnessId>,
    cwd: Option<&std::path::Path>,
) -> bool {
    matches_filters(session.harness, session.meta.cwd.as_deref(), from, cwd)
}

fn matches_filters(
    session_harness: HarnessId,
    session_cwd: Option<&str>,
    from: Option<HarnessId>,
    cwd: Option<&std::path::Path>,
) -> bool {
    from.is_none_or(|harness| session_harness == harness)
        && cwd.is_none_or(|dir| session_cwd.is_some_and(|recorded| under_dir(recorded, dir)))
}

#[must_use]
pub fn find_exact<'a>(
    sessions: &'a [local::Session],
    from: Option<HarnessId>,
    needle: &str,
) -> Option<&'a local::Session> {
    sessions.iter().find(|s| {
        from.is_none_or(|h| s.harness == h)
            && (s.meta.id == needle || s.meta.title.as_deref() == Some(needle))
    })
}

/// # Errors
/// When several distinct ids share the prefix; the message lists them.
pub fn find_session<'a>(
    sessions: &'a [local::Session],
    from: Option<HarnessId>,
    needle: &str,
) -> Result<Option<&'a local::Session>, String> {
    if let Some(found) = find_exact(sessions, from, needle) {
        return Ok(Some(found));
    }
    if needle.is_empty() {
        return Ok(None);
    }
    let scoped: Vec<&local::Session> = sessions
        .iter()
        .filter(|s| from.is_none_or(|h| s.harness == h))
        .collect();
    let hits = distinct_prefix_matches(scoped.iter().map(|s| s.meta.id.as_str()), needle);
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(scoped[*one])),
        many => {
            let candidates: Vec<&local::Session> = many.iter().map(|&i| scoped[i]).collect();
            Err(ambiguous_message(needle, &candidates))
        }
    }
}

type LoadedSession = Result<(Transcript<Common>, Option<fragment::SpanReq>), String>;

pub(crate) fn load_direct_claude_chat(
    source: &str,
    from: Option<HarnessId>,
) -> Option<LoadedSession> {
    if from != Some(HarnessId::ClaudeChat) {
        return None;
    }
    let (id, request) = fragment::parse_ref(source);
    let conversation_uuid = uuid::Uuid::parse_str(id).ok()?.to_string();
    Some((|| {
        let store = claude_chat::ClaudeChatStore::from_desktop().map_err(|e| e.to_string())?;
        let reference = store
            .conversation_ref(conversation_uuid, None)
            .map_err(|e| e.to_string())?;
        let native = store.load(&reference).map_err(|e| e.to_string())?;
        let common = claude_chat::ClaudeChat::to_common(&native).map_err(|e| e.to_string())?;
        Ok((common, request))
    })())
}

pub(crate) fn load_direct_chatgpt(source: &str, from: Option<HarnessId>) -> Option<LoadedSession> {
    if from != Some(HarnessId::ChatGpt) {
        return None;
    }
    let (id, request) = fragment::parse_ref(source);
    let conversation_id = uuid::Uuid::parse_str(id).ok()?.to_string();
    Some((|| {
        let store = chatgpt::ChatGptStore::from_codex().map_err(|error| error.to_string())?;
        let reference = store
            .conversation_ref(conversation_id)
            .map_err(|error| error.to_string())?;
        let native = store.load(&reference).map_err(|error| error.to_string())?;
        let common = chatgpt::ChatGpt::to_common(&native).map_err(|error| error.to_string())?;
        Ok((common, request))
    })())
}

pub(crate) fn load_direct_cowork_remote(
    source: &str,
    from: Option<HarnessId>,
) -> Option<LoadedSession> {
    if from != Some(HarnessId::CoworkRemote) {
        return None;
    }
    let (id, request) = fragment::parse_ref(source);
    let normalized = cowork_remote::normalize_id(id);
    if normalized.is_err()
        && !id.contains("://")
        && !id.starts_with("cse_")
        && !id.starts_with("session_")
        && uuid::Uuid::parse_str(id).is_err()
    {
        return None;
    }
    Some((|| {
        let id = normalized.map_err(|error| error.to_string())?;
        let store =
            cowork_remote::CoworkRemoteStore::from_desktop().map_err(|error| error.to_string())?;
        let reference = store
            .session_ref(&id, None)
            .map_err(|error| error.to_string())?;
        let native = store.load(&reference).map_err(|error| error.to_string())?;
        let common =
            cowork_remote::CoworkRemote::to_common(&native).map_err(|error| error.to_string())?;
        Ok((common, request))
    })())
}

pub(crate) fn load_direct_remote(
    source: &str,
    from: Option<HarnessId>,
) -> Option<(HarnessId, LoadedSession)> {
    let harness = from?;
    let loaded = match harness {
        HarnessId::ClaudeChat => load_direct_claude_chat(source, from),
        HarnessId::ChatGpt => load_direct_chatgpt(source, from),
        HarnessId::CoworkRemote => load_direct_cowork_remote(source, from),
        _ => return None,
    }?;
    Some((harness, loaded))
}

fn distinct_prefix_matches<'a>(ids: impl Iterator<Item = &'a str>, prefix: &str) -> Vec<usize> {
    let mut seen: Vec<&str> = Vec::new();
    let mut hits = Vec::new();
    for (i, id) in ids.enumerate() {
        if id.starts_with(prefix) && !seen.contains(&id) {
            seen.push(id);
            hits.push(i);
        }
    }
    hits
}

fn ambiguous_message(needle: &str, candidates: &[&local::Session]) -> String {
    use std::fmt::Write as _;
    let mut msg = format!(
        "`{needle}` prefixes {} session ids — add characters:",
        candidates.len()
    );
    for s in candidates.iter().take(10) {
        let title = s.meta.title.as_deref().unwrap_or("");
        let _ = write!(
            msg,
            "\n  {:<12}  {}  {}",
            s.harness,
            style::scrub(&s.meta.id),
            style::scrub(title)
        );
    }
    if candidates.len() > 10 {
        let _ = write!(msg, "\n  …and {} more", candidates.len() - 10);
    }
    msg
}

/// # Errors
/// When `s` is neither RFC3339 nor a bare date.
pub fn parse_since(s: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    parse_when(s, false)
}

/// # Errors
/// When `s` is neither RFC3339 nor a bare date.
pub fn parse_until(s: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    parse_when(s, true)
}

fn parse_when(s: &str, end_of_day: bool) -> Result<chrono::DateTime<chrono::Utc>, String> {
    use chrono::TimeZone as _;
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&chrono::Utc));
    }
    let date = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| {
        format!("`{s}` is neither RFC3339 (2026-08-18T10:00:00Z) nor a date (2026-08-18)")
    })?;
    let time = if end_of_day {
        chrono::NaiveTime::from_hms_opt(23, 59, 59).unwrap_or(chrono::NaiveTime::MIN)
    } else {
        chrono::NaiveTime::MIN
    };
    Ok(
        match chrono::Local.from_local_datetime(&date.and_time(time)) {
            chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
                t.with_timezone(&chrono::Utc)
            }
            chrono::LocalResult::None => chrono::Utc.from_utc_datetime(&date.and_time(time)),
        },
    )
}

fn format_when(ts: chrono::DateTime<chrono::Utc>) -> String {
    format_when_at(ts, chrono::Utc::now())
}

fn format_when_at(ts: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>) -> String {
    let delta = now.signed_duration_since(ts);
    match delta {
        d if d.num_seconds() < 60 => "just now".to_string(),
        d if d.num_minutes() < 60 => format!("{}m ago", d.num_minutes()),
        d if d.num_hours() < 24 => format!("{}h ago", d.num_hours()),
        d if d.num_days() < 7 => format!("{}d ago", d.num_days()),
        _ => ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string(),
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn omitted_filters_include_every_harness_and_missing_cwd() {
        assert!(matches_filters(HarnessId::Codex, None, None, None));
        assert!(matches_filters(
            HarnessId::ClaudeCode,
            Some("/some/project"),
            None,
            None
        ));
    }

    #[test]
    fn supplied_filters_require_matching_harness_and_recorded_cwd() {
        let cwd = std::path::Path::new("/some/project");
        assert!(matches_filters(
            HarnessId::Codex,
            Some("/some/project"),
            Some(HarnessId::Codex),
            Some(cwd)
        ));
        assert!(!matches_filters(
            HarnessId::ClaudeCode,
            Some("/some/project"),
            Some(HarnessId::Codex),
            Some(cwd)
        ));
        assert!(!matches_filters(
            HarnessId::Codex,
            None,
            Some(HarnessId::Codex),
            Some(cwd)
        ));
    }

    #[test]
    fn cwd_filter_admits_subdirectories_on_component_boundaries() {
        let repo = std::path::Path::new("/some/repo");
        assert!(matches_filters(
            HarnessId::Codex,
            Some("/some/repo/packages/foo"),
            None,
            Some(repo)
        ));
        assert!(!matches_filters(
            HarnessId::Codex,
            Some("/some/repo2"),
            None,
            Some(repo)
        ));
        assert!(!matches_filters(
            HarnessId::Codex,
            Some("/some"),
            None,
            Some(repo)
        ));
    }

    #[test]
    fn strip_verbatim_prefix_leaves_plain_paths_alone() {
        let p = std::path::Path::new("some/relative/dir");
        assert_eq!(super::strip_verbatim_prefix(p), p.to_path_buf());
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_prefix_strips_device_and_unc_forms() {
        assert_eq!(
            super::strip_verbatim_prefix(std::path::Path::new(r"\\?\C:\some\repo")),
            std::path::PathBuf::from(r"C:\some\repo")
        );
        assert_eq!(
            super::strip_verbatim_prefix(std::path::Path::new(r"\\?\UNC\server\share")),
            std::path::PathBuf::from(r"\\server\share")
        );
    }

    #[cfg(windows)]
    #[test]
    fn cwd_filter_matches_vanished_child_of_live_dir() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("packages").join("foo");
        assert!(super::under_dir(gone.to_str().unwrap(), dir.path()));
    }

    #[cfg(windows)]
    #[test]
    fn cwd_filter_handles_windows_verbatim_prefixes_and_casing() {
        let dir = std::path::Path::new(r"C:\some\repo");
        assert!(super::under_dir(r"C:\some\repo\packages\foo", dir));
        assert!(super::under_dir(r"c:\Some\Repo\packages\foo", dir));
        assert!(super::under_dir(r"C:/some/repo/packages/foo", dir));
        assert!(!super::under_dir(r"C:\some\repo2", dir));
        assert!(!super::under_dir(r"C:\other\repo", dir));
    }
}

#[cfg(test)]
mod resolve_tests {

    #[test]
    fn cowork_urls_require_explicit_source_and_invalid_urls_never_become_searches() {
        let valid = "https://claude.ai/chat/00000000-0000-8000-8000-000000000002";
        assert!(super::load_direct_remote(valid, None).is_none());
        for source in [
            "https://evil.test/cowork/cse_one",
            "cse_../bad",
            "https://claude.ai/chat/00000000-0000-4000-8000-000000000002",
        ] {
            assert!(matches!(
                super::load_direct_remote(source, Some(seam_lib::HarnessId::CoworkRemote)),
                Some((seam_lib::HarnessId::CoworkRemote, Err(_)))
            ));
        }
    }
    use super::distinct_prefix_matches;

    #[test]
    fn prefixes_match_first_copy_of_each_distinct_id() {
        let ids = ["abc123", "abcdef", "abc123", "zzz"];
        assert_eq!(distinct_prefix_matches(ids.into_iter(), "abc"), [0, 1]);
        assert_eq!(distinct_prefix_matches(ids.into_iter(), "abc1"), [0]);
        assert_eq!(
            distinct_prefix_matches(ids.into_iter(), "nope"),
            [] as [usize; 0]
        );
    }
}

#[cfg(test)]
mod when_tests {
    use super::{format_when_at, parse_since, parse_until};

    #[test]
    fn ages_stay_within_the_ten_char_column() {
        let now: chrono::DateTime<chrono::Utc> = "2026-08-18T12:00:00Z".parse().unwrap();
        let at = |s: &str| format_when_at(s.parse().unwrap(), now);
        assert_eq!(at("2026-08-18T11:59:30Z"), "just now");
        assert_eq!(at("2026-08-18T11:15:00Z"), "45m ago");
        assert_eq!(at("2026-08-18T02:00:00Z"), "10h ago");
        assert_eq!(at("2026-08-15T12:00:00Z"), "3d ago");
        assert_eq!(at("2026-01-01T00:00:00Z").len(), 10);
        assert_eq!(at("2026-08-18T12:00:20Z"), "just now");
    }

    #[test]
    fn bounds_accept_rfc3339_and_bare_dates() {
        let expected: chrono::DateTime<chrono::Utc> = "2026-08-18T10:00:00Z".parse().unwrap();
        assert_eq!(parse_since("2026-08-18T10:00:00Z").unwrap(), expected);
        let since = parse_since("2026-08-18").unwrap();
        let until = parse_until("2026-08-18").unwrap();
        assert!(until > since);
        assert_eq!((until - since).num_seconds(), 24 * 3600 - 1);
        assert!(parse_since("yesterday").is_err());
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::{HarnessId, stamp_live_cwd};

    #[test]
    fn unavailable_cwds_rehome_to_the_current_directory_except_for_exports() {
        let current = std::env::current_dir().unwrap();

        for cwd in [None, Some(String::new())] {
            let mut copy = super::identity_tests::transcript();
            copy.meta.cwd = cwd;
            stamp_live_cwd(&mut copy, None);
            assert_eq!(copy.meta.cwd.as_deref(), current.to_str());

            let root = tempfile::tempdir().unwrap();
            let written =
                seam_lib::local::write(HarnessId::ClaudeCode, &copy, Some(root.path())).unwrap();
            let reference = std::path::PathBuf::from(written.location.trim_matches('"'));
            assert_ne!(reference.parent(), Some(root.path()));
            assert_eq!(
                reference.parent().and_then(std::path::Path::parent),
                Some(root.path())
            );
        }

        let mut copy = super::identity_tests::transcript();
        copy.meta.cwd = Some("/no/such/dir/seam-test".into());
        stamp_live_cwd(&mut copy, None);
        assert_eq!(copy.meta.cwd.as_deref(), current.to_str());

        let mut copy = super::identity_tests::transcript();
        copy.meta.cwd = current.to_str().map(String::from);
        stamp_live_cwd(&mut copy, None);
        assert_eq!(copy.meta.cwd.as_deref(), current.to_str());

        let mut copy = super::identity_tests::transcript();
        copy.meta.cwd = Some("/no/such/dir/seam-test".into());
        stamp_live_cwd(&mut copy, Some(std::path::Path::new("/tmp/x")));
        assert_eq!(copy.meta.cwd.as_deref(), Some("/no/such/dir/seam-test"));

        let mut copy = super::identity_tests::transcript();
        copy.meta.cwd = None;
        stamp_live_cwd(&mut copy, Some(std::path::Path::new("/tmp/x")));
        assert_eq!(copy.meta.cwd, None);
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::style::scrub;

    #[test]
    fn control_characters_become_spaces_one_for_one() {
        let hostile = "a\x1b[31mred\x1b]52;c;evil\x07b\nrow\ttab";
        let cleaned = scrub(hostile);
        assert!(!cleaned.chars().any(char::is_control));
        assert_eq!(cleaned.chars().count(), hostile.chars().count());
        assert_eq!(scrub("plain text stays"), "plain text stays");
        let line = super::query::highlight("a\x1bb\x07", &[], 80, false);
        assert_eq!(line, "a b ");
    }
}

#[cfg(test)]
mod crop_command_tests {
    use super::*;

    #[test]
    fn crop_parses_a_required_range_and_optional_harnesses() {
        let cli = Cli::try_parse_from([
            "seam",
            "crop",
            "session-123#2-4",
            "--from",
            "claude_code",
            "--with",
            "codex",
        ])
        .unwrap();

        let Command::Session(SessionCommand::Crop { source, from, with }) = cli.command else {
            panic!("expected crop command");
        };
        assert_eq!(source, "session-123#2-4");
        assert_eq!(from, Some(HarnessId::ClaudeCode));
        assert_eq!(with, Some(HarnessId::Codex));
    }

    #[test]
    fn crop_accepts_a_plain_session_and_uses_a_range_as_initial_selection() {
        let (plain, request) = crop_ref("session-123");
        assert_eq!(plain, "session-123");
        assert!(request.is_none());

        let (ranged, request) = crop_ref("session-123#2-4");
        assert_eq!(ranged, "session-123");
        assert!(request.is_some());
    }

    #[test]
    fn crop_rejects_read_only_destinations_before_opening_the_editor() {
        for target in [
            HarnessId::ClaudeChat,
            HarnessId::ChatGpt,
            HarnessId::Hermes,
            HarnessId::Amp,
            HarnessId::Simple,
        ] {
            let error = ensure_crop_target(target).unwrap_err();
            assert!(error.contains("cannot store cropped sessions"));
            assert!(error.contains("--with"));
        }
        assert!(ensure_crop_target(HarnessId::ClaudeCode).is_ok());
        assert!(ensure_crop_target(HarnessId::Codex).is_ok());
    }
}

#[cfg(test)]
mod identity_tests {
    use super::{Common, HarnessId, Transcript, ensure_resumable_source, fresh_identity};
    use seam_lib::common::Meta;

    pub(crate) fn transcript() -> Transcript<Common> {
        Transcript::new(
            Meta {
                id: "bb3c5476-0d25-46d0-803a-0ed9de155e6b".into(),
                timestamp: "2026-07-30T20:33:48Z".parse().unwrap_or_default(),
                cwd: Some("/work/aristotle".into()),
                git_branch: None,
                title: None,
                cli_version: None,
                model: None,
                lineage: None,
            },
            Vec::new(),
        )
    }

    #[test]
    fn a_copy_into_a_live_store_becomes_its_own_session() {
        let mut copy = transcript();
        let (id, ts) = (copy.meta.id.clone(), copy.meta.timestamp);
        fresh_identity(&mut copy, HarnessId::ClaudeCode, None);
        assert_ne!(copy.meta.id, id);
        assert!(copy.meta.timestamp > ts, "the copy is filed under today");
        assert_eq!(&copy.meta.id[14..15], "4");
        assert!(matches!(&copy.meta.id[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn codex_copies_get_the_v7_shape_codex_mints_itself() {
        let mut copy = transcript();
        fresh_identity(&mut copy, HarnessId::Codex, None);
        assert_eq!(&copy.meta.id[14..15], "7");
    }

    #[test]
    fn an_out_export_keeps_the_source_identity() {
        let mut copy = transcript();
        let (id, ts) = (copy.meta.id.clone(), copy.meta.timestamp);
        fresh_identity(
            &mut copy,
            HarnessId::Codex,
            Some(std::path::Path::new("/tmp/x")),
        );
        assert_eq!(copy.meta.id, id);
        assert_eq!(copy.meta.timestamp, ts);
    }

    #[test]
    fn cowork_remote_is_refused_even_for_an_in_place_continue() {
        let error =
            ensure_resumable_source(HarnessId::CoworkRemote, HarnessId::CoworkRemote).unwrap_err();
        assert!(error.contains("pull-only"));
    }

    #[test]
    fn claude_chat_is_refused_even_for_an_in_place_continue() {
        let error =
            ensure_resumable_source(HarnessId::ClaudeChat, HarnessId::ClaudeChat).unwrap_err();
        assert!(error.contains("pull-only"));
    }

    #[test]
    fn claude_chat_as_a_target_uses_the_normal_write_boundary() {
        assert!(ensure_resumable_source(HarnessId::Codex, HarnessId::ClaudeChat).is_ok());
    }

    #[test]
    fn chatgpt_is_refused_even_for_an_in_place_continue() {
        let error = ensure_resumable_source(HarnessId::ChatGpt, HarnessId::ChatGpt).unwrap_err();
        assert!(error.contains("pull-only"));
    }

    #[test]
    fn resume_alias_is_accepted_for_continue_command() {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from(["seam", "resume", "session-123"]).unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::Session(crate::SessionCommand::Continue { ref id, .. }) if id == "session-123"
        ));
    }
}

fn cmd_list(
    from: Option<HarnessId>,
    cwd: Option<&std::path::Path>,
    limit: Option<usize>,
    since: Option<chrono::DateTime<chrono::Utc>>,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), String> {
    let sessions = discover_with_spinner(from)?;
    let listed: Vec<_> = sessions
        .iter()
        .filter(|s| {
            selected(s, from, cwd)
                && since.is_none_or(|t| s.meta.timestamp >= t)
                && until.is_none_or(|t| s.meta.timestamp <= t)
        })
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    if listed.is_empty() {
        let scope = cwd.map_or(String::new(), |d| format!(" for {}", d.display()));
        let when = match (since, until) {
            (None, None) => String::new(),
            _ => " in that time range".to_string(),
        };
        match from {
            Some(HarnessId::CoworkRemote) => {
                println!("no cloud Cowork sessions found{scope}{when}");
            }
            Some(HarnessId::ClaudeChat) => {
                println!("no Claude Chat sessions found{scope}{when}");
            }
            Some(HarnessId::ChatGpt) => {
                println!("no ChatGPT sessions found{scope}{when}");
            }
            Some(h) => println!("no local {h} sessions found{scope}{when}"),
            None => println!("no local sessions found{scope}{when}"),
        }
    } else {
        use std::io::Write;
        let color = style::enabled();
        let mut out = std::io::stdout().lock();
        let header = format!(
            "{:<12}  {:<10}  {:<38}  TITLE / FIRST MESSAGE",
            "HARNESS", "WHEN", "ID"
        );
        if writeln!(out, "{}", style::dim(&header, color)).is_err() {
            return Ok(());
        }
        for s in listed {
            let label = s
                .meta
                .title
                .clone()
                .unwrap_or_else(|| s.meta.cwd.clone().unwrap_or_default());
            let row = format!(
                "{}  {}  {}  {}",
                style::harness(s.harness, 12, color),
                style::dim(&format!("{:<10}", format_when(s.meta.timestamp)), color),
                style::dim(
                    &format!("{:<38}", truncate(&style::scrub(&s.meta.id), 38)),
                    color
                ),
                truncate(&style::scrub(&label), 60)
            );
            if writeln!(out, "{row}").is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

mod style {
    use std::io::IsTerminal;

    use seam_lib::HarnessId;

    pub fn enabled() -> bool {
        std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
    }

    pub fn enabled_err() -> bool {
        std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal()
    }

    pub fn dim(s: &str, on: bool) -> String {
        if on {
            format!("\x1b[2m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn scrub(s: &str) -> String {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    }

    pub fn harness(h: HarnessId, pad: usize, on: bool) -> String {
        let name = format!("{:<pad$}", h.as_str());
        if on {
            format!("{}{name}\x1b[0m", color(h))
        } else {
            name
        }
    }

    const fn color(h: HarnessId) -> &'static str {
        match h {
            HarnessId::ClaudeCode => "\x1b[33m",
            HarnessId::CoworkRemote | HarnessId::ClaudeChat => "\x1b[38;5;214m",
            HarnessId::ChatGpt => "\x1b[38;5;71m",
            HarnessId::Codex => "\x1b[36m",
            HarnessId::OpenCode => "\x1b[32m",
            HarnessId::Pi => "\x1b[35m",
            HarnessId::Campfire => "\x1b[91m",
            HarnessId::Cursor => "\x1b[34m",
            HarnessId::CursorDesktop => "\x1b[96m",
            HarnessId::Grok => "\x1b[37m",
            HarnessId::GrokBot => "\x1b[97m",
            HarnessId::Fx => "\x1b[38;5;39m",
            HarnessId::Hermes => "\x1b[93m",
            HarnessId::Amp => "\x1b[95m",
            HarnessId::Antigravity => "\x1b[94m",
            HarnessId::Simple => "\x1b[92m",
            HarnessId::Cowork => "\x1b[38;5;208m",
        }
    }
}

fn crop_ref(source: &str) -> (&str, Option<fragment::SpanReq>) {
    fragment::parse_ref(source)
}

fn cmd_crop(
    source: &str,
    with: Option<HarnessId>,
    from: Option<HarnessId>,
) -> Result<ExitCode, String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("crop is interactive and requires a terminal".to_string());
    }
    if let Some(target) = with {
        ensure_crop_target(target)?;
    }

    if with.is_none()
        && let Some(source) = from
    {
        ensure_crop_target(source)?;
    }
    if let Some((source_harness, loaded)) = load_direct_remote(source, from) {
        let target = with.unwrap_or(source_harness);
        ensure_crop_target(target)?;
        let (common, request) = loaded?;
        return crop_loaded(&common, source_harness, target, request.as_ref());
    }
    let sessions = discover_with_spinner(from)?;
    let (id, request) = match crop_ref(source) {
        (_, Some(_)) if find_exact(&sessions, from, source).is_some() => (source, None),
        parsed => parsed,
    };
    match find_session(&sessions, from, id)? {
        Some(found) => {
            let target = with.unwrap_or(found.harness);
            ensure_crop_target(target)?;
            let common = found.read().map_err(|error| error.to_string())?;
            crop_loaded(&common, found.harness, target, request.as_ref())
        }
        None if matches!(from, None | Some(HarnessId::Amp)) && is_amp_thread_id(id) => {
            let target = with.unwrap_or(HarnessId::Amp);
            ensure_crop_target(target)?;
            let common = load_amp_server_thread(id)?;
            crop_loaded(&common, HarnessId::Amp, target, request.as_ref())
        }
        None => Err(match from {
            Some(harness) => format!(
                "no {harness} session matches `{id}` (try `{} list`)",
                program()
            ),
            None => format!("no local session matches `{id}` (try `{} list`)", program()),
        }),
    }
}

fn crop_loaded(
    common: &Transcript<Common>,
    source: HarnessId,
    target: HarnessId,
    request: Option<&fragment::SpanReq>,
) -> Result<ExitCode, String> {
    ensure_crop_target(target)?;
    let total = common.body.len();
    let initial = request.map(|req| req.resolve(total)).transpose()?;
    let (columns, _) = terminal_size::terminal_size().map_or((80, 24), |(width, height)| {
        (usize::from(width.0), usize::from(height.0))
    });
    let editor_width = pager::crop_render_width(columns);
    let color = std::env::var_os("NO_COLOR").is_none();
    let mut document = view::Document::new(common.clone(), seam_lib::Span(0..total), color, None);
    let rendered = document
        .render(editor_width, view::Filters::crop())
        .ok_or_else(|| format!("cannot render a session with {total} messages"))?;
    let Some(outcome) = pager::crop(document, rendered, editor_width, initial)? else {
        return Ok(ExitCode::SUCCESS);
    };
    let mut cropped = outcome
        .common
        .crop_to(&outcome.spans)
        .map_err(|error| error.to_string())?;
    fresh_identity(&mut cropped, target, None);
    stamp_live_cwd(&mut cropped, None);
    let cropped_id = write_and_report(source, target, &cropped, None, None)?;
    let edited = match outcome.edited {
        0 => String::new(),
        1 => " (1 message edited)".to_string(),
        count => format!(" ({count} messages edited)"),
    };
    println!(
        "  cropped {}{edited} as {}",
        fragment::format_spans(&outcome.spans),
        style::scrub(&cropped_id)
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_continue(
    id: &str,
    with: Option<HarnessId>,
    from: Option<HarnessId>,
    out: Option<&PathBuf>,
    no_resume: bool,
    metadata_specs: &[String],
) -> Result<ExitCode, String> {
    let metadata = parse_metadata_specs(metadata_specs)?;
    let metadata =
        (!metadata.as_object().is_some_and(serde_json::Map::is_empty)).then_some(metadata);
    let metadata = metadata.as_ref();

    if let Some((input, request)) = document_source(id) {
        if from.is_some() {
            return Err(
                "--from scopes the search for a local session; a Simple document \
                 is its own input and takes --with only"
                    .to_string(),
            );
        }
        let target = with.ok_or_else(|| {
            "a Simple document has no harness of its own to resume; \
             pass --with <harness> (e.g. --with claude_code)"
                .to_string()
        })?;
        let resume = wants_resume(target, out.is_some(), no_resume);
        return continue_document(
            &input,
            request.as_ref(),
            Some(target),
            out.map(PathBuf::as_path),
            resume,
            metadata,
        );
    }

    if let Some(source) = from {
        ensure_resumable_source(source, with.unwrap_or(source))?;
    }
    if let Some((source_harness, loaded)) = load_direct_remote(id, from) {
        let target = with.unwrap_or(source_harness);
        ensure_resumable_source(source_harness, target)?;
        let (common, request) = loaded?;
        return continue_loaded_remote(
            common,
            source_harness,
            target,
            request.as_ref(),
            out.map(PathBuf::as_path),
            wants_resume(target, out.is_some(), no_resume),
            metadata,
        );
    }
    let sessions = discover_with_spinner(from)?;
    let (src, request) = match fragment::parse_ref(id) {
        (_, Some(_)) if find_exact(&sessions, from, id).is_some() => (id, None),
        parsed => parsed,
    };
    let found = find_session(&sessions, from, src)?;

    match found {
        Some(found) => {
            let target = with.unwrap_or(found.harness);
            continue_session(
                found,
                with,
                request.as_ref(),
                out.map(PathBuf::as_path),
                wants_resume(target, out.is_some(), no_resume),
                metadata,
            )
        }
        None if matches!(from, None | Some(HarnessId::Amp)) && is_amp_thread_id(src) => {
            let target = with.unwrap_or(HarnessId::Amp);
            continue_amp_server_thread(
                src,
                with,
                request.as_ref(),
                out.map(PathBuf::as_path),
                wants_resume(target, out.is_some(), no_resume),
                metadata,
            )
        }
        None => Err(match from {
            Some(h) => format!("no {h} session matches `{src}` (try `{} list`)", program()),
            None if src.contains(['/', '\\']) => format!(
                "no local session matches `{src}`, and no such file exists \
                 (a Simple document must be an existing file, or `-` for stdin)"
            ),
            None => format!(
                "no local session matches `{src}` (try `{} list`)",
                program()
            ),
        }),
    }
}

fn wants_resume(target: HarnessId, has_out: bool, no_resume: bool) -> bool {
    target != HarnessId::GrokBot && !has_out && !no_resume
}

fn parse_metadata_specs(specs: &[String]) -> Result<serde_json::Value, String> {
    let mut map = serde_json::Map::new();
    for spec in specs {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            let value: serde_json::Value =
                serde_json::from_str(trimmed).map_err(|e| format!("--metadata JSON: {e}"))?;
            let Some(obj) = value.as_object() else {
                return Err("--metadata JSON must be an object".to_string());
            };
            for (k, v) in obj {
                map.insert(k.clone(), v.clone());
            }
        } else if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            if key.is_empty() {
                return Err(format!(
                    "--metadata expects key=value or a JSON object, got `{spec}`"
                ));
            }
            map.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        } else {
            return Err(format!(
                "--metadata expects key=value or a JSON object, got `{spec}`"
            ));
        }
    }
    Ok(serde_json::Value::Object(map))
}

enum DocInput {
    Stdin,
    File(PathBuf),
}

fn document_source(input: &str) -> Option<(DocInput, Option<fragment::SpanReq>)> {
    if input == "-" {
        return Some((DocInput::Stdin, None));
    }
    if readable_document(input) {
        return Some((DocInput::File(PathBuf::from(input)), None));
    }
    let (src, request) = fragment::parse_ref(input);
    if src == "-" {
        return Some((DocInput::Stdin, request));
    }
    if readable_document(src) {
        return Some((DocInput::File(PathBuf::from(src)), request));
    }
    None
}

fn readable_document(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir())
}

fn continue_document(
    input: &DocInput,
    span_req: Option<&fragment::SpanReq>,
    with: Option<HarnessId>,
    out: Option<&std::path::Path>,
    resume: bool,
    metadata: Option<&serde_json::Value>,
) -> Result<ExitCode, String> {
    let target = with.ok_or_else(|| {
        "a Simple document has no harness of its own to resume; \
         pass --with <harness> (e.g. --with claude_code)"
            .to_string()
    })?;
    let text = match input {
        DocInput::Stdin => {
            let mut buffer = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
                .map_err(|e| format!("reading stdin: {e}"))?;
            buffer
        }
        DocInput::File(path) => {
            std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?
        }
    };
    let origin = match input {
        DocInput::Stdin => None,
        DocInput::File(path) => Some(path.as_path()).filter(|p| p.is_file()),
    };
    let common = document_to_common(&text, origin)?;

    let mut copy = match span_req {
        Some(req) => fragment::sliced(&common, req)?,
        None => common,
    };
    fresh_identity(&mut copy, target, out);
    if copy.meta.id.is_empty() {
        copy.meta.id = uuid::Uuid::new_v4().to_string();
    }
    stamp_live_cwd(&mut copy, out);
    let resume_id = write_and_report(HarnessId::Simple, target, &copy, out, metadata)?;
    let stdin_tty = matches!(input, DocInput::Stdin);
    launch_via(
        target,
        &resume_id,
        copy.meta.cwd.as_deref(),
        resume,
        stdin_tty,
        &[],
    )
}

fn document_to_common(
    text: &str,
    origin: Option<&std::path::Path>,
) -> Result<Transcript<Common>, String> {
    let native = simple::Simple::from_text(text).map_err(|e| e.to_string())?;
    let mut common = simple::Simple::to_common(&native).map_err(|e| e.to_string())?;
    if common.meta.id.is_empty()
        && let Some(stem) = origin.and_then(|p| p.file_stem())
    {
        common.meta.id = stem.to_string_lossy().into_owned();
    }
    Ok(common)
}

#[cfg(test)]
mod document_tests {
    use super::{DocInput, document_source, document_to_common};

    #[test]
    fn dash_is_stdin_and_session_references_are_not_documents() {
        assert!(matches!(
            document_source("-"),
            Some((DocInput::Stdin, None))
        ));
        assert!(matches!(
            document_source("-#1-3"),
            Some((DocInput::Stdin, Some(_)))
        ));
        assert!(document_source("a57bc87d").is_none());
        assert!(document_source("Fix the parser").is_none());
        assert!(document_source("./no/such/file.json").is_none());
    }

    #[test]
    fn an_existing_file_wins_over_the_range_interpretation() {
        let dir = tempfile::tempdir().unwrap();
        let hashed = dir.path().join("notes#5.json");
        std::fs::write(&hashed, "{}").unwrap();
        assert!(matches!(
            document_source(hashed.to_str().unwrap()),
            Some((DocInput::File(p), None)) if p == hashed
        ));

        let plain = dir.path().join("run.json");
        std::fs::write(&plain, "{}").unwrap();
        let ranged = format!("{}#1-2", plain.display());
        assert!(matches!(
            document_source(&ranged),
            Some((DocInput::File(p), Some(_))) if p == plain
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_a_document_like_process_substitution_provides() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fd-like");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(matches!(
            document_source(fifo.to_str().unwrap()),
            Some((DocInput::File(p), None)) if p == fifo
        ));
        assert!(document_source(dir.path().to_str().unwrap()).is_none());
    }

    #[test]
    fn an_empty_document_id_falls_back_to_the_file_stem() {
        let text = r#"{"messages": [{"role": "user", "content": "hi"}]}"#;
        let from_file = document_to_common(
            text,
            Some(std::path::Path::new("/anywhere/dropped-here.json")),
        )
        .unwrap();
        assert_eq!(from_file.meta.id, "dropped-here");
        assert_eq!(document_to_common(text, None).unwrap().meta.id, "");
    }
}

fn is_amp_thread_id(id: &str) -> bool {
    id.strip_prefix("T-").is_some_and(|rest| {
        rest.len() >= 8 && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn load_amp_server_thread(id: &str) -> Result<Transcript<Common>, String> {
    eprintln!(
        "not on disk; fetching: {}",
        style::dim(&format!("amp threads export {id}"), style::enabled_err())
    );
    let output = std::process::Command::new("amp")
        .args(["threads", "export", id])
        .output()
        .map_err(|e| format!("running `amp threads export {id}`: {e} (is amp on PATH?)"))?;
    if !output.status.success() {
        return Err(format!(
            "`amp threads export {id}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let native = amp::Amp::from_text(&text).map_err(|e| e.to_string())?;
    amp::Amp::to_common(&native).map_err(|e| e.to_string())
}

fn continue_amp_server_thread(
    id: &str,
    with: Option<HarnessId>,
    span_req: Option<&fragment::SpanReq>,
    out: Option<&std::path::Path>,
    resume: bool,
    metadata: Option<&serde_json::Value>,
) -> Result<ExitCode, String> {
    let common = load_amp_server_thread(id)?;

    let target = with.unwrap_or(HarnessId::Amp);
    let resume_id = match (span_req, target == HarnessId::Amp && out.is_none()) {
        (None, true) => id.to_string(),
        (None, false) => {
            let mut copy = common.clone();
            fresh_identity(&mut copy, target, out);
            stamp_live_cwd(&mut copy, out);
            write_and_report(HarnessId::Amp, target, &copy, out, metadata)?
        }
        (Some(req), _) => {
            let mut copy = fragment::sliced(&common, req)?;
            fresh_identity(&mut copy, target, out);
            stamp_live_cwd(&mut copy, out);
            write_and_report(HarnessId::Amp, target, &copy, out, metadata)?
        }
    };
    launch(target, &resume_id, common.meta.cwd.as_deref(), resume)
}

fn continue_session(
    found: &local::Session,
    with: Option<HarnessId>,
    span_req: Option<&fragment::SpanReq>,
    out: Option<&std::path::Path>,
    resume: bool,
    metadata: Option<&serde_json::Value>,
) -> Result<ExitCode, String> {
    let target = with.unwrap_or(found.harness);
    let resume_id = prepared_resume_id(found, with, span_req, out, metadata)?;
    launch(target, &resume_id, found.meta.cwd.as_deref(), resume)
}

fn prepared_resume_id(
    found: &local::Session,
    with: Option<HarnessId>,
    span_req: Option<&fragment::SpanReq>,
    out: Option<&std::path::Path>,
    metadata: Option<&serde_json::Value>,
) -> Result<String, String> {
    let target = with.unwrap_or(found.harness);
    ensure_resumable_source(found.harness, target)?;
    let in_place = span_req.is_none() && target == found.harness && out.is_none();

    Ok(match (span_req, in_place) {
        (None, true) => found.meta.id.clone(),
        (None, false) => {
            let mut common = found.read().map_err(|e| e.to_string())?;
            fresh_identity(&mut common, target, out);
            stamp_live_cwd(&mut common, out);
            write_and_report(found.harness, target, &common, out, metadata)?
        }
        (Some(req), _) => {
            let common = found.read().map_err(|e| e.to_string())?;
            let mut copy = fragment::sliced(&common, req)?;
            fresh_identity(&mut copy, target, out);
            stamp_live_cwd(&mut copy, out);
            write_and_report(found.harness, target, &copy, out, metadata)?
        }
    })
}

fn continue_loaded_remote(
    common: Transcript<Common>,
    source: HarnessId,
    target: HarnessId,
    span_req: Option<&fragment::SpanReq>,
    out: Option<&std::path::Path>,
    resume: bool,
    metadata: Option<&serde_json::Value>,
) -> Result<ExitCode, String> {
    let cwd = common.meta.cwd.clone();
    let mut copy = match span_req {
        Some(request) => fragment::sliced(&common, request)?,
        None => common,
    };
    fresh_identity(&mut copy, target, out);
    stamp_live_cwd(&mut copy, out);
    let resume_id = write_and_report(source, target, &copy, out, metadata)?;
    launch(target, &resume_id, cwd.as_deref(), resume)
}

fn ensure_crop_target(target: HarnessId) -> Result<(), String> {
    if matches!(
        target,
        HarnessId::CoworkRemote
            | HarnessId::ClaudeChat
            | HarnessId::ChatGpt
            | HarnessId::Hermes
            | HarnessId::Amp
            | HarnessId::Simple
    ) {
        Err(format!(
            "{target} cannot store cropped sessions; pass --with <writable harness>"
        ))
    } else {
        Ok(())
    }
}

fn ensure_resumable_source(source: HarnessId, target: HarnessId) -> Result<(), String> {
    if source == HarnessId::CoworkRemote && target == HarnessId::CoworkRemote {
        Err("cloud Cowork is pull-only; choose another --with harness".into())
    } else if source == HarnessId::ClaudeChat && target == HarnessId::ClaudeChat {
        Err(
            "Claude Chat is pull-only: choose another --with harness; seam never continues conversations in Claude"
                .to_string(),
        )
    } else if source == HarnessId::ChatGpt && target == HarnessId::ChatGpt {
        Err(
            "ChatGPT is pull-only: choose another --with harness; seam never continues conversations in ChatGPT"
                .to_string(),
        )
    } else {
        Ok(())
    }
}

fn fresh_identity(
    common: &mut Transcript<Common>,
    target: HarnessId,
    out: Option<&std::path::Path>,
) {
    if out.is_some() {
        return;
    }
    common.meta.id = match target {
        HarnessId::Codex => uuid::Uuid::now_v7().to_string(),
        _ => uuid::Uuid::new_v4().to_string(),
    };
    common.meta.timestamp = chrono::Utc::now();
}

fn stamp_live_cwd(common: &mut Transcript<Common>, out: Option<&std::path::Path>) {
    if out.is_some() {
        return;
    }
    let unavailable = common
        .meta
        .cwd
        .as_deref()
        .is_none_or(|c| c.is_empty() || !std::path::Path::new(c).is_dir());
    if unavailable && let Ok(current) = std::env::current_dir() {
        common.meta.cwd = Some(current.to_string_lossy().into_owned());
    }
}

fn write_and_report(
    source: HarnessId,
    target: HarnessId,
    common: &Transcript<Common>,
    out: Option<&std::path::Path>,
    metadata: Option<&serde_json::Value>,
) -> Result<String, String> {
    let foreign;
    let native_copy = source != target
        && matches!(
            target,
            HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::OpenCode
        );
    let common = if native_copy {
        let mut copy = common.clone();
        copy.shed_source_provenance();
        if matches!(target, HarnessId::ClaudeCode | HarnessId::OpenCode) {
            copy.split_patch_calls();
        }
        if matches!(target, HarnessId::ClaudeCode | HarnessId::Codex) {
            copy.directory_reads_as_listings();
        }
        if target == HarnessId::ClaudeCode {
            claude_code::adopt_foreign_calls(&mut copy);
        }
        if out.is_none() {
            copy.meta.cli_version = installed_version(target)?;
        }
        foreign = copy;
        &foreign
    } else {
        common
    };
    let written = local::write_with(
        target,
        common,
        local::WriteOpts {
            root: out,
            metadata,
            startup_instructions: native_copy && out.is_none(),
        },
    )
    .map_err(|e| e.to_string())?;
    let on = style::enabled();
    println!(
        "{} → {}  {}",
        style::harness(source, 0, on),
        style::harness(target, 0, on),
        style::dim(written.location.trim_matches('"'), on)
    );
    Ok(written.id)
}

fn installed_version(target: HarnessId) -> Result<Option<String>, String> {
    if !matches!(target, HarnessId::ClaudeCode | HarnessId::Codex) {
        return Ok(None);
    }
    let (bin, _) = local::resume_command(target, "");
    let text = output(&bin, &["--version"])?;
    let line = text.trim();
    let (version, shape) = if target == HarnessId::ClaudeCode {
        (
            line.strip_suffix(" (Claude Code)"),
            "<version> (Claude Code)",
        )
    } else {
        (line.strip_prefix("codex-cli "), "codex-cli <version>")
    };
    version
        .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()) && !v.contains(char::is_whitespace))
        .map(|v| Some(v.to_string()))
        .ok_or_else(|| format!("`{bin} --version` printed `{line}`, not `{shape}`"))
}

pub(crate) fn output<S: AsRef<str>>(bin: &str, args: &[S]) -> Result<String, String> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let shown = format!("{bin} {}", args.join(" "));
    let out = seam_lib::harness::with_cmd_shim(bin, |program| {
        std::process::Command::new(program)
            .args(&args)
            .stdin(std::process::Stdio::null())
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

fn launch(
    target: HarnessId,
    resume_id: &str,
    cwd: Option<&str>,
    resume: bool,
) -> Result<ExitCode, String> {
    launch_via(target, resume_id, cwd, resume, false, &[])
}

fn launch_via(
    target: HarnessId,
    resume_id: &str,
    cwd: Option<&str>,
    resume: bool,
    stdin_tty: bool,
    extra: &[String],
) -> Result<ExitCode, String> {
    if target == HarnessId::GrokBot {
        let _ = seam_lib::harness::grok_bot::open_in_ui(resume_id);
        return Ok(ExitCode::SUCCESS);
    }
    let (bin, mut args) = local::resume_command(target, resume_id);
    args.extend_from_slice(extra);
    if !resume {
        return print_resume_command(&bin, &args);
    }
    let stdin = if stdin_tty {
        let Some(tty) = tty_stdin() else {
            eprintln!("stdin carried the session document and no terminal is available");
            return print_resume_command(&bin, &args);
        };
        Some(tty)
    } else if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        real_tty()
    } else {
        None
    };
    let workdir = resume_workdir(cwd);
    let shown = style::scrub(
        &std::iter::once(&bin)
            .chain(&args)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" "),
    );
    match &workdir {
        Some(dir) => eprintln!(
            "resuming: {shown} {}",
            style::dim(&format!("(in {})", dir.display()), style::enabled_err())
        ),
        None => eprintln!("resuming: {shown}"),
    }
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        std::thread::sleep(std::time::Duration::from_millis(600));
    }
    handoff(&bin, &args, workdir.as_deref(), stdin)
}

#[allow(clippy::unnecessary_wraps)]
fn print_resume_command(bin: &str, args: &[String]) -> Result<ExitCode, String> {
    println!(
        "  resume with: {}",
        style::scrub(&format!("{} {}", bin, args.join(" ")))
    );
    Ok(ExitCode::SUCCESS)
}

fn resume_workdir(cwd: Option<&str>) -> Option<PathBuf> {
    cwd.filter(|c| !c.is_empty()).and_then(|c| {
        let dir = PathBuf::from(c);
        if dir.is_dir() {
            Some(dir)
        } else {
            eprintln!(
                "warning: session cwd `{}` no longer exists; resuming from the current directory",
                style::scrub(c)
            );
            None
        }
    })
}

fn discover_with_spinner(from: Option<HarnessId>) -> Result<Vec<local::Session>, String> {
    let spinner = spin::Spinner::start("searching local sessions…");
    let sessions = if matches!(
        from,
        Some(HarnessId::ClaudeChat | HarnessId::CoworkRemote | HarnessId::ChatGpt)
    ) {
        let harness = from.unwrap_or(HarnessId::ClaudeChat);
        spinner.set(format!("reading {harness}…"));
        local::discover_harness(harness).map_err(|error| error.to_string())?
    } else {
        local::discover_with(|harness, count| {
            spinner.set(format!("scanning {harness}… ({count} found)"));
        })
    };
    spinner.finish();
    Ok(sessions)
}

#[cfg(unix)]
fn handoff(
    bin: &str,
    args: &[String],
    workdir: Option<&std::path::Path>,
    stdin: Option<std::fs::File>,
) -> Result<ExitCode, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    if let Some(dir) = workdir {
        cmd.current_dir(dir);
    }
    if let Some(stdin) = stdin {
        cmd.stdin(stdin);
    }
    let e = cmd.exec();
    Err(format!("failed to launch `{bin}`: {e} (is it on PATH?)"))
}

#[cfg(unix)]
fn tty_stdin() -> Option<std::fs::File> {
    real_tty().or_else(|| open_tty_rw(std::path::Path::new("/dev/tty")))
}

#[cfg(unix)]
fn real_tty() -> Option<std::fs::File> {
    resolved_tty_path().as_deref().and_then(open_tty_rw)
}

#[cfg(unix)]
fn open_tty_rw(path: &std::path::Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok()
}

#[cfg(windows)]
fn tty_stdin() -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
        .ok()
}

#[cfg(windows)]
fn real_tty() -> Option<std::fs::File> {
    None
}

#[cfg(unix)]
fn resolved_tty_path() -> Option<PathBuf> {
    use std::io::IsTerminal;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let stream_rdev = |fd: i32, terminal: bool| {
        terminal
            .then(|| std::fs::metadata(format!("/dev/fd/{fd}")).ok())
            .flatten()
            .map(|m| m.rdev())
    };
    let rdev = stream_rdev(2, std::io::stderr().is_terminal())
        .or_else(|| stream_rdev(1, std::io::stdout().is_terminal()))?;

    for dir in ["/dev/pts", "/dev"] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.file_type().is_char_device()
                && meta.rdev() == rdev
                && entry.path() != std::path::Path::new("/dev/tty")
            {
                return Some(entry.path());
            }
        }
    }
    None
}

#[cfg(not(unix))]
fn handoff(
    bin: &str,
    args: &[String],
    workdir: Option<&std::path::Path>,
    stdin: Option<std::fs::File>,
) -> Result<ExitCode, String> {
    let retry_stdin = stdin.as_ref().and_then(|f| f.try_clone().ok());
    let mut stdins = [stdin, retry_stdin].into_iter();
    let status = seam_lib::harness::with_cmd_shim(bin, |program| {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        if let Some(dir) = workdir {
            cmd.current_dir(dir);
        }
        if let Some(stdin) = stdins.next().flatten() {
            cmd.stdin(stdin);
        }
        cmd.status()
    })
    .map_err(|e| format!("failed to launch `{bin}`: {e} (is it on PATH?)"))?;
    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::SUCCESS,
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

mod spin {
    use std::io::{IsTerminal, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    pub struct Spinner {
        running: Arc<AtomicBool>,
        label: Arc<Mutex<String>>,
        handle: Option<JoinHandle<()>>,
        active: bool,
    }

    impl Spinner {
        pub fn start(initial: &str) -> Self {
            let active = std::io::stderr().is_terminal();
            let running = Arc::new(AtomicBool::new(true));
            let label = Arc::new(Mutex::new(initial.to_string()));
            let handle = active.then(|| {
                let (running, label) = (running.clone(), label.clone());
                thread::spawn(move || {
                    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let mut err = std::io::stderr();
                    let mut i = 0;
                    while running.load(Ordering::Relaxed) {
                        let text = label.lock().map(|g| g.clone()).unwrap_or_default();
                        let _ = write!(err, "\r\x1b[2K{} {text}", FRAMES[i % FRAMES.len()]);
                        let _ = err.flush();
                        i += 1;
                        thread::sleep(Duration::from_millis(80));
                    }
                })
            });
            Self {
                running,
                label,
                handle,
                active,
            }
        }

        pub fn set(&self, text: String) {
            if self.active
                && let Ok(mut g) = self.label.lock()
            {
                *g = text;
            }
        }

        pub fn finish(self) {
            self.running.store(false, Ordering::Relaxed);
            if let Some(h) = self.handle {
                let _ = h.join();
            }
            if self.active {
                let mut err = std::io::stderr();
                let _ = write!(err, "\r\x1b[2K");
                let _ = err.flush();
            }
        }
    }
}

pub use query::{Sessions, build_index, doc_key};

mod query {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use seam_lib::search::{Case, DocKey, Extracted, Found, Index, Origin, Query, Scan};
    use seam_lib::{Common, HarnessId, Transcript, local};

    use super::cache::Cache;

    pub type Sessions = HashMap<DocKey, local::Session>;

    #[must_use]
    pub fn doc_key(session: &local::Session) -> DocKey {
        DocKey {
            harness: session.harness,
            id: session.meta.id.clone(),
            source: Some(session.location()),
        }
    }

    pub(super) struct Scope<'a> {
        pub from: Option<HarnessId>,
        pub cwd: Option<&'a Path>,
        pub git_branch: Option<&'a str>,
        pub model: Option<&'a str>,
        pub since: Option<chrono::DateTime<chrono::Utc>>,
        pub until: Option<chrono::DateTime<chrono::Utc>>,
    }

    impl Scope<'_> {
        fn holds(&self, session: &local::Session) -> bool {
            if !super::selected(session, self.from, self.cwd) {
                return false;
            }
            if let Some(branch) = self.git_branch
                && session.meta.git_branch.as_deref() != Some(branch)
            {
                return false;
            }
            if let Some(model) = self.model
                && !session
                    .meta
                    .model
                    .as_deref()
                    .is_some_and(|m| m.to_lowercase().contains(&model.to_lowercase()))
            {
                return false;
            }
            if let Some(since) = self.since
                && session.meta.timestamp < since
            {
                return false;
            }
            if let Some(until) = self.until
                && session.meta.timestamp > until
            {
                return false;
            }
            true
        }
    }

    pub(super) struct Job<'a> {
        pub scope: Scope<'a>,
        pub cache: Option<&'a Path>,
        pub workers: usize,
        pub cancelled: &'a (dyn Fn() -> bool + Sync),
    }

    pub(super) fn every_core() -> usize {
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
    }

    #[cfg(feature = "mcp")]
    pub(super) fn half_the_cores() -> usize {
        (every_core() / 2).max(1)
    }

    pub(super) fn user_query(pattern: &str, tool_output: bool) -> Query {
        let mut q = Query::substring(pattern);
        q.case = Case::Insensitive;
        if tool_output {
            q.origins = Origin::ALL.to_vec();
        }
        q
    }

    pub(super) fn one_shot_query(pattern: &str, tool_output: bool) -> Query {
        let mut q = user_query(pattern, tool_output);
        q.limit = Some(20);
        q.hits_per_doc = Some(3);
        q
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn cmd_query(
        pattern: Option<String>,
        tool_output: bool,
        with: Option<HarnessId>,
        from: Option<HarnessId>,
        cwd: Option<&Path>,
        git_branch: Option<&str>,
        model: Option<&str>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        until: Option<chrono::DateTime<chrono::Utc>>,
        cache: Option<&Path>,
    ) -> Result<std::process::ExitCode, String> {
        if let Some(pattern) = pattern {
            let job = Job {
                scope: Scope {
                    from,
                    cwd,
                    git_branch,
                    model,
                    since,
                    until,
                },
                cache,
                workers: every_core(),
                cancelled: &|| false,
            };
            let found = find(&job, &one_shot_query(&pattern, tool_output))?;
            if with.is_some() {
                eprintln!("warning: --with ignored with a pattern");
            }
            one_shot(&found, &pattern);
            return Ok(std::process::ExitCode::SUCCESS);
        }
        let (index, sessions) = build_index(from, cwd, git_branch, model, since, until, cache)?;
        match tui::pick(&index, tool_output)? {
            None => Ok(std::process::ExitCode::SUCCESS),
            Some(key) => {
                let session = sessions
                    .get(&key)
                    .ok_or("internal error: picked session not found")?;
                drop(index);
                super::continue_session(
                    session,
                    with,
                    None,
                    None,
                    with != Some(HarnessId::GrokBot),
                    None,
                )
            }
        }
    }

    /// # Errors
    /// Returns an error when an explicitly selected live store cannot be
    /// discovered or read.
    #[allow(clippy::too_many_arguments)]
    pub fn build_index(
        from: Option<HarnessId>,
        cwd: Option<&Path>,
        git_branch: Option<&str>,
        model: Option<&str>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        until: Option<chrono::DateTime<chrono::Utc>>,
        cache: Option<&Path>,
    ) -> Result<(Index, Sessions), String> {
        let job = Job {
            scope: Scope {
                from,
                cwd,
                git_branch,
                model,
                since,
                until,
            },
            cache,
            workers: every_core(),
            cancelled: &|| false,
        };
        let mut arrived = Vec::new();
        let read = read_sessions(
            &job,
            "indexing…",
            || (),
            |(), doc| doc,
            |n, doc| arrived.push((n, doc)),
        )?;
        arrived.sort_unstable_by_key(|&(n, _)| n);
        let mut read: Vec<Option<local::Session>> = read.into_iter().map(Some).collect();
        let mut index = Index::new();
        let mut sessions = Sessions::new();
        for (n, doc) in arrived {
            if let Some(session) = read[n].take() {
                sessions.insert(doc_key(&session), session);
            }
            index.insert_extracted(doc);
        }
        Ok((index, sessions))
    }

    pub(super) fn find(job: &Job<'_>, query: &Query) -> Result<Vec<Found>, String> {
        let mut best = Best::new(query.limit);
        read_sessions(
            job,
            "searching…",
            || Scan::new(query),
            |scan, doc| scan.search(&doc),
            |n, found| {
                if let Some(found) = found {
                    best.push(n, found);
                }
            },
        )?;
        Ok(best.finish())
    }

    struct Best {
        limit: Option<usize>,
        found: Vec<(usize, Found)>,
    }

    impl Best {
        fn new(limit: Option<usize>) -> Best {
            Best {
                limit,
                found: Vec::new(),
            }
        }

        fn push(&mut self, n: usize, found: Found) {
            self.found.push((n, found));
            if let Some(limit) = self.limit
                && self.found.len() >= limit.saturating_mul(2).max(16)
            {
                self.rank();
            }
        }

        fn rank(&mut self) {
            self.found.sort_unstable_by(|(a_at, a), (b_at, b)| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| b.meta.timestamp.cmp(&a.meta.timestamp))
                    .then_with(|| a_at.cmp(b_at))
            });
            if let Some(limit) = self.limit {
                self.found.truncate(limit);
            }
        }

        fn finish(mut self) -> Vec<Found> {
            self.rank();
            self.found.into_iter().map(|(_, found)| found).collect()
        }
    }

    fn read_sessions<S, T: Send>(
        job: &Job<'_>,
        label: &str,
        state: impl Fn() -> S + Sync,
        each: impl Fn(&mut S, Extracted) -> T + Sync,
        mut arrive: impl FnMut(usize, T),
    ) -> Result<Vec<local::Session>, String> {
        let found = super::discover_with_spinner(job.scope.from)?;
        let spinner = super::spin::Spinner::start(label);
        let cache = job.cache.and_then(|path| match Cache::open(path) {
            Ok(cache) => Some(Mutex::new(cache)),
            Err(e) => {
                eprintln!("warning: search cache unavailable ({e}); indexing without it");
                None
            }
        });
        let live: HashSet<DocKey> = if cache.is_some() {
            found.iter().map(doc_key).collect()
        } else {
            HashSet::new()
        };
        let sessions: Vec<local::Session> = found
            .into_iter()
            .filter(|session| job.scope.holds(session))
            .collect();
        let total = sessions.len();
        let keys: Vec<DocKey> = sessions.iter().map(doc_key).collect();
        let cursors = cache
            .as_ref()
            .map(|_| local::fingerprints(&sessions))
            .unwrap_or_default();

        let mut arrived = 0;
        Pass {
            keys: &keys,
            cursors: &cursors,
            read: &|n| sessions[n].read().ok(),
            cache: cache.as_ref(),
            workers: job.workers,
            cancelled: job.cancelled,
        }
        .run(state, each, |n, out| {
            if arrived % 32 == 0 {
                spinner.set(format!("{label} ({arrived}/{total})"));
            }
            arrived += 1;
            arrive(n, out);
        });
        let cancelled = (job.cancelled)();
        if let Some(cache) = cache.as_ref().filter(|_| !cancelled)
            && let Err(e) = lock(cache).retain(&live)
        {
            eprintln!("warning: search cache not updated: {e}");
        }
        spinner.finish();
        if cancelled {
            return Err("cancelled before every session was read".to_string());
        }
        Ok(sessions)
    }

    const BATCH_ROWS: usize = 64;
    const BATCH_BYTES: usize = 32 * 1024 * 1024;

    struct Pass<'a> {
        keys: &'a [DocKey],
        cursors: &'a [String],
        read: &'a (dyn Fn(usize) -> Option<Transcript<Common>> + Sync),
        cache: Option<&'a Mutex<Cache>>,
        workers: usize,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    }

    impl Pass<'_> {
        fn run<S, T: Send>(
            &self,
            state: impl Fn() -> S + Sync,
            each: impl Fn(&mut S, Extracted) -> T + Sync,
            mut arrive: impl FnMut(usize, T),
        ) {
            let next = AtomicUsize::new(0);
            let (tx, rx) = std::sync::mpsc::sync_channel(self.workers.max(1) * 2);
            std::thread::scope(|scope| {
                for _ in 0..self.workers.max(1).min(self.keys.len()) {
                    let tx = tx.clone();
                    let (next, state, each) = (&next, &state, &each);
                    scope.spawn(move || {
                        let mut state = state();
                        while !(self.cancelled)() {
                            let n = next.fetch_add(1, Ordering::Relaxed);
                            if n >= self.keys.len() {
                                break;
                            }
                            let Some((doc, row)) = self.extract(n) else {
                                continue;
                            };
                            let _ = tx.send((n, row, each(&mut state, doc)));
                        }
                    });
                }
                drop(tx);
                let mut rows: Vec<(usize, Vec<u8>)> = Vec::new();
                let mut bytes = 0;
                let mut caching = true;
                for (n, row, out) in rx {
                    if let Some(row) = row.filter(|_| caching) {
                        bytes += row.len();
                        rows.push((n, row));
                        if rows.len() >= BATCH_ROWS || bytes >= BATCH_BYTES {
                            caching = self.store(&mut rows);
                            bytes = 0;
                        }
                    }
                    arrive(n, out);
                }
                self.store(&mut rows);
            });
        }

        fn extract(&self, n: usize) -> Option<(Extracted, Option<Vec<u8>>)> {
            let key = &self.keys[n];
            let cached = self
                .cache
                .and_then(|cache| lock(cache).get_raw(key, self.cursor(n)));
            if let Some(doc) = cached.and_then(|bytes| serde_json::from_slice(&bytes).ok()) {
                return Some((doc, None));
            }
            let doc = Extracted::new(key.clone(), &(self.read)(n)?);
            let row = self.cache.and_then(|_| serde_json::to_vec(&doc).ok());
            Some((doc, row))
        }

        fn cursor(&self, n: usize) -> &str {
            self.cursors.get(n).map_or("", String::as_str)
        }

        fn store(&self, rows: &mut Vec<(usize, Vec<u8>)>) -> bool {
            let Some(cache) = self.cache.filter(|_| !rows.is_empty()) else {
                return true;
            };
            let written = lock(cache).put_raw(
                rows.iter()
                    .map(|(n, row)| (&self.keys[*n], self.cursor(*n), row.as_slice())),
            );
            rows.clear();
            match written {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("warning: search cache not updated: {e}");
                    false
                }
            }
        }
    }

    fn lock(cache: &Mutex<Cache>) -> MutexGuard<'_, Cache> {
        cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn one_shot(matches: &[Found], pattern: &str) {
        use std::io::{IsTerminal, Write};
        if matches.is_empty() {
            println!("no matches for `{pattern}`");
        } else {
            let color = std::io::stdout().is_terminal();
            let mut out = std::io::stdout().lock();
            for m in matches {
                if writeln!(out, "{}", doc_line(m, color)).is_err() {
                    return;
                }
                for hit in &m.hits {
                    let line = format!(
                        "  [{:>11}] {}",
                        origin_label(hit.origin),
                        highlight(&hit.line, &hit.highlights, 120, color)
                    );
                    if writeln!(out, "{line}").is_err() {
                        return;
                    }
                }
            }
        }
    }

    pub(super) fn origin_label(origin: Origin) -> &'static str {
        match origin {
            Origin::User => "user",
            Origin::Assistant => "assistant",
            Origin::Thinking => "thinking",
            Origin::ToolUse => "tool_use",
            Origin::ToolResult => "tool_result",
            Origin::Meta => "meta",
        }
    }

    fn doc_line(m: &Found, color: bool) -> String {
        let label = m
            .meta
            .title
            .clone()
            .or_else(|| m.meta.cwd.as_deref().map(basename))
            .unwrap_or_default();
        let date = m.meta.timestamp.format("%Y-%m-%d %H:%M");
        format!(
            "{}  {}  {}  {}",
            crate::style::harness(m.key.harness, 0, color),
            crate::style::dim(&crate::style::scrub(&m.key.id), color),
            crate::style::dim(&date.to_string(), color),
            crate::style::scrub(&label)
        )
    }

    pub(super) fn basename(path: &str) -> String {
        std::path::Path::new(path)
            .file_name()
            .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
    }

    pub(super) fn highlight(
        line: &str,
        spans: &[std::ops::Range<u32>],
        width: usize,
        color: bool,
    ) -> String {
        let mut out = String::new();
        let mut in_span = false;
        for (i, ch) in line.chars().take(width).enumerate() {
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            let now = spans.iter().any(|s| s.contains(&i));
            if color && now != in_span {
                out.push_str(if now { "\x1b[1;31m" } else { "\x1b[0m" });
                in_span = now;
            }
            out.push(if ch.is_control() { ' ' } else { ch });
        }
        if color && in_span {
            out.push_str("\x1b[0m");
        }
        if line.chars().count() > width {
            out.push('…');
        }
        out
    }

    #[cfg(unix)]
    mod tui {
        use std::collections::VecDeque;
        use std::io::{IsTerminal, Read, Write};
        use std::process::{Command, Stdio};

        use seam_lib::search::{DocKey, DocMatch, Hit, Index};
        use terminal_size::{Height, Width};

        struct Term {
            saved: String,
        }

        impl Term {
            fn enter() -> Result<Term, String> {
                let saved = stty(&["-g"])?.trim().to_string();
                stty(&["raw", "-echo", "min", "0", "time", "1"])?;
                print!("\x1b[?1049h\x1b[?25l");
                let _ = std::io::stdout().flush();
                Ok(Term { saved })
            }
        }

        fn term_size() -> (usize, usize) {
            terminal_size::terminal_size().map_or((24, 80), |(Width(cols), Height(rows))| {
                (usize::from(rows), usize::from(cols))
            })
        }

        impl Drop for Term {
            fn drop(&mut self) {
                print!("\x1b[?25h\x1b[?1049l");
                let _ = std::io::stdout().flush();
                let _ = stty(&[&self.saved]);
            }
        }

        fn stty(args: &[&str]) -> Result<String, String> {
            let out = Command::new("stty")
                .args(args)
                .stdin(Stdio::inherit())
                .output()
                .map_err(|e| format!("stty: {e}"))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            } else {
                Err(format!(
                    "stty {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        }

        #[derive(Clone, Copy)]
        enum Key {
            Char(char),
            Backspace,
            Clear,
            Up,
            Down,
            Enter,
            Cancel,
            None,
        }

        pub(super) fn pick(index: &Index, tool_output: bool) -> Result<Option<DocKey>, String> {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                Err("interactive query needs a terminal (pass a pattern instead)".into())
            } else {
                let term = Term::enter()?;
                let mut input = String::new();
                let mut selected = 0usize;
                let mut stdin = Input::new(std::io::stdin().lock());
                let (mut rows, mut cols) = term_size();
                let mut results = query(index, &input, rows, tool_output);
                let mut pending = None;
                render(&input, &results, selected, index.len(), rows, cols);

                let picked = 'ui: loop {
                    let key = pending.take().map_or_else(|| read_key(&mut stdin), Ok)?;
                    match key {
                        Key::None => {}
                        Key::Char(_) | Key::Backspace | Key::Clear => {
                            apply_edit(&mut input, key);
                            pending = drain_edits(&mut stdin, &mut input)?;
                            selected = 0;
                            render_input(&input);
                            (rows, cols) = term_size();
                            results = query(index, &input, rows, tool_output);
                            render(&input, &results, selected, index.len(), rows, cols);
                        }
                        Key::Up | Key::Down => {
                            move_selection(&mut selected, key, results.len());
                            pending = drain_navigation(&mut stdin, &mut selected, results.len())?;

                            let (new_rows, new_cols) = term_size();
                            if new_rows != rows {
                                results = query(index, &input, new_rows, tool_output);
                                selected = selected.min(results.len().saturating_sub(1));
                            }
                            (rows, cols) = (new_rows, new_cols);
                            render(&input, &results, selected, index.len(), rows, cols);
                        }
                        Key::Enter => {
                            if let Some(key) = results.key(selected) {
                                break 'ui Some(key.clone());
                            }
                        }
                        Key::Cancel => break 'ui None,
                    }
                };
                drop(term);
                Ok(picked)
            }
        }

        struct Results<'a> {
            docs: Vec<DocMatch<'a>>,
            rows: Vec<ResultRow>,
            searching: bool,
        }

        #[derive(Clone, Copy)]
        struct ResultRow {
            doc: usize,
            hit: Option<usize>,
        }

        impl<'a> Results<'a> {
            fn len(&self) -> usize {
                self.rows.len()
            }

            fn key(&self, row: usize) -> Option<&DocKey> {
                self.rows
                    .get(row)
                    .and_then(|row| self.docs.get(row.doc))
                    .map(|doc| doc.key)
            }

            fn get(&self, row: usize) -> Option<(&DocMatch<'a>, Option<&Hit>)> {
                let row = self.rows.get(row)?;
                let doc = self.docs.get(row.doc)?;
                Some((doc, row.hit.and_then(|hit| doc.hits.get(hit))))
            }
        }

        fn query<'a>(index: &'a Index, input: &str, rows: usize, tool_output: bool) -> Results<'a> {
            let visible = rows.saturating_sub(2).max(1);
            let searching = !input.trim().is_empty();
            let mut q = super::user_query(input, tool_output);
            q.limit = Some(visible);
            q.hits_per_doc = searching.then_some(visible);
            let docs = index.query(&q);

            let mut result_rows = if searching {
                docs.iter()
                    .enumerate()
                    .flat_map(|(doc, result)| {
                        (0..result.hits.len()).map(move |hit| ResultRow {
                            doc,
                            hit: Some(hit),
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                (0..docs.len())
                    .map(|doc| ResultRow { doc, hit: None })
                    .collect()
            };

            if searching {
                result_rows.sort_by(|a, b| {
                    let a_score = a.hit.map_or(0, |hit| docs[a.doc].hits[hit].score);
                    let b_score = b.hit.map_or(0, |hit| docs[b.doc].hits[hit].score);
                    b_score
                        .cmp(&a_score)
                        .then_with(|| a.doc.cmp(&b.doc))
                        .then_with(|| a.hit.cmp(&b.hit))
                });
                result_rows.truncate(visible);
            }

            Results {
                docs,
                rows: result_rows,
                searching,
            }
        }

        fn move_selection(selected: &mut usize, key: Key, len: usize) {
            match key {
                Key::Up => *selected = selected.saturating_sub(1),
                Key::Down => {
                    *selected = selected.saturating_add(1).min(len.saturating_sub(1));
                }
                _ => {}
            }
        }

        fn apply_edit(input: &mut String, key: Key) {
            match key {
                Key::Char(c) => input.push(c),
                Key::Backspace => {
                    input.pop();
                }
                Key::Clear => input.clear(),
                _ => {}
            }
        }

        fn drain_edits(
            stdin: &mut Input<impl Read>,
            input: &mut String,
        ) -> Result<Option<Key>, String> {
            while stdin.has_buffered() {
                let key = read_key(stdin)?;
                match key {
                    Key::Char(_) | Key::Backspace | Key::Clear => apply_edit(input, key),
                    Key::None => {}
                    other => return Ok(Some(other)),
                }
            }
            Ok(None)
        }

        fn render_input(input: &str) {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            let _ = write!(out, "\x1b[H\x1b[2K\x1b[1m>\x1b[0m {input}\x1b[7m \x1b[0m");
            let _ = out.flush();
        }

        fn drain_navigation(
            stdin: &mut Input<impl Read>,
            selected: &mut usize,
            len: usize,
        ) -> Result<Option<Key>, String> {
            while stdin.has_buffered() {
                let key = read_key(stdin)?;
                match key {
                    Key::Up | Key::Down => move_selection(selected, key, len),
                    Key::None => {}
                    other => return Ok(Some(other)),
                }
            }
            Ok(None)
        }

        fn render(
            input: &str,
            results: &Results<'_>,
            selected: usize,
            total: usize,
            rows: usize,
            cols: usize,
        ) {
            use std::fmt::Write as _;
            let count = if results.len() >= rows.saturating_sub(2) {
                format!("{}+", results.len())
            } else {
                results.len().to_string()
            };
            let summary = if results.searching {
                format!("{count} matches")
            } else {
                format!("{count}/{total}")
            };
            let mut frame = String::from("\x1b[H\x1b[2J");
            let _ = write!(
                frame,
                "\x1b[1m>\x1b[0m {input}\x1b[7m \x1b[0m\r\n\x1b[2m  {summary}\x1b[0m"
            );
            for i in 0..results.len().min(rows.saturating_sub(2)) {
                let Some((doc, hit)) = results.get(i) else {
                    continue;
                };
                let line = row(doc, hit, cols.saturating_sub(2));
                if i == selected {
                    let pad =
                        " ".repeat(cols.saturating_sub(2).saturating_sub(visible_width(&line)));
                    let line = line.replace("\x1b[0m", "\x1b[0m\x1b[4m");
                    let _ = write!(frame, "\r\n\x1b[4m▌{line}{pad}\x1b[0m");
                } else {
                    let _ = write!(frame, "\r\n {line}");
                }
            }
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(frame.as_bytes());
            let _ = out.flush();
        }

        fn row(m: &DocMatch<'_>, hit: Option<&Hit>, cols: usize) -> String {
            let label = m
                .meta
                .title
                .clone()
                .or_else(|| m.meta.cwd.as_deref().map(super::basename))
                .unwrap_or_default();
            let head = format!(
                "{} \x1b[2m{} {:<8}\x1b[0m {:<24} ",
                crate::style::harness(m.key.harness, 11, true),
                m.meta.timestamp.format("%m-%d %H:%M"),
                truncate_chars(&crate::style::scrub(&m.key.id), 8),
                truncate_chars(&crate::style::scrub(&label), 24),
            );
            let room = cols.saturating_sub(58);
            let preview = hit.map_or_else(String::new, |hit| {
                format!(
                    "\x1b[2m{:>11}\x1b[0m {}",
                    super::origin_label(hit.origin),
                    super::highlight(&hit.line, &hit.highlights, room.saturating_sub(12), true)
                )
            });
            format!("{head}{preview}")
        }

        fn visible_width(s: &str) -> usize {
            let mut in_escape = false;
            s.chars()
                .filter(|&c| match (in_escape, c) {
                    (false, '\x1b') => {
                        in_escape = true;
                        false
                    }
                    (false, _) => true,
                    (true, 'm') => {
                        in_escape = false;
                        false
                    }
                    (true, _) => false,
                })
                .count()
        }

        fn truncate_chars(s: &str, max: usize) -> String {
            if s.chars().count() <= max {
                s.to_string()
            } else {
                let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
                t.push('…');
                t
            }
        }

        #[allow(clippy::match_same_arms)]
        fn read_key(stdin: &mut Input<impl Read>) -> Result<Key, String> {
            let key = match stdin.read_byte()? {
                None => Key::None,
                Some(0x03) => Key::Cancel,
                Some(0x0a | 0x0d) => Key::Enter,
                Some(0x7f | 0x08) => Key::Backspace,
                Some(0x15) => Key::Clear,
                Some(0x0e) => Key::Down,
                Some(0x10) => Key::Up,
                Some(0x1b) => match stdin.read_byte()? {
                    Some(b'[') => match stdin.read_byte()? {
                        Some(b'A') => Key::Up,
                        Some(b'B') => Key::Down,
                        Some(_) | None => Key::None,
                    },
                    None => Key::Cancel,
                    Some(_) => Key::None,
                },
                Some(b) if (0x20..0x7f).contains(&b) => Key::Char(b as char),
                Some(b) if b >= 0xc2 => utf8_tail(stdin, b)?,
                Some(_) => Key::None,
            };
            Ok(key)
        }

        fn utf8_tail(stdin: &mut Input<impl Read>, lead: u8) -> Result<Key, String> {
            let len = match lead {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let tail: Option<Vec<u8>> = (1..len)
                .map(|_| stdin.read_byte())
                .collect::<Result<_, _>>()?;
            Ok(tail
                .map(|rest| std::iter::once(lead).chain(rest).collect())
                .and_then(|buf| String::from_utf8(buf).ok())
                .and_then(|s| s.chars().next())
                .map_or(Key::None, Key::Char))
        }

        struct Input<R> {
            inner: R,
            buffered: VecDeque<u8>,
        }

        impl<R: Read> Input<R> {
            fn new(inner: R) -> Self {
                Self {
                    inner,
                    buffered: VecDeque::new(),
                }
            }

            fn has_buffered(&self) -> bool {
                !self.buffered.is_empty()
            }

            fn read_byte(&mut self) -> Result<Option<u8>, String> {
                if let Some(byte) = self.buffered.pop_front() {
                    return Ok(Some(byte));
                }

                let mut chunk = [0u8; 4096];
                match self.inner.read(&mut chunk) {
                    Ok(0) => Ok(None),
                    Ok(read) => {
                        self.buffered.extend(&chunk[1..read]);
                        Ok(Some(chunk[0]))
                    }
                    Err(e) => Err(format!("reading stdin: {e}")),
                }
            }
        }

        #[cfg(test)]
        mod tests {
            use super::{
                Input, Key, apply_edit, drain_edits, drain_navigation, move_selection, read_key,
            };

            #[test]
            fn queued_navigation_is_applied_before_one_render() {
                let bytes = b"\x1b[B\x1b[B\x1b[B\x1b[B\x1b[Bx";
                let mut input = Input::new(&bytes[..]);
                let first = read_key(&mut input).unwrap();
                let mut selected = 0;
                move_selection(&mut selected, first, 20);

                let pending = drain_navigation(&mut input, &mut selected, 20).unwrap();

                assert_eq!(selected, 5);
                assert!(matches!(pending, Some(Key::Char('x'))));
            }

            #[test]
            fn a_burst_of_typing_costs_one_search() {
                let bytes = b"needle";
                let mut input = Input::new(&bytes[..]);
                let first = read_key(&mut input).unwrap();
                let mut typed = String::new();
                apply_edit(&mut typed, first);

                let pending = drain_edits(&mut input, &mut typed).unwrap();

                assert_eq!(typed, "needle");
                assert!(pending.is_none());
            }

            #[test]
            fn draining_a_burst_stops_at_the_first_non_edit_key() {
                let bytes = b"ab\x7f\r";
                let mut input = Input::new(&bytes[..]);
                let first = read_key(&mut input).unwrap();
                let mut typed = String::new();
                apply_edit(&mut typed, first);

                let pending = drain_edits(&mut input, &mut typed).unwrap();

                assert_eq!(typed, "a");
                assert!(matches!(pending, Some(Key::Enter)));
            }

            #[test]
            fn batched_navigation_preserves_boundary_order() {
                let bytes = b"\x1b[A\x1b[B";
                let mut input = Input::new(&bytes[..]);
                let first = read_key(&mut input).unwrap();
                let mut selected = 0;
                move_selection(&mut selected, first, 20);

                let pending = drain_navigation(&mut input, &mut selected, 20).unwrap();

                assert_eq!(selected, 1);
                assert!(pending.is_none());
            }
        }
    }

    #[cfg(not(unix))]
    mod tui {
        use seam_lib::search::{DocKey, Index};

        pub(super) fn pick(_: &Index, _: bool) -> Result<Option<DocKey>, String> {
            Err("the interactive picker is unix-only; pass a pattern instead".into())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use chrono::{TimeZone, Utc};
        use seam_lib::common::{Block, Message, Meta, Role, ToolOutput};
        use seam_lib::search::{Case, DocKey, Hit, Index, Mode, Origin, Query, Scan};
        use seam_lib::{Common, HarnessId, Transcript};

        use super::{Best, Pass, one_shot_query, user_query};
        use crate::cache::Cache;

        #[test]
        fn patterns_are_literal_and_case_insensitive() {
            for tool_output in [false, true] {
                let q = user_query("Cargo build", tool_output);
                assert_eq!(q.mode, Mode::Substring);
                assert_eq!(q.case, Case::Insensitive);
                assert_eq!(q.pattern, "Cargo build");
            }
        }

        #[test]
        fn tool_output_flag_only_widens_the_origins() {
            assert_eq!(user_query("x", false).origins, Origin::DEFAULT.to_vec());
            assert_eq!(user_query("x", true).origins, Origin::ALL.to_vec());
            let (mut narrow, wide) = (user_query("x", false), user_query("x", true));
            narrow.origins = wide.origins.clone();
            assert_eq!(narrow, wide);
        }

        #[test]
        fn text_only_in_tool_output_is_found_with_the_flag() {
            let at = chrono::DateTime::UNIX_EPOCH;
            let message = |role, content| Message {
                role,
                content,
                timestamp: at,
                model: None,
                stop_reason: None,
                usage: None,
            };
            let meta = Meta {
                id: "s1".to_string(),
                timestamp: at,
                cwd: None,
                git_branch: None,
                title: None,
                cli_version: None,
                model: None,
                lineage: None,
            };
            let transcript = Transcript::new(
                meta,
                vec![
                    message(
                        Role::User,
                        vec![Block::Text {
                            text: "run the build".to_string(),
                        }],
                    ),
                    message(
                        Role::User,
                        vec![Block::ToolResult {
                            tool_use_id: "t1".to_string(),
                            content: ToolOutput::Text(
                                "compiling\nerror: Linker_Fault in libfoo.a".to_string(),
                            ),
                            is_error: true,
                        }],
                    ),
                ],
            );
            let mut index = Index::new();
            let key = DocKey {
                harness: HarnessId::ClaudeCode,
                id: "s1".to_string(),
                source: None,
            };
            index.insert(key, &transcript);

            assert!(index.query(&user_query("linker_fault", false)).is_empty());
            let found = index.query(&user_query("linker_fault", true));
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].hits.len(), 1);
            assert_eq!(found[0].hits[0].origin, Origin::ToolResult);
            assert_eq!(found[0].hits[0].line, "error: Linker_Fault in libfoo.a");
        }

        fn corpus() -> Vec<(DocKey, Transcript<Common>)> {
            const SAID: [&str; 5] = [
                "needle",
                "there is a needle in here\nand a second needle\nNEEDLE, a third\nneedle four",
                "xneedlex",
                "nothing of the kind",
                "the Needle",
            ];
            (0..150)
                .map(|n: u32| {
                    let at = Utc
                        .timestamp_opt(1_780_000_000 + i64::from(n % 7) * 100, 0)
                        .single()
                        .unwrap_or_default();
                    let meta = Meta {
                        id: format!("s{n}"),
                        timestamp: at,
                        cwd: Some("/work/app".to_string()),
                        git_branch: None,
                        title: Some(format!("session {n}")),
                        cli_version: None,
                        model: None,
                        lineage: None,
                    };
                    let said = Message {
                        role: Role::User,
                        content: vec![Block::Text {
                            text: SAID[n as usize % SAID.len()].to_string(),
                        }],
                        timestamp: at,
                        model: None,
                        stop_reason: None,
                        usage: None,
                    };
                    let key = DocKey {
                        harness: HarnessId::Codex,
                        id: format!("s{n}"),
                        source: Some(format!("/sessions/s{n}.jsonl")),
                    };
                    (key, Transcript::new(meta, vec![said]))
                })
                .collect()
        }

        fn found(pass: &Pass<'_>, query: &Query) -> Vec<(DocKey, u32, Vec<Hit>)> {
            let mut best = Best::new(query.limit);
            pass.run(
                || Scan::new(query),
                |scan, doc| scan.search(&doc),
                |n, found| {
                    if let Some(found) = found {
                        best.push(n, found);
                    }
                },
            );
            best.finish()
                .into_iter()
                .map(|found| (found.key, found.score, found.hits))
                .collect()
        }

        #[test]
        fn a_search_returns_what_an_index_of_the_same_sessions_would() {
            let corpus = corpus();
            let keys: Vec<DocKey> = corpus.iter().map(|(key, _)| key.clone()).collect();
            let mut index = Index::new();
            for (key, transcript) in &corpus {
                index.insert(key.clone(), transcript);
            }
            let pass = Pass {
                keys: &keys,
                cursors: &[],
                read: &|n| Some(corpus[n].1.clone()),
                cache: None,
                workers: 4,
                cancelled: &|| false,
            };

            let mut few = one_shot_query("needle", false);
            few.limit = Some(5);
            let mut newest = user_query("  ", false);
            newest.limit = Some(3);
            for query in [
                one_shot_query("needle", false),
                few,
                user_query("needle", false),
                newest,
            ] {
                let indexed: Vec<_> = index
                    .query(&query)
                    .into_iter()
                    .map(|m| (m.key.clone(), m.score, m.hits))
                    .collect();
                assert!(!indexed.is_empty(), "{query:?} matches something");
                assert_eq!(found(&pass, &query), indexed, "{query:?}");
            }
        }

        #[test]
        fn a_second_search_parses_only_the_sessions_that_changed() {
            let dir = tempfile::tempdir().unwrap();
            let cache = Mutex::new(Cache::open(&dir.path().join("cache.sqlite")).unwrap());
            let corpus = corpus();
            let keys: Vec<DocKey> = corpus.iter().map(|(key, _)| key.clone()).collect();
            let mut cursors: Vec<String> = (0..corpus.len()).map(|n| format!("{n}:1")).collect();
            let parsed = AtomicUsize::new(0);
            let query = one_shot_query("needle", false);
            let search = |cursors: &[String]| {
                let pass = Pass {
                    keys: &keys,
                    cursors,
                    read: &|n| {
                        parsed.fetch_add(1, Ordering::Relaxed);
                        Some(corpus[n].1.clone())
                    },
                    cache: Some(&cache),
                    workers: 3,
                    cancelled: &|| false,
                };
                found(&pass, &query)
            };

            let first = search(&cursors);
            assert_eq!(parsed.swap(0, Ordering::Relaxed), corpus.len());

            let second = search(&cursors);
            assert_eq!(parsed.swap(0, Ordering::Relaxed), 0, "all from the cache");
            assert_eq!(second, first);

            cursors[7] = "7:2".to_string();
            assert_eq!(search(&cursors), first);
            assert_eq!(parsed.load(Ordering::Relaxed), 1, "only the changed one");
        }

        #[test]
        fn a_cancelled_search_starts_no_further_session() {
            let corpus = corpus();
            let keys: Vec<DocKey> = corpus.iter().map(|(key, _)| key.clone()).collect();
            let read = AtomicUsize::new(0);
            let mut arrived = 0;
            Pass {
                keys: &keys,
                cursors: &[],
                read: &|n| {
                    read.fetch_add(1, Ordering::Relaxed);
                    Some(corpus[n].1.clone())
                },
                cache: None,
                workers: 1,
                cancelled: &|| read.load(Ordering::Relaxed) >= 3,
            }
            .run(|| (), |(), doc| drop(doc), |_, ()| arrived += 1);
            assert_eq!(arrived, 3);
        }
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::parse_metadata_specs;

    #[test]
    fn merges_key_value_and_json_left_to_right() {
        let specs = vec![
            "name=First".into(),
            r#"{"name":"Second","description":"d","extra":true}"#.into(),
            "description=overridden".into(),
        ];
        let v = parse_metadata_specs(&specs).unwrap();
        assert_eq!(v["name"], "Second");
        assert_eq!(v["description"], "overridden");
        assert_eq!(v["extra"], true);
    }

    #[test]
    fn rejects_non_object_json() {
        let err = parse_metadata_specs(&[r#""just a string""#.into()]).unwrap_err();
        assert!(err.contains("key=value") || err.contains("JSON"), "{err}");
    }
}
