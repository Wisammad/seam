#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! `continue` into another harness, run through the real `seam` binary
//! against a synthetic Claude Code store in a temp home.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ID: &str = "22222222-aaaa-4aaa-8aaa-000000000001";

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
        let user = format!(
            r#"{{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"{ID}","cwd":"{cwd}","timestamp":"2026-01-02T03:04:01.000Z","message":{{"role":"user","content":"hello"}}}}"#
        );
        let reply = format!(
            r#"{{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"{ID}","cwd":"{cwd}","timestamp":"2026-01-02T03:04:02.000Z","message":{{"role":"assistant","model":"claude-opus-5-5","content":[{{"type":"thinking","thinking":"PLAIN-REASONING","signature":"sig"}},{{"type":"text","text":"hi"}}]}}}}"#
        );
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
        let out = cmd
            .args(args)
            .args(["--from", "claude-code", "--no-resume"])
            .output()
            .unwrap();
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
    let (ok, out) = env.run(&["continue", &format!("{ID}#1-2")], &[]);
    assert!(ok, "{out}");
}

#[test]
fn a_copy_into_pi_keeps_its_reasoning() {
    let env = Env::new();
    let (ok, out) = env.run(&["continue", ID, "--with", "pi"], &[]);
    assert!(ok, "{out}");
    assert!(written_text(&env.dir("pi")).contains("PLAIN-REASONING"));
}

#[cfg(unix)]
#[test]
fn the_version_stamp_asks_the_binary_the_resume_command_names() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new();
    let bin = env.dir("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("fake-codex");
    fs::write(&fake, "#!/bin/sh\necho 'codex-cli 9.9.9'\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let template = format!("{} resume {{id}}", fake.display());
    let (ok, out) = env.run(
        &["continue", ID, "--with", "codex"],
        &[("TRANSCRIPT_CODEX_RESUME_CMD", &template)],
    );
    assert!(ok, "{out}");
    assert!(
        written_text(&env.dir("codex")).contains(r#""cli_version":"9.9.9""#),
        "{out}"
    );
}
