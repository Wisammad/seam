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
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "core.autocrlf")
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("GIT_CONFIG_KEY_1", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_1", "always")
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
    let file = env.session(cwd);
    let (ok, out) = env.seam(cwd, &["share", file.to_str().unwrap()]);
    assert!(ok, "{out}");
    share_id(&out)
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
    fs::write(work.join("staged.txt"), "staged\n").unwrap();
    env.git(&work, &["add", "staged.txt"]);
    let before = env.git(&work, &["status", "--porcelain=v2", "--branch"]);
    let staged = env.git(&work, &["diff", "--cached"]);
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
    assert_eq!(env.git(&work, &["diff", "--cached"]), staged);

    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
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
    assert!(tree.join("staged.txt").exists());
    assert!(!tree.join("secret.env").exists());
    assert!(!tree.join(".seam").exists());
    assert!(
        env.git(&tree, &["branch", "--show-current"])
            .contains(&format!("seam/{id}"))
    );
    let head = env.git(&work, &["rev-parse", "HEAD"]);
    let parent = env.git(&env.path("mate"), &["rev-parse", &format!("seam/{id}^")]);
    assert_eq!(parent, head);
    let (open, close) = if cfg!(windows) {
        ("first: cd /d \"", '"')
    } else {
        ("first: cd '", '\'')
    };
    let first = out
        .split_once(open)
        .and_then(|(_, rest)| rest.split_once(close))
        .map(|(dir, _)| PathBuf::from(dir));
    assert_eq!(first, Some(tree.join("sub")), "{out}");
    let (header, text) = pi_session(&env);
    assert_eq!(
        header["cwd"].as_str().map(PathBuf::from),
        Some(tree.join("sub")),
        "{text}"
    );
    assert!(text.contains("hi there"), "{text}");

    let (ok, out) = env.seam(&env.path("mate"), &["shared"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(&id) && out.contains("Ann") && out.contains("try this"),
        "{out}"
    );

    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(!ok && out.contains("already exists"), "{out}");
}

#[test]
fn a_failed_take_leaves_nothing_behind() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let missing = env.path("no-such-claude").display().to_string();
    let (ok, out) = env.seam_env(
        &env.path("mate"),
        &["take", &id, "--with", "claude_code", "--no-resume"],
        &[("TRANSCRIPT_CLAUDE_CODE_RESUME_CMD", &missing)],
    );
    assert!(!ok, "{out}");
    assert!(!env.path(&format!("home/seam/mate-{id}")).exists(), "{out}");
    assert_eq!(
        env.git(&env.path("mate"), &["branch", "--list", "seam/*"]),
        ""
    );
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(ok, "{out}");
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
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert!(tree.join("empty").is_dir());
    assert_eq!(
        pi_session(&env).0["cwd"].as_str().map(PathBuf::from),
        Some(tree.join("empty"))
    );
}

#[test]
fn shared_lists_only_share_branches() {
    let env = Env::new();
    let work = env.path("work");
    env.git(
        &work,
        &["push", "-q", "origin", "HEAD:refs/heads/seam/fix-login"],
    );
    let id = share(&env, &work);
    let (ok, out) = env.seam(&env.path("mate"), &["shared"]);
    assert!(
        ok && out.contains(&id) && !out.contains("fix-login"),
        "{out}"
    );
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

#[test]
fn share_by_session_id_from_a_harness_store() {
    let env = Env::new();
    let work = env.path("work");
    let file = env.session(&work);
    let (ok, out) = env.seam(
        &work,
        &[
            "continue",
            file.to_str().unwrap(),
            "--with",
            "pi",
            "--no-resume",
        ],
    );
    assert!(ok, "{out}");
    let session = out.split_once("pi --session ").map_or_else(
        || panic!("no resume line in {out}"),
        |(_, id)| id.trim().to_string(),
    );
    let (ok, out) = env.seam(&work, &["share", &session, "--from", "pi"]);
    assert!(ok, "{out}");
    share_id(&out);
}

#[test]
fn a_project_file_named_seam_does_not_block_sharing() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join(".seam"), "mine\n").unwrap();
    let id = share(&env, &work);
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(ok, "{out}");
    assert_eq!(
        fs::read_to_string(env.path(&format!("home/seam/mate-{id}/.seam"))).unwrap(),
        "mine\n"
    );
}

