//! Runs a bulk rename on disk: the moves of [`rf_core::rename_plan::order`], one by one, each
//! with a rename that fails instead of replacing. No window needed (the dialog, undo / redo and
//! the tests all come through here).
//!
//! What happens on a failure:
//! * a direct move fails: the item keeps its name; a later move that wanted that name is not
//!   tried (reported as "still taken"), and so on down the chain;
//! * the move to a temporary name fails: the item keeps its name, its cycle stops there;
//! * the move from the temporary name fails: the cycle is rolled back (its finished moves in
//!   reverse, then the temporary name back to the original name). If even that fails, the
//!   item's temporary name is reported, never hidden.
//!
//! [`Outcome::done`] lists exactly the items that have their new names (for undo and tags),
//! [`Outcome::failed`] every item that does not, with the reason.
//!
//! Before the first move, a journal of the batch (every old -> new full path, and the
//! temporary name of each cycle) is written to the config folder as
//! `rename-journal-{salt}.toml`, and it is deleted when the batch ends. One that is still there
//! at the next start is from a batch that did not end (crash, power loss): [`report_journals`]
//! logs it and keeps it, nothing is done to the files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rf_core::rename_plan::{self, Move, MoveKind, NameRules, Row, Status};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The item, under its original name.
    pub path: PathBuf,
    /// The name it was meant to get.
    pub to: String,
    pub reason: String,
    /// The item could not be put back and is now under this temporary name.
    pub left_at: Option<PathBuf>,
}

impl Failure {
    pub fn line(&self) -> String {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match &self.left_at {
            Some(t) => format!("{name} → {}: {} (the file is now named {})", self.to, self.reason, t.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()),
            None => format!("{name} → {}: {}", self.to, self.reason),
        }
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// (original path, new path) of every item that has its new name.
    pub done: Vec<(PathBuf, PathBuf)>,
    pub failed: Vec<Failure>,
    /// Stopped early because cancellation was requested (never inside a swap cycle).
    pub cancelled: bool,
    /// The rows with a problem that "Skip items with problems" left out, one line each.
    pub skipped: Vec<String>,
}

/// The rename every move uses: fails when the target exists (the existing safe rename of leaf).
pub fn native_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    leaf_sys::fileops::rename_no_replace(from, to)
}

/// Every name in each folder now (what the plan checks collisions against). A folder that
/// cannot be listed gives no names; the moves still never replace anything.
pub fn listings<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> HashMap<PathBuf, Vec<String>> {
    let mut out = HashMap::new();
    for d in dirs {
        if out.contains_key(d) {
            continue;
        }
        let names = std::fs::read_dir(d).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        out.insert(d.to_path_buf(), names);
    }
    out
}

/// Part of the temporary names and of the journal's name: this process, this moment, and a
/// count (two batches started in the same millisecond still differ).
pub fn salt() -> String {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{}-{n}", std::process::id(), ms % 100_000_000)
}

const JOURNAL_PREFIX: &str = "rename-journal-";

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct JournalFile {
    pid: u32,
    started_ms: u64,
    #[serde(default, rename = "item")]
    items: Vec<JournalItem>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct JournalItem {
    from: String,
    to: String,
    /// The name the item has between the first and the last move of its cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    temp: Option<String>,
}

/// The config folder, where the journals go (`None`: there is none; the batch then runs
/// without a journal, as nothing else of leaf could be kept either).
pub fn journal_dir() -> Option<PathBuf> {
    crate::settings::app_dir()
}

/// Writes the journal of `moves` to `dir` (a temporary file, then renamed into place).
fn write_journal(dir: &Path, salt: &str, rows: &[Row], moves: &[Move]) -> std::io::Result<PathBuf> {
    let mut temp: HashMap<usize, String> = HashMap::new();
    for m in moves.iter().filter(|m| m.kind == MoveKind::ToTemp) {
        temp.insert(m.row, m.dir.join(&m.to).to_string_lossy().into_owned());
    }
    let mut seen = HashSet::new();
    let items = moves
        .iter()
        .filter(|m| seen.insert(m.row))
        .map(|m| {
            let r = &rows[m.row];
            JournalItem { from: r.dir.join(&r.old).to_string_lossy().into_owned(), to: r.dir.join(&r.new).to_string_lossy().into_owned(), temp: temp.remove(&m.row) }
        })
        .collect();
    let started_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let text = toml::to_string(&JournalFile { pid: std::process::id(), started_ms, items }).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{JOURNAL_PREFIX}{salt}.toml"));
    let part = dir.join(format!("{JOURNAL_PREFIX}{salt}.toml.part"));
    std::fs::write(&part, text)?;
    std::fs::rename(&part, &path)?;
    Ok(path)
}

/// Journals left in `dir` by batches that did not end. Each is logged and kept (a later
/// version can offer to put the names back); nothing is done to the files.
pub fn report_journals(dir: &Path) -> Vec<PathBuf> {
    let found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(JOURNAL_PREFIX))).collect())
        .unwrap_or_default();
    for p in &found {
        let items = rf_core::read_config(p).ok().and_then(|t| toml::from_str::<JournalFile>(&t).ok()).map(|j| j.items.len());
        log::warn!(
            "bulk rename: {} is left from a batch that did not finish ({} items; or one still running in another leaf process). Each item has its old name, its new name, or the temporary name listed there. Kept, nothing changed.",
            p.display(),
            items.map(|n| n.to_string()).unwrap_or_else(|| "unreadable".into())
        );
    }
    found
}

