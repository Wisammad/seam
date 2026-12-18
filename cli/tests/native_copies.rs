#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! `continue` into another harness, run through the real `seam` binary
//! against a synthetic Claude Code store in a temp home.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::RwLock;

const ID: &str = "22222222-aaaa-4aaa-8aaa-000000000001";

/// A child forked while a fake CLI is open for writing keeps it open until
/// the child runs its own program, and running the fake meanwhile fails with
/// "Text file busy". Writing a fake excludes spawning, and `spawn` returns
/// only once the child runs its program.
static SPAWN: RwLock<()> = RwLock::new(());

struct Env {
    home: tempfile::TempDir,
}

impl Env {
    /// A two-message Claude Code session whose reply carries reasoning,
    /// recorded in the project directory `project`.
    fn new() -> Self {
        let env = Self {
            home: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(env.project()).unwrap();
        let cwd = env.project().display().to_string();
        let folder = env.home.path().join(".claude/projects/p");
        fs::create_dir_all(&folder).unwrap();
        let user = serde_json::json!({
            "type": "user", "uuid": "u1", "parentUuid": null, "sessionId": ID, "cwd": cwd,
            "timestamp": "2026-01-02T03:04:01.000Z",
            "message": {"role": "user", "content": "hello"},
        });
        let reply = serde_json::json!({
            "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": ID, "cwd": cwd,
            "timestamp": "2026-01-02T03:04:02.000Z",
            "message": {"role": "assistant", "model": "claude-opus-5-5", "content": [
                {"type": "thinking", "thinking": "PLAIN-REASONING", "signature": "sig"},
                {"type": "text", "text": "hi"},
            ]},
        });
        fs::write(
            folder.join(format!("{ID}.jsonl")),
            format!("{user}\n{reply}\n"),
        )
        .unwrap();
        env
    }

    fn project(&self) -> PathBuf {
        self.home.path().join("project")
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> (bool, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_seam"));
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env("CODEX_HOME", self.dir("codex"))
            .env("PI_CODING_AGENT_DIR", self.dir("pi"));
        for var in [
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "OPENCODE_DB",
            "HERMES_HOME",
            "FX_HOME",
            "GROK_HOME",
            "COWORK_SESSIONS_DIR",
            "AMP_THREADS_DIR",
            "CURSOR_DESKTOP_USER_DIR",
            "TXCRIPT_GROK_BOT_ROOT",
        ] {
            cmd.env(var, self.dir("empty"));
        }
        for (key, value) in extra {
            cmd.env(key, value);
        }
        let child = {
            let _spawning = SPAWN.read().unwrap();
            cmd.args(args)
                .arg("--no-resume")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn written_text(dir: &Path) -> String {
    files_under(dir)
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect()
}

#[test]
fn a_range_copy_within_claude_code_ignores_instruction_files_it_does_not_rebuild() {
    let env = Env::new();
    fs::write(env.project().join("CLAUDE.local.md"), "local rules\n").unwrap();
    let (ok, out) = env.run(
        &["continue", &format!("{ID}#1-2"), "--from", "claude-code"],
        &[],
    );
    assert!(ok, "{out}");
}

#[test]
fn a_copy_into_pi_keeps_its_reasoning() {
    let env = Env::new();
    let (ok, out) = env.run(
        &["continue", ID, "--from", "claude-code", "--with", "pi"],
        &[],
    );
    assert!(ok, "{out}");
    assert!(written_text(&env.dir("pi")).contains("PLAIN-REASONING"));
}

/// A fake CLI in `bin` running the shell `script`; returns the
/// `TRANSCRIPT_<HARNESS>_RESUME_CMD` that names it with `args`.
#[cfg(unix)]
fn fake_cli(env: &Env, name: &str, script: &str, args: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = env.dir("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join(name);
    let _writing = SPAWN.write().unwrap();
    fs::write(&fake, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    format!("{} {args}", fake.display())
}

#[cfg(unix)]
#[test]
fn the_version_stamp_asks_the_binary_the_resume_command_names() {
    let env = Env::new();
    let template = fake_cli(
        &env,
        "fake-codex",
        "[ \"$*\" = --version ] && echo 'codex-cli 9.9.9'",
        "resume {id}",
    );
    let (ok, out) = env.run(
        &["continue", ID, "--from", "claude-code", "--with", "codex"],
        &[("TRANSCRIPT_CODEX_RESUME_CMD", &template)],
    );
    assert!(ok, "{out}");
    assert!(
        written_text(&env.dir("codex")).contains(r#""cli_version":"9.9.9""#),
        "{out}"
    );
}

#[cfg(unix)]
#[test]
fn a_copy_into_claude_code_records_its_startup_instructions_after_the_first_prompt() {
    let env = Env::new();
    fs::write(
        env.home.path().join(".claude/CLAUDE.md"),
        "USER-RULES<!-- private -->\n",
    )
    .unwrap();
    fs::write(env.project().join("CLAUDE.md"), "PROJECT-RULES\n").unwrap();
    let doc = env.dir("run.json");
    fs::write(
        &doc,
        serde_json::json!({
            "id": "simple-run",
            "cwd": env.project().display().to_string(),
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
            ],
        })
        .to_string(),
    )
    .unwrap();
    let template = fake_cli(
        &env,
        "fake-claude",
        "echo '2.1.351 (Claude Code)'",
        "--resume {id}",
    );
    let (ok, out) = env.run(
        &[
            "continue",
            &doc.display().to_string(),
            "--with",
            "claude_code",
        ],
        &[("TRANSCRIPT_CLAUDE_CODE_RESUME_CMD", &template)],
    );
    assert!(ok, "{out}");

    let written: String = files_under(&env.home.path().join(".claude/projects"))
        .iter()
        .filter(|p| !p.ends_with(format!("p/{ID}.jsonl")))
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    let records: Vec<serde_json::Value> = written
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["user", "attachment", "assistant"]);
    let (prompt, attachment, reply) = (&records[0], &records[1], &records[2]);
    assert_eq!(attachment["parentUuid"], prompt["uuid"]);
    assert_eq!(reply["parentUuid"], attachment["uuid"]);
    let files = attachment["attachment"]["files"].as_array().unwrap();
    let contents: Vec<&str> = files
        .iter()
        .map(|f| f["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, ["USER-RULES", "PROJECT-RULES"]);
}

#[cfg(unix)]
#[test]
fn a_copy_into_opencode_takes_the_model_its_project_configures() {
    let env = Env::new();
    let script = "case \"$1 $2\" in\n\
        \"--version \") echo 'opencode v2.1.4' ;;\n\
        \"debug config\") printf '[{\"type\":\"document\",\"path\":\"c\",\"info\":{\"model\":\"p/%s\"}}]' \"$(basename \"$PWD\")\" ;;\n\
        \"session import\") for last; do :; done; cp \"$last\" \"$IMPORTED\"; echo 'Imported session: ses_fake' ;;\n\
        *) exit 1 ;;\n\
        esac";
    fake_cli(&env, "opencode", script, "");
    let bin = env.dir("bin");
    let imported = env.dir("imported.json");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let (ok, out) = env.run(
        &[
            "continue",
            ID,
            "--from",
            "claude-code",
            "--with",
            "opencode",
        ],
        &[
            ("PATH", &path),
            ("IMPORTED", &imported.display().to_string()),
        ],
    );
    assert!(ok, "{out}");
    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&imported).unwrap()).unwrap();
    assert_eq!(doc["info"]["model"]["id"], "project");
    let replies: Vec<_> = doc["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["type"] == "assistant")
        .collect();
    assert_ne!(replies.len(), 0);
    assert!(
        replies.iter().all(|m| m["model"]["id"] == "project"),
        "{replies:?}"
    );
}

#[test]
fn bare_seam_without_a_terminal_names_the_command_to_use() {
    let child = {
        let _spawning = SPAWN.read().unwrap();
        Command::new(env!("CARGO_BIN_EXE_seam"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("continue <id> --with <harness>"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_copy_into_opencode_imports_with_a_given_model_over_any_configured_one() {
    let env = Env::new();
    let script = "case \"$1 $2\" in\n\
        \"--version \") echo 'opencode v2.1.4' ;;\n\
        \"debug config\") echo \"$CONFIG\" ;;\n\
        \"session import\") for last; do :; done; cp \"$last\" \"$IMPORTED\"; echo 'Imported session: ses_fake' ;;\n\
        *) exit 1 ;;\n\
        esac";
    fake_cli(&env, "opencode", script, "");
    let imported = env.dir("imported.json");
    let path = format!("{}:/usr/bin:/bin", env.dir("bin").display());
    let configured = r#"[{"type":"document","path":"c","info":{"model":"other/configured#low"}}]"#;
    for config in ["[]", configured] {
        let (ok, out) = env.run(
            &[
                "continue",
                ID,
                "--from",
                "claude-code",
                "--with",
                "opencode",
                "--metadata",
                r#"{"model":{"id":"m","providerID":"p","variant":"high"}}"#,
            ],
            &[
                ("PATH", &path),
                ("CONFIG", config),
                ("IMPORTED", &imported.display().to_string()),
                ("XDG_STATE_HOME", &env.dir("state").display().to_string()),
            ],
        );
        assert!(ok, "{out}");
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&imported).unwrap()).unwrap();
        assert_eq!(
            doc["info"]["model"],
            serde_json::json!({"id": "m", "providerID": "p", "variant": "high"}),
            "{config}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_copy_into_opencode_that_fails_before_import_writes_no_attachments() {
    let env = Env::new();
    let script = "[ \"$*\" = --version ] && echo \"$VERSION\" && exit 0\n\
        [ \"$1 $2\" = \"debug config\" ] && echo '[]' && exit 0\n\
        exit 1";
    fake_cli(&env, "opencode", script, "");
    let doc = env.dir("doc.json");
    fs::write(
        &doc,
        r#"{"messages":[
            {"role":"user","content":[{"type":"artifact","artifact":{"id":"a1","name":"notes.txt","source":{"type":"text","text":"hi"}}}]},
            {"role":"assistant","content":"ok"}]}"#,
    )
    .unwrap();
    let db = env.dir("oc").join("opencode.db");
    let path = format!("{}:/usr/bin:/bin", env.dir("bin").display());
    let picked = r#"{"model":{"id":"m","providerID":"p"}}"#;
    for (version, metadata, error) in [
        ("opencode v2.1.4", r#"{"model":"p/m"}"#, "invalid type"),
        ("opencode v2.1.4", "{}", "no model to import with"),
        ("1.19.6", picked, "needs OpenCode 2.x"),
    ] {
        let (ok, out) = env.run(
            &[
                "continue",
                &doc.display().to_string(),
                "--with",
                "opencode",
                "--metadata",
                metadata,
            ],
            &[
                ("PATH", &path),
                ("VERSION", version),
                ("OPENCODE_DB", &db.display().to_string()),
                ("XDG_STATE_HOME", &env.dir("state").display().to_string()),
            ],
        );
        assert!(!ok, "{out}");
        assert!(out.contains(error), "{out}");
        assert!(!env.dir("oc").join("txcript-artifacts").exists(), "{out}");
    }
}

#[cfg(unix)]
#[test]
fn a_copy_into_opencode_1_x_names_the_version_it_needs() {
    let env = Env::new();
    fake_cli(
        &env,
        "opencode",
        "[ \"$*\" = --version ] && echo 1.19.6 && exit 0; touch \"$RAN\"; exit 1",
        "",
    );
    let ran = env.dir("ran");
    let path = format!("{}:/usr/bin:/bin", env.dir("bin").display());
    let picked = r#"{"model":{"id":"m","providerID":"p"}}"#;
    for given in [&[][..], &["--metadata", picked][..]] {
        let args = [
            &[
                "continue",
                ID,
                "--from",
                "claude-code",
                "--with",
                "opencode",
            ][..],
            given,
        ]
        .concat();
        let (ok, out) = env.run(
            &args,
            &[("PATH", &path), ("RAN", &ran.display().to_string())],
        );
        assert!(!ok, "{out}");
        assert!(out.contains("needs OpenCode 2.x"), "{out}");
        assert!(out.contains("`1.19.6`"), "{out}");
        assert!(!ran.exists(), "{out}");
    }
}

#[cfg(unix)]
#[test]
fn a_wrapper_version_is_not_stamped() {
    let env = Env::new();
    let template = fake_cli(
        &env,
        "fake-env",
        "echo 'env (GNU coreutils) 9.1'",
        "codex resume {id}",
    );
    let (ok, out) = env.run(
        &["continue", ID, "--from", "claude-code", "--with", "codex"],
        &[("TRANSCRIPT_CODEX_RESUME_CMD", &template)],
    );
    assert!(!ok, "{out}");
    assert!(out.contains("not `codex-cli <version>`"), "{out}");
    assert_eq!(files_under(&env.dir("codex")), Vec::<PathBuf>::new());
}

#[cfg(unix)]
#[test]
fn a_version_command_that_fails_stamps_nothing() {
    let env = Env::new();
    let template = fake_cli(
        &env,
        "fake-codex",
        "echo 'codex-cli 9.9.9'; exit 3",
        "resume {id}",
    );
    let (ok, out) = env.run(
        &["continue", ID, "--from", "claude-code", "--with", "codex"],
        &[("TRANSCRIPT_CODEX_RESUME_CMD", &template)],
    );
    assert!(!ok, "{out}");
    assert!(out.contains("--version` failed"), "{out}");
    assert_eq!(files_under(&env.dir("codex")), Vec::<PathBuf>::new());
}