#[cfg(unix)]
#[test]
fn a_failing_checkout_hook_leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let hook = env.path("mate/.git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let take = ["take", id.as_str(), "--with", "pi", "--no-resume"];
    let (ok, out) = env.seam(&env.path("mate"), &take);
    assert!(!ok, "{out}");
    fs::remove_file(&hook).unwrap();
    let (ok, out) = env.seam(&env.path("mate"), &take);
    assert!(ok, "{out}");
}

#[test]
fn a_file_the_user_untracked_and_ignored_is_not_shared() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("config.env"), "public\n").unwrap();
    env.git(&work, &["add", "config.env"]);
    env.git(&work, &["commit", "-q", "-m", "config"]);
    env.git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    env.git(&work, &["rm", "-q", "--cached", "config.env"]);
    fs::write(work.join(".gitignore"), "secret.env\nconfig.env\n").unwrap();
    fs::write(work.join("config.env"), "SECRET\n").unwrap();
    let id = share(&env, &work);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("config.env"), "{snapshot}");
}

#[test]
fn a_failed_launch_keeps_the_imported_handoff() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let missing = env.path("no-such-pi").display().to_string();
    let (ok, out) = env.seam_env(
        &env.path("mate"),
        &["take", &id, "--with", "pi"],
        &[(
            "TRANSCRIPT_PI_RESUME_CMD",
            &format!("{missing} --session {{id}}"),
        )],
    );
    // Unix reports the failed exec; Windows runs the missing program through cmd, which exits 1.
    assert!(
        !ok && (!cfg!(unix) || out.contains("failed to launch")),
        "{out}"
    );
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert!(tree.join("a.txt").exists(), "{out}");
    assert_eq!(
        pi_session(&env).0["cwd"].as_str().map(PathBuf::from),
        Some(tree)
    );
}

#[test]
fn assume_unchanged_edits_are_shared() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["update-index", "--assume-unchanged", "a.txt"]);
    fs::write(work.join("a.txt"), "edited\n").unwrap();
    let id = share(&env, &work);
    let shared = env.git(&work, &["show", &format!("origin/seam/{id}^:a.txt")]);
    assert_eq!(shared, "edited\n");
}

#[test]
fn a_chat_file_inside_the_project_is_not_in_the_snapshot() {
    let env = Env::new();
    let work = env.path("work");
    let doc = work.join("chat.json");
    fs::rename(env.session(&work), &doc).unwrap();
    let source = format!("{}#1", doc.display());
    let (ok, out) = env.seam(&work, &["share", &source]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("chat.json"), "{snapshot}");
    let chat = env.git(
        &work,
        &["show", &format!("origin/seam/{id}:.seam/chat.json")],
    );
    assert!(
        chat.contains("hello") && !chat.contains("hi there"),
        "{chat}"
    );
}

#[test]
fn a_chat_file_named_like_a_pattern_is_not_in_the_snapshot() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("chat1.json"), "tracked\n").unwrap();
    env.git(&work, &["add", "chat1.json"]);
    env.git(&work, &["commit", "-q", "-m", "chat1"]);
    let doc = work.join("chat[1].json");
    fs::rename(env.session(&work), &doc).unwrap();
    let (ok, out) = env.seam(&work, &["share", doc.to_str().unwrap()]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("chat[1].json"), "{snapshot}");
    assert!(snapshot.lines().any(|l| l == "chat1.json"), "{snapshot}");
}

