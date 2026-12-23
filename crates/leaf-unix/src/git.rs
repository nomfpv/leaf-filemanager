//! Linux twin of rf_win::git (same code, exact-case paths, no console flags). Status: REAL
//! Git integration for the details view (per-file state column / colours) and the status bar
//! (branch, ahead/behind). Shells out to the user's `git` with `status --porcelain=v2 -z`
//! instead of linking libgit2: no extra binary size, and identical results to the command line
//! (ignore rules, submodules, sparse checkout, ...). Blocking: call off the UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};


#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileState {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Ignored,
    Conflicted,
}

impl FileState {
    /// Priority when folding several descendants into one folder state.
    fn rank(self) -> u8 {
        match self {
            FileState::Conflicted => 4,
            FileState::Modified | FileState::Added | FileState::Deleted | FileState::Renamed => 3,
            FileState::Untracked => 2,
            FileState::Ignored => 1,
        }
    }

    /// Short Turkish label for tooltips / a state column.
    pub fn label(self) -> &'static str {
        match self {
            FileState::Modified => "Modified",
            FileState::Added => "Added",
            FileState::Deleted => "Deleted",
            FileState::Renamed => "Renamed",
            FileState::Untracked => "Untracked",
            FileState::Ignored => "Ignored",
            FileState::Conflicted => "Conflict",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GitStatus {
    /// Repository root the paths below are relative to.
    pub root: PathBuf,
    /// Current branch, or `HEAD (abc1234)` when detached.
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    /// Repo-relative path -> state. Untracked / ignored folders appear as one entry for the
    /// whole folder (git collapses them), not per file.
    pub files: HashMap<PathBuf, FileState>,
    /// Derived: repo-relative folder -> aggregated state of tracked-or-untracked descendants
    /// (ignored descendants do not propagate). Built by [`GitStatus::reindex`].
    pub dirs: HashMap<PathBuf, FileState>,
}

impl GitStatus {
    /// Rebuilds [`dirs`](Self::dirs) from [`files`](Self::files). Call after editing `files`.
    pub fn reindex(&mut self) {
        let mut dirs: HashMap<PathBuf, FileState> = HashMap::new();
        for (p, &st) in &self.files {
            if st == FileState::Ignored {
                continue;
            }
            // Any change below a folder shows the folder as Modified; Untracked / Conflicted stay.
            let folded = match st {
                FileState::Conflicted => FileState::Conflicted,
                FileState::Untracked => FileState::Untracked,
                _ => FileState::Modified,
            };
            for a in p.ancestors().skip(1) {
                if a.as_os_str().is_empty() {
                    break;
                }
                dirs.entry(a.to_path_buf())
                    .and_modify(|cur| {
                        if folded.rank() > cur.rank() || (folded.rank() == cur.rank() && folded == FileState::Modified) {
                            *cur = folded;
                        }
                    })
                    .or_insert(folded);
            }
        }
        self.dirs = dirs;
    }

    /// True when nothing differs from HEAD (ignored files do not count).
    pub fn is_clean(&self) -> bool {
        self.files.values().all(|&s| s == FileState::Ignored)
    }
}

/// Walks up from `dir` looking for a `.git` entry (directory, or file for worktrees and
/// submodules). Pure filesystem check, cheap enough for every navigation.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|a| a.join(".git").exists()).filter(|a| !too_wide(a)).map(Path::to_path_buf)
}

/// A `.git` in the user's home folder or at the top of a drive is not treated as a project: a status there walks the whole
/// profile or drive (seen: a stray home-folder repository kept `git status` busy for hours on every folder under it).
fn too_wide(root: &Path) -> bool {
    if root.parent().is_none() {
        return true;
    }
    let plain = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(std::path::PathBuf::from);
    home.is_some_and(|h| plain(&h) == plain(root))
}

/// git in `root`, with no arguments yet: they go on through [`leaf_proc::git::args`], never directly.
fn git_cmd(root: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--no-optional-locks")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    c
}

/// [`git_cmd`] with `args`; fails for a writing call that needs a filter of the repository the user has not allowed.
fn git_with(root: &Path, args: &[&str]) -> Result<Command> {
    let mut c = git_cmd(root);
    leaf_proc::git::args(&mut c, root, args).map_err(anyhow::Error::msg)?;
    Ok(c)
}

/// How long a `git status` may run before it is killed (a hung one, a share that does not answer, must not live on).
const STATUS_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
/// The same for the `git log` behind the commit columns.
const LOG_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
/// The same for the other short git calls (config, branch, one commit).
const RUN_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);


/// `Command::output` with a time limit: a git still running after `limit` is ended with everything it started, and the call fails. At most
/// a few gits run at once in the whole app (the rest wait), and they end with leaf.
fn output_within(c: &mut Command, limit: std::time::Duration) -> std::io::Result<std::process::Output> {
    let _turn = leaf_proc::GIT.enter();
    leaf_proc::output_helper(c, Some(limit))
}

