//! Reading a git repository, never changing it: the repository root, `status`, and the `diff` of one file against HEAD.
//!
//! The one exception is [`add_worktree`], which runs `git worktree add` (the Review page's staging and commit are in `review`). Otherwise only `rev-parse`, `status`, `diff`, `ls-files`,
//! `worktree list` and `for-each-ref` are run (no shell; `GIT_OPTIONAL_LOCKS=0` so even `status` takes no lock and
//! writes nothing), each with a time limit and a cap on the output. Everything here blocks: call it off the UI thread. The
//! parsers are plain functions on text so they can be tested without a repository.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one git call may take.
pub const TIMEOUT: Duration = Duration::from_secs(20);
/// The most bytes of one git answer that are read (the rest is dropped and the answer marked cut).
pub const MAX_OUT: usize = 4 * 1024 * 1024;
/// The most diff lines kept for one file; more is cut with `truncated` set.
pub const MAX_LINES: usize = 4000;
/// A file bigger than this is not read to show an untracked file as all added.
const MAX_UNTRACKED: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Not in HEAD: untracked, or added to the index.
    New,
    Changed,
    Deleted,
    Renamed,
    Conflicted,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::New => "New",
            Kind::Changed => "Changed",
            Kind::Deleted => "Deleted",
            Kind::Renamed => "Renamed",
            Kind::Conflicted => "Conflicted",
        }
    }

    /// The letter of the small mark: A (added), M, D, R, U (unmerged).
    pub fn letter(self, untracked: bool) -> char {
        match self {
            Kind::New if untracked => '?',
            Kind::New => 'A',
            Kind::Changed => 'M',
            Kind::Deleted => 'D',
            Kind::Renamed => 'R',
            Kind::Conflicted => 'U',
        }
    }
}

/// One changed path of `git status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Relative to the repository root, with `/`.
    pub path: String,
    /// For a rename: where it was.
    pub from: Option<String>,
    pub kind: Kind,
    /// The index differs from HEAD for it (staged).
    pub staged: bool,
    /// Not known to git at all.
    pub untracked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub new_start: u32,
    /// The `@@ -a,b +c,d @@ section` line.
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub hunks: Vec<Hunk>,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
    /// Lines (or bytes) were left out: past [`MAX_LINES`] or [`MAX_OUT`].
    pub truncated: bool,
}