#[test]
fn edits_outside_a_sparse_checkout_are_shared() {
    let env = Env::new();
    let work = env.path("work");
    fs::create_dir_all(work.join("far")).unwrap();
    fs::write(work.join("far/f.txt"), "old\n").unwrap();
    env.git(&work, &["add", "far/f.txt"]);
    env.git(&work, &["commit", "-q", "-m", "far"]);
    env.git(&work, &["sparse-checkout", "set", "sub"]);
    fs::create_dir_all(work.join("far")).unwrap();
    fs::write(work.join("far/f.txt"), "new\n").unwrap();
    let id = share(&env, &work);
    let far = env.git(&work, &["show", &format!("origin/seam/{id}^:far/f.txt")]);
    assert_eq!(far, "new\n");
}

#[test]
fn a_chat_file_outside_a_sparse_checkout_is_not_in_the_snapshot() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["sparse-checkout", "set", "sub"]);
    fs::create_dir_all(work.join("far")).unwrap();
    let doc = work.join("far/chat.json");
    fs::rename(env.session(&work), &doc).unwrap();
    let (ok, out) = env.seam(&work, &["share", doc.to_str().unwrap()]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("far/chat.json"), "{snapshot}");
}

#[test]
fn take_checks_out_every_file_in_a_sparse_recipient() {
    let env = Env::new();
    let work = env.path("work");
    fs::create_dir_all(work.join("far")).unwrap();
    fs::write(work.join("far/f.txt"), "far\n").unwrap();
    let id = share(&env, &work);
    env.git(&env.path("mate"), &["sparse-checkout", "set", "sub"]);
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert!(tree.join("far/f.txt").exists(), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn assume_unchanged_files_with_non_utf8_names_are_shared() {
    use std::os::unix::ffi::OsStrExt as _;
    let env = Env::new();
    let work = env.path("work");
    let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    fs::write(work.join(name), "old\n").unwrap();
    env.git(&work, &["add", "-A"]);
    env.git(&work, &["commit", "-q", "-m", "bad"]);
    let out = env
        .command("git", &work)
        .args(["update-index", "--assume-unchanged", "--"])
        .arg(name)
        .output()
        .unwrap();
    assert!(out.status.success());
    fs::write(work.join(name), "new\n").unwrap();
    let id = share(&env, &work);
    let mut spec = format!("origin/seam/{id}^:").into_bytes();
    spec.extend_from_slice(name.as_bytes());
    let out = env
        .command("git", &work)
        .arg("show")
        .arg(std::ffi::OsStr::from_bytes(&spec))
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"new\n");
}

#[test]
fn take_keeps_local_tags_and_fetch_head() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let mate = env.path("mate");
    env.git(&mate, &["config", "fetch.prune", "true"]);
    env.git(&mate, &["config", "fetch.pruneTags", "true"]);
    env.git(&mate, &["tag", "local-only"]);
    env.git(&mate, &["fetch", "-q", "origin", "main"]);
    let fetch_head = fs::read_to_string(mate.join(".git/FETCH_HEAD")).unwrap();
    let (ok, out) = env.seam(&mate, &["shared"]);
    assert!(ok, "{out}");
    let (ok, out) = env.seam(&mate, &["take", &id, "--with", "pi", "--no-resume"]);
    assert!(ok, "{out}");
    assert!(env.git(&mate, &["tag", "--list"]).contains("local-only"));
    assert_eq!(
        fs::read_to_string(mate.join(".git/FETCH_HEAD")).unwrap(),
        fetch_head
    );
}

#[test]
fn share_links_the_repository_it_pushed_to() {
    let env = Env::new();
    let work = env.path("work");
    env.git(
        &work,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/o/fetch.git",
        ],
    );
    env.git(
        &work,
        &["remote", "set-url", "--push", "origin", "../origin.git"],
    );
    let file = env.session(&work);
    let (ok, out) = env.seam(&work, &["share", file.to_str().unwrap()]);
    assert!(ok && !out.contains("github.com"), "{out}");
}

