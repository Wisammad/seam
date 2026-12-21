//! `seam share`, `shared` and `take`: hand a chat and the exact state of its
//! git worktree to a teammate through a `seam/<id>` branch on `origin`.
//!
//! The branch holds two commits on top of HEAD: C, a snapshot of the work
//! tree (uncommitted and untracked files included, gitignored files not),
//! and D, which adds `.seam/chat.json` and carries the metadata as trailers.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use txcript::{Common, HarnessId, Transcript};

use crate::{
    DocInput, document_source, document_to_common, export, fragment, fresh_identity, launch_via,
    strip_verbatim_prefix, write_and_report,
};

const CHAT_PATH: &str = ".seam/chat.json";

fn git(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    git_raw(dir, args, env, stdin).map(|out| {
        String::from_utf8_lossy(&out)
            .trim_end_matches('\n')
            .to_string()
    })
}

/// `git` with stdout as bytes, for paths that need not be UTF-8.
fn git_raw(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .envs(env.iter().copied());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("running git: {e}"))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(bytes)
            .map_err(|e| format!("writing to git: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("running git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn toplevel(dir: &Path) -> Result<PathBuf, String> {
    git(dir, &["rev-parse", "--show-toplevel"], &[], None)
        .map(PathBuf::from)
        .map_err(|e| format!("{} is not inside a git work tree ({e})", dir.display()))
}

/// A scratch index: `file` for this process, `for_git` as git spelled it, since
/// git cannot lock a Windows verbatim (`\\?\`) path.
struct TempIndex {
    file: PathBuf,
    for_git: String,
}

impl TempIndex {
    fn new(top: &Path) -> Result<Self, String> {
        let name = format!("seam-index-{}", uuid::Uuid::new_v4());
        let for_git = git(top, &["rev-parse", "--git-path", &name], &[], None)?;
        Ok(Self {
            file: top.join(&for_git),
            for_git,
        })
    }

    fn env(&self) -> [(&str, &OsStr); 1] {
        [("GIT_INDEX_FILE", OsStr::new(&self.for_git))]
    }

    /// `args` for git on this index; never split, so git cannot expire a shared index the real one uses.
    fn args<'a>(args: &[&'a str]) -> Vec<&'a str> {
        [&["-c", "core.splitIndex=false"], args].concat()
    }

    fn git(&self, top: &Path, args: &[&str]) -> Result<String, String> {
        git(top, &Self::args(args), &self.env(), None)
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

fn github_tree_url(remote: &str, id: &str) -> Option<String> {
    let path = [
        "git@github.com:",
        "ssh://git@github.com/",
        "https://github.com/",
    ]
    .iter()
    .find_map(|prefix| remote.strip_prefix(prefix))?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = path.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
        .then(|| format!("https://github.com/{owner}/{repo}/tree/seam/{id}"))
}

fn is_share_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn trailer<'a>(message: &'a str, key: &str) -> Option<&'a str> {
    message
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))
}

/// The chat to share, and the document file it was read from, if any.
fn load_chat(
    source: &str,
    from: Option<HarnessId>,
) -> Result<(Transcript<Common>, Option<PathBuf>), String> {
    let document = if from.is_some() {
        None
    } else {
        document_source(source)
    };
    match document {
        Some((DocInput::File(path), request)) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            let common = document_to_common(&text, Some(&path))?;
            let common = match &request {
                Some(req) => fragment::sliced(&common, req)?,
                None => common,
            };
            Ok((common, Some(path)))
        }
        Some((DocInput::Stdin, _)) => {
            Err("share needs a session or a document file, not stdin".into())
        }
        None => Ok((export::selected(source, from)?, None)),
    }
}

/// Keep the shared document file out of the snapshot unless the project tracks it:
/// the chat travels separately, possibly cut to a range.
fn exclude_untracked(top: &Path, index: &TempIndex, doc: &Path) -> Result<(), String> {
    let Ok(rel) = doc.strip_prefix(top) else {
        return Ok(());
    };
    let rel = slash_path(rel)?;
    let tracked = ["rev-parse", "--verify", "--quiet", &format!(":0:{rel}")];
    let rel = format!(":(literal){rel}");
    if git(top, &tracked, &[], None).is_err() {
        index.git(
            top,
            &[
                "rm",
                "--cached",
                "--sparse",
                "-q",
                "--ignore-unmatch",
                "--",
                &rel,
            ],
        )?;
    }
    Ok(())
}