fn git(root: &Path) -> Command {
    let mut c = Command::new("git");
    crate::checkpoint::clean_env(&mut c);
    c.arg("-C").arg(root).args(["--no-pager", "-c", "core.quotepath=false"]);
    c.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").env("GIT_LITERAL_PATHSPECS", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Puts one file back to its state in HEAD (`git restore --source=HEAD --staged --worktree`, argument list). `put_away` is called
/// first with the file's full path when it exists: it must keep the current content somewhere (leaf: the Trash) and may remove the
/// file; when it fails nothing is touched. Blocks: off the UI thread. `Err` carries a short reason (git's own text last).
pub fn revert_file(root: &Path, rel: &str, put_away: &dyn Fn(&Path) -> Result<(), String>) -> Result<(), String> {
    if rel.is_empty() || rel.starts_with('-') {
        return Err("The file name is not valid".into());
    }
    let full = root.join(rel);
    let mut c = Command::new("git");
    crate::checkpoint::clean_env(&mut c);
    c.arg("-C").arg(root).arg("--no-pager");
    // (asked first: a refused restore must not have moved the file away)
    leaf_proc::git::args(&mut c, root, &["restore", "--source=HEAD", "--staged", "--worktree", "--", rel])?;
    if full.symlink_metadata().is_ok() {
        put_away(&full)?;
        // (a put-away that kept nothing, e.g. a cancelled Trash step, must never let git write over the file)
        if full.symlink_metadata().is_ok() {
            return Err("The current version did not reach the Trash; nothing was changed".into());
        }
    }
    // (a path is a path: "[ab].txt" must never restore a.txt and b.txt too)
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_LITERAL_PATHSPECS", "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let _turn = leaf_proc::GIT.enter();
    let out = leaf_proc::output_helper(&mut c, Some(std::time::Duration::from_secs(120))).map_err(|e| format!("git could not be started: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// Runs git with `args` in `dir`: the output (at most `cap` bytes) and whether it was cut, or `None` when git is missing, fails or
/// takes longer than `timeout`.
pub(crate) fn run(dir: &Path, args: &[&str], timeout: Duration, cap: usize) -> Option<(Vec<u8>, bool)> {
    let _turn = leaf_proc::GIT.enter();
    run_now(dir, args, timeout, cap)
}

/// [`run`] without waiting for a turn: for the short reads of refs that a click waits for (worktrees, branches), which must
/// not stand behind a long `git log` or `status`.
fn run_now(dir: &Path, args: &[&str], timeout: Duration, cap: usize) -> Option<(Vec<u8>, bool)> {
    let mut c = git(dir);
    leaf_proc::git::args(&mut c, dir, args).ok()?;
    let (mut child, tree) = leaf_proc::spawn_helper_tree(&mut c).ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        let mut cut = false;
        loop {
            match out.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                    if n > room || buf.len() >= cap {
                        cut = true;
                        break;
                    }
                }
            }
        }
        (buf, cut)
    });
    let start = Instant::now();
    let mut timed_out = false;
    while !reader.is_finished() {
        if start.elapsed() > timeout {
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let (buf, cut) = if timed_out {
        leaf_proc::kill_tree(&mut child, &tree);
        let _ = child.wait();
        return None;
    } else {
        reader.join().ok()?
    };
    if cut {
        leaf_proc::kill_tree(&mut child, &tree);
    }
    let status = child.wait().ok()?;
    (status.success() || cut).then_some((buf, cut))
}

fn run_text(dir: &Path, args: &[&str]) -> Option<String> {
    let (b, _) = run(dir, args, Duration::from_secs(5), 64 * 1024)?;
    Some(String::from_utf8_lossy(&b).trim().to_string())
}

/// The top of the repository `dir` is in (`git rev-parse --show-toplevel`), `None` outside one or without git.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    let t = run_text(dir, &["rev-parse", "--show-toplevel"])?;
    (!t.is_empty()).then(|| PathBuf::from(t))
}

/// For a file: its repository root and its path relative to it (with `/`).
pub fn locate(file: &Path) -> Option<(PathBuf, String)> {
    let dir = file.parent()?;
    let name = file.file_name()?.to_string_lossy().into_owned();
    let t = run_text(dir, &["rev-parse", "--show-toplevel", "--show-prefix"])?;
    let mut lines = t.lines();
    let root = PathBuf::from(lines.next()?.trim());
    let prefix = lines.next().unwrap_or("").trim();
    (!root.as_os_str().is_empty()).then(|| (root, format!("{prefix}{name}")))
}

/// Every changed, new, deleted, renamed and conflicted path of the repository (ignored files left out; untracked files one by one).
pub fn status(root: &Path) -> Option<Vec<Change>> {
    let (raw, _) = run(root, &["status", "--porcelain=v2", "-z", "--untracked-files=all"], TIMEOUT, MAX_OUT * 2)?;
    Some(parse_status(&raw))
}

/// Parses `git status --porcelain=v2 -z` output. Records it does not know are skipped.
pub fn parse_status(raw: &[u8]) -> Vec<Change> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    let mut recs = text.split('\0');
    while let Some(rec) = recs.next() {
        let Some(tag) = rec.chars().next() else { continue };
        match tag {
            '1' => {
                // 1 XY sub mH mI mW hH hI path
                let f: Vec<&str> = rec.splitn(9, ' ').collect();
                if f.len() < 9 {
                    continue;
                }
                let xy: Vec<char> = f[1].chars().collect();
                let (x, y) = (xy.first().copied().unwrap_or('.'), xy.get(1).copied().unwrap_or('.'));
                let kind = if x == 'D' || y == 'D' {
                    Kind::Deleted
                } else if x == 'A' {
                    Kind::New
                } else {
                    Kind::Changed
                };
                out.push(Change { path: f[8].to_string(), from: None, kind, staged: x != '.', untracked: false });
            }
            '2' => {
                // 2 XY sub mH mI mW hH hI Xscore path \0 origPath
                let f: Vec<&str> = rec.splitn(10, ' ').collect();
                let orig = recs.next().map(str::to_string);
                if f.len() < 10 {
                    continue;
                }
                let x = f[1].chars().next().unwrap_or('.');
                out.push(Change { path: f[9].to_string(), from: orig, kind: Kind::Renamed, staged: x != '.', untracked: false });
            }
            'u' => {
                // u XY sub m1 m2 m3 mW h1 h2 h3 path
                let f: Vec<&str> = rec.splitn(11, ' ').collect();
                if f.len() < 11 {
                    continue;
                }
                out.push(Change { path: f[10].to_string(), from: None, kind: Kind::Conflicted, staged: false, untracked: false });
            }
            '?' => {
                if let Some(p) = rec.get(2..).filter(|p| !p.is_empty()) {
                    out.push(Change { path: p.to_string(), from: None, kind: Kind::New, staged: false, untracked: true });
                }
            }
            _ => {}
        }
    }
    out
}

