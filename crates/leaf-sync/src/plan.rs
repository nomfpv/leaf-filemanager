//! The plan: both sides read, every path compared, a row for each one a run would touch. Nothing here writes.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use leaf_vfs::{Fs, FsError, Kind, VPath, copy::MAX_DEPTH, names};
use serde::{Deserialize, Serialize};

use crate::filter::{Filter, GitStack};
use crate::state::State;
use crate::{CompareBy, Error, Job, Mode, TIME_SLACK_MS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Copy (or, for a folder, make) from the left to the right.
    ToRight,
    ToLeft,
    /// Remove on the right (to the Trash / `.leaf-sync-trash`, never for good).
    DeleteRight,
    DeleteLeft,
    /// Changed on both sides: nothing is done, both stay.
    Conflict,
    Skip,
}

impl Action {
    /// What the list shows.
    pub fn text(self) -> &'static str {
        match self {
            Action::ToRight => "Copy \u{2192}",
            Action::ToLeft => "Copy \u{2190}",
            Action::DeleteRight => "Remove on the right",
            Action::DeleteLeft => "Remove on the left",
            Action::Conflict => "Conflict",
            Action::Skip => "Skip",
        }
    }
}

/// What one side has at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub dir: bool,
    pub link: bool,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Debug, Clone)]
pub struct Row {
    /// The path folded the way the job compares names (case folded when a side ignores case).
    pub key: String,
    /// The path as shown (the left side's spelling when it has one).
    pub rel: String,
    /// The path on each side, in that side's spelling (made from the other side's for what is not there yet).
    pub left_rel: String,
    pub right_rel: String,
    pub left: Option<Info>,
    pub right: Option<Info>,
    /// What the plan chose, and what the run will do (the user may change it: [`Plan::set_action`]).
    pub proposed: Action,
    pub action: Action,
    pub why: &'static str,
    /// For a removed folder taken as a whole: the files in it and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// A row that can only be skipped (a link, a name clash, a folder against a file).
    pub fixed: bool,
    /// A removed folder taken as a whole (everything in it goes with it, in one move to the Trash).
    pub whole: bool,
}

impl Row {
    pub fn is_dir(&self) -> bool {
        self.left.or(self.right).is_some_and(|i| i.dir)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Files copied each way, and folders made.
    pub to_right: u64,
    pub to_left: u64,
    pub folders: u64,
    /// Files removed on each side (a folder taken as a whole counts its files).
    pub delete_right: u64,
    pub delete_left: u64,
    pub conflicts: u64,
    pub skipped: u64,
    /// Bytes copied.
    pub bytes: u64,
}

#[derive(Clone)]
pub struct Plan {
    pub job: Job,
    pub left_root: VPath,
    pub right_root: VPath,
    pub rows: Vec<Row>,
    /// Paths that are the same on both sides (for the state of the next run): key, left, right.
    pub(crate) same: Vec<(String, Info, Info)>,
    /// Files seen on each side (inside the filter).
    pub left_files: u64,
    pub right_files: u64,
    /// Names that were left out because they cannot be used here, or folders that could not be read: "where: why".
    pub refused: Vec<String>,
    pub left_missing: bool,
    pub right_missing: bool,
    pub made_ms: i64,
    /// Made by [`plan_anyway`]: the missing or empty side check was off. Before it runs, the app looks again that the side is still
    /// missing or empty (the drive may have come back since the preview).
    pub anyway: bool,
    pub(crate) state: State,
    /// Every path either side has inside the filter (the state keeps only these).
    pub(crate) seen: BTreeSet<String>,
}

impl Plan {
    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for r in &self.rows {
            let dir = r.is_dir();
            match r.action {
                Action::ToRight | Action::ToLeft if dir => c.folders += 1,
                Action::ToRight => {
                    c.to_right += 1;
                    c.bytes += r.left.map_or(0, |i| i.size);
                }
                Action::ToLeft => {
                    c.to_left += 1;
                    c.bytes += r.right.map_or(0, |i| i.size);
                }
                Action::DeleteRight => c.delete_right += if dir { r.files } else { 1 },
                Action::DeleteLeft => c.delete_left += if dir { r.files } else { 1 },
                Action::Conflict => c.conflicts += 1,
                Action::Skip => c.skipped += 1,
            }
        }
        c
    }