/// A repository nested in the work tree that is not a submodule would be shared
/// as an empty directory: refuse it instead.
fn refuse_new_gitlinks(top: &Path, index: &TempIndex) -> Result<(), String> {
    let gitlinks = |listing: String| -> Vec<String> {
        listing
            .split('\0')
            .filter(|e| e.starts_with("160000 "))
            .filter_map(|e| e.split_once('\t').map(|(_, path)| path.to_string()))
            .collect()
    };
    let known = gitlinks(git(top, &["ls-files", "-s", "-z"], &[], None)?);
    let nested: Vec<String> = gitlinks(index.git(top, &["ls-files", "-s", "-z"])?)
        .into_iter()
        .filter(|path| !known.contains(path))
        .collect();
    if nested.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} is a git repository inside the project but not a submodule; its files would not be shared (add it as a submodule, or move it out)",
            nested.join(", ")
        ))
    }
}

/// `rel` with `/` separators, refused when it is not valid UTF-8.
fn slash_path(rel: &Path) -> Result<String, String> {
    Ok(rel
        .components()
        .map(|c| {
            c.as_os_str()
                .to_str()
                .ok_or_else(|| format!("{} is not valid UTF-8", rel.display()))
        })
        .collect::<Result<Vec<_>, _>>()?
        .join("/"))
}

/// The repository root holding `cwd`, and `cwd` relative to it with `/` separators.
fn repo_and_relative_cwd(cwd: &Path) -> Result<(PathBuf, String), String> {
    let cwd = cwd.canonicalize().map_err(|e| {
        format!(
            "the session's working directory {} is not available here: {e}",
            cwd.display()
        )
    })?;
    let top = toplevel(&cwd)?
        .canonicalize()
        .map_err(|e| format!("resolving the repository root: {e}"))?;
    let rel = slash_path(
        cwd.strip_prefix(&top)
            .map_err(|e| format!("{} is outside {}: {e}", cwd.display(), top.display()))?,
    )?;
    if rel.contains(char::is_control) {
        return Err(format!(
            "the session's working directory {rel:?} contains a control character"
        ));
    }
    Ok((top, if rel.is_empty() { ".".to_string() } else { rel }))
}

/// The tree of the work tree as it is now: tracked and new non-ignored files.
fn snapshot_tree(top: &Path, document: Option<&Path>) -> Result<String, String> {
    let index = TempIndex::new(top)?;
    // Seeded from the real index, so files the user untracked and ignored stay out.
    let real_index = top.join(git(top, &["rev-parse", "--git-path", "index"], &[], None)?);
    let meta = std::fs::metadata(&real_index).map_err(|e| {
        format!(
            "this clone has no index at {} (cloned with --no-checkout?): {e}",
            real_index.display()
        )
    })?;
    std::fs::copy(&real_index, &index.file)
        .map_err(|e| format!("copying {}: {e}", real_index.display()))?;
    // Keep the index's mtime: git rechecks entries by comparing file mtimes against it.
    std::fs::File::options()
        .write(true)
        .open(&index.file)
        .and_then(|f| f.set_modified(meta.modified()?))
        .map_err(|e| format!("dating {}: {e}", index.file.display()))?;
    let listed = git_raw(
        top,
        &TempIndex::args(&["ls-files", "-v", "-z"]),
        &index.env(),
        None,
    )?;
    let assumed: Vec<u8> = listed
        .split(|&b| b == 0)
        .filter(|e| e.first().is_some_and(u8::is_ascii_lowercase))
        .filter_map(|e| e.get(2..))
        .flat_map(|path| path.iter().copied().chain([0]))
        .collect();
    if !assumed.is_empty() {
        git(
            top,
            &TempIndex::args(&["update-index", "--no-assume-unchanged", "-z", "--stdin"]),
            &index.env(),
            Some(&assumed),
        )?;
    }
    index.git(top, &["add", "-A", "--sparse"])?;
    refuse_new_gitlinks(top, &index)?;
    if let Some(doc) = document {
        let doc = doc
            .canonicalize()
            .map_err(|e| format!("resolving {}: {e}", doc.display()))?;
        exclude_untracked(top, &index, &doc)?;
    }
    index.git(top, &["write-tree"])
}