/// The changes of one file against HEAD, with `context` unchanged lines round each change (a big number shows the whole file).
/// `from` is the old path of a rename. An untracked file shows as all added. `None` when git could not answer.
pub fn diff_file(root: &Path, rel: &str, from: Option<&str>, context: u32) -> Option<FileDiff> {
    let u = format!("-U{context}");
    let mut args = vec!["diff", "HEAD", "--no-color", "--no-ext-diff", "-M", &u, "--"];
    if let Some(f) = from {
        args.push(f);
    }
    args.push(rel);
    let first = run(root, &args, TIMEOUT, MAX_OUT);
    // a repository without a commit has no HEAD: what is staged is the difference
    let first = first.or_else(|| {
        args[1] = "--cached";
        run(root, &args, TIMEOUT, MAX_OUT)
    });
    if let Some((raw, cut)) = &first {
        if !raw.is_empty() {
            let mut d = parse_diff(&String::from_utf8_lossy(raw), MAX_LINES);
            d.truncated |= *cut;
            return Some(d);
        }
    }
    // nothing against HEAD: an untracked file is all added
    let (listed, _) = run(root, &["ls-files", "--others", "--exclude-standard", "-z", "--", rel], Duration::from_secs(5), 64 * 1024)?;
    if listed.is_empty() {
        return first.map(|_| FileDiff::default());
    }
    let path = root.join(rel);
    let len = std::fs::metadata(&path).ok()?.len();
    let mut buf = Vec::new();
    std::fs::File::open(&path).ok()?.take(MAX_UNTRACKED).read_to_end(&mut buf).ok()?;
    let mut d = all_added(&buf, MAX_LINES);
    d.truncated |= len > MAX_UNTRACKED;
    Some(d)
}

/// A new file's bytes as a diff of added lines only (binary when it holds NUL bytes).
pub fn all_added(bytes: &[u8], max_lines: usize) -> FileDiff {
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return FileDiff { binary: true, ..Default::default() };
    }
    let text = String::from_utf8_lossy(bytes);
    let mut d = FileDiff::default();
    let mut lines = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if lines.len() >= max_lines {
            d.truncated = true;
            break;
        }
        lines.push(DiffLine { kind: LineKind::Added, old_no: None, new_no: Some(i as u32 + 1), text: l.to_string() });
    }
    d.added = lines.len() as u32;
    if !lines.is_empty() {
        d.hunks.push(Hunk { old_start: 0, new_start: 1, header: format!("@@ -0,0 +1,{} @@", lines.len()), lines });
    }
    d
}

fn parse_range(s: &str, sign: char) -> Option<u32> {
    let s = s.strip_prefix(sign)?;
    s.split(',').next()?.parse().ok()
}