    /// The largest share of one side's files the run removes.
    pub fn delete_share(&self) -> f64 {
        let c = self.counts();
        let l = c.delete_left as f64 / self.left_files.max(1) as f64;
        let r = c.delete_right as f64 / self.right_files.max(1) as f64;
        l.max(r)
    }

    /// Removes so much that the app asks a second time.
    pub fn needs_second_ask(&self) -> bool {
        let c = self.counts();
        c.delete_left + c.delete_right > 0 && self.delete_share() > crate::ASK_SHARE
    }

    /// For a plan made by [`plan_anyway`] that removes files from the twin of an empty or missing side: that empty side's folder, the
    /// folder the files go from, and how many. The app asks this by name before such a run starts. `None` for a normal plan.
    pub fn anyway_removal(&self) -> Option<(String, String, u64)> {
        if !self.anyway {
            return None;
        }
        let c = self.counts();
        let (left_gone, right_gone) = (self.left_missing || self.left_files == 0, self.right_missing || self.right_files == 0);
        if left_gone && c.delete_right > 0 {
            Some((self.left_root.to_string(), self.right_root.to_string(), c.delete_right))
        } else if right_gone && c.delete_left > 0 {
            Some((self.right_root.to_string(), self.left_root.to_string(), c.delete_left))
        } else {
            None
        }
    }

    /// The caller renamed what the right side had at row `i` out of the job's way (a one-way share): the record forgets it and is
    /// saved at once, so that a run that fails after this never leaves it to be read as "removed on the right" once changes go
    /// both ways, nor the right side as one that lost its files.
    pub fn moved_aside(&mut self, i: usize, state_dir: &Path) {
        let Some(row) = self.rows.get(i) else { return };
        let (key, files) = (row.key.clone(), if row.is_dir() { row.files } else { 1 });
        let under = format!("{key}/");
        let recorded = self.state.entries.iter().filter(|(k, s)| !s.dir && (**k == key || k.starts_with(&under))).count() as u64;
        self.state.forget(&key);
        self.state.right_files = self.state.right_files.saturating_sub(recorded);
        self.right_files = self.right_files.saturating_sub(files);
        if let Err(e) = self.state.save(state_dir, &self.job.id) {
            log::warn!("sync: the state of job {} could not be saved: {e}", self.job.id);
        }
    }

    /// Nothing to do.
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|r| matches!(r.action, Action::Skip))
    }

    /// What a row may be turned into: what was planned, skip, and the other direction where both are possible.
    pub fn choices(&self, i: usize) -> Vec<Action> {
        let Some(r) = self.rows.get(i) else { return Vec::new() };
        if r.fixed {
            return vec![Action::Skip];
        }
        // skip comes right after what was planned: one click leaves a row alone, never turns a copy around
        let mut v = vec![r.proposed];
        if r.proposed != Action::Skip {
            v.push(Action::Skip);
        }
        let usable = |s: Option<Info>| s.is_some_and(|s| !s.link);
        if !r.is_dir() {
            if usable(r.left) && !v.contains(&Action::ToRight) {
                v.push(Action::ToRight);
            }
            if usable(r.right) && !v.contains(&Action::ToLeft) {
                v.push(Action::ToLeft);
            }
        }
        v
    }

    /// Sets what the run does with row `i`; false when that is not one of its [`choices`](Plan::choices).
    pub fn set_action(&mut self, i: usize, a: Action) -> bool {
        if !self.choices(i).contains(&a) {
            return false;
        }
        self.rows[i].action = a;
        true
    }
}

// ------------------------------------------------------------------------------------------------------------------------ scan

struct Item {
    rel: String,
    info: Info,
}

#[derive(Default)]
struct Scan {
    items: BTreeMap<String, Item>,
    /// Left out (filters, unreadable folders): with everything under them, on both sides.
    out: BTreeSet<String>,
    /// Two names on this side that are one name to the other side (case).
    dup: BTreeSet<String>,
    refused: Vec<String>,
    files: u64,
    missing: bool,
    /// The `.gitignore` files read, by their folder.
    ignores: BTreeMap<String, String>,
}

pub(crate) fn key_of(rel: &str, fold: bool) -> String {
    if fold { rel.to_lowercase() } else { rel.to_string() }
}

/// Does the comparison ignore case? When either side is a local folder on a system that does.
pub(crate) fn folds(l: &VPath, r: &VPath) -> bool {
    cfg!(any(windows, target_os = "macos")) && (l.scheme() == "file" || r.scheme() == "file")
}