pub fn cmd_share(
    source: &str,
    from: Option<HarnessId>,
    note: Option<&str>,
) -> Result<ExitCode, String> {
    let (common, document) = load_chat(source, from)?;
    let cwd = common
        .meta
        .cwd
        .as_deref()
        .ok_or("the session has no recorded working directory")?;
    let (top, rel) = repo_and_relative_cwd(Path::new(cwd))?;

    let head = git(&top, &["rev-parse", "--verify", "HEAD"], &[], None)
        .map_err(|e| format!("the repository has no commits yet ({e})"))?;
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();

    let tree = snapshot_tree(&top, document.as_deref())?;
    let code = git(
        &top,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            &format!("seam: code snapshot {id}"),
        ],
        &[],
        None,
    )?;

    let blob = git(
        &top,
        &["hash-object", "-w", "--stdin"],
        &[],
        Some(export::render(&common)?.as_bytes()),
    )?;
    let chat_index = TempIndex::new(&top)?;
    chat_index.git(&top, &["read-tree", &code])?;
    chat_index.git(
        &top,
        &[
            "update-index",
            "--add",
            "--replace",
            "--cacheinfo",
            &format!("100644,{blob},{CHAT_PATH}"),
        ],
    )?;
    let chat_tree = chat_index.git(&top, &["write-tree"])?;
    let subject = note
        .or(common.meta.title.as_deref())
        .unwrap_or("shared chat");
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    let branch = git(&top, &["branch", "--show-current"], &[], None)?;
    let branch = if branch.is_empty() {
        "detached"
    } else {
        &branch
    };
    let message =
        format!("seam: {subject}\n\nSeam-Id: {id}\nSeam-Cwd: {rel}\nSeam-Branch: {branch}\n");
    let chat = git(
        &top,
        &["commit-tree", &chat_tree, "-p", &code, "-m", &message],
        &[],
        None,
    )?;

    git(
        &top,
        &[
            "push",
            "--no-follow-tags",
            "--recurse-submodules=check",
            "origin",
            &format!("{chat}:refs/heads/seam/{id}"),
        ],
        &[],
        None,
    )?;

    println!("shared as branch seam/{id}");
    println!("teammate: seam take {id} --with <harness>");
    // The configured URL, before insteadOf rewriting: the address a browser can open.
    let configured = |key| git(&top, &["config", "--get", key], &[], None).ok();
    if let Some(url) = configured("remote.origin.pushurl")
        .or_else(|| configured("remote.origin.url"))
        .and_then(|remote| github_tree_url(&remote, &id))
    {
        println!("{url}");
    }
    println!(
        "included: tracked files and new files not gitignored (so not .env), plus any unpushed commits on {branch}"
    );
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_shared() -> Result<ExitCode, String> {
    let top = toplevel(Path::new("."))?;
    git(
        &top,
        &[
            "fetch",
            "origin",
            "+refs/heads/seam/*:refs/remotes/origin/seam/*",
            "--prune",
            "--no-prune-tags",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
        ],
        &[],
        None,
    )?;
    let list = git(
        &top,
        &[
            "for-each-ref",
            "refs/remotes/origin/seam/",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=4)  %(authorname)  %(committerdate:relative)  %(contents:subject)",
        ],
        &[],
        None,
    )?;
    let rows: Vec<&str> = list
        .lines()
        .filter(|row| row.split_once("  ").is_some_and(|(id, _)| is_share_id(id)))
        .collect();
    if rows.is_empty() {
        println!("no shared chats on origin");
    }
    for row in rows {
        println!("{}", crate::style::scrub(row));
    }
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_take(
    id: &str,
    with: HarnessId,
    dir: Option<&Path>,
    no_resume: bool,
) -> Result<ExitCode, String> {
    if !is_share_id(id) {
        return Err(format!("`{id}` is not a share id"));
    }
    let top = toplevel(Path::new("."))?;
    let dir = if let Some(dir) = dir {
        strip_verbatim_prefix(
            &std::path::absolute(dir).map_err(|e| format!("resolving {}: {e}", dir.display()))?,
        )
    } else {
        let home = std::env::home_dir().ok_or("no home directory; pass --dir")?;
        let name = top
            .file_name()
            .ok_or("the repository root has no directory name")?;
        home.join("seam")
            .join(format!("{}-{id}", name.to_string_lossy()))
    };
    if dir.exists() {
        return Err(format!("{} already exists", dir.display()));
    }
    let remote_ref = format!("refs/remotes/origin/seam/{id}");
    git(
        &top,
        &[
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
            "origin",
            &format!("+refs/heads/seam/{id}:{remote_ref}"),
        ],
        &[],
        None,
    )
    .map_err(|e| format!("no shared chat {id} on origin ({e})"))?;
    let chat_commit = git(&top, &["rev-parse", &remote_ref], &[], None)?;
    let code = git(&top, &["rev-parse", &format!("{chat_commit}^")], &[], None)?;
    let chat = git(
        &top,
        &["show", &format!("{chat_commit}:{CHAT_PATH}")],
        &[],
        None,
    )?;
    let mut common = document_to_common(&chat, None)?;
    common.meta.git_branch = Some(format!("seam/{id}"));
    let message = git(&top, &["log", "-1", "--format=%B", &chat_commit], &[], None)?;
    let rel =
        Path::new(trailer(&message, "Seam-Cwd").ok_or("the shared commit has no Seam-Cwd line")?);
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || rel.to_string_lossy().contains(char::is_control)
    {
        return Err(format!(
            "refusing Seam-Cwd {}: not a path inside the repository",
            rel.display()
        ));
    }

    let branch = format!("seam/{id}");
    let exists = [
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{branch}"),
    ];
    if git(&top, &exists, &[], None).is_ok() {
        return Err(format!("branch {branch} already exists here"));
    }
    let dir_arg = dir
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", dir.display()))?;
    let imported = git(
        &top,
        &["worktree", "add", "-b", &branch, dir_arg, &code],
        &[],
        None,
    )
    .and_then(|_| check_out_everything(&dir))
    .and_then(|()| import_into(&dir, rel, common, with));
    let (resume_id, cwd) = match imported {
        Ok(imported) => imported,
        Err(e) => {
            // Undo this attempt's worktree and branch so a retry starts clean.
            let _ = git(&top, &["worktree", "remove", "--force", dir_arg], &[], None);
            let _ = git(&top, &["branch", "-D", &branch], &[], None);
            return Err(e);
        }
    };
    if no_resume {
        if cfg!(windows) {
            println!("  first: cd /d \"{cwd}\"");
        } else {
            println!("  first: cd '{}'", cwd.replace('\'', "'\\''"));
        }
    }
    launch_via(with, &resume_id, Some(&cwd), !no_resume, false, &[])
}