/// Runs `git status` for the repository at `repo_root` (use [`repo_root`] to find it).
/// Errors when git is not installed or the command fails.
pub fn status(repo_root: &Path) -> Result<GitStatus> {
    let mut c = git_with(repo_root, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal", "--ignored=traditional"])?;
    let out = output_within(&mut c, STATUS_LIMIT)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("Git not found (not installed or not on PATH)")
            } else {
                anyhow::Error::new(e).context("couldn't run git")
            }
        })?;
    if !out.status.success() {
        bail!("git status failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(parse_porcelain_v2(repo_root, &out.stdout))
}

fn map_xy(kind: char, x: char, y: char) -> FileState {
    if kind == '2' {
        FileState::Renamed
    } else if x == 'D' || y == 'D' {
        FileState::Deleted
    } else if x == 'A' || y == 'A' {
        FileState::Added
    } else {
        FileState::Modified
    }
}

/// Parses `git status --porcelain=v2 --branch -z` output. Tolerant: unknown or malformed
/// records are skipped.
pub fn parse_porcelain_v2(root: &Path, raw: &[u8]) -> GitStatus {
    let text = String::from_utf8_lossy(raw);
    let mut st = GitStatus { root: root.to_path_buf(), ..Default::default() };
    let mut oid = String::new();
    let mut recs = text.split('\0');
    while let Some(rec) = recs.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix("# ") {
            if let Some(v) = h.strip_prefix("branch.oid ") {
                oid = v.to_string();
            } else if let Some(v) = h.strip_prefix("branch.head ") {
                st.branch = v.to_string();
            } else if let Some(v) = h.strip_prefix("branch.ab ") {
                for tok in v.split_whitespace() {
                    if let Some(n) = tok.strip_prefix('+') {
                        st.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = tok.strip_prefix('-') {
                        st.behind = n.parse().unwrap_or(0);
                    }
                }
            }
            continue;
        }
        let mut chars = rec.chars();
        let kind = chars.next().unwrap_or(' ');
        let (state, path) = match kind {
            '1' => {
                // 1 XY sub mH mI mW hH hI path  (path may contain spaces => splitn(9))
                let f: Vec<&str> = rec.splitn(9, ' ').collect();
                if f.len() < 9 {
                    continue;
                }
                let mut xy = f[1].chars();
                (map_xy('1', xy.next().unwrap_or('.'), xy.next().unwrap_or('.')), f[8])
            }
            '2' => {
                // 2 XY sub mH mI mW hH hI Xscore path \0 origPath
                let f: Vec<&str> = rec.splitn(10, ' ').collect();
                let _orig = recs.next(); // consumed: the old path is not a separate record
                if f.len() < 10 {
                    continue;
                }
                (FileState::Renamed, f[9])
            }
            'u' => {
                // u XY sub m1 m2 m3 mW h1 h2 h3 path
                let f: Vec<&str> = rec.splitn(11, ' ').collect();
                if f.len() < 11 {
                    continue;
                }
                (FileState::Conflicted, f[10])
            }
            '?' => match rec.get(2..) {
                Some(p) => (FileState::Untracked, p),
                None => continue,
            },
            '!' => match rec.get(2..) {
                Some(p) => (FileState::Ignored, p),
                None => continue,
            },
            _ => continue,
        };
        let p = path.trim_end_matches('/');
        if !p.is_empty() {
            st.files.insert(PathBuf::from(p), state);
        }
    }
    if st.branch == "(detached)" {
        let short: String = oid.chars().take(7).collect();
        st.branch = if short.is_empty() { "HEAD".into() } else { format!("HEAD ({short})") };
    }
    st.reindex();
    st
}

/// `path` relative to `root`, comparing components exactly (Linux).
fn rel_to(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut rc = root.components();
    let mut pc = path.components();
    loop {
        match (rc.next(), pc.next()) {
            (None, rest) => {
                let mut out = PathBuf::new();
                if let Some(c) = rest {
                    out.push(c.as_os_str());
                }
                out.extend(pc.map(|c| c.as_os_str()));
                return Some(out);
            }
            (Some(a), Some(b)) if a.as_os_str() == b.as_os_str() => {}
            _ => return None,
        }
    }
}

/// State of the entry `name` inside the listed folder `dir` (absolute path inside the repo).
/// Files report their own state. Folders report the aggregate of their descendants (any
/// changed descendant -> `Modified`, conflict wins, then `Untracked`); a folder inside an
/// untracked or ignored folder inherits that state. `None` = clean / not in the repo.
pub fn state_for_child(status: &GitStatus, dir: &Path, name: &str) -> Option<FileState> {
    let child = rel_to(&status.root, dir)?.join(name);
    if let Some(&s) = status.files.get(&child) {
        return Some(s);
    }
    // Inside a collapsed untracked / ignored folder?
    for a in child.ancestors().skip(1) {
        if a.as_os_str().is_empty() {
            break;
        }
        if let Some(&s @ (FileState::Untracked | FileState::Ignored)) = status.files.get(a) {
            return Some(s);
        }
    }
    status.dirs.get(&child).copied()
}

/// The different states the direct children of `dir` show (what [`state_for_child`] answers for them), found from the status
/// alone and not child by child: for a list that wants to know what its status column will hold. Empty: every child is clean, or
/// `dir` is not in the repository.
pub fn states_in(status: &GitStatus, dir: &Path) -> Vec<FileState> {
    let Some(rel) = rel_to(&status.root, dir) else { return Vec::new() };
    let mut out: Vec<FileState> = Vec::new();
    let mut add = |s: FileState| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    // the folder is, or lies inside, an untracked or ignored folder: every child inherits that
    for a in rel.ancestors().take_while(|a| !a.as_os_str().is_empty()) {
        if let Some(&s @ (FileState::Untracked | FileState::Ignored)) = status.files.get(a) {
            add(s);
        }
    }
    for (p, s) in status.files.iter().chain(status.dirs.iter()) {
        if p.parent() == Some(rel.as_path()) {
            add(*s);
        }
    }
    out
}


// ---------------------------------------------------------------------------------------------
// Branches, checkout, network operations, last commit. All blocking: call off the UI thread.
// ---------------------------------------------------------------------------------------------

fn spawn_err(e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow::anyhow!("Git not found (not installed or not on PATH)")
    } else {
        anyhow::Error::new(e).context("couldn't run git")
    }
}

/// Runs git and returns the raw output (even on a non-zero exit).
fn run_git(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut c = git_with(root, args)?;
    let _turn = leaf_proc::GIT.enter();
    leaf_proc::output_helper(&mut c, Some(RUN_LIMIT)).map_err(spawn_err)
}

