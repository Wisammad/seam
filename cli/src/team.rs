//! `seam share`, `shared` and `take`: hand a chat and the exact state of its
//! git worktree to a teammate through a `seam/<id>` branch on `origin`.
//!
//! The branch holds two commits on top of HEAD: a snapshot of the work tree
//! (uncommitted and untracked files included, gitignored files not), then one
//! that adds `.seam/chat.json`.

use std::io::Write;
use std::path::{Component, MAIN_SEPARATOR_STR, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use seam_lib::{Common, HarnessId, Transcript};

use crate::{
    document_to_common, export, fresh_identity, launch_via, strip_verbatim_prefix, style,
    write_and_report,
};

const CHAT_PATH: &str = ".seam/chat.json";

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_with(dir, args, None, "")
}

fn git_with(
    dir: &Path,
    args: &[&str],
    index: Option<&Path>,
    stdin: &str,
) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .envs(index.map(|file| ("GIT_INDEX_FILE", file)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("running git: {e}"))?;
    if let Some(mut pipe) = child.stdin.take()
        && !stdin.is_empty()
    {
        pipe.write_all(stdin.as_bytes())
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
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string())
}

fn toplevel(dir: &Path) -> Result<PathBuf, String> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .map_err(|e| format!("{} is not inside a git work tree ({e})", dir.display()))
}

/// A scratch copy of the index, so sharing never touches the real one.
struct TempIndex(PathBuf);

impl TempIndex {
    fn new(top: &Path) -> Result<Self, String> {
        let real = top.join(git(top, &["rev-parse", "--git-path", "index"])?);
        let copy = Self(real.with_file_name(format!("seam-index-{}", uuid::Uuid::new_v4())));
        // Git spots same-second edits by comparing file mtimes with the index's: keep it.
        std::fs::metadata(&real)
            .and_then(|meta| {
                let mtime = meta.modified()?;
                std::fs::copy(&real, &copy.0)?;
                let file = std::fs::File::options().write(true).open(&copy.0)?;
                file.set_modified(mtime)
            })
            .map_err(|e| format!("copying {}: {e}", real.display()))?;
        Ok(copy)
    }

    fn git(&self, top: &Path, args: &[&str]) -> Result<String, String> {
        git_with(top, args, Some(&self.0), "")
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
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
    let path = path.trim_end_matches(".git");
    Some(format!("https://github.com/{path}/tree/seam/{id}"))
}

fn is_share_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn refuse_sparse(top: &Path) -> Result<(), String> {
    let sparse = [
        "config",
        "--type=bool",
        "--default=false",
        "core.sparseCheckout",
    ];
    if git(top, &sparse)? == "true" {
        return Err(
            "this clone is a sparse checkout, so files would be missing; use a full clone".into(),
        );
    }
    Ok(())
}

/// Refuse what the snapshot would silently leave out: files git was told not to
/// look at and repositories inside this one.
fn refuse_incomplete(listing: &str) -> Result<(), String> {
    for entry in listing.split('\0') {
        let Some((flags, path)) = entry.split_once('\t') else {
            continue;
        };
        let reason = if flags.contains(" 160000 ") {
            "is a repository inside this one (a submodule or nested clone)"
        } else if flags.starts_with(|tag: char| tag == 'S' || tag.is_ascii_lowercase()) {
            "is hidden from git (skip-worktree or assume-unchanged)"
        } else {
            continue;
        };
        return Err(format!(
            "cannot share: {path} {reason}, so its changes would be lost"
        ));
    }
    Ok(())
}

pub fn cmd_share(
    source: &str,
    from: Option<HarnessId>,
    note: Option<&str>,
) -> Result<ExitCode, String> {
    let mut common = export::selected(source, from)?;
    let cwd = common
        .meta
        .cwd
        .as_deref()
        .ok_or("the session has no recorded working directory")?;
    let resolve = |dir: &Path| {
        dir.canonicalize()
            .map(|dir| strip_verbatim_prefix(&dir))
            .map_err(|e| format!("resolving {}: {e}", dir.display()))
    };
    let cwd = resolve(Path::new(cwd))?;
    let top = resolve(&toplevel(&cwd)?)?;
    let rel = cwd
        .strip_prefix(&top)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| format!("cannot share from {}", cwd.display()))?
        .replace(MAIN_SEPARATOR_STR, "/");
    common.meta.cwd = Some(rel);

    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    refuse_sparse(&top)?;
    let head = git(&top, &["rev-parse", "--verify", "HEAD"])?;
    let index = TempIndex::new(&top)?;
    index.git(&top, &["add", "-A"])?;
    refuse_incomplete(&index.git(&top, &["ls-files", "-v", "-s", "-z"])?)?;
    let tree = index.git(&top, &["write-tree"])?;
    let message = format!("seam: code snapshot {id}");
    let code = git(&top, &["commit-tree", &tree, "-p", &head, "-m", &message])?;