/// `worktree add` copies the recipient's sparse-checkout patterns and leaves
/// submodules empty; the handoff needs every file.
fn check_out_everything(dir: &Path) -> Result<(), String> {
    let sparse = [
        "config",
        "--type=bool",
        "--default=false",
        "core.sparseCheckout",
    ];
    if git(dir, &sparse, &[], None)? == "true" {
        git(dir, &["sparse-checkout", "disable"], &[], None)?;
    }
    if dir.join(".gitmodules").is_file() {
        git(
            dir,
            &["submodule", "update", "--init", "--recursive", "--checkout"],
            &[],
            None,
        )?;
    }
    Ok(())
}

/// Write the shared chat into `with`'s store with its working directory in
/// the new worktree; returns the id to resume and that directory.
fn import_into(
    dir: &Path,
    rel: &Path,
    mut common: Transcript<Common>,
    with: HarnessId,
) -> Result<(String, String), String> {
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("resolving {}: {e}", dir.display()))?;
    let target = dir.join(rel);
    if let Some(existing) = target.ancestors().find(|a| a.exists()) {
        let existing = existing
            .canonicalize()
            .map_err(|e| format!("resolving {}: {e}", existing.display()))?;
        if !existing.starts_with(&dir) {
            return Err(format!(
                "the shared working directory resolves outside the worktree, to {}",
                existing.display()
            ));
        }
    }
    // Git stores no empty directories, so the session's own may be absent.
    std::fs::create_dir_all(&target)
        .map_err(|e| format!("creating {}: {e}", dir.join(rel).display()))?;
    let cwd = dir
        .join(rel)
        .canonicalize()
        .map_err(|e| format!("resolving {}: {e}", dir.join(rel).display()))?;
    if !cwd.starts_with(&dir) {
        return Err(format!(
            "the shared working directory resolves outside the worktree, to {}",
            cwd.display()
        ));
    }
    let cwd = strip_verbatim_prefix(&cwd).to_string_lossy().into_owned();
    common.meta.cwd = Some(cwd.clone());
    fresh_identity(&mut common, with, None);
    println!("worktree: {}", strip_verbatim_prefix(&dir).display());
    let resume_id = write_and_report(HarnessId::Simple, with, &common, None, None)?;
    Ok((resume_id, cwd))
}

#[cfg(test)]
mod tests {
    use super::{github_tree_url, trailer};

    #[test]
    fn only_github_remotes_get_a_tree_url() {
        let want = Some("https://github.com/o/r/tree/seam/ab12".to_string());
        assert_eq!(github_tree_url("git@github.com:o/r.git", "ab12"), want);
        assert_eq!(github_tree_url("https://github.com/o/r", "ab12"), want);
        assert_eq!(
            github_tree_url("ssh://git@github.com/o/r.git/", "ab12"),
            want
        );
        assert_eq!(github_tree_url("/tmp/bare.git", "ab12"), None);
        assert_eq!(github_tree_url("https://gitlab.com/o/r.git", "ab12"), None);
    }

    #[test]
    fn trailers_are_read_by_key() {
        assert_eq!(
            trailer("seam: x\n\nSeam-Id: a\nSeam-Cwd: sub/dir\n", "Seam-Cwd"),
            Some("sub/dir")
        );
        assert_eq!(trailer("seam: x\n", "Seam-Cwd"), None);
    }
}