/// Parses a unified diff of one file (what `git diff` prints) into hunks with the old and new line number of every line. Keeps at
/// most `max_lines` lines and then sets `truncated`.
pub fn parse_diff(text: &str, max_lines: usize) -> FileDiff {
    let mut d = FileDiff::default();
    let mut kept = 0usize;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("@@ ") {
            let mut parts = rest.split_whitespace();
            let (o, n) = (parts.next().and_then(|s| parse_range(s, '-')), parts.next().and_then(|s| parse_range(s, '+')));
            let (Some(o), Some(n)) = (o, n) else { continue };
            old_no = o;
            new_no = n;
            d.hunks.push(Hunk { old_start: o, new_start: n, header: line.to_string(), lines: Vec::new() });
            continue;
        }
        let Some(h) = d.hunks.last_mut() else {
            if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                d.binary = true;
            }
            continue;
        };
        let (kind, body) = match line.as_bytes().first() {
            Some(b'+') => (LineKind::Added, &line[1..]),
            Some(b'-') => (LineKind::Removed, &line[1..]),
            Some(b' ') => (LineKind::Context, &line[1..]),
            None => (LineKind::Context, ""),
            // "\ No newline at end of file", or the next file's header
            _ => continue,
        };
        if kept >= max_lines {
            d.truncated = true;
            break;
        }
        kept += 1;
        let (o, n) = match kind {
            LineKind::Context => {
                let r = (Some(old_no), Some(new_no));
                old_no += 1;
                new_no += 1;
                r
            }
            LineKind::Added => {
                d.added += 1;
                new_no += 1;
                (None, Some(new_no - 1))
            }
            LineKind::Removed => {
                d.removed += 1;
                old_no += 1;
                (Some(old_no - 1), None)
            }
        };
        h.lines.push(DiffLine { kind, old_no: o, new_no: n, text: body.to_string() });
    }
    d
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// The branch checked out (`main`, without `refs/heads/`); `None` when the head is detached or the entry is bare.
    pub branch: Option<String>,
    /// The commit at the head (full hash; empty for a bare entry).
    pub head: String,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

impl Worktree {
    /// The name to show: the branch, or `(detached abc1234)`, or the folder name for a bare entry.
    pub fn label(&self) -> String {
        match &self.branch {
            Some(b) => b.clone(),
            None if self.bare => self.path.file_name().map_or_else(|| "bare".into(), |n| n.to_string_lossy().into_owned()),
            None => format!("(detached {})", self.head.chars().take(7).collect::<String>()),
        }
    }
}

/// Every worktree of the repository at `root`, the main one first (`git worktree list --porcelain`).
pub fn worktrees(root: &Path) -> Option<Vec<Worktree>> {
    let (raw, _) = run_now(root, &["worktree", "list", "--porcelain", "-z"], TIMEOUT, MAX_OUT)?;
    Some(parse_worktrees(&raw))
}

/// Parses `git worktree list --porcelain -z`: attribute records end with NUL, an entry ends with an empty record. Plain
/// newline-separated output is read as well.
pub fn parse_worktrees(raw: &[u8]) -> Vec<Worktree> {
    let text = String::from_utf8_lossy(raw);
    let sep = if text.contains('\0') { '\0' } else { '\n' };
    let mut out = Vec::new();
    let mut cur: Option<Worktree> = None;
    for rec in text.split(sep) {
        let rec = rec.trim_end_matches('\r');
        if rec.is_empty() {
            out.extend(cur.take());
            continue;
        }
        let (key, val) = rec.split_once(' ').unwrap_or((rec, ""));
        if key == "worktree" {
            out.extend(cur.take());
            cur = Some(Worktree { path: PathBuf::from(val), branch: None, head: String::new(), bare: false, locked: false, prunable: false });
            continue;
        }
        let Some(w) = cur.as_mut() else { continue };
        match key {
            "HEAD" => w.head = val.to_string(),
            "branch" => w.branch = Some(val.strip_prefix("refs/heads/").unwrap_or(val).to_string()),
            "bare" => w.bare = true,
            "locked" => w.locked = true,
            "prunable" => w.prunable = true,
            _ => {}
        }
    }
    out.extend(cur);
    out
}

