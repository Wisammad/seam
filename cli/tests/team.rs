#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! `share`, `shared` and `take` through the real `seam` binary, against a
//! temp repository, a local bare `origin` and a teammate's clone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Env {
    root: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let env = Self { root };
        fs::create_dir_all(env.path("home")).unwrap();
        env.git(&env.path("."), &["init", "-q", "--bare", "origin.git"]);
        env.git(&env.path("."), &["init", "-q", "work"]);
        let work = env.path("work");
        fs::create_dir_all(work.join("sub")).unwrap();
        fs::write(work.join("a.txt"), "one\n").unwrap();
        fs::write(work.join(".gitignore"), "secret.env\n").unwrap();
        env.git(&work, &["add", "."]);
        env.git(&work, &["commit", "-q", "-m", "init"]);
        env.git(
            &work,
            &[
                "remote",
                "add",
                "origin",
                env.path("origin.git").to_str().unwrap(),
            ],
        );
        env.git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        env.git(&env.path("."), &["clone", "-q", "origin.git", "mate"]);
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(dir)
            .env("HOME", self.path("home"))
            .env("CLAUDE_CONFIG_DIR", self.path("home/.claude"))
            .env("GIT_AUTHOR_NAME", "Ann")
            .env("GIT_AUTHOR_EMAIL", "ann@example.com")
            .env("GIT_COMMITTER_NAME", "Ann")
            .env("GIT_COMMITTER_EMAIL", "ann@example.com");
        cmd
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.command("git", dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn seam(&self, dir: &Path, args: &[&str]) -> (bool, String) {
        let out = self
            .command(env!("CARGO_BIN_EXE_seam"), dir)
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn session(&self, cwd: &Path) -> PathBuf {
        let file = self.path("home/chat.json");
        let doc = serde_json::json!({
            "id": "s1", "cwd": cwd, "title": "Fix the bug",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi there"},
            ],
        });
        fs::write(&file, doc.to_string()).unwrap();
        file
    }
}

fn share_id(out: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix("shared as branch seam/"))
        .unwrap_or_else(|| panic!("no branch line in {out}"))
        .to_string()
}

#[test]
fn share_snapshots_the_work_tree_and_take_restores_it() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(work.join("sub/new.txt"), "fresh\n").unwrap();
    fs::write(work.join("secret.env"), "KEY=1\n").unwrap();
    let before = env.git(&work, &["status", "--porcelain=v2", "--branch"]);
    let file = env.session(&work.join("sub"));

    let (ok, out) = env.seam(
        &work,
        &["share", file.to_str().unwrap(), "--note", "try this"],
    );
    assert!(ok, "{out}");
    let id = share_id(&out);
    assert!(out.contains(&format!("seam take {id} --with")), "{out}");
    assert!(!out.contains("github.com"), "{out}");
    assert_eq!(
        env.git(&work, &["status", "--porcelain=v2", "--branch"]),
        before
    );
    assert_eq!(env.git(&work, &["diff", "--cached", "--name-only"]), "");

    let (ok, out) = env.seam(&env.path("mate"), &["shared"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(&id) && out.contains("Ann") && out.contains("try this"),
        "{out}"
    );

    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "claude_code", "--no-resume"],
    );
    assert!(ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert_eq!(
        fs::read_to_string(tree.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(
        fs::read_to_string(tree.join("sub/new.txt")).unwrap(),
        "fresh\n"
    );
    assert!(!tree.join("secret.env").exists());
    assert!(!tree.join(".seam").exists());
    assert!(
        env.git(&tree, &["branch", "--show-current"])
            .contains(&format!("seam/{id}"))
    );
    let sessions = fs::read_dir(env.path("home/.claude/projects"))
        .unwrap()
        .count();
    assert_eq!(sessions, 1);

    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "claude_code", "--no-resume"],
    );
    assert!(!ok && out.contains("already exists"), "{out}");
}

#[test]
fn share_outside_a_git_repository_fails() {
    let env = Env::new();
    let plain = env.path("plain");
    fs::create_dir_all(&plain).unwrap();
    let file = env.session(&plain);
    let (ok, out) = env.seam(&plain, &["share", file.to_str().unwrap()]);
    assert!(!ok && out.contains("not inside a git work tree"), "{out}");
}

#[test]
fn take_of_an_unknown_id_fails() {
    let env = Env::new();
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", "deadbeef", "--with", "claude_code", "--no-resume"],
    );
    assert!(!ok && out.contains("no shared chat deadbeef"), "{out}");
}
