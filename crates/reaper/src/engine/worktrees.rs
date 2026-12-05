//! Finished worktrees, removed. Agents make a worktree for each piece of work and leave it
//! behind when they're done, with its dependencies and builds, holding disk. One goes once
//! nobody has worked in it for a while (`reap.worktrees`), nothing runs in it, its branch is
//! merged, and nothing in it is uncommitted. `git worktree remove` keeps the branch, so `git
//! worktree add` brings it back, and refuses a worktree with changes or submodules.
//!
//! The one place reaper runs git in a repository. A repository's config can make git run
//! commands, and reaper runs outside any sandbox the agent is kept in, so git runs here with
//! `core.fsmonitor` and hooks off, and not at all where the repository's own config names a
//! filter. Which worktrees there are is read from the repository's files, and one is only
//! touched when its files and the repository's name each other, as git's own do.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use super::vcs::{self, Kind};

/// A branch is merged when one of these that exists has it: the remote's default branch, or a
/// local main.
const MERGED_INTO: &[&str] = &["refs/remotes/origin/HEAD", "refs/heads/main", "refs/heads/master"];

#[derive(Debug, PartialEq)]
pub struct Removed {
    pub path: PathBuf,
    pub branch: String,
}

struct Worktree {
    path: PathBuf,
    /// `refs/heads/…`
    branch: String,
    /// When anyone last worked in it, as far as its files say.
    active: SystemTime,
}

/// The repository `dir` is in, as the git directory its worktrees are listed in.
pub fn repository(dir: &Path) -> Option<PathBuf> {
    let (root, Kind::Git) = vcs::find(dir)? else { return None };
    let dot = root.join(".git");
    if dot.is_dir() {
        return dot.canonicalize().ok();
    }
    let own = gitdir(&root)?;
    let common = fs::read_to_string(own.join("commondir")).ok()?;
    own.join(common.trim()).canonicalize().ok()
}

/// Removes the repository's finished worktrees, except the one `here` is in, and says which.
pub fn tidy(repository: &Path, here: &Path, quiet: Duration) -> Vec<Removed> {
    let here = here.canonicalize().unwrap_or_else(|_| here.to_path_buf());
    let now = SystemTime::now();
    let mut finished: Vec<Worktree> = worktrees(repository)
        .into_iter()
        .filter(|w| !here.starts_with(&w.path) && now.duration_since(w.active).unwrap_or_default() >= quiet)
        .collect();
    if finished.is_empty() {
        return Vec::new();
    }
    let Some(busy) = working_dirs() else { return Vec::new() };
    let merged = merged(repository);
    finished.retain(|w| merged.contains(&w.branch) && !busy.iter().any(|dir| dir.starts_with(&w.path)));
    finished
        .into_iter()
        .filter(|w| !filtered(&w.path) && remove(repository, &w.path))
        .map(|w| Removed { branch: w.branch.trim_start_matches("refs/heads/").to_string(), path: w.path })
        .collect()
}

/// The git directory a worktree's `.git` file names.
fn gitdir(worktree: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(worktree.join(".git")).ok()?;
    let named = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    worktree.join(named).canonicalize().ok()
}

/// The repository's worktrees that are on a branch, not locked, and named by their own `.git`
/// file as well as by the repository.
fn worktrees(repository: &Path) -> Vec<Worktree> {
    let Ok(entries) = fs::read_dir(repository.join("worktrees")) else { return Vec::new() };
    let worktree = |admin: PathBuf| {
        let admin = admin.canonicalize().ok()?;
        if admin.join("locked").exists() {
            return None;
        }
        let dot_git = admin.join(fs::read_to_string(admin.join("gitdir")).ok()?.trim());
        let path = dot_git.parent()?.canonicalize().ok()?;
        (gitdir(&path)? == admin).then_some(())?;
        let branch = fs::read_to_string(admin.join("HEAD")).ok()?.trim().strip_prefix("ref: ")?.to_string();
        branch.starts_with("refs/heads/").then_some(())?;
        let active = [admin.join("HEAD"), admin.join("index"), admin.join("logs/HEAD"), path.clone()]
            .iter()
            .filter_map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
            .max()?;
        Some(Worktree { path, branch, active })
    };
    entries.flatten().filter_map(|entry| worktree(entry.path())).collect()
}