#[test]
fn a_chat_file_replacing_a_tracked_directory_is_not_in_the_snapshot() {
    let env = Env::new();
    let work = env.path("work");
    fs::create_dir_all(work.join("chat.json")).unwrap();
    fs::write(work.join("chat.json/x"), "x\n").unwrap();
    env.git(&work, &["add", "chat.json/x"]);
    env.git(&work, &["commit", "-q", "-m", "dir"]);
    fs::remove_dir_all(work.join("chat.json")).unwrap();
    let doc = work.join("chat.json");
    fs::rename(env.session(&work), &doc).unwrap();
    let source = format!("{}#1", doc.display());
    let (ok, out) = env.seam(&work, &["share", &source]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.lines().any(|l| l == "chat.json"), "{snapshot}");
}

#[test]
fn share_explains_a_clone_without_an_index() {
    let env = Env::new();
    env.git(
        &env.path("."),
        &["clone", "-q", "--no-checkout", "origin.git", "bare-ish"],
    );
    let clone = env.path("bare-ish");
    let file = env.session(&clone);
    let (ok, out) = env.seam(&clone, &["share", file.to_str().unwrap()]);
    assert!(!ok && out.contains("no index"), "{out}");
}

#[cfg(unix)]
#[test]
fn a_session_directory_through_a_symlink_is_refused_before_creating_anything() {
    let env = Env::new();
    let work = env.path("work");
    let outside = env.path("outside");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("link")).unwrap();
    env.git(&work, &["add", "link"]);
    env.git(&work, &["commit", "-q", "-m", "link"]);
    let id = share(&env, &work);
    let chat = format!("origin/seam/{id}");
    let crafted_id = if id == "deadbeef" {
        "deadbeee"
    } else {
        "deadbeef"
    };
    let message = format!("seam: crafted\n\nSeam-Id: {crafted_id}\nSeam-Cwd: link/new\n");
    let tree = env.git(&work, &["rev-parse", &format!("{chat}^{{tree}}")]);
    let crafted = env.git(
        &work,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            &format!("{chat}^"),
            "-m",
            &message,
        ],
    );
    env.git(
        &work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/seam/{crafted_id}", crafted.trim()),
        ],
    );
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", crafted_id, "--with", "pi", "--no-resume"],
    );
    assert!(!ok && out.contains("outside the worktree"), "{out}");
    assert!(!outside.join("new").exists());
}

#[cfg(unix)]
#[test]
fn the_taken_session_records_the_share_branch() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let fake = env.path("fake-claude");
    fs::write(&fake, "#!/bin/sh\necho '2.1.351 (Claude Code)'\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    // Relative to `mate`, where seam runs: the template is split on whitespace.
    let template = "../fake-claude --resume {id}".to_string();
    let (ok, out) = env.seam_env(
        &env.path("mate"),
        &["take", &id, "--with", "claude_code", "--no-resume"],
        &[("TRANSCRIPT_CLAUDE_CODE_RESUME_CMD", &template)],
    );
    assert!(ok, "{out}");
    let projects = env.path("home/.claude/projects");
    let written: String = fs::read_dir(&projects)
        .unwrap()
        .flat_map(|d| fs::read_dir(d.unwrap().path()).unwrap())
        .map(|f| fs::read_to_string(f.unwrap().path()).unwrap_or_default())
        .collect();
    assert!(
        written.contains(&format!(r#""gitBranch":"seam/{id}""#)),
        "{written}"
    );
}

#[test]
fn share_pushes_the_branch_whatever_submodule_push_setting() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["config", "push.recurseSubmodules", "only"]);
    let id = share(&env, &work);
    let branches = env.git(&env.path("origin.git"), &["branch", "--list", "seam/*"]);
    assert!(branches.contains(&id), "{branches}");
}