    let chat = export::render(&common)?;
    let blob = git_with(&top, &["hash-object", "-w", "--stdin"], None, &chat)?;
    let entry = format!("100644,{blob},{CHAT_PATH}");
    index.git(&top, &["update-index", "--add", "--cacheinfo", &entry])?;
    let tree = index.git(&top, &["write-tree"])?;
    let subject = note
        .or(common.meta.title.as_deref())
        .unwrap_or("shared chat");
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    let message = format!("seam: {subject}");
    let commit = git(&top, &["commit-tree", &tree, "-p", &code, "-m", &message])?;
    let refspec = format!("{commit}:refs/heads/seam/{id}");
    git(&top, &["push", "--no-follow-tags", "origin", &refspec])?;

    println!("shared as branch seam/{id}");
    println!("teammate: seam take {id} --with <harness>");
    if let Some(url) = github_tree_url(&git(&top, &["remote", "get-url", "--push", "origin"])?, &id)
    {
        println!("{url}");
    }
    println!(
        "included: tracked files and new files not gitignored (so not .env), plus any unpushed commits"
    );
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_shared() -> Result<ExitCode, String> {
    let top = toplevel(Path::new("."))?;
    let refspec = "+refs/heads/seam/*:refs/remotes/origin/seam/*";
    git(&top, &["fetch", "--prune", "origin", refspec])?;
    let list = git(
        &top,
        &[
            "for-each-ref",
            "refs/remotes/origin/seam/",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=4)  %(authorname)  %(committerdate:relative)  %(contents:subject)",
        ],
    )?;
    if list.is_empty() {
        println!("no shared chats on origin");
    }
    for row in list.lines() {
        println!("{}", style::scrub(row));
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
        std::path::absolute(dir).map_err(|e| format!("resolving {}: {e}", dir.display()))?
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
    let dir_arg = dir
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", dir.display()))?;
    let branch = format!("seam/{id}");
    if !git(&top, &["branch", "--list", &branch])?.is_empty() {
        return Err(format!("branch {branch} already exists here"));
    }
    refuse_sparse(&top)?;

    let shared = format!("refs/remotes/origin/{branch}");
    let refspec = format!("+refs/heads/{branch}:{shared}");
    git(&top, &["fetch", "origin", &refspec])
        .map_err(|e| format!("no shared chat {id} on origin ({e})"))?;
    let chat = git(&top, &["show", &format!("{shared}:{CHAT_PATH}")])?;
    let common = document_to_common(&chat, None)?;

    let code = format!("{shared}^");
    let add = ["worktree", "add", "-b", &branch, dir_arg, &code];
    let imported = git(&top, &add).and_then(|_| import_into(&dir, &branch, common, with));
    let (resume_id, cwd) = match imported {
        Ok(imported) => imported,
        Err(e) => {
            // Undo this attempt's worktree and branch so a retry starts clean.
            let _ = git(&top, &["worktree", "remove", "--force", dir_arg]);
            let _ = git(&top, &["branch", "-D", &branch]);
            return Err(e);
        }
    };
    println!("working directory: {cwd}");
    launch_via(with, &resume_id, Some(&cwd), !no_resume, false, &[])
}

/// Write the shared chat into `with`'s store with its working directory in
/// the new worktree; returns the id to resume and that directory.
fn import_into(
    dir: &Path,
    branch: &str,
    mut common: Transcript<Common>,
    with: HarnessId,
) -> Result<(String, String), String> {
    let rel = common
        .meta
        .cwd
        .take()
        .ok_or("the shared chat has no working directory")?;
    let resolve = |path: &Path| {
        path.canonicalize()
            .map_err(|e| format!("resolving {}: {e}", path.display()))
    };
    let dir = resolve(dir)?;
    let cwd = dir.join(&rel);
    // The share comes from someone else: neither `..` nor a symlink may lead out of the worktree.
    let mut parts = Path::new(&rel).components();
    let existing = cwd.ancestors().find(|a| a.exists()).unwrap_or(&dir);
    if rel.contains(char::is_control)
        || !parts.all(|c| matches!(c, Component::Normal(_)))
        || !resolve(existing)?.starts_with(&dir)
    {
        return Err(format!(
            "refusing the shared working directory {rel:?}: not inside the repository"
        ));
    }
    // Git stores no empty directories, so the session's own may be absent.
    std::fs::create_dir_all(&cwd).map_err(|e| format!("creating {}: {e}", cwd.display()))?;
    let cwd = strip_verbatim_prefix(&resolve(&cwd)?)
        .to_string_lossy()
        .into_owned();
    common.meta.cwd = Some(cwd.clone());
    common.meta.git_branch = Some(branch.to_string());
    fresh_identity(&mut common, with, None);
    let resume_id = write_and_report(HarnessId::Simple, with, &common, None, None)?;
    Ok((resume_id, cwd))
}

#[cfg(test)]
mod tests {
    use super::github_tree_url;

    #[test]
    fn only_github_remotes_get_a_tree_url() {
        let want = Some("https://github.com/o/r/tree/seam/ab12".to_string());
        assert_eq!(github_tree_url("git@github.com:o/r.git", "ab12"), want);
        assert_eq!(github_tree_url("https://github.com/o/r", "ab12"), want);
        assert_eq!(
            github_tree_url("ssh://git@github.com/o/r.git", "ab12"),
            want
        );
        assert_eq!(github_tree_url("/tmp/bare.git", "ab12"), None);
    }
}