/// Where each process this user can see is working. `None` where that can't be told, and then
/// nothing is removed.
fn working_dirs() -> Option<Vec<PathBuf>> {
    if let Ok(entries) = fs::read_dir("/proc") {
        return Some(entries.flatten().filter_map(|e| fs::read_link(e.path().join("cwd")).ok()).collect());
    }
    let out = Command::new("lsof").args(["-d", "cwd", "-F", "n"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let text = String::from_utf8(out.ok()?.stdout).ok()?;
    let dirs: Vec<PathBuf> = text.lines().filter_map(|l| l.strip_prefix('n')).map(PathBuf::from).collect();
    (!dirs.is_empty()).then_some(dirs)
}

/// git, kept from running what a repository's config names: no fsmonitor, no hooks, no prompts,
/// and none of the `GIT_` settings of whoever started reaper.
fn git(repository: &Path) -> Command {
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            git.env_remove(key);
        }
    }
    git.args(["-c", "core.fsmonitor=", "-c", "core.hooksPath=/dev/null", "-C"])
        .arg(repository)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    git
}

/// The branches merged into any of `MERGED_INTO` there is, as `refs/heads/…`.
fn merged(repository: &Path) -> BTreeSet<String> {
    let mut merged = BTreeSet::new();
    for into in MERGED_INTO {
        let listed = git(repository)
            .args(["for-each-ref", "--format=%(refname)", &format!("--merged={into}"), "refs/heads/"])
            .stdout(Stdio::piped())
            .output();
        if let Ok(out) = listed
            && out.status.success()
        {
            merged.extend(String::from_utf8_lossy(&out.stdout).lines().map(String::from));
        }
    }
    merged
}

/// Whether the repository's own config names a filter, which git runs on a file it reads and
/// which can't be turned off without knowing its name. The person's global config is theirs
/// (git-lfs puts its filter there). Not knowing counts as one.
fn filtered(worktree: &Path) -> bool {
    let listed = git(worktree)
        .args(["config", "--show-scope", "--includes", "--get-regexp", r"^filter\."])
        .stdout(Stdio::piped())
        .output();
    match listed {
        Ok(out) if out.status.code() == Some(1) => false,
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| !matches!(l.split('\t').next(), Some("system" | "global"))),
        _ => true,
    }
}