pub(crate) fn is_part(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".leaf-part")
}

/// The path of `rel` (`/` between parts) under `root`, every part checked again.
pub(crate) fn join(root: &VPath, rel: &str) -> Result<VPath, &'static str> {
    let mut p = root.clone();
    for part in rel.split('/') {
        p = names::vchild(&p, part)?;
    }
    Ok(p)
}

/// `source`: set for the destination of a one-way job (Mirror, Backup). Its own `.gitignore` files then only leave out what
/// the source does not have: they never keep a source file out of the copy.
fn scan(which: &str, fs: &dyn Fs, root: &VPath, filter: &Filter, fold: bool, source: Option<&BTreeMap<String, Item>>, cancelled: &dyn Fn() -> bool) -> Result<Scan, Error> {
    let mut s = Scan::default();
    match fs.stat(root) {
        Ok(m) if m.kind == Kind::Dir => {}
        Ok(m) if m.kind == Kind::Link => {
            return Err(Error::new(format!("The {which} folder is a link; leaf does not sync through links"), root.to_string()));
        }
        Ok(_) => return Err(Error::new(format!("The {which} side is a file, not a folder"), root.to_string())),
        Err(FsError::NotFound) => {
            s.missing = true;
            return Ok(s);
        }
        Err(FsError::Cancelled) => return Err(cancelled_error()),
        Err(e) => return Err(Error::new(format!("The {which} folder could not be read"), e.to_string())),
    }
    let mut git = GitStack::default();
    // (the last value: the folder is one a `.gitignore` ignores, looked into only because the source has it too)
    let mut stack: Vec<(VPath, String, usize, bool)> = vec![(root.clone(), String::new(), 0, false)];
    while let Some((dir, rel, depth, ignored_above)) = stack.pop() {
        if cancelled() {
            return Err(cancelled_error());
        }
        let mut entries = Vec::new();
        if let Err(e) = fs.list(&dir, 1024, cancelled, &mut |b| entries.extend(b)) {
            if e == FsError::Cancelled {
                return Err(cancelled_error());
            }
            if rel.is_empty() {
                return Err(Error::new(format!("The {which} folder could not be read"), e.to_string()));
            }
            // never "empty": a folder that cannot be read is left out on both sides (its twin is not removed)
            s.out.insert(key_of(&rel, fold));
            s.refused.push(format!("{which}: {rel}: could not be read ({e})"));
            continue;
        }
        if filter.gitignore {
            git.leave_to(&rel);
            if let Some(e) = entries.iter().find(|e| &*e.name == ".gitignore" && !e.is_dir() && !e.link)
                && e.size <= 1 << 20
                && let Ok(p) = names::vchild(&dir, ".gitignore")
                && let Ok(mut r) = fs.open_read(&p, 0)
            {
                let mut text = String::new();
                if r.by_ref().take(1 << 20).read_to_string(&mut text).is_ok() {
                    git.push(&rel, &text);
                    s.ignores.insert(rel.clone(), text);
                }
            }
        }
        for e in entries {
            let name = e.name.to_string();
            if rel.is_empty() && name == crate::TRASH_DIR || is_part(&name) {
                continue;
            }
            let child = match names::vchild(&dir, &name) {
                Ok(c) => c,
                Err(why) => {
                    s.refused.push(format!("{which}: {}{name}: {why}", if rel.is_empty() { String::new() } else { format!("{rel}/") }));
                    // the folder holding it is never taken as a whole (the name would be lost)
                    if !rel.is_empty() {
                        s.out.insert(format!("{}\u{0}", key_of(&rel, fold)));
                    }
                    continue;
                }
            };
            let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let link = e.link || e.is_symlink();
            let info = Info { dir: e.is_dir() && !link, link, size: if e.is_dir() { 0 } else { e.size }, mtime_ms: e.modified_ms };
            let key = key_of(&child_rel, fold);
            let ignored = filter.gitignore && (ignored_above || git.ignores(&child_rel, info.dir));
            if filter.leaves_out(&child_rel, &name, info.dir, e.is_hidden()) || ignored && !source.is_some_and(|src| src.contains_key(&key)) {
                s.out.insert(key);
                continue;
            }
            if s.items.contains_key(&key) {
                s.dup.insert(key);
                continue;
            }
            if !info.dir && !info.link {
                s.files += 1;
            }
            if info.dir {
                if depth + 1 >= MAX_DEPTH {
                    return Err(Error::new(format!("The {which} folder goes deeper than {MAX_DEPTH} levels"), child_rel));
                }
                stack.push((child, child_rel.clone(), depth + 1, ignored));
            }
            s.items.insert(key, Item { rel: child_rel, info });
        }
    }
    Ok(s)
}