#[test]
fn take_never_writes_local_seam_branches_through_fetch_config() {
    let env = Env::new();
    let id = share(&env, &env.path("work"));
    let mate = env.path("mate");
    env.git(
        &mate,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/seam/*:refs/heads/seam/*",
        ],
    );
    let (ok, out) = env.seam(&mate, &["shared"]);
    assert!(ok, "{out}");
    let (ok, out) = env.seam(&mate, &["take", &id, "--with", "pi", "--no-resume"]);
    assert!(ok, "{out}");
}

#[test]
fn take_checks_out_submodules() {
    let env = Env::new();
    env.git(&env.path("."), &["init", "-q", "lib"]);
    let lib = env.path("lib");
    fs::write(lib.join("l.txt"), "lib\n").unwrap();
    env.git(&lib, &["add", "l.txt"]);
    env.git(&lib, &["commit", "-q", "-m", "lib"]);
    let work = env.path("work");
    env.git(&work, &["submodule", "add", "-q", "../lib", "lib"]);
    env.git(&work, &["commit", "-q", "-m", "submodule"]);
    let id = share(&env, &work);
    env.git(
        &env.path("mate"),
        &["config", "submodule.lib.update", "none"],
    );
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", &id, "--with", "pi", "--no-resume"],
    );
    assert!(ok, "{out}");
    let tree = env.path(&format!("home/seam/mate-{id}"));
    assert!(tree.join("lib/l.txt").exists(), "{out}");
}

#[cfg(unix)]
#[test]
fn a_chat_file_named_like_a_stage_is_not_in_the_snapshot() {
    let env = Env::new();
    let work = env.path("work");
    fs::write(work.join("chat.json"), "tracked\n").unwrap();
    env.git(&work, &["add", "chat.json"]);
    env.git(&work, &["commit", "-q", "-m", "chat"]);
    let doc = work.join("0:chat.json");
    fs::rename(env.session(&work), &doc).unwrap();
    let (ok, out) = env.seam(&work, &["share", doc.to_str().unwrap()]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("0:chat.json"), "{snapshot}");
}

#[test]
fn share_leaves_a_split_index_usable() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["config", "core.splitIndex", "true"]);
    env.git(&work, &["config", "splitIndex.sharedIndexExpire", "now"]);
    env.git(&work, &["update-index", "--split-index"]);
    fs::write(work.join("a.txt"), "edited\n").unwrap();
    share(&env, &work);
    env.git(&work, &["status", "--porcelain"]);
}

#[test]
fn share_refuses_a_nested_repository_that_is_not_a_submodule() {
    let env = Env::new();
    let work = env.path("work");
    env.git(&work, &["init", "-q", "nested"]);
    fs::write(work.join("nested/n.txt"), "n\n").unwrap();
    env.git(&work.join("nested"), &["add", "n.txt"]);
    env.git(&work.join("nested"), &["commit", "-q", "-m", "n"]);
    let file = env.session(&work);
    let (ok, out) = env.seam(&work, &["share", file.to_str().unwrap()]);
    assert!(!ok && out.contains("nested is a git repository"), "{out}");
}

#[test]
fn share_refuses_an_unpushed_submodule_commit() {
    let env = Env::new();
    env.git(&env.path("."), &["init", "-q", "lib"]);
    let lib = env.path("lib");
    fs::write(lib.join("l.txt"), "lib\n").unwrap();
    env.git(&lib, &["add", "l.txt"]);
    env.git(&lib, &["commit", "-q", "-m", "lib"]);
    let work = env.path("work");
    env.git(&work, &["submodule", "add", "-q", "../lib", "lib"]);
    env.git(&work, &["commit", "-q", "-m", "submodule"]);
    fs::write(work.join("lib/l.txt"), "local\n").unwrap();
    env.git(&work.join("lib"), &["commit", "-q", "-am", "local only"]);
    env.git(&work, &["add", "lib"]);
    let file = env.session(&work);
    let (ok, out) = env.seam(&work, &["share", file.to_str().unwrap()]);
    assert!(!ok && out.contains("submodule"), "{out}");
    env.git(
        &lib,
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    env.git(&work.join("lib"), &["push", "-q", "origin", "HEAD"]);
    let (ok, out) = env.seam(&work, &["share", file.to_str().unwrap()]);
    assert!(ok, "{out}");
}

#[test]
fn inherited_pathspec_modes_do_not_leak_the_chat_file() {
    let env = Env::new();
    let work = env.path("work");
    let doc = work.join("chat.json");
    fs::rename(env.session(&work), &doc).unwrap();
    let source = format!("{}#1", doc.display());
    let (ok, out) = env.seam_env(
        &work,
        &["share", &source],
        &[("GIT_LITERAL_PATHSPECS", "1")],
    );
    assert!(ok, "{out}");
    let id = share_id(&out);
    let snapshot = env.git(
        &work,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("origin/seam/{id}^"),
        ],
    );
    assert!(!snapshot.contains("chat.json"), "{snapshot}");
}

#[test]
fn an_unreachable_submodule_does_not_block_shared_or_take() {
    let env = Env::new();
    env.git(&env.path("."), &["init", "-q", "lib"]);
    let lib = env.path("lib");
    fs::write(lib.join("l.txt"), "lib\n").unwrap();
    env.git(&lib, &["add", "l.txt"]);
    env.git(&lib, &["commit", "-q", "-m", "lib"]);
    let work = env.path("work");
    env.git(&work, &["submodule", "add", "-q", "../lib", "lib"]);
    env.git(&work, &["commit", "-q", "-m", "submodule"]);
    env.git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let mate = env.path("mate");
    env.git(&mate, &["pull", "-q", "origin", "main"]);
    env.git(&mate, &["submodule", "update", "-q", "--init"]);
    let id = share(&env, &work);
    fs::remove_dir_all(&lib).unwrap();
    env.git(&mate, &["config", "fetch.recurseSubmodules", "true"]);
    let (ok, out) = env.seam(&mate, &["shared"]);
    assert!(ok && out.contains(&id), "{out}");
    env.git(&mate, &["submodule", "deinit", "-q", "--all"]);
    let (ok, out) = env.seam(&mate, &["take", &id, "--with", "pi", "--no-resume"]);
    assert!(!ok && !out.contains("Fetching submodule"), "{out}");
}

#[test]
fn share_prints_the_github_link_for_a_github_remote() {
    let env = Env::new();
    let work = env.path("work");
    let github = "https://github.com/o/r.git";
    env.git(&work, &["remote", "set-url", "origin", github]);
    let local = env.path("origin.git").display().to_string();
    env.git(
        &work,
        &["config", &format!("url.{local}.insteadOf"), github],
    );
    let file = env.session(&work);
    let (ok, out) = env.seam(&work, &["share", file.to_str().unwrap()]);
    assert!(ok, "{out}");
    let id = share_id(&out);
    assert!(
        out.contains(&format!("https://github.com/o/r/tree/seam/{id}")),
        "{out}"
    );
}

#[cfg(unix)]
#[test]
fn take_refuses_control_characters_in_the_shared_directory() {
    let env = Env::new();
    let work = env.path("work");
    let id = share(&env, &work);
    let chat = format!("origin/seam/{id}");
    let crafted_id = if id == "deadbeef" {
        "deadbeee"
    } else {
        "deadbeef"
    };
    let message = format!("seam: crafted\n\nSeam-Id: {crafted_id}\nSeam-Cwd: x\u{1b}[2J\n");
    let tree = env.git(&work, &["rev-parse", &format!("{chat}^{{tree}}")]);
    let crafted = env.git(
        &work,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            &format!("{chat}^"),
            "-m",
            &message,
        ],
    );
    env.git(
        &work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/seam/{crafted_id}", crafted.trim()),
        ],
    );
    let (ok, out) = env.seam(
        &env.path("mate"),
        &["take", crafted_id, "--with", "pi", "--no-resume"],
    );
    assert!(!ok && out.contains("refusing Seam-Cwd"), "{out}");
}

#[cfg(unix)]
#[test]
fn share_refuses_a_directory_take_would_refuse() {
    let env = Env::new();
    let dir = env.path("work").join("a\tb");
    fs::create_dir(&dir).unwrap();
    let file = env.session(&dir);
    let (ok, out) = env.seam(&dir, &["share", file.to_str().unwrap()]);
    assert!(!ok && out.contains("control character"), "{out}");
}