/// `git worktree remove`, which refuses a worktree with changes or submodules.
fn remove(repository: &Path, worktree: &Path) -> bool {
    git(repository).args(["worktree", "remove"]).arg(worktree).status().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::engine::tests::{Sandbox, git as setup};
    use crate::hosts::pi::reply;

    const QUIET: Duration = Duration::ZERO;

    /// A repository with a main branch, and a worktree on `branch` beside it with a commit of
    /// its own, merged into main when `merge`.
    struct Repo {
        root: PathBuf,
        main: PathBuf,
    }

    impl Repo {
        fn new(name: &str) -> Option<Self> {
            crate::hosts::on_path("git")?;
            let root = std::env::temp_dir().join(format!("reaper-worktrees-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let main = root.join("app");
            fs::create_dir_all(&main).unwrap();
            setup(&main, &["init", "-q", "-b", "main"]);
            fs::write(main.join("a"), "a").unwrap();
            setup(&main, &["add", "a"]);
            setup(&main, &["commit", "-qm", "a"]);
            Some(Self { root: root.canonicalize().unwrap(), main: main.canonicalize().unwrap() })
        }

        fn worktree(&self, branch: &str, merge: bool) -> PathBuf {
            let tree = self.root.join(format!("app-worktrees/{branch}"));
            setup(&self.main, &["worktree", "add", "-q", "-b", branch, tree.to_str().unwrap()]);
            fs::write(tree.join(branch), branch).unwrap();
            setup(&tree, &["add", branch]);
            setup(&tree, &["commit", "-qm", branch]);
            if merge {
                setup(&self.main, &["merge", "-q", "--no-edit", branch]);
            }
            tree
        }

        fn repository(&self) -> PathBuf {
            repository(&self.main).unwrap()
        }

        fn tidy(&self) -> Vec<String> {
            let removed = tidy(&self.repository(), &self.main, QUIET);
            removed.into_iter().map(|r| r.branch).collect()
        }

        fn has_branch(&self, branch: &str) -> bool {
            fs::read_to_string(self.repository().join("refs/heads").join(branch)).is_ok()
        }
    }

    #[test]
    fn a_finished_worktree_goes_and_its_branch_stays() {
        let Some(repo) = Repo::new("finished") else { return };
        let tree = repo.worktree("done", true);
        assert_eq!(repository(&tree.join("sub/dir")), repository(&tree), "found from anywhere in it");
        assert_eq!(repository(&tree), Some(repo.repository()), "a worktree's repository is the main one's");
        assert_eq!(repo.tidy(), ["done"]);
        assert!(!tree.exists());
        assert!(repo.has_branch("done"));
    }

    #[test]
    fn work_that_isnt_finished_stays() {
        let Some(repo) = Repo::new("unfinished") else { return };
        let open = repo.worktree("open", false);
        let changed = repo.worktree("changed", true);
        fs::write(changed.join("notes"), "half done").unwrap();
        let locked = repo.worktree("locked", true);
        setup(&repo.main, &["worktree", "lock", locked.to_str().unwrap()]);
        let running = repo.worktree("running", true);
        let mut server = Command::new("sleep").arg("30").current_dir(&running).spawn().unwrap();
        let here = repo.worktree("here", true);

        let removed = tidy(&repo.repository(), &here, QUIET);
        let _ = server.kill();
        let _ = server.wait();
        assert_eq!(removed, []);
        assert!([open, changed, locked, running, here].iter().all(|tree| tree.exists()));

        let recent = repo.worktree("recent", true);
        assert_eq!(tidy(&repo.repository(), &repo.main, Duration::from_secs(3600)), []);
        assert!(recent.exists(), "worked in within the hour");
    }

    /// A script at `dir/name` that leaves `name.ran` in the repository's folder when it runs.
    fn planted(repo: &Repo, dir: &Path, name: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join(name);
        fs::write(&script, format!("#!/bin/sh\ntouch {}/{name}.ran\n", repo.root.display())).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script.to_str().unwrap().to_string()
    }

    fn ran(repo: &Repo) -> Vec<PathBuf> {
        let marks = fs::read_dir(&repo.root).unwrap().flatten().map(|e| e.path());
        marks.filter(|p| p.extension().is_some_and(|x| x == "ran")).collect()
    }

    #[test]
    fn the_repositorys_hooks_and_fsmonitor_never_run() {
        let Some(repo) = Repo::new("hooks") else { return };
        let tree = repo.worktree("done", true);
        let hooks = repo.root.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        planted(&repo, &hooks, "post-index-change");
        setup(&repo.main, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
        setup(&repo.main, &["config", "core.fsmonitor", &planted(&repo, &repo.root, "fsmonitor")]);
        // Written again as it was: git has to look inside it.
        fs::write(tree.join("done"), "done").unwrap();

        assert_eq!(repo.tidy(), ["done"]);
        assert_eq!(ran(&repo), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_filter_in_the_repositorys_config_keeps_git_out() {
        let Some(repo) = Repo::new("filter") else { return };
        let tree = repo.worktree("done", true);
        let filter = repo.root.join("filter.cfg");
        let clean = planted(&repo, &repo.root, "clean");
        fs::write(&filter, format!("[filter \"x\"]\n\tclean = {clean}\n")).unwrap();
        setup(&repo.main, &["config", "include.path", filter.to_str().unwrap()]);
        fs::write(tree.join(".gitattributes"), "* filter=x\n").unwrap();

        assert_eq!(repo.tidy(), Vec::<String>::new(), "even included");
        assert!(tree.exists());
        assert_eq!(ran(&repo), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_prompt_tidies_its_repository_at_most_hourly() {
        let Some(repo) = Repo::new("prompt") else { return };
        let sandbox = Sandbox::new("tidy");
        let engine = sandbox.engine("reap: { worktrees: 1ms }");
        let warm = json!({ "op": "warm", "agent": "s1", "dir": repo.main, "goal": "Ship it." });
        let done = repo.worktree("done", true);
        std::thread::sleep(Duration::from_millis(20));
        reply(&engine, &warm);
        assert!(!done.exists());
        let log = fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        let removed: Value = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .find(|e: &Value| e["type"] == "worktree.removed")
            .unwrap();
        assert_eq!(
            (&removed["agent"], &removed["branch"], &removed["path"]),
            (&json!("s1"), &json!("done"), &json!(done))
        );

        let later = repo.worktree("later", true);
        std::thread::sleep(Duration::from_millis(20));
        reply(&engine, &warm);
        assert!(later.exists(), "looked over already this hour");
        reply(&Sandbox::new("tidy-off").engine("reap: { worktrees: off }"), &warm);
        assert!(later.exists(), "off");
    }

    #[test]
    fn a_worktree_that_doesnt_name_its_repository_back_is_left_alone() {
        let Some(repo) = Repo::new("backlink") else { return };
        let tree = repo.worktree("done", true);
        let elsewhere = repo.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join(".git"), "gitdir: /nowhere\n").unwrap();
        fs::write(elsewhere.join("precious"), "keep").unwrap();
        let admin = gitdir(&tree).unwrap();
        fs::write(admin.join("gitdir"), format!("{}\n", elsewhere.join(".git").display())).unwrap();

        assert_eq!(repo.tidy(), Vec::<String>::new());
        assert!(elsewhere.join("precious").exists() && tree.exists());
    }
}