/// Leaves out of `s` what the other side's `.gitignore` files ignore too: a side without the file (or with an older one) must
/// not have items that are ignored on the other removed as "not there".
fn leave_out_ignored(s: &mut Scan, other: &BTreeMap<String, String>) {
    let mut git = GitStack::default();
    // (in the order of the paths: a folder comes before what is in it, so the deepest file has the last word)
    for (dir, text) in other {
        git.push(dir, text);
    }
    let ignored: Vec<String> = s.items.iter().filter(|(_, i)| git.ignores(&i.rel, i.info.dir)).map(|(k, _)| k.clone()).collect();
    s.out.extend(ignored);
    s.files = s.items.iter().filter(|(k, i)| !i.info.dir && !i.info.link && !under(k, &s.out)).count() as u64;
}

fn cancelled_error() -> Error {
    Error::new("Cancelled", "")
}

/// `key` itself or one of the folders above it is in `set`.
fn under(key: &str, set: &BTreeSet<String>) -> bool {
    if set.contains(key) {
        return true;
    }
    key.char_indices().filter(|(_, c)| *c == '/').any(|(i, _)| set.contains(&key[..i]))
}

/// Something in `set` lies strictly below `key` (or is the marker of a refused name in it).
fn has_below(key: &str, set: &BTreeSet<String>) -> bool {
    set.contains(&format!("{key}\u{0}")) || set.range(format!("{key}/")..format!("{key}0")).next().is_some()
}

fn meta_eq(a: &Info, size: u64, mtime: i64) -> bool {
    a.size == size && (a.mtime_ms == 0 || mtime == 0 || (a.mtime_ms - mtime).abs() <= TIME_SLACK_MS)
}

pub(crate) fn hash(fs: &dyn Fs, p: &VPath, cancelled: &dyn Fn() -> bool) -> Result<[u8; 32], FsError> {
    use sha2::{Digest, Sha256};
    let mut r = fs.open_read(p, 0)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancelled() {
            return Err(FsError::Cancelled);
        }
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(h.finalize().into())
}

// ------------------------------------------------------------------------------------------------------------------------ plan

/// Reads both sides of `job` and says what a run would do. `state_dir`: where the job's state is kept (leaf's data folder).
pub fn plan(job: &Job, left_fs: &dyn Fs, right_fs: &dyn Fs, state_dir: &Path, cancelled: &dyn Fn() -> bool) -> Result<Plan, Error> {
    plan_with(job, left_fs, right_fs, state_dir, cancelled, false)
}

/// Like [`plan`], but a side that is missing or empty (the refusal with `side_gone`) is taken as meant: for one manual run, after
/// the user said so. Never for a scheduled run, which uses [`plan_scheduled`].
pub fn plan_anyway(job: &Job, left_fs: &dyn Fs, right_fs: &dyn Fs, state_dir: &Path, cancelled: &dyn Fn() -> bool) -> Result<Plan, Error> {
    plan_with(job, left_fs, right_fs, state_dir, cancelled, true)
}

/// The plan of a scheduled run, which never asks anything: a refusal stays a refusal, and a plan that would need the second
/// confirmation (it removes a large share of a side) is an error too, so the caller leaves a notice instead of running it.
pub fn plan_scheduled(job: &Job, left_fs: &dyn Fs, right_fs: &dyn Fs, state_dir: &Path, cancelled: &dyn Fn() -> bool) -> Result<Plan, Error> {
    let p = plan_with(job, left_fs, right_fs, state_dir, cancelled, false)?;
    refuse_unattended(&p)?;
    Ok(p)
}

/// A share sync removes this many files without asking, however small the folder (they go to the Trash or `.leaf-sync-trash`).
pub const SHARE_FREE_REMOVALS: u64 = 10;