/// Runs git and returns stdout; on failure bails with `what: <stderr>`.
fn git_text(root: &Path, args: &[&str], what: &str) -> Result<String> {
    let out = run_git(root, args)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { err };
        bail!("{what}: {}", err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A local or remote-tracking branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// `main` for local branches, `origin/main` for remote-tracking ones.
    pub name: String,
    pub is_remote: bool,
    /// The currently checked-out branch.
    pub is_head: bool,
    /// Short name of the upstream (`origin/main`), local branches only.
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

/// Lists local branches (HEAD first, then by name) followed by remote-tracking branches
/// (by name). Symbolic `origin/HEAD` refs are skipped.
pub fn branches(root: &Path) -> Result<Vec<Branch>> {
    let text = git_text(
        root,
        &[
            "for-each-ref",
            "--format=%(HEAD)%00%(refname)%00%(upstream:short)%00%(upstream:track,nobracket)",
            "refs/heads",
            "refs/remotes",
        ],
        "Couldn't list the branches",
    )?;
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() < 4 {
            continue;
        }
        let (is_head, refname, upstream, track) = (f[0].trim() == "*", f[1], f[2], f[3]);
        if let Some(n) = refname.strip_prefix("refs/heads/") {
            let (mut ahead, mut behind) = (0, 0);
            for part in track.split(',') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("ahead ") {
                    ahead = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("behind ") {
                    behind = v.trim().parse().unwrap_or(0);
                }
            }
            local.push(Branch {
                name: n.to_string(),
                is_remote: false,
                is_head,
                upstream: (!upstream.is_empty()).then(|| upstream.to_string()),
                ahead,
                behind,
            });
        } else if let Some(n) = refname.strip_prefix("refs/remotes/") {
            if n.ends_with("/HEAD") || !n.contains('/') {
                continue;
            }
            remote.push(Branch { name: n.to_string(), is_remote: true, is_head: false, upstream: None, ahead: 0, behind: 0 });
        }
    }
    local.sort_by(|a, b| b.is_head.cmp(&a.is_head).then_with(|| a.name.cmp(&b.name)));
    remote.sort_by(|a, b| a.name.cmp(&b.name));
    local.extend(remote);
    Ok(local)
}

/// What to do with uncommitted changes when switching branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutMode {
    /// Plain switch; fails when local changes would be overwritten.
    Normal,
    /// Stash (including untracked files), switch, then pop the stash.
    Stash,
    /// Take every uncommitted change (new files too) out of the way, then switch. It is kept in a stash: never destroyed.
    Discard,
}

enum Target {
    Local(String),
    /// Remote-tracking ref (`origin/foo`) without a local branch yet: create and track.
    Track(String),
}

fn ref_exists(root: &Path, full_ref: &str) -> bool {
    run_git(root, &["show-ref", "--verify", "--quiet", full_ref]).map(|o| o.status.success()).unwrap_or(false)
}

fn resolve_target(root: &Path, branch: &str) -> Result<Target> {
    if branch.starts_with('-') || branch.is_empty() {
        bail!("Invalid branch name: {branch}");
    }
    if ref_exists(root, &format!("refs/heads/{branch}")) {
        return Ok(Target::Local(branch.to_string()));
    }
    if ref_exists(root, &format!("refs/remotes/{branch}")) {
        let local = branch.split_once('/').map(|(_, n)| n).unwrap_or(branch);
        if ref_exists(root, &format!("refs/heads/{local}")) {
            return Ok(Target::Local(local.to_string()));
        }
        return Ok(Target::Track(branch.to_string()));
    }
    bail!("Branch not found: {branch}")
}

/// Never `--force`: git itself refuses to touch what is not committed, and with the flag ignored files too (it overwrites them
/// without a word otherwise).
fn switch_to(root: &Path, target: &Target) -> Result<()> {
    let mut args: Vec<&str> = vec!["switch", "--no-overwrite-ignore"];
    match target {
        Target::Local(n) => args.push(n),
        Target::Track(r) => {
            args.push("--track");
            args.push(r);
        }
    }
    let out = run_git(root, &args)?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err.trim();
    if err.contains("overwritten") || err.contains("would be lost") {
        bail!("Couldn't switch the branch: local changes conflict. Stash or discard the changes.\n{err}");
    }
    bail!("Couldn't switch the branch: {err}")
}

/// What is not committed, by path: files git has from an earlier commit that differ now, and new files never committed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pending {
    pub changed: Vec<String>,
    pub new: Vec<String>,
}

pub fn pending_changes(root: &Path) -> Result<Pending> {
    let out = git_text(root, &["status", "--porcelain", "-z", "--untracked-files=all"], "git status failed")?;
    let mut p = Pending::default();
    let mut records = out.split('\0');
    while let Some(r) = records.next() {
        let (Some(xy), Some(path)) = (r.get(..2), r.get(3..)) else { continue };
        // (a rename or copy is followed by the path it came from)
        if xy.contains(['R', 'C']) {
            records.next();
        }
        if xy == "??" || matches!(xy, "A " | "AM" | "AD" | " A") {
            p.new.push(path.to_string());
        } else {
            p.changed.push(path.to_string());
        }
    }
    Ok(p)
}