/// The local branches of the repository, by name.
pub fn local_branches(root: &Path) -> Option<Vec<String>> {
    let (raw, _) = run_now(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"], Duration::from_secs(5), MAX_OUT)?;
    Some(String::from_utf8_lossy(&raw).lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
}

/// The branch checked out at `root`, `None` on a detached head.
pub fn current_branch(root: &Path) -> Option<String> {
    let (raw, _) = run_now(root, &["symbolic-ref", "--short", "-q", "HEAD"], Duration::from_secs(5), 64 * 1024)?;
    Some(String::from_utf8_lossy(&raw).trim().to_string()).filter(|b| !b.is_empty())
}

/// One commit of the log: when (unix seconds) and its subject line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub unix: i64,
    pub subject: String,
}

/// The last `n` commits of HEAD, newest first (`git log -n`). `None` when git cannot answer (no commit yet, not a repository).
pub fn log(root: &Path, n: usize) -> Option<Vec<Commit>> {
    let count = format!("-n{n}");
    let (raw, _) = run(root, &["log", &count, "--no-color", "--format=%ct%x09%s"], Duration::from_secs(5), 64 * 1024)?;
    Some(parse_log(&String::from_utf8_lossy(&raw)))
}

/// Parses `git log --format=%ct%x09%s`: a line is the commit time, a tab and the subject. Lines it does not understand are skipped.
pub fn parse_log(text: &str) -> Vec<Commit> {
    text.lines()
        .filter_map(|l| {
            let (t, s) = l.split_once('\t')?;
            Some(Commit { unix: t.trim().parse().ok()?, subject: s.trim().to_string() })
        })
        .collect()
}

/// The files changed most in the last `days` days, most first: `(path relative to the root with /, commits that touched it)`.
/// `None` when git cannot answer. Blocks: off the UI thread.
pub fn hot_files(root: &Path, days: u32, top: usize) -> Option<Vec<(String, u32)>> {
    let since = format!("--since={days}.days.ago");
    let (raw, _) = run(root, &["log", &since, "--no-merges", "--no-renames", "--name-only", "--format="], Duration::from_secs(10), MAX_OUT)?;
    Some(parse_hot(&String::from_utf8_lossy(&raw), top))
}

/// Counts how often each path appears in `git log --name-only --format=` output and keeps the `top` most frequent (ties by name).
pub fn parse_hot(text: &str, top: usize) -> Vec<(String, u32)> {
    let mut n: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        *n.entry(l).or_default() += 1;
    }
    let mut v: Vec<(String, u32)> = n.into_iter().map(|(k, c)| (k.to_string(), c)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(top);
    v
}

/// Writes a file that was deleted since the last commit back from HEAD (`git show HEAD:path`). It never overwrites: when anything
/// is at `root/rel` already the answer is an error and nothing is read or written. Returns the path written. Blocks.
pub fn restore_deleted(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.starts_with('-') || rel.split('/').any(|c| c == "..") {
        return Err("The file name is not valid".into());
    }
    let full = root.join(rel);
    if full.symlink_metadata().is_ok() {
        return Err("A file of that name is there again; nothing was changed".into());
    }
    let spec = format!("HEAD:{rel}");
    // as a checkout would write it (line ends, git-crypt, LFS): a filter the user has not allowed refuses here
    leaf_proc::git::args(&mut Command::new("git"), root, &["cat-file", "--filters", &spec])?;
    let (bytes, cut) = run(root, &["cat-file", "--filters", &spec], Duration::from_secs(20), 256 * 1024 * 1024).ok_or("HEAD does not have this file")?;
    if cut {
        return Err("The file is too big to restore from here".into());
    }
    if let Some(dir) = full.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    // (create_new: a file that appeared meanwhile is never written over)
    std::fs::OpenOptions::new().write(true).create_new(true).open(&full).and_then(|mut f| std::io::Write::write_all(&mut f, &bytes)).map_err(|e| e.to_string())?;
    Ok(full)
}

/// Commits ahead of and behind the upstream branch, `(ahead, behind)`; `None` without an upstream or when git is slow (5 s limit).
pub fn ahead_behind(root: &Path) -> Option<(u32, u32)> {
    let (raw, _) = run(root, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"], Duration::from_secs(5), 4096)?;
    parse_counts(&String::from_utf8_lossy(&raw))
}

/// Parses the `--left-right --count` answer of `@{upstream}...HEAD`: "behind<TAB>ahead"; returns `(ahead, behind)`.
pub fn parse_counts(text: &str) -> Option<(u32, u32)> {
    let mut it = text.split_whitespace();
    let behind = it.next()?.parse().ok()?;
    let ahead = it.next()?.parse().ok()?;
    Some((ahead, behind))
}
/// THE ONE GIT COMMAND OF LEAF THAT WRITES: `git worktree add`. With `new_branch` the branch is created from the current HEAD,
/// otherwise the existing local branch is checked out. `folder` must not exist or be empty (git checks it too). It adds a folder
/// and a branch entry; it never touches existing files, and there is no force, remove or prune. Blocks: off the UI thread.
/// `Err` carries git's own error text.
pub fn add_worktree(root: &Path, branch: &str, new_branch: bool, folder: &Path) -> Result<(), String> {
    if branch.trim().is_empty() || branch.starts_with('-') {
        return Err("The branch name is not valid".into());
    }
    if folder.exists() && folder.read_dir().map(|mut d| d.next().is_some()).unwrap_or(true) {
        return Err("The folder already exists and is not empty".into());
    }
    let mut c = Command::new("git");
    crate::checkpoint::clean_env(&mut c);
    c.arg("-C").arg(root).arg("--no-pager");
    let mut args: Vec<&std::ffi::OsStr> = vec!["worktree".as_ref(), "add".as_ref()];
    if new_branch {
        args.extend(["-b".as_ref(), branch.as_ref(), "--".as_ref(), folder.as_os_str()]);
    } else {
        args.extend(["--".as_ref(), folder.as_os_str(), branch.as_ref()]);
    }
    leaf_proc::git::args(&mut c, root, &args)?;
    c.env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let _turn = leaf_proc::GIT.enter();
    let (mut child, tree) = leaf_proc::spawn_helper_tree(&mut c).map_err(|e| format!("git could not be started: {e}"))?;
    let mut err = child.stderr.take();
    let mut out = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = err.as_mut() {
            let mut b = Vec::new();
            let _ = e.take(64 * 1024).read_to_end(&mut b);
            s = String::from_utf8_lossy(&b).trim().to_string();
        }
        if let Some(o) = out.as_mut() {
            let mut b = Vec::new();
            let _ = o.take(64 * 1024).read_to_end(&mut b);
        }
        s
    });
    let start = Instant::now();
    while !reader.is_finished() {
        if start.elapsed() > Duration::from_secs(120) {
            leaf_proc::kill_tree(&mut child, &tree);
            let _ = child.wait();
            return Err("git took too long".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = reader.join().unwrap_or_default();
    match child.wait() {
        Ok(st) if st.success() => Ok(()),
        _ => Err(if text.is_empty() { "git failed".into() } else { text }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The outer config's `diff.submodule=diff` must not make a diff run inside a nested repository, with that one's programs.
    #[test]
    fn a_nested_repositorys_diff_program_does_not_run() {
        let base = std::env::temp_dir().join(format!("leaf-read-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (dir, sub) = (base.join("repo"), base.join("repo").join("sub"));
        std::fs::create_dir_all(&sub).unwrap();
        let git = |d: &Path, args: &[&str]| std::process::Command::new("git").arg("-C").arg(d).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output();
        if git(&dir, &["init", "-q"]).is_err() {
            return;
        }
        assert!(git(&sub, &["init", "-q"]).unwrap().status.success());
        std::fs::write(sub.join("f"), "a\n").unwrap();
        for (d, args) in [(&sub, &["add", "f"][..]), (&sub, &["commit", "-qm", "a"]), (&dir, &["add", "sub"]), (&dir, &["commit", "-qm", "x"])] {
            assert!(git(d, args).unwrap().status.success(), "{args:?}");
        }
        std::fs::write(sub.join("f"), "b\n").unwrap();
        assert!(git(&sub, &["commit", "-qam", "b"]).unwrap().status.success());
        let marker = base.join("ran").to_string_lossy().replace('\\', "/");
        assert!(git(&sub, &["config", "diff.external", &format!("echo x >> '{marker}' #")]).unwrap().status.success());
        assert!(git(&dir, &["config", "diff.submodule", "diff"]).unwrap().status.success());
        assert!(diff_file(&dir, "sub", None, 3).is_some());
        assert!(!base.join("ran").exists(), "the nested repository's program ran");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// DEV-3: what Changes, Review and the Home widget read starts no program named in the repository's `.git/config`.
    #[test]
    fn reading_runs_no_program_of_the_repository() {
        let base = std::env::temp_dir().join(format!("leaf-read-evil-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&dir).args(args).output();
        if git(&["init", "-q"]).is_err() {
            return;
        }
        std::fs::write(dir.join(".gitattributes"), "*.txt filter=leafevil diff=leafevil\n").unwrap();
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        assert!(git(&["add", "-A"]).unwrap().status.success());
        assert!(git(&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "x"]).unwrap().status.success());
        let marker = base.join("ran").to_string_lossy().replace('\\', "/");
        // (git runs these through its shell: whatever follows `#` is ignored)
        let evil = format!("echo x >> '{marker}' #");
        for k in ["core.fsmonitor", "diff.external", "diff.leafevil.textconv", "diff.leafevil.command", "filter.leafevil.clean", "filter.leafevil.process"] {
            assert!(git(&["config", k, &evil]).unwrap().status.success());
        }
        std::fs::write(dir.join("f.txt"), "bb\n").unwrap();
        assert!(status(&dir).is_some_and(|c| c.iter().any(|c| c.path == "f.txt")));
        assert!(diff_file(&dir, "f.txt", None, 3).is_some());
        assert!(log(&dir, 5).is_some());
        assert!(!base.join("ran").exists(), "a program from the repository's config ran");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn revert_keeps_the_current_content_and_restores_head() {
        let tmp = std::env::temp_dir().join(format!("leaf-revert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let g = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&tmp).args(args).output().unwrap().status.success(), "{args:?}");
        g(&["init", "-q"]);
        std::fs::write(tmp.join("a.txt"), "head\n").unwrap();
        g(&["add", "a.txt"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "one"]);
        std::fs::write(tmp.join("a.txt"), "mine\n").unwrap();
        let kept = tmp.join("kept.txt");
        let k2 = kept.clone();
        revert_file(&tmp, "a.txt", &move |p| std::fs::rename(p, &k2).map_err(|e| e.to_string())).unwrap();
        assert_eq!(std::fs::read_to_string(tmp.join("a.txt")).unwrap().trim(), "head");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "mine\n");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn restore_deleted_refuses_when_the_path_exists_again() {
        let tmp = std::env::temp_dir().join(format!("leaf-ghost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("a.txt"), "new
").unwrap();
        let err = restore_deleted(&tmp, "a.txt").unwrap_err();
        assert!(err.contains("there again"), "{err}");
        assert_eq!(std::fs::read_to_string(tmp.join("a.txt")).unwrap(), "new
");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hot_counts_rank_by_commits() {
        let got = parse_hot("src/a.rs
src/b.rs

src/a.rs
README.md
src/a.rs
src/b.rs
", 2);
        assert_eq!(got, vec![("src/a.rs".to_string(), 3), ("src/b.rs".to_string(), 2)]);
    }

    #[test]
    fn worktree_list() {
        let raw = "worktree C:/demo/app\0HEAD aaaa1111bbbb\0branch refs/heads/main\0\0\
                   worktree C:/demo/app-feature x\0HEAD cccc2222dddd\0branch refs/heads/feature/x\0locked\0\0\
                   worktree C:/demo/app-old\0HEAD eeee3333ffff\0detached\0prunable gitdir file points to non-existent location\0\0";
        let got = parse_worktrees(raw.as_bytes());
        let flat: Vec<(String, String, bool, bool)> = got.iter().map(|w| (w.path.to_string_lossy().into_owned(), w.label(), w.locked, w.prunable)).collect();
        assert_eq!(
            flat,
            vec![
                ("C:/demo/app".to_string(), "main".to_string(), false, false),
                ("C:/demo/app-feature x".to_string(), "feature/x".to_string(), true, false),
                ("C:/demo/app-old".to_string(), "(detached eeee333)".to_string(), false, true),
            ]
        );
    }

    #[test]
    fn status_records() {
        let raw = "1 .M N... 100644 100644 100644 aaaa bbbb src/main.rs\0\
                   1 A. N... 000000 100644 100644 0000 cccc docs/new one.md\0\
                   1 .D N... 100644 100644 000000 dddd eeee old.txt\0\
                   2 R. N... 100644 100644 100644 ffff 1111 R100 renamed/to.rs\0renamed/from.rs\0\
                   u UU N... 100644 100644 100644 100644 2222 3333 4444 merge.c\0\
                   ? scratch/notes.txt\0\
                   # unknown\0";
        let got = parse_status(raw.as_bytes());
        let flat: Vec<(&str, Kind, bool, bool, Option<&str>)> =
            got.iter().map(|c| (c.path.as_str(), c.kind, c.staged, c.untracked, c.from.as_deref())).collect();
        assert_eq!(
            flat,
            vec![
                ("src/main.rs", Kind::Changed, false, false, None),
                ("docs/new one.md", Kind::New, true, false, None),
                ("old.txt", Kind::Deleted, false, false, None),
                ("renamed/to.rs", Kind::Renamed, true, false, Some("renamed/from.rs")),
                ("merge.c", Kind::Conflicted, false, false, None),
                ("scratch/notes.txt", Kind::New, false, true, None),
            ]
        );
        assert_eq!(Kind::New.letter(true), '?');
        assert_eq!(Kind::New.letter(false), 'A');
    }

    #[test]
    fn diff_hunks_and_numbers() {
        let text = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n\
                    @@ -3,4 +3,5 @@ fn section\n keep one\n-gone\n+new a\n+new b\n keep two\n\\ No newline at end of file\n\
                    @@ -20,2 +21,1 @@\n tail\n-last\n";
        let d = parse_diff(text, 100);
        assert_eq!((d.added, d.removed, d.hunks.len(), d.binary, d.truncated), (2, 2, 2, false, false));
        let h = &d.hunks[0];
        assert_eq!((h.old_start, h.new_start), (3, 3));
        let rows: Vec<(LineKind, Option<u32>, Option<u32>, &str)> = h.lines.iter().map(|l| (l.kind, l.old_no, l.new_no, l.text.as_str())).collect();
        assert_eq!(
            rows,
            vec![
                (LineKind::Context, Some(3), Some(3), "keep one"),
                (LineKind::Removed, Some(4), None, "gone"),
                (LineKind::Added, None, Some(4), "new a"),
                (LineKind::Added, None, Some(5), "new b"),
                (LineKind::Context, Some(5), Some(6), "keep two"),
            ]
        );
        assert_eq!(d.hunks[1].lines[1].old_no, Some(21));
        // cut, binary and an untracked file
        assert!(parse_diff(text, 3).truncated);
        assert!(parse_diff("diff --git a/x b/x\nBinary files a/x and b/x differ\n", 10).binary);
        let a = all_added(b"one\ntwo\n", 10);
        assert_eq!((a.added, a.hunks[0].lines[1].new_no), (2, Some(2)));
        assert!(all_added(b"ab\0cd", 10).binary);
    }

    #[test]
    fn log_and_counts_parse() {
        let got = parse_log("1700000000\tFix the thing\nnot a line\n1699990000\tTab\tinside subject\n");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], Commit { unix: 1700000000, subject: "Fix the thing".into() });
        assert_eq!(got[1].subject, "Tab\tinside subject");
        assert_eq!(parse_counts("2\t5\n"), Some((5, 2)));
        assert_eq!(parse_counts("x"), None);
    }}