/// What a share sync holds back until the user says it is meant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// A side that had files at the last run and has none now.
    #[serde(default)]
    pub left_empty: bool,
    #[serde(default)]
    pub right_empty: bool,
    /// The removals: `L/` or `R/` (the side removed from) and the row's key, with the files the row takes.
    #[serde(default)]
    pub removals: BTreeMap<String, u64>,
    /// The first few removed paths, for the question.
    #[serde(default)]
    pub names: Vec<String>,
    /// The files all removals take together.
    #[serde(default)]
    pub files: u64,
}

impl Held {
    /// Whether what the user allowed covers all of `now`: nothing more than was shown goes.
    fn covers(&self, now: &Held) -> bool {
        (self.left_empty || !now.left_empty)
            && (self.right_empty || !now.right_empty)
            && now.removals.iter().all(|(k, n)| self.removals.get(k).is_some_and(|had| n <= had))
    }
}

/// The plan of a share's sync, which runs by itself. A side that is not there is refused. An emptied side, or more than
/// [`SHARE_FREE_REMOVALS`] files that are also a large share of a side, comes back as [`Held`] and the plan must not run until
/// `allowed` (what the user confirmed) covers it.
///
/// `keep_own`: a one-way share, where the right side is another person's: the second value is the rows that would replace or
/// remove something they changed or made there themselves since the last run, for the caller to put aside first. Their removals
/// are turned into skips here, so they do not count as removals (a row that replaces stays as it is).
pub fn plan_share(job: &Job, left_fs: &dyn Fs, right_fs: &dyn Fs, state_dir: &Path, cancelled: &dyn Fn() -> bool, keep_own: bool, allowed: Option<&Held>) -> Result<(Plan, Vec<usize>, Option<Held>), Error> {
    // (made without the missing or empty side check: it is made here, where an emptied folder can be confirmed)
    let mut p = plan_with(job, left_fs, right_fs, state_dir, cancelled, true)?;
    p.anyway = false;
    for (which, missing, needed) in [
        ("left", p.left_missing, p.state.left_files > 0 || job.mode != Mode::TwoWay),
        ("right", p.right_missing, p.state.right_files > 0),
    ] {
        if missing && needed {
            let mut e = Error::new(format!("The {which} folder is not there. The drive may not be connected; nothing was changed"), String::new());
            e.side_gone = true;
            return Err(e);
        }
    }
    let own = if keep_own { own_on_right(&p, left_fs, right_fs, cancelled)? } else { Vec::new() };
    for &i in &own {
        if p.rows[i].action == Action::DeleteRight {
            p.rows[i].action = Action::Skip;
        }
    }
    refuse_without_record(&p)?;
    let mut held = Held {
        left_empty: p.state.left_files > 0 && p.left_files == 0,
        right_empty: p.state.right_files > 0 && p.right_files == 0,
        ..Held::default()
    };
    for r in &p.rows {
        let side = match r.action {
            Action::DeleteLeft => "L",
            Action::DeleteRight => "R",
            _ => continue,
        };
        let files = if r.is_dir() { r.files } else { 1 };
        held.removals.insert(format!("{side}/{}", r.key), files);
        held.files += files;
        if held.names.len() < 5 {
            held.names.push(r.rel.clone());
        }
    }
    let ask = held.left_empty || held.right_empty || held.files > SHARE_FREE_REMOVALS && p.delete_share() > crate::ASK_SHARE;
    let held = (ask && !allowed.is_some_and(|a| a.covers(&held))).then_some(held);
    Ok((p, own, held))
}

