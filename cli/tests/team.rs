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
        env.git(&work, &["remote", "add", "origin", "../origin.git"]);
        env.git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        env.git(
            &env.path("origin.git"),
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        );
        env.git(&env.path("."), &["clone", "-q", "origin.git", "mate"]);
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        let root = self.root.path().canonicalize().unwrap();
        let root = root.to_string_lossy();
        PathBuf::from(root.strip_prefix(r"\\?\").unwrap_or(&root)).join(name)
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(dir)
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("CLAUDE_CONFIG_DIR", self.path("home/.claude"))
            .env("PI_CODING_AGENT_SESSION_DIR", self.path("home/pi"))
            .env_remove("TRANSCRIPT_PI_RESUME_CMD")
            .env_remove("TRANSCRIPT_CLAUDE_CODE_RESUME_CMD")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.autocrlf")
            .env("GIT_CONFIG_VALUE_0", "false")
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
        self.seam_env(dir, args, &[])
    }

    fn seam_env(&self, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> (bool, String) {
        let out = self
            .command(env!("CARGO_BIN_EXE_seam"), dir)
            .args(args)
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    /// Ann's session in `cwd`, in a pi store of her own; returns its id.
    fn session(&self, cwd: &Path) -> String {
        let file = self.path("home/chat.json");
        let doc = serde_json::json!({
            "id": "s1", "cwd": cwd,
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi there"},
            ],
        });
        fs::write(&file, doc.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let (ok, out) = self.ann(cwd, &["continue", file, "--with", "pi", "--no-resume"]);
        assert!(ok, "{out}");
        let (_, id) = out.split_once("pi --session ").unwrap();
        id.trim().to_string()
    }

    fn ann(&self, dir: &Path, args: &[&str]) -> (bool, String) {
        let store = self.path("home/ann").display().to_string();
        self.seam_env(dir, args, &[("PI_CODING_AGENT_SESSION_DIR", &store)])
    }

    fn take(&self, id: &str) -> (bool, String) {
        let args = ["take", id, "--with", "pi", "--no-resume"];
        self.seam(&self.path("mate"), &args)
    }
}

/// The one session written to pi's store: its header and the whole text.
fn pi_session(env: &Env) -> (serde_json::Value, String) {
    let dirs: Vec<_> = fs::read_dir(env.path("home/pi")).unwrap().collect();
    assert_eq!(dirs.len(), 1);
    let files: Vec<_> = fs::read_dir(dirs[0].as_ref().unwrap().path())
        .unwrap()
        .collect();
    assert_eq!(files.len(), 1);
    let text = fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
    let header = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    (header, text)
}

fn share(env: &Env, cwd: &Path) -> String {
    let (ok, out) = env.ann(cwd, &["share", &env.session(cwd), "--note", "try\n\nthis"]);
    assert!(ok, "{out}");
    out.lines()
        .find_map(|l| l.strip_prefix("shared as branch seam/"))
        .unwrap_or_else(|| panic!("no branch line in {out}"))
        .to_string()
}

fn share_error(env: &Env, cwd: &Path) -> String {
    let (ok, out) = env.ann(cwd, &["share", &env.session(cwd)]);
    assert!(!ok, "{out}");
    let origin = env.path("origin.git");
    assert_eq!(env.git(&origin, &["branch", "--list", "seam/*"]), "");
    out
}

#[test]
fn share_snapshots_the_work_tree_and_take_restores_it() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(work.join("sub/new.txt"), "fresh\n").unwrap();
    fs::write(work.join("secret.env"), "KEY=1\n").unwrap();
    fs::write(work.join("staged.txt"), "staged\n").unwrap();
    env.git(&work, &["add", "staged.txt"]);
    let before = env.git(&work, &["status", "--porcelain=v2", "--branch"]);
    let id = share(&env, &work.join("sub"));
    assert_eq!(
        env.git(&work, &["status", "--porcelain=v2", "--branch"]),
        before
    );

    let mate = env.path("mate");
    let (ok, out) = env.seam(&mate, &["shared"]);
    assert!(
        ok && out.contains(&id) && out.contains("Ann") && out.contains("try this"),
        "{out}"
    );

    let (ok, out) = env.take(&id);
    assert!(ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    let read = |name: &str| fs::read_to_string(tree.join(name)).unwrap();
    assert_eq!(read("a.txt"), "one\ntwo\n");
    assert_eq!(read("sub/new.txt"), "fresh\n");
    assert_eq!(read("staged.txt"), "staged\n");
    assert!(!tree.join("secret.env").exists());
    assert!(!tree.join(".seam").exists());
    assert_eq!(
        env.git(&tree, &["branch", "--show-current"]).trim(),
        format!("seam/{id}")
    );
    assert_eq!(
        env.git(&tree, &["rev-parse", "HEAD^"]),
        env.git(&work, &["rev-parse", "HEAD"])
    );
    let cwd = out
        .lines()
        .find_map(|l| l.strip_prefix("working directory: "));
    assert_eq!(cwd.map(PathBuf::from), Some(tree.join("sub")), "{out}");
    let (header, text) = pi_session(&env);
    assert_eq!(
        header["cwd"].as_str().map(PathBuf::from),
        Some(tree.join("sub")),
        "{text}"
    );
    assert!(text.contains("hi there"), "{text}");

    let (ok, out) = env.take(&id);
    assert!(!ok && out.contains("already exists"), "{out}");
}

#[test]
fn a_failed_take_leaves_nothing_behind() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let mate = env.path("mate");
    let missing = env.path("no-such-claude").display().to_string();
    let (ok, out) = env.seam_env(
        &mate,
        &["take", &id, "--with", "claude_code", "--no-resume"],
        &[("TRANSCRIPT_CLAUDE_CODE_RESUME_CMD", &missing)],
    );
    assert!(!ok, "{out}");
    assert!(!env.path(&format!("home/seam/mate-{id}")).exists(), "{out}");
    assert_eq!(env.git(&mate, &["branch", "--list", "seam/*"]), "");
    let (ok, out) = env.take(&id);
    assert!(ok, "{out}");
}

#[cfg(unix)]
#[test]
fn a_failing_checkout_hook_leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let mate = env.path("mate");
    let hook = mate.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\necho hook ran >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let (ok, out) = env.take(&id);
    assert!(!ok && out.contains("hook ran"), "{out}");
    assert!(!env.path(&format!("home/seam/mate-{id}")).exists(), "{out}");
    assert_eq!(env.git(&mate, &["branch", "--list", "seam/*"]), "");
}