/// [`run_cancellable`] with the journal around it. `Err`: the journal could not be written, nothing ran.
fn run_journaled(
    rows: &[Row],
    moves: &[Move],
    rules: NameRules,
    salt: &str,
    journal: Option<&Path>,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(usize, usize, &str),
) -> Result<Outcome, String> {
    let written = match journal {
        Some(dir) if !moves.is_empty() => Some(write_journal(dir, salt, rows, moves).map_err(|e| format!("{} {e}", crate::t!("Nothing was renamed: the rename journal could not be written:")))?),
        _ => None,
    };
    let out = run_cancellable(rows, moves, rules, rename, cancel, on_progress);
    // an item left under its temporary name (a rollback that failed): keep the journal, it is
    // the only record of what that item was called
    let stranded = out.failed.iter().any(|f| f.left_at.is_some());
    if let Some(p) = written {
        if stranded {
            log::warn!("bulk rename: an item was left under a temporary name; the journal {} is kept", p.display());
        } else if let Err(e) = std::fs::remove_file(&p) {
            log::warn!("bulk rename: the journal {} could not be removed: {e}", p.display());
        }
    }
    Ok(out)
}

/// Runs `moves` (made by `order` from `rows`).
#[cfg(test)]
pub fn run(rows: &[Row], moves: &[Move], rules: NameRules, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Outcome {
    let never = AtomicBool::new(false);
    run_cancellable(rows, moves, rules, rename, &never, &|_, _, _| {})
}

/// Runs `moves` (made by `order` from `rows`), stopping between moves (never inside a swap
/// cycle) when `cancel` is set.
pub fn run_cancellable(
    rows: &[Row],
    moves: &[Move],
    rules: NameRules,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(usize, usize, &str),
) -> Outcome {
    let key = |dir: &Path, n: &str| (dir.to_path_buf(), rules.key(n));
    // names that an item still holds because its own move failed or was not tried
    let mut blocked: HashSet<(PathBuf, String)> = HashSet::new();
    let mut at_temp: HashMap<usize, PathBuf> = HashMap::new();
    let mut finished = vec![false; rows.len()];
    let mut failed: HashMap<usize, Failure> = HashMap::new();
    let mut cycle_done: HashMap<usize, Vec<usize>> = HashMap::new();
    let fail = |failed: &mut HashMap<usize, Failure>, row: usize, reason: String, left_at: Option<PathBuf>| {
        let r = &rows[row];
        failed.insert(row, Failure { path: r.dir.join(&r.old), to: r.new.clone(), reason, left_at });
    };
    let total = moves.len();
    let mut cancelled = false;
    for (mi, m) in moves.iter().enumerate() {
        // Never stop while an item sits at a temporary name (inside a swap cycle).
        if at_temp.is_empty() && cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        on_progress(mi, total, &m.from);
        let (from, to) = (m.dir.join(&m.from), m.dir.join(&m.to));
        match m.kind {
            MoveKind::Direct => {
                if blocked.contains(&key(&m.dir, &m.to)) {
                    fail(&mut failed, m.row, format!("not renamed: \"{}\" is still taken because an earlier rename failed", m.to), None);
                    blocked.insert(key(&m.dir, &m.from));
                    continue;
                }
                match rename(&from, &to) {
                    Ok(()) => {
                        finished[m.row] = true;
                        if let Some(c) = m.cycle {
                            cycle_done.entry(c).or_default().push(mi);
                        }
                    }
                    Err(e) => {
                        fail(&mut failed, m.row, e.to_string(), None);
                        blocked.insert(key(&m.dir, &m.from));
                    }
                }
            }
            MoveKind::ToTemp => match rename(&from, &to) {
                Ok(()) => {
                    at_temp.insert(m.row, to);
                }
                Err(e) => {
                    fail(&mut failed, m.row, e.to_string(), None);
                    blocked.insert(key(&m.dir, &m.from));
                }
            },
            MoveKind::FromTemp => {
                // (no temporary file: the move there failed and was reported)
                let Some(tmp) = at_temp.remove(&m.row) else { continue };
                let r = if blocked.contains(&key(&m.dir, &m.to)) {
                    Err(std::io::Error::other(format!("\"{}\" is still taken because an earlier rename failed", m.to)))
                } else {
                    rename(&tmp, &to)
                };
                if let Err(e) = r {
                    // roll the cycle back: its finished moves in reverse, then the original name
                    let mut back_ok = true;
                    for &dm in m.cycle.and_then(|c| cycle_done.get(&c)).map(Vec::as_slice).unwrap_or(&[]).iter().rev() {
                        let d = &moves[dm];
                        if rename(&d.dir.join(&d.to), &d.dir.join(&d.from)).is_ok() {
                            finished[d.row] = false;
                            fail(&mut failed, d.row, "put back: a swap it is part of could not be completed".into(), None);
                        } else {
                            back_ok = false;
                            break;
                        }
                    }
                    let original = m.dir.join(&rows[m.row].old);
                    if back_ok && rename(&tmp, &original).is_ok() {
                        fail(&mut failed, m.row, e.to_string(), None);
                    } else {
                        fail(&mut failed, m.row, e.to_string(), Some(tmp));
                    }
                } else {
                    finished[m.row] = true;
                }
            }
        }
    }
    let mut out = Outcome { cancelled, ..Outcome::default() };
    for (i, r) in rows.iter().enumerate() {
        if finished[i] {
            out.done.push((r.dir.join(&r.old), r.dir.join(&r.new)));
        } else if let Some(f) = failed.remove(&i) {
            out.failed.push(f);
        }
    }
    out
}

/// Runs a batch the dialog previewed (`preview`, rows after [`rename_plan::check`]): lists the
/// folders again, checks again, and runs what may still run. `Err` (nothing was renamed) when
/// the batch can no longer run as a whole, e.g. a new collision while "skip items with
/// problems" is off.
///
/// A row that the preview showed as renamed but that is a problem now (another program took
/// its new name meanwhile, say) is not renamed and is listed in [`Outcome::failed`] with the
/// reason: it is never left out silently.
#[cfg(test)]
pub fn apply_batch(preview: &[Row], skip_problems: bool, journal: Option<&Path>, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Result<Outcome, String> {
    let never = AtomicBool::new(false);
    apply_batch_cancellable(preview, skip_problems, journal, rename, &never, &|_, _, _| {})
}

/// [`apply_batch`] that stops between moves (never inside a swap cycle) when `cancel` is set,
/// and reports progress via `on_progress`.
pub fn apply_batch_cancellable(
    preview: &[Row],
    skip_problems: bool,
    journal: Option<&Path>,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(usize, usize, &str),
) -> Result<Outcome, String> {
    let rules = NameRules::native();
    // the folders as they are now: something may have changed since the preview
    let existing = listings(preview.iter().map(|r| r.dir.as_path()));
    if cancel.load(Ordering::Relaxed) {
        return Ok(Outcome { cancelled: true, ..Outcome::default() });
    }
    let mut rows = preview.to_vec();
    rename_plan::check(&mut rows, &existing, rules);
    if !rename_plan::Summary::of(&rows).can_run(skip_problems) {
        return Err(crate::t!("The folder changed since the preview: check the list and try again").to_string());
    }
    let salt = salt();
    let moves = rename_plan::order(&rows, &existing, rules, &salt);
    let mut out = run_journaled(&rows, &moves, rules, &salt, journal, rename, cancel, on_progress)?;
    for (before, now) in preview.iter().zip(&rows) {
        if before.status.runs()
            && let Status::Problem(p) = &now.status
        {
            out.failed.push(Failure { path: now.dir.join(&now.old), to: now.new.clone(), reason: format!("{} {p}", crate::t!("Not renamed, the folder changed since the preview:")), left_at: None });
        } else if let Status::Problem(p) = &now.status {
            out.skipped.push(format!("{}: {} {p}", now.old, crate::t!("Skipped:")));
        }
    }
    Ok(out)
}

/// Renames (old path -> new path) pairs within their folders with the same checks and the same
/// safe order as a batch: undo (the pairs reversed) and redo of a bulk rename. A pair that can
/// no longer be done (the file is gone, the name is taken) is reported, the rest still run.
pub fn run_pairs(pairs: &[(PathBuf, PathBuf)], journal: Option<&Path>, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Outcome {
    let rules = NameRules::native();
    let existing = listings(pairs.iter().filter_map(|(a, _)| a.parent()));
    let mut rows = rename_plan::rows_for_pairs(pairs, &existing, rules);
    // a file that is not there any more (its name is then free, so nothing collides with it)
    for r in rows.iter_mut() {
        if r.status.runs() && !existing.get(&r.dir).is_some_and(|names| names.iter().any(|n| rules.key(n) == rules.key(&r.old))) {
            r.status = Status::Problem(rename_plan::Problem::Missing);
        }
    }
    let salt = salt();
    let moves = rename_plan::order(&rows, &existing, rules, &salt);
    let never = AtomicBool::new(false);
    let mut out = match run_journaled(&rows, &moves, rules, &salt, journal, rename, &never, &|_, _, _| {}) {
        Ok(out) => out,
        Err(reason) => Outcome {
            skipped: Vec::new(),
            done: Vec::new(),
            failed: rows.iter().filter(|r| r.status.runs()).map(|r| Failure { path: r.dir.join(&r.old), to: r.new.clone(), reason: reason.clone(), left_at: None }).collect(),
            cancelled: false,
        },
    };
    for r in &rows {
        if let Status::Problem(p) = &r.status {
            out.failed.push(Failure { path: r.dir.join(&r.old), to: r.new.clone(), reason: p.to_string(), left_at: None });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    //! On throwaway files under the workspace's `target` folder, through the real rename.
    use super::*;
    use rf_core::organize::{Condition, FileFact, FileKind, NameOp};
    use rf_core::rename::RenameItem;
    use rf_core::rename_plan::{Summary, check, order};
    use rf_core::rename_rules::{self, Op, Part, RuleStep};

    const RULES: NameRules = NameRules::WINDOWS;

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new(tag: &str) -> Sandbox {
            let d = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().join("target").join(format!("rename-exec-test-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Sandbox(d)
        }
        fn write(&self, name: &str, content: &[u8]) {
            std::fs::write(self.0.join(name), content).unwrap();
        }
        /// name -> content hash, every file of the folder.
        fn state(&self) -> std::collections::BTreeMap<String, u64> {
            std::fs::read_dir(&self.0).unwrap().flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), fnv(&std::fs::read(e.path()).unwrap()))).collect()
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fnv(b: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for x in b {
            h ^= *x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    /// `n` files `f000.txt`… with distinct contents, plus `keep_0.txt`… that are not in the batch.
    fn fill(s: &Sandbox, n: usize, keep: usize) {
        for i in 0..n {
            s.write(&format!("f{i:03}.txt"), format!("content of file {i} / {}", "x".repeat(i % 37)).as_bytes());
        }
        for i in 0..keep {
            s.write(&format!("keep_{i}.txt"), format!("not part of the batch {i}").as_bytes());
        }
    }

    fn rows_for(s: &Sandbox, pairs: &[(String, String)]) -> (Vec<Row>, HashMap<PathBuf, Vec<String>>) {
        let ex = listings([s.0.as_path()]);
        let mut rows: Vec<Row> = pairs.iter().map(|(a, b)| Row::new(s.0.clone(), a.clone(), Ok(b.clone()))).collect();
        check(&mut rows, &ex, RULES);
        (rows, ex)
    }

    fn rename_all(rows: &[Row], ex: &HashMap<PathBuf, Vec<String>>, rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>) -> Outcome {
        let moves = order(rows, ex, RULES, &salt());
        run(rows, &moves, RULES, rename)
    }

    fn inverse(done: &[(PathBuf, PathBuf)]) -> Vec<(PathBuf, PathBuf)> {
        done.iter().map(|(a, b)| (b.clone(), a.clone())).collect()
    }

    /// After a run: every content still there exactly once, and where the plan said.
    fn assert_contents(before: &std::collections::BTreeMap<String, u64>, after: &std::collections::BTreeMap<String, u64>, moved: &HashMap<String, String>) {
        let mut b: Vec<u64> = before.values().copied().collect();
        let mut a: Vec<u64> = after.values().copied().collect();
        b.sort();
        a.sort();
        assert_eq!(a, b, "a file's content was lost or duplicated");
        for (old, h) in before {
            let now = moved.get(old).unwrap_or(old);
            assert_eq!(after.get(now), Some(h), "{old} should be {now}");
        }
    }

    fn moved_map(out: &Outcome) -> HashMap<String, String> {
        let n = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        out.done.iter().map(|(a, b)| (n(a), n(b))).collect()
    }

    #[test]
    fn swaps_chains_and_collisions_with_existing_files_on_disk_then_undo() {
        let s = Sandbox::new("swap");
        fill(&s, 300, 5);
        let before = s.state();
        assert_eq!(before.len(), 305);
        // the rule list: reverse the numbers (150 two-way swaps), through the core's rules
        let names: Vec<String> = (0..300).map(|i| format!("f{i:03}.txt")).collect();
        let items: Vec<RenameItem> = names.iter().map(|n| RenameItem::new(n.clone(), false, 0)).collect();
        let facts: Vec<FileFact> = names.iter().map(|n| FileFact::new(s.0.join(n), 1, 1, 1, FileKind::Document)).collect();
        let mut steps = vec![RuleStep::new(Op::Template { template: "f{n:3}".into(), part: Part::Name, start: 299, step: -1, per_folder: false })];
        // ... and f007 / f008 aim at files outside the batch: collisions with existing files
        steps.push(RuleStep::new(Op::Template { template: "keep_1".into(), part: Part::Name, start: 1, step: 1, per_folder: false }).when(Condition::Name { op: NameOp::Wildcard, text: "f007.txt;f008.txt".into() }));
        let ex = listings([s.0.as_path()]);
        let rows = rename_rules::plan(&steps, &items, &facts, &ex, RULES, 0);
        let sum = Summary::of(&rows);
        // f007, f008 collide with keep_1; their partners f292 / f291 would take a name f007 / f008 keep
        assert_eq!(sum.collisions, 4, "{sum:?}");
        assert_eq!(sum.rename, 296);
        assert!(!sum.can_run(false) && sum.can_run(true));
        let out = rename_all(&rows, &ex, &mut native_rename);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(out.done.len(), 296);
        let after = s.state();
        assert_contents(&before, &after, &moved_map(&out));
        assert_eq!(after.len(), 305, "no temporary file left");
        assert_eq!(after.get("keep_1.txt"), before.get("keep_1.txt"));
        assert_eq!(after.get("f000.txt"), before.get("f299.txt"));
        // undo: the exact original names
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(s.state(), before);
    }

    #[test]
    fn three_cycles_chains_and_case_only_on_disk() {
        let s = Sandbox::new("cycle");
        for n in ["a", "b", "c", "d", "x", "Mixed.TXT", "p", "q"] {
            s.write(n, n.as_bytes());
        }
        let before = s.state();
        let pairs: Vec<(String, String)> = [("a", "b"), ("b", "c"), ("c", "a"), ("x", "d"), ("d", "e"), ("Mixed.TXT", "mixed.txt"), ("p", "Q"), ("q", "P")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let (rows, ex) = rows_for(&s, &pairs);
        assert!(rows.iter().all(|r| r.status.runs()), "{rows:?}");
        let out = rename_all(&rows, &ex, &mut native_rename);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        let after = s.state();
        assert_contents(&before, &after, &moved_map(&out));
        // the letter case is what was asked for (not only the same name ignoring case)
        assert!(after.contains_key("mixed.txt") && after.contains_key("P") && after.contains_key("Q"), "{after:?}");
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(s.state(), before);
    }

    #[test]
    fn a_failure_mid_batch_is_reported_exactly_and_undo_restores_everything() {
        let s = Sandbox::new("fail");
        fill(&s, 200, 0);
        let before = s.state();
        // 90 swaps (f000<->f001, ...) and a chain of 20 (f180 -> f181 -> ... -> f199 -> g.txt)
        let mut pairs: Vec<(String, String)> = (0..180).map(|i| (format!("f{i:03}.txt"), format!("f{:03}.txt", i ^ 1))).collect();
        pairs.extend((180..200).map(|i| (format!("f{i:03}.txt"), if i == 199 { "g.txt".to_string() } else { format!("f{:03}.txt", i + 1) })));
        let (rows, ex) = rows_for(&s, &pairs);
        // the first rename from some names fails: every 13th file, and the move out of every 3rd
        // temporary name to its new name (a swap starts at its even file, so that target is odd);
        // the way back (to the even original) works
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut temps = 0usize;
        let mut failing = |a: &Path, b: &Path| {
            let first = seen.insert(a.to_path_buf());
            let name = a.file_name().unwrap().to_string_lossy().into_owned();
            let to = b.file_name().unwrap().to_string_lossy().into_owned();
            let is_temp = name.contains(".~leaf-");
            let forward = is_temp && to[1..4].parse::<usize>().is_ok_and(|i| i % 2 == 1);
            if first && forward {
                temps += 1;
            }
            let fail = first && ((!is_temp && name[1..4].parse::<usize>().is_ok_and(|i| i % 13 == 5)) || (forward && temps % 3 == 0));
            if fail { Err(std::io::Error::other("simulated failure")) } else { native_rename(a, b) }
        };
        let out = rename_all(&rows, &ex, &mut failing);
        eprintln!("mid-batch failure: {} renamed, {} reported as not renamed", out.done.len(), out.failed.len());
        assert!(out.failed.len() > 20, "{}", out.failed.len());
        assert!(out.done.len() > 100, "{}", out.done.len());
        assert_eq!(out.done.len() + out.failed.len(), 200, "every item is either done or reported");
        // the chain runs from its end: f187 fails, so f186 ... f180 are not even tried
        assert!(out.failed.iter().any(|f| f.reason.contains("still taken")), "{:?}", out.failed);
        let after = s.state();
        assert_eq!(after.len(), 200, "no stray temporary file");
        assert!(out.failed.iter().all(|f| f.left_at.is_none()), "every failed swap was put back: {:?}", out.failed);
        // what is reported done really is, what is reported failed really is not
        assert_contents(&before, &after, &moved_map(&out));
        for f in &out.failed {
            let old = f.path.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(after.get(&old), before.get(&old), "{old} was reported as not renamed");
        }
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(s.state(), before);
    }

    #[test]
    fn a_failed_chain_stops_and_nothing_is_overwritten() {
        let s = Sandbox::new("chain");
        for n in ["a", "b", "c"] {
            s.write(n, n.as_bytes());
        }
        let before = s.state();
        let pairs = vec![("a".to_string(), "b".to_string()), ("b".to_string(), "c".to_string()), ("c".to_string(), "d".to_string())];
        let (rows, ex) = rows_for(&s, &pairs);
        // the first move (c -> d) fails: b and a must not even be tried
        let mut tried = Vec::new();
        let mut first_fails = |a: &Path, b: &Path| {
            tried.push(a.file_name().unwrap().to_string_lossy().into_owned());
            if tried.len() == 1 { Err(std::io::Error::other("simulated failure")) } else { native_rename(a, b) }
        };
        let out = rename_all(&rows, &ex, &mut first_fails);
        assert_eq!(tried, ["c"]);
        assert!(out.done.is_empty());
        assert_eq!(out.failed.len(), 3);
        assert_eq!(s.state(), before);
    }

    #[test]
    fn a_failure_at_the_end_of_a_swap_rolls_the_swap_back() {
        let s = Sandbox::new("rollback");
        for n in ["a", "b", "c"] {
            s.write(n, n.as_bytes());
        }
        let before = s.state();
        let pairs = vec![("a".to_string(), "b".to_string()), ("b".to_string(), "c".to_string()), ("c".to_string(), "a".to_string())];
        let (rows, ex) = rows_for(&s, &pairs);
        let moves = order(&rows, &ex, RULES, "t");
        assert_eq!(moves.last().unwrap().kind, MoveKind::FromTemp);
        let last = moves.len();
        let mut calls = 0;
        let mut last_fails = |a: &Path, b: &Path| {
            calls += 1;
            if calls == last { Err(std::io::Error::other("simulated failure")) } else { native_rename(a, b) }
        };
        let out = run(&rows, &moves, RULES, &mut last_fails);
        assert!(out.done.is_empty(), "{:?}", out.done);
        assert_eq!(out.failed.len(), 3);
        assert!(out.failed.iter().all(|f| f.left_at.is_none()));
        assert_eq!(s.state(), before);
        // and when even the way back fails, the temporary name is reported, not hidden
        let mut calls = 0;
        let mut all_fail_after = |a: &Path, b: &Path| {
            calls += 1;
            if calls >= last { Err(std::io::Error::other("simulated failure")) } else { native_rename(a, b) }
        };
        let out = run(&rows, &moves, RULES, &mut all_fail_after);
        let stranded: Vec<&Failure> = out.failed.iter().filter(|f| f.left_at.is_some()).collect();
        assert_eq!(stranded.len(), 1);
        let st = s.state();
        assert!(st.contains_key(stranded[0].left_at.as_ref().unwrap().file_name().unwrap().to_str().unwrap()));
        let mut a: Vec<u64> = st.values().copied().collect();
        let mut b: Vec<u64> = before.values().copied().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "no content lost");
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_file_is_reported_and_the_rest_is_renamed() {
        use std::os::windows::fs::OpenOptionsExt;
        let s = Sandbox::new("locked");
        fill(&s, 50, 0);
        let before = s.state();
        let pairs: Vec<(String, String)> = (0..50).map(|i| (format!("f{i:03}.txt"), format!("g{i:03}.txt"))).collect();
        let (rows, ex) = rows_for(&s, &pairs);
        // no sharing at all: the file cannot be renamed while this handle is open
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(s.0.join("f010.txt")).unwrap();
        let out = rename_all(&rows, &ex, &mut native_rename);
        drop(lock);
        assert_eq!(out.done.len(), 49);
        assert_eq!(out.failed.len(), 1);
        assert_eq!(out.failed[0].path.file_name().unwrap(), "f010.txt");
        let after = s.state();
        assert_contents(&before, &after, &moved_map(&out));
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(s.state(), before);
    }

    #[test]
    fn a_skipped_row_is_named() {
        let s = Sandbox::new("skipped");
        for n in ["a", "c"] {
            s.write(n, n.as_bytes());
        }
        let pairs: Vec<(String, String)> = [("a", "x"), ("c", "c/d")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let (preview, _) = rows_for(&s, &pairs);
        let out = apply_batch(&preview, true, None, &mut native_rename).unwrap();
        assert_eq!((out.done.len(), out.failed.len(), out.skipped.len()), (1, 0, 1), "{out:?}");
        assert!(out.skipped[0].starts_with("c: "), "{:?}", out.skipped);
    }

    #[test]
    fn a_row_that_becomes_a_problem_before_apply_is_reported_not_skipped_silently() {
        let s = Sandbox::new("recheck");
        for n in ["a", "b", "c"] {
            s.write(n, n.as_bytes());
        }
        // preview: a -> x and b -> y would run, c has a problem ("skip items with problems" is on)
        let pairs: Vec<(String, String)> = [("a", "x"), ("b", "y"), ("c", "c?")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let (preview, _) = rows_for(&s, &pairs);
        assert_eq!(Summary::of(&preview).rename, 2);
        assert!(Summary::of(&preview).can_run(true));
        // then another program creates "x"
        s.write("x", b"someone else's x");
        let before = s.state();
        let out = apply_batch(&preview, true, None, &mut native_rename).unwrap();
        assert_eq!(moved_map(&out), HashMap::from([("b".to_string(), "y".to_string())]));
        assert_eq!(out.failed.len(), 1, "{:?}", out.failed);
        assert_eq!(out.failed[0].path, s.0.join("a"));
        assert!(out.failed[0].reason.contains("already exists"), "{:?}", out.failed);
        let after = s.state();
        assert_contents(&before, &after, &moved_map(&out));
        assert_eq!(after.get("x"), before.get("x"), "the other program's file is untouched");
        // without "skip items with problems" the whole batch is refused and nothing moves
        let s = Sandbox::new("recheck2");
        for n in ["a", "b"] {
            s.write(n, n.as_bytes());
        }
        let (preview, _) = rows_for(&s, &[("a".to_string(), "x".to_string()), ("b".to_string(), "y".to_string())]);
        assert!(Summary::of(&preview).can_run(false));
        s.write("x", b"new");
        let before = s.state();
        assert!(apply_batch(&preview, false, None, &mut native_rename).is_err());
        assert_eq!(s.state(), before);
    }

    #[test]
    fn a_swap_writes_a_journal_and_its_temporary_name_keeps_the_original_name() {
        let s = Sandbox::new("journal");
        let jd = Sandbox::new("journal-cfg");
        // a 250-character name: its temporary name has to be shortened
        let long = "l".repeat(246) + ".jpg";
        s.write(&long, b"long one");
        s.write("short.jpg", b"short one");
        let before = s.state();
        let (preview, _) = rows_for(&s, &[(long.clone(), "short.jpg".to_string()), ("short.jpg".to_string(), long.clone())]);
        let mut temps = Vec::new();
        let mut journals = Vec::new();
        let mut watch = |a: &Path, b: &Path| {
            journals.push(std::fs::read_dir(&jd.0).unwrap().flatten().map(|e| std::fs::read_to_string(e.path()).unwrap()).collect::<Vec<_>>());
            let to = b.file_name().unwrap().to_str().unwrap().to_string();
            if to.contains(".~leaf-") {
                temps.push(to);
            }
            native_rename(a, b)
        };
        let out = apply_batch(&preview, false, Some(&jd.0), &mut watch).unwrap();
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_contents(&before, &s.state(), &moved_map(&out));
        assert_eq!(temps.len(), 1);
        let t = &temps[0];
        assert!(t.encode_utf16().count() <= rf_core::rename_plan::MAX_NAME_UNITS && !t.ends_with(".tmp"), "{t}");
        assert!(t.starts_with(&long[..200]) || t.starts_with("short.jpg"), "the original name is kept: {t}");
        // before every move there was exactly one journal naming both items and the temporary name
        for j in &journals {
            assert_eq!(j.len(), 1);
            let f: JournalFile = toml::from_str(&j[0]).unwrap();
            let full = |n: &str| s.0.join(n).to_string_lossy().into_owned();
            assert_eq!(f.items.len(), 2, "{}", j[0]);
            assert!(f.items.iter().any(|i| i.from == full(&long) && i.to == full("short.jpg")), "{}", j[0]);
            assert!(f.items.iter().any(|i| i.from == full("short.jpg") && i.to == full(&long)), "{}", j[0]);
            assert!(f.items.iter().any(|i| i.temp.as_deref() == Some(full(t).as_str())), "{}", j[0]);
        }
        assert_eq!(std::fs::read_dir(&jd.0).unwrap().count(), 0, "the journal is gone once the batch ended");
        // one left by a batch that did not end is reported and kept
        let rows: Vec<Row> = rows_for(&s, &[("short.jpg".to_string(), "x.jpg".to_string())]).0;
        let moves = order(&rows, &listings([s.0.as_path()]), RULES, "t");
        let left = write_journal(&jd.0, "t", &rows, &moves).unwrap();
        assert_eq!(report_journals(&jd.0), vec![left.clone()]);
        assert!(left.exists());
        assert!(s.0.join("short.jpg").exists(), "nothing was done to the files");
    }

    #[test]
    fn an_item_inside_a_folder_of_the_same_batch_is_refused_and_undo_is_exact() {
        let s = Sandbox::new("nested");
        std::fs::create_dir(s.0.join("sub")).unwrap();
        std::fs::write(s.0.join("sub").join("f.txt"), b"inner").unwrap();
        s.write("other.txt", b"other");
        // sub\f.txt -> g.txt, sub -> sub2, other.txt -> other2.txt (the tag view can mix folders like this)
        let sub = s.0.join("sub");
        let mut preview = vec![Row::new(sub.clone(), "f.txt", Ok("g.txt".into())), Row::new(s.0.clone(), "sub", Ok("sub2".into())), Row::new(s.0.clone(), "other.txt", Ok("other2.txt".into()))];
        check(&mut preview, &listings([sub.as_path(), s.0.as_path()]), RULES);
        assert_eq!(preview[0].status, Status::Problem(rf_core::rename_plan::Problem::InsideRenamed("sub".into())));
        assert!(preview[1].status.runs() && preview[2].status.runs());
        assert!(!Summary::of(&preview).can_run(false), "shown as a problem: not run without skipping");
        let out = apply_batch(&preview, true, None, &mut native_rename).unwrap();
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(out.done, vec![(s.0.join("sub"), s.0.join("sub2")), (s.0.join("other.txt"), s.0.join("other2.txt"))]);
        assert_eq!(std::fs::read(s.0.join("sub2").join("f.txt")).unwrap(), b"inner", "the inner item kept its name");
        // undo puts everything back, nothing left over
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(std::fs::read(s.0.join("sub").join("f.txt")).unwrap(), b"inner");
        assert_eq!(std::fs::read(s.0.join("other.txt")).unwrap(), b"other");
        assert!(!s.0.join("sub2").exists() && !s.0.join("other2.txt").exists());
    }

    #[test]
    fn undo_reports_what_cannot_be_put_back() {
        let s = Sandbox::new("undo");
        for n in ["a", "b", "z"] {
            s.write(n, n.as_bytes());
        }
        // a -> x was done; meanwhile someone made a new "a" and deleted b's result
        let d = &s.0;
        let out = run_pairs(&[(d.join("z"), d.join("a")), (d.join("gone"), d.join("b2"))], None, &mut native_rename);
        assert!(out.done.is_empty());
        assert_eq!(out.failed.len(), 2);
        assert!(out.failed.iter().any(|f| f.reason.contains("already exists")), "{:?}", out.failed);
        assert!(out.failed.iter().any(|f| f.reason.contains("not there")), "{:?}", out.failed);
        assert_eq!(std::fs::read(d.join("a")).unwrap(), b"a");
        assert_eq!(std::fs::read(d.join("z")).unwrap(), b"z");
    }

    #[test]
    fn cancel_stops_between_moves_finishes_active_cycle_and_undo_is_exact() {
        // 1. Cancel mid-batch on direct moves: stops early, journal removed, undo restores all.
        let s = Sandbox::new("cancel-direct");
        let jd = Sandbox::new("cancel-direct-j");
        fill(&s, 10, 2);
        let before = s.state();
        let pairs: Vec<(String, String)> = (0..10).map(|i| (format!("f{i:03}.txt"), format!("g{i:03}.txt"))).collect();
        let (preview, _) = rows_for(&s, &pairs);
        let cancel = AtomicBool::new(false);
        let mut calls = 0usize;
        let mut step = |a: &Path, b: &Path| {
            let r = native_rename(a, b);
            calls += 1;
            if calls == 3 {
                cancel.store(true, Ordering::Relaxed);
            }
            r
        };
        let out = apply_batch_cancellable(&preview, false, Some(&jd.0), &mut step, &cancel, &|_, _, _| {}).unwrap();
        assert!(out.cancelled);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(out.done.len(), 3);
        assert_eq!(std::fs::read_dir(&jd.0).unwrap().count(), 0, "journal removed cleanly after cancel");
        assert_contents(&before, &s.state(), &moved_map(&out));
        let back = run_pairs(&inverse(&out.done), None, &mut native_rename);
        assert!(back.failed.is_empty(), "{:?}", back.failed);
        assert_eq!(s.state(), before);

        // 2. Cancel during a swap cycle: finishes the swap (no temporary name left) and stops before the next cycle.
        let s2 = Sandbox::new("cancel-cycle");
        let jd2 = Sandbox::new("cancel-cycle-j");
        for (n, c) in [("a.txt", b"A" as &[u8]), ("b.txt", b"B"), ("c.txt", b"C"), ("d.txt", b"D")] {
            s2.write(n, c);
        }
        let before2 = s2.state();
        // Two independent swaps: (a <-> b) and (c <-> d).
        let (preview2, _) = rows_for(
            &s2,
            &[
                ("a.txt".into(), "b.txt".into()),
                ("b.txt".into(), "a.txt".into()),
                ("c.txt".into(), "d.txt".into()),
                ("d.txt".into(), "c.txt".into()),
            ],
        );
        let cancel2 = AtomicBool::new(false);
        let mut calls2 = 0usize;
        let mut step2 = |a: &Path, b: &Path| {
            let r = native_rename(a, b);
            calls2 += 1;
            // Cancel right after the first ToTemp move of the first swap cycle.
            if calls2 == 1 {
                cancel2.store(true, Ordering::Relaxed);
            }
            r
        };
        let out2 = apply_batch_cancellable(&preview2, false, Some(&jd2.0), &mut step2, &cancel2, &|_, _, _| {}).unwrap();
        assert!(out2.cancelled);
        assert!(out2.failed.is_empty(), "{:?}", out2.failed);
        assert_eq!(out2.done.len(), 2, "only the first swap cycle completed");
        assert_eq!(std::fs::read_dir(&jd2.0).unwrap().count(), 0, "journal removed cleanly");
        let after2 = s2.state();
        assert!(!after2.keys().any(|k| k.contains(".~leaf-")), "no file left under a temporary name: {after2:?}");
        assert_contents(&before2, &after2, &moved_map(&out2));
        // Undo restores the exact original state.
        let back2 = run_pairs(&inverse(&out2.done), None, &mut native_rename);
        assert!(back2.failed.is_empty(), "{:?}", back2.failed);
        assert_eq!(s2.state(), before2);
    }
}