/// The rows of `p` whose right side holds something the last run did not leave there.
fn own_on_right(p: &Plan, left_fs: &dyn Fs, right_fs: &dyn Fs, cancelled: &dyn Fn() -> bool) -> Result<Vec<usize>, Error> {
    let fold = folds(&p.left_root, &p.right_root);
    let as_left = |key: &str, i: &Info| p.state.entries.get(key).is_some_and(|s| !s.dir && meta_eq(i, s.r_size, s.r_mtime));
    let bad = |w: &'static str| Error::new("A name cannot be used", w);
    let mut own = Vec::new();
    for (i, row) in p.rows.iter().enumerate() {
        let Some(r) = row.right.filter(|r| !r.link) else { continue };
        match row.action {
            Action::ToRight if !r.dir && !as_left(&row.key, &r) => {
                // the same bytes under another time are nobody's work: nothing to keep
                if row.left.is_some_and(|l| l.size == r.size) {
                    let a = hash(left_fs, &join(&p.left_root, &row.left_rel).map_err(bad)?, cancelled);
                    let b = hash(right_fs, &join(&p.right_root, &row.right_rel).map_err(bad)?, cancelled);
                    if matches!((a, b), (Ok(a), Ok(b)) if a == b) {
                        continue;
                    }
                }
                own.push(i);
            }
            Action::DeleteRight if !r.dir => {
                if !as_left(&row.key, &r) {
                    own.push(i);
                }
            }
            // a folder that goes as a whole: kept as a whole when any file in it is theirs
            Action::DeleteRight if row.whole => {
                let mut stack = vec![(join(&p.right_root, &row.right_rel).map_err(bad)?, row.key.clone())];
                'walk: while let Some((dir, key)) = stack.pop() {
                    let mut entries = Vec::new();
                    right_fs
                        .list(&dir, 1024, cancelled, &mut |b| entries.extend(b))
                        .map_err(|e| Error::new("The right folder could not be read", e.to_string()))?;
                    for e in entries {
                        let name = e.name.to_string();
                        if is_part(&name) || e.link || e.is_symlink() {
                            continue;
                        }
                        let child = format!("{key}/{}", key_of(&name, fold));
                        if e.is_dir() {
                            stack.push((names::vchild(&dir, &name).map_err(bad)?, child));
                        } else if !as_left(&child, &Info { dir: false, link: false, size: e.size, mtime_ms: e.modified_ms }) {
                            own.push(i);
                            break 'walk;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(own)
}

/// No record of an earlier run (a new job, other folders or mode, other filters, or a state file that could not be read): the
/// missing-side check is off and nobody has seen a preview, so nothing may be removed unattended.
fn refuse_without_record(p: &Plan) -> Result<(), Error> {
    let c = p.counts();
    if c.delete_left + c.delete_right > 0 && p.state.entries.is_empty() && p.state.left_files == 0 && p.state.right_files == 0 {
        return Err(Error::new("The scheduled run was not started: this job has no record of an earlier run and the run would remove files. Run the job by hand once and look at the preview", String::new()));
    }
    Ok(())
}

/// What a run nobody watches refuses to do.
fn refuse_unattended(p: &Plan) -> Result<(), Error> {
    refuse_without_record(p)?;
    if p.needs_second_ask() {
        let share = (p.delete_share() * 100.0).round() as u32;
        return Err(Error::new(
            format!("The scheduled run was not started: it would remove {share}% of the files of one side. Run the job by hand to look at the preview"),
            String::new(),
        ));
    }
    Ok(())
}

fn plan_with(job: &Job, left_fs: &dyn Fs, right_fs: &dyn Fs, state_dir: &Path, cancelled: &dyn Fn() -> bool, anyway: bool) -> Result<Plan, Error> {
    let (lroot, rroot) = job.sides()?;
    let fold = folds(&lroot, &rroot);
    let filter = Filter::of(job);
    let state = State::load(state_dir, &job.id);
    let two_way = job.mode == Mode::TwoWay;
    let mut l = scan("left", left_fs, &lroot, &filter, fold, None, cancelled)?;
    let mut r = scan("right", right_fs, &rroot, &filter, fold, (!two_way).then_some(&l.items), cancelled)?;

    if filter.gitignore {
        // (one way, the destination's rules say nothing about the source)
        if two_way {
            leave_out_ignored(&mut l, &r.ignores);
        }
        leave_out_ignored(&mut r, &l.ignores);
    }

    // a missing or empty side that had files at the last run: the drive is not there, the share is not mounted...
    let gone = |which: &str, s: &Scan, before: u64| -> Result<(), Error> {
        if before > 0 && (s.missing || s.files == 0) && !anyway {
            let mut e = Error::new(
                format!(
                    "The {which} folder is {} now, but the last run found {before} files there. The drive may not be connected; nothing was changed",
                    if s.missing { "not there" } else { "empty" }
                ),
                String::new(),
            );
            e.side_gone = true;
            return Err(e);
        }
        Ok(())
    };
    gone("left", &l, state.left_files)?;
    gone("right", &r, state.right_files)?;
    if l.missing && job.mode != Mode::TwoWay && !anyway {
        let mut e = Error::new("The left folder is not there. The drive may not be connected; nothing was changed", lroot.to_string());
        e.side_gone = true;
        return Err(e);
    }

    let out: BTreeSet<String> = l.out.union(&r.out).cloned().collect();
    let mut blocked: BTreeSet<String> = l.dup.union(&r.dup).cloned().collect();
    let keys: BTreeSet<&String> = l.items.keys().chain(r.items.keys()).collect();
    let seen_keys: BTreeSet<String> = keys.iter().filter(|k| !under(k, &out)).map(|k| (*k).clone()).collect();
    let mut rows: Vec<Row> = Vec::new();
    let mut same = Vec::new();
    // each path's spelling on the left and on the right (parents come before their children)
    let mut spell: BTreeMap<String, (String, String)> = BTreeMap::new();

    for key in keys {
        if under(key, &out) {
            continue;
        }
        let (li, ri) = (l.items.get(key), r.items.get(key));
        let (lrel, rrel) = {
            let name_of = |rel: &str| rel.rsplit('/').next().unwrap_or(rel).to_string();
            let parent = key.rsplit_once('/').map(|(p, _)| p);
            let pre = |left: bool| -> String {
                match parent.and_then(|p| spell.get(p)) {
                    Some((pl, pr)) => format!("{}/", if left { pl } else { pr }),
                    None => parent.map_or(String::new(), |_| {
                        let other = li.or(ri).map_or(String::new(), |i| i.rel.clone());
                        other.rsplit_once('/').map_or(String::new(), |(p, _)| format!("{p}/"))
                    }),
                }
            };
            let other_name = name_of(&li.or(ri).map_or(key.clone(), |i| i.rel.clone()));
            (
                li.map_or_else(|| format!("{}{other_name}", pre(true)), |i| i.rel.clone()),
                ri.map_or_else(|| format!("{}{other_name}", pre(false)), |i| i.rel.clone()),
            )
        };
        spell.insert(key.clone(), (lrel.clone(), rrel.clone()));
        let seen = state.entries.get(key);
        let mut row = |action: Action, why: &'static str, fixed: bool| {
            let (lf, rf) = (li.map(|i| i.info), ri.map(|i| i.info));
            let size = lf.or(rf).filter(|i| !i.dir).map_or(0, |i| i.size);
            rows.push(Row {
                key: key.clone(),
                rel: li.map_or(rrel.clone(), |i| i.rel.clone()),
                left_rel: lrel.clone(),
                right_rel: rrel.clone(),
                left: lf,
                right: rf,
                proposed: action,
                action,
                why,
                files: if lf.or(rf).is_some_and(|i| i.dir) { 0 } else { 1 },
                bytes: size,
                fixed,
                whole: false,
            });
        };
        if under(key, &blocked) && !blocked.contains(key) {
            row(Action::Skip, "inside a link, or a folder that is a file on the other side", true);
            continue;
        }
        if blocked.contains(key) {
            row(Action::Skip, "two names that differ only in case", true);
            continue;
        }
        let (lx, rx) = (li.map(|i| i.info), ri.map(|i| i.info));
        if lx.is_some_and(|i| i.link) || rx.is_some_and(|i| i.link) {
            blocked.insert(key.clone());
            row(Action::Skip, "a link (never followed)", true);
            continue;
        }
        match (lx, rx) {
            (Some(a), Some(b)) if a.dir != b.dir => {
                blocked.insert(key.clone());
                row(Action::Skip, "a folder on one side, a file on the other", true);
            }
            (Some(a), Some(b)) if a.dir => same.push((key.clone(), a, b)),
            (Some(a), Some(b)) => {
                let seen_file = seen.filter(|s| !s.dir);
                let unchanged_l = seen_file.is_some_and(|s| meta_eq(&a, s.l_size, s.l_mtime));
                let unchanged_r = seen_file.is_some_and(|s| meta_eq(&b, s.r_size, s.r_mtime));
                let equal = (unchanged_l && unchanged_r)
                    || match job.compare {
                        CompareBy::Time => meta_eq(&a, b.size, b.mtime_ms),
                        CompareBy::Hash => {
                            a.size == b.size && {
                                let lp = join(&lroot, &lrel).map_err(|w| Error::new("A name cannot be used", w))?;
                                let rp = join(&rroot, &rrel).map_err(|w| Error::new("A name cannot be used", w))?;
                                let hl = hash(left_fs, &lp, cancelled);
                                let hr = hash(right_fs, &rp, cancelled);
                                match (hl, hr) {
                                    (Ok(x), Ok(y)) => x == y,
                                    (Err(FsError::Cancelled), _) | (_, Err(FsError::Cancelled)) => return Err(cancelled_error()),
                                    _ => false,
                                }
                            }
                        }
                    };
                if equal {
                    same.push((key.clone(), a, b));
                } else if !two_way {
                    row(Action::ToRight, if b.mtime_ms > a.mtime_ms + TIME_SLACK_MS { "the right one is newer; it is replaced" } else { "different" }, false);
                } else if seen_file.is_none() {
                    row(Action::Conflict, "different on both sides, and no earlier run tells which one changed", false);
                } else {
                    match (unchanged_l, unchanged_r) {
                        (false, true) => row(Action::ToRight, "changed on the left", false),
                        (true, false) => row(Action::ToLeft, "changed on the right", false),
                        _ => row(Action::Conflict, "changed on both sides", false),
                    }
                }
            }
            (Some(a), None) => {
                let seen_kind = seen.filter(|s| s.dir == a.dir);
                if !two_way || seen_kind.is_none() {
                    row(Action::ToRight, if a.dir { "new folder" } else { "only on the left" }, false);
                } else if a.dir || seen_kind.is_some_and(|s| meta_eq(&a, s.l_size, s.l_mtime)) {
                    row(Action::DeleteLeft, "removed on the right", false);
                } else {
                    row(Action::ToRight, "changed on the left, removed on the right", false);
                }
            }
            (None, Some(b)) => {
                let seen_kind = seen.filter(|s| s.dir == b.dir);
                match job.mode {
                    Mode::Mirror => row(Action::DeleteRight, "not on the left", false),
                    Mode::Backup if b.dir => {}
                    Mode::Backup => row(Action::Skip, "only on the right (a backup never removes)", false),
                    Mode::TwoWay if seen_kind.is_none() => row(Action::ToLeft, if b.dir { "new folder" } else { "only on the right" }, false),
                    Mode::TwoWay if b.dir || seen_kind.is_some_and(|s| meta_eq(&b, s.r_size, s.r_mtime)) => {
                        row(Action::DeleteRight, "removed on the left", false)
                    }
                    Mode::TwoWay => row(Action::ToLeft, "changed on the right, removed on the left", false),
                }
            }
            (None, None) => {}
        }
    }

    // a folder removed with everything in it is one row (and one move to the Trash), unless something in it stays
    let by_key: BTreeMap<String, usize> = rows.iter().enumerate().map(|(i, r)| (r.key.clone(), i)).collect();
    let mut gone_rows = vec![false; rows.len()];
    for i in 0..rows.len() {
        let r = &rows[i];
        if gone_rows[i] || !r.is_dir() || !matches!(r.proposed, Action::DeleteLeft | Action::DeleteRight) {
            continue;
        }
        let kind = r.proposed;
        if has_below(&r.key, &out) || has_below(&r.key, &blocked) {
            continue;
        }
        let kids: Vec<usize> = by_key.range(format!("{}/", r.key)..format!("{}0", r.key)).map(|(_, &j)| j).collect();
        if kids.iter().any(|&j| rows[j].proposed != kind) {
            continue;
        }
        let (mut files, mut bytes) = (0, 0);
        for &j in &kids {
            gone_rows[j] = true;
            if !rows[j].is_dir() {
                files += 1;
                bytes += rows[j].bytes;
            }
        }
        rows[i].files = files;
        rows[i].bytes = bytes;
        rows[i].whole = true;
    }
    let rows: Vec<Row> = rows.into_iter().zip(gone_rows).filter(|(_, g)| !g).map(|(r, _)| r).collect();

    let mut refused = l.refused;
    refused.extend(r.refused);
    Ok(Plan {
        job: job.clone(),
        left_root: lroot,
        right_root: rroot,
        rows,
        same,
        left_files: l.files,
        right_files: r.files,
        refused,
        left_missing: l.missing,
        right_missing: r.missing,
        made_ms: crate::now_ms(),
        anyway,
        state,
        seen: seen_keys,
    })
}

/// Forgets what the last run saw (the next plan is a first run): after the user said a side is empty on purpose.
pub fn forget_state(state_dir: &Path, job_id: &str) {
    let _ = std::fs::remove_file(crate::state::path_of(state_dir, job_id));
}