#[test]
fn take_keeps_a_branch_it_did_not_make() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let mate = env.path("mate");
    let branch = format!("seam/{id}");
    env.git(&mate, &["branch", &branch]);
    let (ok, out) = env.take(&id);
    assert!(!ok && out.contains("already exists here"), "{out}");
    assert!(env.git(&mate, &["branch", "--list", &branch]).contains(&id));
}

#[test]
fn take_resolves_a_relative_dir_from_where_it_runs() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let sub = env.path("mate/deep");
    fs::create_dir_all(&sub).unwrap();
    let (ok, out) = env.seam(
        &sub,
        &["take", &id, "--with", "pi", "--no-resume", "--dir", "here"],
    );
    assert!(ok, "{out}");
    assert!(sub.join("here/a.txt").exists(), "{out}");
}

#[test]
fn an_empty_session_directory_is_recreated() {
    let env = Env::new();
    let empty = env.path("work/empty");
    fs::create_dir_all(&empty).unwrap();
    let id = share(&env, &empty);
    let (ok, out) = env.take(&id);
    assert!(ok, "{out}");
    let recreated = env.path(&format!("home/seam/mate-{id}/empty"));
    assert!(recreated.is_dir(), "{out}");
    let cwd = pi_session(&env).0["cwd"].as_str().map(PathBuf::from);
    assert_eq!(cwd, Some(recreated));
}

#[test]
fn share_outside_a_git_repository_fails() {
    let env = Env::new();
    let plain = env.path("plain");
    fs::create_dir_all(&plain).unwrap();
    let out = share_error(&env, &plain);
    assert!(out.contains("not inside a git work tree"), "{out}");
}

#[test]
fn take_of_an_unknown_id_fails() {
    let env = Env::new();
    let (ok, out) = env.take("deadbeef");
    assert!(!ok && out.contains("no shared chat deadbeef"), "{out}");
}

#[test]
fn a_file_the_user_untracked_and_ignored_is_not_shared() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("config.env"), "public\n").unwrap();
    env.git(&work, &["add", "config.env"]);
    env.git(&work, &["commit", "-q", "-m", "config"]);
    env.git(&work, &["rm", "-q", "--cached", "config.env"]);
    fs::write(work.join(".gitignore"), "secret.env\nconfig.env\n").unwrap();
    fs::write(work.join("config.env"), "SECRET\n").unwrap();
    let id = share(&env, &work);
    let snapshot = format!("origin/seam/{id}^");
    let files = env.git(&work, &["ls-tree", "-r", "--name-only", &snapshot]);
    assert!(!files.contains("config.env"), "{files}");
}