/// Ignored files here that the other branch has a file of its own for. Asked before anything is stashed or switched: a stash does
/// not take them, so bringing changes along or discarding them cannot help.
fn refuse_ignored_in_the_way(root: &Path, target: &Target) -> Result<()> {
    let rev = match target {
        Target::Local(n) => format!("refs/heads/{n}"),
        Target::Track(r) => format!("refs/remotes/{r}"),
    };
    // (no commit yet: nothing to compare, git's own refusal is left)
    let Ok(added) = git_text(root, &["diff", "--name-only", "-z", "--no-renames", "--diff-filter=A", "HEAD", &rev, "--"], "") else { return Ok(()) };
    let mut found: Vec<String> = Vec::new();
    for path in added.split('\0').filter(|p| !p.is_empty()) {
        // what is there at that path, or the file where the other branch has a folder
        let there = Path::new(path)
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .find_map(|a| std::fs::symlink_metadata(root.join(a)).ok().map(|m| (a, m.is_dir())));
        let Some((at, dir)) = there else { continue };
        if dir && at != Path::new(path) {
            continue;
        }
        let at = at.to_string_lossy().into_owned();
        if !found.contains(&at) && run_git(root, &["check-ignore", "-q", "--", &at])?.status.success() {
            found.push(at);
        }
    }
    if !found.is_empty() {
        bail!(
            "Couldn't switch the branch: an ignored file is in the way. The other branch has its own file there: move or rename yours, then switch again.\n{}",
            listed(&found)
        );
    }
    Ok(())
}

/// A stash leaf made: its commit, and the message it is listed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub sha: String,
    pub name: String,
}

impl Kept {
    pub fn how_back(&self) -> String {
        format!("The changes are in the git stash \"{}\". To get them back: git stash apply --index {}", self.name, self.sha)
    }
}

/// The stash list, newest first, as (commit, message). It is one list for all worktrees of a repository, and other programs add to
/// it at any time: ours is found by what it is, never taken for "the newest".
fn stashes(root: &Path) -> Result<Vec<(String, String)>> {
    let list = git_text(root, &["stash", "list", "--format=%H %gs"], "Couldn't read the stash list (the changes may be in it: git stash list)")?;
    Ok(list.lines().filter_map(|l| l.split_once(' ')).map(|(h, s)| (h.to_string(), s.to_string())).collect())
}

/// Stashes everything, new files included, under a message nobody else uses. `None` when git made no stash: there was nothing it
/// can take (changes inside a submodule alone).
fn stash_all(root: &Path, message: &str, what: &str) -> Result<Option<Kept>> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!("{message} [{}-{stamp}]", std::process::id());
    let r = git_text(root, &["stash", "push", "--include-untracked", "-m", &name], what);
    let kept = stashes(root)?.into_iter().find(|(_, s)| s.ends_with(&name)).map(|(sha, _)| Kept { sha, name });
    match (r, kept) {
        (Ok(_), kept) => Ok(kept),
        (Err(e), Some(k)) => bail!("{e}\n{}", k.how_back()),
        (Err(e), None) => Err(e),
    }
}

/// Puts our stash back and, only when that worked, takes it off the list.
fn stash_back(root: &Path, kept: &Kept) -> Result<()> {
    if let Err(e) = git_text(root, &["stash", "apply", "--index", &kept.sha], "git stash apply failed") {
        // (what was staged may not fit another branch: without it then, when the first try touched nothing)
        if has_changes(root) {
            return Err(e);
        }
        git_text(root, &["stash", "apply", &kept.sha], "git stash apply failed")?;
    }
    if let Some(n) = stashes(root)?.iter().position(|(sha, _)| *sha == kept.sha) {
        let _ = run_git(root, &["stash", "drop", "-q", &format!("stash@{{{n}}}")]);
    }
    Ok(())
}

/// Switches to `branch`. A remote-tracking name (`origin/foo`) creates and tracks local `foo`
/// (or just switches to it when it already exists). Gives back the stash left in place, when one is (a discard).
pub fn checkout(root: &Path, branch: &str, mode: CheckoutMode) -> Result<Option<Kept>> {
    let target = resolve_target(root, branch)?;
    refuse_ignored_in_the_way(root, &target)?;
    match mode {
        CheckoutMode::Normal => switch_to(root, &target).map(|()| None),
        CheckoutMode::Discard => {
            let message = format!("leaf: set aside when switching to {branch}");
            let kept = stash_all(root, &message, "Couldn't keep the changes, so nothing was discarded")?;
            switch_or_put_back(root, &target, kept.as_ref())?;
            Ok(kept)
        }
        CheckoutMode::Stash => {
            let kept = stash_all(root, "leaf checkout", "Couldn't stash the changes")?;
            switch_or_put_back(root, &target, kept.as_ref())?;
            if let Some(k) = &kept
                && let Err(e) = stash_back(root, k)
            {
                bail!("The branch was switched but the stashed changes couldn't be applied again. {}\n{e}", k.how_back());
            }
            Ok(None)
        }
    }
}

fn switch_or_put_back(root: &Path, target: &Target, kept: Option<&Kept>) -> Result<()> {
    let r = switch_to(root, target);
    if let (Err(e), Some(k)) = (&r, kept)
        && let Err(back) = stash_back(root, k)
    {
        bail!("{e}\nThe changes could not be put back. {}\n{back}", k.how_back());
    }
    r
}