#[test]
fn a_failed_launch_keeps_the_imported_handoff() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let missing = format!("{} --session {{id}}", env.path("no-such-pi").display());
    let (ok, out) = env.seam_env(
        &env.path("mate"),
        &["take", &id, "--with", "pi"],
        &[("TRANSCRIPT_PI_RESUME_CMD", &missing)],
    );
    assert!(!ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert!(tree.join("a.txt").exists(), "{out}");
    pi_session(&env);
}

#[test]
fn an_edit_made_in_the_same_second_as_the_index_is_shared() {
    let env = Env::new();
    let work = env.path("work");
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let date = |name: &str| {
        let file = fs::File::options().write(true).open(work.join(name));
        file.unwrap().set_modified(old).unwrap();
    };
    env.git(&work, &["config", "core.trustctime", "false"]);
    date("a.txt");
    env.git(&work, &["add", "a.txt"]);
    fs::write(work.join("a.txt"), "two\n").unwrap();
    date("a.txt");
    date(".git/index");
    let id = share(&env, &work);
    let shared = env.git(&work, &["show", &format!("origin/seam/{id}^:a.txt")]);
    assert_eq!(shared, "two\n");
}

#[test]
fn share_refuses_files_hidden_from_git() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let env = Env::new();
        let work = env.path("work");
        env.git(&work, &["update-index", flag, "a.txt"]);
        fs::write(work.join("a.txt"), "edited\n").unwrap();
        let out = share_error(&env, &work);
        assert!(out.contains("a.txt is hidden from git"), "{flag}: {out}");
    }
}

#[test]
fn share_refuses_a_repository_inside_the_project() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["clone", "-q", "../origin.git", "nested"]);
    let out = share_error(&env, &work);
    assert!(out.contains("nested is a repository inside"), "{out}");
}

#[test]
fn share_does_not_publish_local_tags() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["config", "push.followTags", "true"]);
    env.git(&work, &["tag", "-a", "mine", "-m", "mine"]);
    share(&env, &work);
    assert_eq!(env.git(&env.path("origin.git"), &["tag"]), "");
}

#[test]
fn sparse_clones_are_refused() {
    let env = Env::new();
    let work = env.path("work");
    let id = share(&env, &work);
    env.git(&work, &["config", "core.sparseCheckout", "true"]);
    let (ok, out) = env.ann(&work, &["share", &env.session(&work)]);
    assert!(!ok && out.contains("sparse checkout"), "{out}");
    env.git(&env.path("mate"), &["sparse-checkout", "set", "sub"]);
    let (ok, out) = env.take(&id);
    assert!(!ok && out.contains("sparse checkout"), "{out}");
}

#[test]
fn take_refuses_a_crafted_working_directory() {
    let env = Env::new();
    let work = env.path("work");
    let id = share(&env, &work);
    env.git(&work, &["checkout", "-q", &format!("origin/seam/{id}")]);
    let mut crafted = vec!["../out", "x/../../out", "x\u{1b}[2J"];
    if cfg!(unix) {
        #[cfg(unix)]
        std::os::unix::fs::symlink("../..", work.join("link")).unwrap();
        crafted.push("link/new");
    }
    let parent = env.git(&work, &["rev-parse", "HEAD^"]);
    for (n, cwd) in crafted.into_iter().enumerate() {
        env.git(&work, &["reset", "-q", "--soft", parent.trim()]);
        env.git(&work, &["add", "-A"]);
        env.git(&work, &["commit", "-q", "-m", "code"]);
        let doc = serde_json::json!({
            "id": "x", "cwd": cwd, "messages": [{"role": "user", "content": "hi"}],
        });
        fs::write(work.join(".seam/chat.json"), doc.to_string()).unwrap();
        env.git(&work, &["add", "-A"]);
        env.git(&work, &["commit", "-q", "-m", "seam: crafted"]);
        let crafted_id = format!("0000000{n}");
        let refspec = format!("HEAD:refs/heads/seam/{crafted_id}");
        env.git(&work, &["push", "-q", "origin", &refspec]);
        let (ok, out) = env.take(&crafted_id);
        assert!(!ok && out.contains("refusing the shared"), "{cwd}: {out}");
        assert!(!env.path("home/new").exists() && !env.path("home/seam/out").exists());
    }
}