/// Local check mirroring `git check-ref-format --branch` (without spawning git).
pub fn is_valid_branch_name(name: &str) -> bool {
    if name.is_empty() || name == "@" || name.starts_with('-') || name.starts_with('/') {
        return false;
    }
    if name.ends_with('/') || name.ends_with(".lock") || name.ends_with('.') {
        return false;
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return false;
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c)) {
        return false;
    }
    name.split('/').all(|c| !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Creates branch `name` (from `from`, default HEAD); optionally switches to it.
pub fn create_branch(root: &Path, name: &str, from: Option<&str>, checkout: bool) -> Result<()> {
    if !is_valid_branch_name(name) {
        bail!("Invalid branch name: {name}");
    }
    if let Some(f) = from
        && (f.is_empty() || f.starts_with('-'))
    {
        bail!("Invalid start point: {f}");
    }
    let mut args: Vec<&str> = if checkout { vec!["switch", "-c", name] } else { vec!["branch", name] };
    if let Some(f) = from {
        args.push(f);
    }
    git_text(root, &args, "Couldn't create branch").map(|_| ())
}

/// Deletes a local branch (`force` = `-D`, allows unmerged branches).
pub fn delete_branch(root: &Path, name: &str, force: bool) -> Result<()> {
    if name.is_empty() || name.starts_with('-') {
        bail!("Invalid branch name: {name}");
    }
    let flag = if force { "-D" } else { "-d" };
    git_text(root, &["branch", flag, name], "Couldn't delete the branch").map(|_| ())
}

fn flush_line(cur: &mut Vec<u8>, kept: &mut Vec<String>, cb: &mut dyn FnMut(&str)) {
    if cur.is_empty() {
        return;
    }
    let line = String::from_utf8_lossy(cur).trim().to_string();
    cur.clear();
    if line.is_empty() {
        return;
    }
    cb(&line);
    if !is_progress_line(&line) {
        kept.push(line);
    }
}

fn is_progress_line(line: &str) -> bool {
    let l = line.strip_prefix("remote: ").unwrap_or(line);
    l.contains('%')
        && ["Receiving objects", "Resolving deltas", "Counting objects", "Compressing objects", "Writing objects", "Enumerating objects", "Updating files"]
            .iter()
            .any(|p| l.starts_with(p))
}

thread_local! {
    /// The cancel flag of the job running on this thread, see [`cancellable`].
    static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// The error of a network call that was stopped.
pub const CANCELLED: &str = "Cancelled";

/// Runs `f` (a pull, push, fetch, sync or clone on this thread) so that setting `flag` stops it: git and what it started end.
pub fn cancellable<T>(flag: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    let before = CANCEL.replace(Some(flag));
    let out = f();
    CANCEL.set(before);
    out
}

fn cancel_flag() -> Option<Arc<AtomicBool>> {
    CANCEL.with_borrow(Clone::clone)
}

/// Runs `cmd`, feeding every stderr line (split on `\r` and `\n`, so progress updates arrive
/// live) to `on_progress`. On failure the error carries the last meaningful output lines. Stops when the job is cancelled.
fn run_streaming(cmd: Command, what: &str, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    stream(cmd, what, on_progress, cancel_flag())
}

/// The step that must not be cut in the middle (the merge of a pull): not started once cancelled, never killed.
fn run_uncut(cmd: Command, what: &str, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    if cancel_flag().is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!(CANCELLED);
    }
    stream(cmd, what, on_progress, None)
}

fn stream(mut cmd: Command, what: &str, on_progress: &mut dyn FnMut(&str), cancel: Option<Arc<AtomicBool>>) -> Result<()> {
    use std::io::Read;
    use std::sync::mpsc::RecvTimeoutError;
    let stop = || cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
    if stop() {
        bail!(CANCELLED);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = leaf_proc::spawn_helper_tree(&mut cmd).map_err(spawn_err)?;
    let mut stdout = child.stdout.take().expect("stdout piped");
    let out_thread = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = stdout.read_to_end(&mut v);
        v
    });
    let mut stderr = child.stderr.take().expect("stderr piped");
    // (read on a thread of its own: a git that says nothing must still be stoppable)
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    let mut kept: Vec<String> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut stopped = false;
    loop {
        if stop() {
            stopped = true;
            // SIGTERM first: git takes its lock files with it
            unsafe {
                libc::killpg(child.id() as libc::pid_t, libc::SIGTERM);
            }
            for _ in 0..40 {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            leaf_proc::kill_tree(&mut child, &tree);
            // the pipe closes once everything git started is gone
            while rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok() {}
            break;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(bytes) => {
                for b in bytes {
                    if b == b'\r' || b == b'\n' {
                        flush_line(&mut cur, &mut kept, on_progress);
                    } else {
                        cur.push(b);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    flush_line(&mut cur, &mut kept, on_progress);
    let status = child.wait().map_err(spawn_err)?;
    // (it may have finished just before it was stopped: then it is done, and said so)
    if status.success() {
        return Ok(());
    }
    if stopped {
        bail!(CANCELLED);
    }
    let out_bytes = out_thread.join().unwrap_or_default();
    let tail = |lines: Vec<String>| -> String {
        let skip = lines.len().saturating_sub(6);
        lines[skip..].join("\n")
    };
    let mut msg = tail(kept);
    if msg.is_empty() {
        let stdout_lines: Vec<String> =
            String::from_utf8_lossy(&out_bytes).lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
        msg = tail(stdout_lines);
    }
    if msg.is_empty() {
        msg = format!("exit code {}", status.code().unwrap_or(-1));
    }
    bail!("{what} failed: {msg}")
}

fn remotes(root: &Path) -> Result<Vec<String>> {
    let t = git_text(root, &["remote"], "Couldn't read the remotes")?;
    Ok(t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
}

fn require_remote(root: &Path) -> Result<Vec<String>> {
    let r = remotes(root)?;
    if r.is_empty() {
        bail!("No remote is set");
    }
    Ok(r)
}

fn current_branch(root: &Path) -> Option<String> {
    let out = run_git(root, &["symbolic-ref", "--short", "-q", "HEAD"]).ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

fn upstream_of(root: &Path, branch: &str) -> Option<String> {
    let out = run_git(root, &["for-each-ref", "--format=%(upstream:short)", &format!("refs/heads/{branch}")]).ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn upstream_ref(root: &Path, branch: &str) -> Option<String> {
    let out = run_git(root, &["for-each-ref", "--format=%(upstream)", &format!("refs/heads/{branch}")]).ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn git_config(root: &Path, key: &str) -> Option<String> {
    let out = run_git(root, &["config", "--get", key]).ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git fetch --all --prune` with live progress lines.
pub fn fetch(root: &Path, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    require_remote(root)?;
    let c = git_with(root, &["fetch", "--all", "--prune", "--progress"])?;
    run_streaming(c, "git fetch", on_progress)
}

/// `git pull --no-edit` (merge strategy unless the user configured `pull.rebase` or `branch.<name>.rebase`).
pub fn pull(root: &Path, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    require_remote(root)?;
    let Some(branch) = current_branch(root) else {
        bail!("Can't pull with a detached HEAD");
    };
    let Some(upstream) = upstream_ref(root, &branch) else {
        bail!("Branch '{branch}' has no upstream branch");
    };
    // the download first, by itself: it is the long part and can be stopped; then integrate locally without touching the remote again
    if cancel_flag().is_some() {
        let f = git_with(root, &["fetch", "--progress"])?;
        run_streaming(f, "git pull", on_progress)?;
        let rebase_cfg = git_config(root, &format!("branch.{branch}.rebase"))
            .or_else(|| git_config(root, "pull.rebase"));
        let mut args: Vec<&str> = match rebase_cfg.as_deref() {
            None => vec!["-c", "pull.rebase=false", "pull", "--no-edit", "--progress"],
            // (no terminal/editor is attached, so interactive, "i" in git's short form, counts as a plain rebase)
            Some(v) if v.eq_ignore_ascii_case("interactive") || v.eq_ignore_ascii_case("i") => vec!["pull", "--no-edit", "--rebase=true", "--progress"],
            Some(_) => vec!["pull", "--no-edit", "--progress"],
        };
        args.extend([".", upstream.as_str()]);
        // (writes, and merges: the repository's filters and merge drivers need the user's leave)
        let c = git_with(root, &args)?;
        return run_uncut(c, "git pull", on_progress);
    }
    let has_rebase_cfg = run_git(root, &["config", "--get", "pull.rebase"]).map(|o| o.status.success()).unwrap_or(false);
    let mut args: Vec<&str> = Vec::new();
    if !has_rebase_cfg {
        args.extend(["-c", "pull.rebase=false"]);
    }
    args.extend(["pull", "--no-edit", "--progress"]);
    let c = git_with(root, &args)?;
    run_uncut(c, "git pull", on_progress)
}

/// `git push`; a branch without upstream is pushed with `-u <remote> <branch>`
/// (`origin` when present, otherwise the first remote).
pub fn push(root: &Path, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    let remotes = require_remote(root)?;
    let Some(branch) = current_branch(root) else {
        bail!("Can't push with a detached HEAD");
    };
    let mut args: Vec<&str> = vec!["push", "--progress"];
    if upstream_of(root, &branch).is_none() {
        let remote = remotes.iter().find(|r| *r == "origin").unwrap_or(&remotes[0]);
        args.extend(["-u", remote, &branch]);
    }
    let c = git_with(root, &args)?;
    run_streaming(c, "git push", on_progress)
}

/// Pull (when the branch has an upstream) then push.
pub fn sync(root: &Path, on_progress: &mut dyn FnMut(&str)) -> Result<()> {
    require_remote(root)?;
    if let Some(b) = current_branch(root)
        && upstream_of(root, &b).is_some()
    {
        pull(root, on_progress)?;
    }
    push(root, on_progress)
}

/// URL of `origin` (or the first remote); `None` when there is no remote.
pub fn remote_url(root: &Path) -> Option<String> {
    // (the Pull / Push menu waits for this: two reads of the config, which take no turn behind the long gits)
    let ask = |args: &[&str]| {
        let mut c = git_with(root, args).ok()?;
        let out = leaf_proc::output_helper(&mut c, Some(RUN_LIMIT)).ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let list = ask(&["remote"])?;
    let mut r = list.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = r.next()?;
    let name = if first == "origin" || r.any(|n| n == "origin") { "origin" } else { first };
    let s = ask(&["remote", "get-url", name])?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Points `origin` at `url` (adds it, or changes its address).
pub fn connect_remote(root: &Path, url: &str) -> Result<()> {
    let url = url.trim();
    if url.is_empty() {
        bail!("The repository address is empty");
    }
    let verb = if remotes(root)?.iter().any(|r| r == "origin") { "set-url" } else { "add" };
    git_text(root, &["remote", verb, "origin", url], "Couldn't connect the remote").map(|_| ())
}

/// Whether there is anything to commit (changed, added, deleted or untracked files).
pub fn has_changes(root: &Path) -> bool {
    git_text(root, &["status", "--porcelain"], "").is_ok_and(|t| !t.trim().is_empty())
}

/// `-z` output of `ls-files -u` / `--resolve-undo` (`mode oid stage<TAB>path`) as its paths, each once.
fn index_paths(raw: &str) -> Vec<String> {
    let mut v: Vec<String> = raw.split('\0').filter_map(|r| r.split_once('\t')).map(|(_, p)| p.to_string()).collect();
    v.sort();
    v.dedup();
    v
}

/// One path a line, cut off where a dialog has no more room.
fn listed(paths: &[String]) -> String {
    let mut s = paths.iter().take(15).map(String::as_str).collect::<Vec<_>>().join("\n");
    if paths.len() > 15 {
        s.push_str(&format!("\nand {} more", paths.len() - 15));
    }
    s
}

fn has_conflict_markers(file: &Path) -> bool {
    std::fs::read(file).is_ok_and(|b| b.split(|&c| c == b'\n').any(|l| l.starts_with(b"<<<<<<< ") || l.starts_with(b">>>>>>> ")))
}

/// A merge (or rebase, cherry-pick, revert) must be really resolved before everything is committed: `add -A` would take a
/// conflicted file as it is, markers included, and end the merge.
fn refuse_open_conflicts(root: &Path) -> Result<()> {
    let open = index_paths(&git_text(root, &["ls-files", "-u", "-z"], "Couldn't check for conflicts")?);
    if !open.is_empty() {
        bail!(
            "Nothing was committed: these files are still in conflict. Resolve them, mark each as resolved (git add <file>), then commit again.\n{}",
            listed(&open)
        );
    }
    // (a rebase is known by its folder: REBASE_HEAD stays behind after it is over. `--git-path` finds it in a worktree too)
    let rebasing = ["rebase-merge", "rebase-apply"]
        .iter()
        .any(|d| git_text(root, &["rev-parse", "--git-path", d], "").is_ok_and(|p| root.join(p.trim_end_matches(['\r', '\n'])).is_dir()));
    let merging = rebasing
        || ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"].iter().any(|h| run_git(root, &["rev-parse", "-q", "--verify", h]).is_ok_and(|o| o.status.success()));
    if merging {
        // (files that were conflicted and are marked resolved: git remembers which)
        let mut left = index_paths(&git_text(root, &["ls-files", "--resolve-undo", "-z"], "Couldn't check for conflicts")?);
        left.retain(|p| has_conflict_markers(&root.join(p)));
        if !left.is_empty() {
            bail!("Nothing was committed: these files still have conflict markers (<<<<<<<). Remove them, then commit again.\n{}", listed(&left));
        }
    }
    Ok(())
}

/// Stages everything and commits it with `message`.
pub fn commit_all(root: &Path, message: &str) -> Result<()> {
    let message = message.trim();
    if message.is_empty() {
        bail!("The commit message is empty");
    }
    refuse_open_conflicts(root)?;
    if !has_changes(root) {
        bail!("Nothing to commit");
    }
    git_text(root, &["add", "-A"], "Couldn't stage the changes")?;
    git_text(root, &["commit", "-q", "-m", message], "Couldn't commit").map(|_| ())
}

/// `git init` in `dir` (created when missing).
pub fn init(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| anyhow::Error::new(e).context("Couldn't create the folder"))?;
    git_text(dir, &["init", "-q"], "Couldn't initialize the repository").map(|_| ())
}

/// Clones `url` into a new folder under `dest_parent` (named after the repository) and returns
/// that folder.
pub fn clone(url: &str, dest_parent: &Path, on_progress: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let url = url.trim();
    if url.is_empty() {
        bail!("The repository address is empty");
    }
    let last = url.trim_end_matches(['/', '\\']).rsplit(['/', '\\', ':']).next().unwrap_or("");
    let name = last.strip_suffix(".git").unwrap_or(last);
    let name = if name.is_empty() { "repo" } else { name };
    std::fs::create_dir_all(dest_parent).map_err(|e| anyhow::Error::new(e).context("Could not create the destination folder"))?;
    let dest = dest_parent.join(name);
    let before = Before::of(&dest);
    let c = git_with(dest_parent, &["clone", "--progress", "--", url, name])?;
    let r = run_streaming(c, "git clone", on_progress);
    if r.as_ref().is_err_and(|e| e.to_string() == CANCELLED) {
        cleanup_cancelled_clone(&dest, before)?;
    }
    r?;
    Ok(dest)
}

/// Cleans up after a cancelled clone. Returns `Ok(())` for a plain quiet cancel, or an error
/// when removal failed or an already-existing empty folder still holds files git had checked out.
fn cleanup_cancelled_clone(dest: &Path, before: Before) -> Result<()> {
    drop_half_clone(dest, before)
        .map_err(|e| anyhow::anyhow!("The clone was cancelled, but the half-finished folder could not be removed: {}: {e}", dest.display()))?;
    if before == Before::EmptyFolder && std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_some()) {
        bail!("The clone was cancelled; files already written are still in {}", dest.display());
    }
    Ok(())
}

/// What was at the clone's destination before it started.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Before {
    Nothing,
    EmptyFolder,
    Something,
}

impl Before {
    fn of(dest: &Path) -> Self {
        match std::fs::symlink_metadata(dest) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Before::Nothing,
            Ok(m) if m.is_dir() && std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_none()) => Before::EmptyFolder,
            _ => Before::Something,
        }
    }
}

/// Removes what a stopped clone left: its own folder, or only its `.git` in a folder that was there (empty) before, so that
/// nothing looks like a finished clone. A folder that held anything is not touched.
fn drop_half_clone(dest: &Path, before: Before) -> std::io::Result<()> {
    let gone = match before {
        Before::Nothing => dest.to_path_buf(),
        Before::EmptyFolder => dest.join(".git"),
        Before::Something => return Ok(()),
    };
    if std::fs::symlink_metadata(&gone).is_err() {
        return Ok(());
    }
    std::fs::remove_dir_all(&gone)
}

/// Latest commit touching a path (or the whole repo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// Abbreviated hash.
    pub sha: String,
    /// Subject line.
    pub message: String,
    pub author: String,
    /// Commit time, milliseconds since the Unix epoch.
    pub time_ms: i64,
}

/// `git log -1` for `path` (or HEAD when `None`). `None` when there is no such commit.
pub fn last_commit(root: &Path, path: Option<&Path>) -> Option<Commit> {
    let mut c = git_with(root, &["log", "-1", "--format=%h%x00%s%x00%an%x00%ct"]).ok()?;
    if let Some(p) = path {
        c.arg("--").arg(p);
    }
    let _turn = leaf_proc::GIT.enter();
    let out = leaf_proc::output_helper(&mut c, Some(RUN_LIMIT)).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let f: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('\0').collect();
    if f.len() < 4 || f[0].is_empty() {
        return None;
    }
    Some(Commit { sha: f[0].into(), message: f[1].into(), author: f[2].into(), time_ms: f[3].trim().parse::<i64>().ok()?.saturating_mul(1000) })
}

/// The latest commit touching each of `names` (children of `dir`, a folder inside the
/// repository at `root`), like Files' commit columns. One `git log` streamed newest first and
/// stopped as soon as every name is found (or after `max_commits`): untracked names just stay
/// missing. Keys are the names as given.
pub fn last_commits_of_children(root: &Path, dir: &Path, names: &[String], max_commits: usize) -> HashMap<String, Commit> {
    use std::io::BufRead;
    let mut out = HashMap::new();
    let Some(rel) = rel_inside(root, dir) else { return out };
    let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
    // names match exactly
    let wanted: HashMap<String, &String> = names.iter().map(|n| (n.to_string(), n)).collect();
    if wanted.is_empty() {
        return out;
    }
    let Ok(mut c) = git_with(root, &["-c", "core.quotepath=false", "log", "--no-renames", "--name-only", "--format=%x01%h%x1f%s%x1f%an%x1f%ct", "--"]) else { return out };
    c.arg(if rel.is_empty() { ".".to_string() } else { rel.clone() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        ;
    let _turn = leaf_proc::GIT.enter();
    let Ok(mut child) = leaf_proc::spawn_helper(&mut c) else { return out };
    let Some(stdout) = child.stdout.take() else { return out };
    // a watchdog ends a git that runs past LOG_LIMIT (the read below then reaches its end)
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (child, done) = (child.clone(), done.clone());
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                if start.elapsed() > LOG_LIMIT {
                    if let Ok(mut c) = child.lock() {
                        let _ = c.kill();
                    }
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
    let mut current: Option<Commit> = None;
    let mut commits = 0usize;
    for line in std::io::BufReader::new(stdout).split(b'\n') {
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches('\r');
        if let Some(h) = line.strip_prefix('\u{1}') {
            commits += 1;
            if commits > max_commits {
                break;
            }
            let f: Vec<&str> = h.split('\u{1f}').collect();
            current = (f.len() >= 4).then(|| Commit {
                sha: f[0].into(),
                message: f[1].into(),
                author: f[2].into(),
                time_ms: f[3].trim().parse::<i64>().unwrap_or(0).saturating_mul(1000),
            });
            continue;
        }
        let (Some(cm), Some(rest)) = (&current, line.strip_prefix(prefix.as_str())) else { continue };
        let first = rest.split('/').next().unwrap_or("");
        if first.is_empty() {
            continue;
        }
        if let Some(name) = wanted.get(first) {
            out.entry((*name).clone()).or_insert_with(|| cm.clone());
            if out.len() == wanted.len() {
                break;
            }
        }
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut c) = child.lock() {
        let _ = c.kill();
        let _ = c.wait();
    }
    out
}

/// `dir` relative to `root` with `/` separators ("" for the root itself); `None` outside it.
/// The root prefix matches case-insensitively (drive letters, Explorer-typed paths).
fn rel_inside(root: &Path, dir: &Path) -> Option<String> {
    let r = root.to_string_lossy().replace('\\', "/");
    let d = dir.to_string_lossy().replace('\\', "/");
    let (r, d) = (r.trim_end_matches('/'), d.trim_end_matches('/'));
    if d.len() < r.len() || !d.is_char_boundary(r.len()) || &d[..r.len()] != r {
        return None;
    }
    let rest = &d[r.len()..];
    if rest.is_empty() {
        return Some(String::new());
    }
    rest.strip_prefix('/').map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stopped clone leaves nothing that looks finished, and a folder that held something stays as it was.
    #[test]
    fn a_stopped_clone_removes_only_what_it_made() {
        let tmp = std::env::temp_dir().join(format!("rf-git-half-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (new, empty, full) = (tmp.join("new"), tmp.join("empty"), tmp.join("full"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(full.join(".git")).unwrap();
        let states = (Before::of(&new), Before::of(&empty), Before::of(&full));
        assert_eq!(states, (Before::Nothing, Before::EmptyFolder, Before::Something));
        std::fs::create_dir_all(new.join(".git")).unwrap();
        std::fs::create_dir_all(empty.join(".git")).unwrap();
        // (as git's object files are)
        std::fs::write(new.join(".git/pack"), "x").unwrap();
        let mut ro = std::fs::metadata(new.join(".git/pack")).unwrap().permissions();
        ro.set_readonly(true);
        std::fs::set_permissions(new.join(".git/pack"), ro).unwrap();
        cleanup_cancelled_clone(&new, states.0).unwrap();
        cleanup_cancelled_clone(&empty, states.1).unwrap();
        cleanup_cancelled_clone(&full, states.2).unwrap();
        assert!(!new.exists());
        assert!(empty.exists() && !empty.join(".git").exists());
        assert!(full.join(".git").exists());
        // an empty folder that received checked-out files before Cancel keeps them and says so
        let leftover = tmp.join("leftover");
        std::fs::create_dir_all(&leftover).unwrap();
        let before = Before::of(&leftover);
        assert_eq!(before, Before::EmptyFolder);
        std::fs::create_dir_all(leftover.join(".git")).unwrap();
        std::fs::write(leftover.join("readme.txt"), "hi").unwrap();
        let err = cleanup_cancelled_clone(&leftover, before).unwrap_err().to_string();
        assert_eq!(err, format!("The clone was cancelled; files already written are still in {}", leftover.display()));
        assert!(!leftover.join(".git").exists() && leftover.join("readme.txt").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Cancel ends a fetch that waits for its remote (here: a "remote shell" that only sleeps). Skipped without git.
    #[test]
    fn cancel_stops_a_fetch_that_hangs() {
        let tmp = std::env::temp_dir().join(format!("rf-git-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let git = |args: &[&str]| git_text(&tmp, args, "git").is_ok();
        if !git(&["init", "-q", "."]) {
            return;
        }
        assert!(git(&["remote", "add", "origin", "ssh://host.invalid/repo.git"]));
        assert!(git(&["config", "core.sshCommand", "f() { sleep 60; }; f"]));
        assert!(git(&["config", "ssh.variant", "simple"]));
        let flag = Arc::new(AtomicBool::new(false));
        let later = flag.clone();
        let press = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(700));
            later.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let r = cancellable(flag, || fetch(&tmp, &mut |_| {}));
        press.join().unwrap();
        assert_eq!(r.unwrap_err().to_string(), CANCELLED);
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "{:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
