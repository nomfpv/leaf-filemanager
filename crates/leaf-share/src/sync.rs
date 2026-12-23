//! One sync of a share, on the PC that shared it: leaf-sync's scheduled plan (it never asks: a refusal pauses the share with its
//! reason) and run, the friend's folder as a remote `Fs`. A file changed on both sides keeps both: the older one is renamed on its
//! side to `name (conflict from <device> <date>).ext` and the next round copies each to the other side.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use leaf_sync::{Action, Control, Job, Mode, Plan, Progress};
use leaf_vfs::{Fs as _, FsError, LocalFs, MetaChange, names};

use crate::remote::{RemoteFs, SCHEME};
use crate::service::Inner;
use crate::store::ShareRec;
use crate::transport::Link;
use crate::wire::HostState;

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a share takes and leaves out: its own globs, the lines of `.leafignore` in its folder, and the parts of transfers.
fn excludes(rec: &ShareRec) -> Vec<String> {
    let mut v = rec.exclude.clone();
    if let Ok(text) = std::fs::read_to_string(rec.folder.join(".leafignore")) {
        v.extend(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string));
    }
    v.push(format!("*{}", rf_nearby::PART));
    v.push(crate::folder::MARK.to_string());
    // the friend's own work put aside in a one-way share ([`own_name`]): it stays on their PC, never removed and never sent
    v.push("* (not sent ????-??-??*)*".to_string());
    v
}

pub(crate) fn job_of(rec: &ShareRec) -> Job {
    let left = LocalFs::address(&rec.folder).to_string();
    let mut job = Job::new(&rec.name, &left, &format!("{SCHEME}://{}/", rec.id));
    job.id = rec.id.clone();
    job.mode = if rec.friend_can_write { Mode::TwoWay } else { Mode::Mirror };
    job.exclude = excludes(rec);
    job.keep_overwritten = true;
    job
}

/// A refusal of a run that never asks (a side missing or emptied, too much removed, no record): the share waits for the user.
fn is_refusal(e: &leaf_sync::Error) -> bool {
    e.side_gone || e.message.starts_with("The scheduled run was not started")
}

/// Why a sync is held back, for the row and the notice.
fn held_reason(h: &leaf_sync::Held) -> String {
    let files = if h.files == 1 { "1 file".to_string() } else { format!("{} files", h.files) };
    let empty = match (h.left_empty, h.right_empty) {
        (true, _) => "The shared folder is empty now",
        (_, true) => "The friend's folder is empty now",
        _ => return format!("{files} would be removed, more than usual; nothing was changed"),
    };
    if h.files == 0 { format!("{empty}; nothing was changed") } else { format!("{empty}; nothing was changed. Going on removes {files}") }
}

fn set_syncing(inner: &Inner, id: &str, n: Option<u64>) {
    if let Some(l) = lock(&inner.live).get_mut(id) {
        l.syncing = n;
    }
    inner.listener.changed();
}

/// Tells the friend's PC how the sync stands (only the sharing PC knows). Blocks: the sync's own thread.
fn tell(inner: &Inner, id: &str, state: HostState) {
    if let Some(s) = inner.session(id) {
        inner.rt.block_on(s.tell(state));
    }
}

/// `ok`: everything got across, and both folders are the same now.
fn finish(inner: &Inner, id: &str, ok: bool, result: String) {
    {
        let mut store = lock(&inner.store);
        if let Some(s) = store.get_mut(id) {
            if ok {
                s.last_sync_ms = crate::now_ms();
            }
            s.last_failed = !ok;
            s.last_result = result;
            store.save();
        }
    }
    set_syncing(inner, id, None);
    if ok && let Some(folder) = lock(&inner.store).get(id).map(|s| s.folder.clone()) {
        crate::folder::mark_if_unmarked(&folder, id);
    }
    tell(inner, id, if ok { HostState::Synced } else { HostState::Failed });
}

pub(crate) fn sync_share(inner: &Arc<Inner>, id: &str, link: Arc<dyn Link>) {
    let Some(rec) = lock(&inner.store).get(id).cloned() else { return };
    let Some(stop) = lock(&inner.live).get(id).map(|l| l.stop.clone()) else { return };
    let remote = RemoteFs { link: link.clone(), share: id.to_string(), rt: inner.rt.clone() };
    let state_dir = inner.cfg.state_dir.join("state");
    // one of the folders is at a new place: what the last sync saw says nothing about it, so nothing is removed on its account
    if rec.relocated {
        leaf_sync::forget_state(&state_dir, id);
        let mut store = lock(&inner.store);
        if let Some(s) = store.get_mut(id) {
            s.relocated = false;
            store.save();
        }
    }
    let job = job_of(&rec);
    let cancelled = || stop.load(Ordering::Relaxed) || link.is_closed();
    set_syncing(inner, id, Some(0));
    tell(inner, id, HostState::Syncing);
    let allowed = rec.allowed.clone();
    let mut summary = String::new();
    // whether the last round left both folders the same
    let mut ok = false;
    let mut left_out = Vec::new();
    for round in 0..3 {
        // one way ("They can change files" is off): what the friend changed or made there is put aside before anything else
        let planned = leaf_sync::plan_share(&job, &LocalFs, &remote, &state_dir, &cancelled, !rec.friend_can_write, allowed.as_ref());
        let plan = match planned {
            Ok((_, _, Some(held))) => {
                let reason = held_reason(&held);
                finish(inner, id, false, reason.clone());
                inner.hold(id, &reason, held);
                tell(inner, id, HostState::Paused);
                return;
            }
            Ok((mut p, own, None)) => {
                // the confirmation is used up by the first plan it lets through
                if allowed.is_some() {
                    let mut store = lock(&inner.store);
                    if let Some(s) = store.get_mut(id) {
                        s.allowed = None;
                        store.save();
                    }
                }
                ok = put_aside(&mut p, &own, &remote, &state_dir) == 0;
                p
            }
            Err(e) if is_refusal(&e) => {
                finish(inner, id, false, e.message.clone());
                inner.pause(id, &e.message);
                tell(inner, id, HostState::Paused);
                return;
            }
            Err(e) => {
                finish(inner, id, false, e.to_string());
                return;
            }
        };
        left_out.clone_from(&plan.refused);
        ok &= left_out.is_empty();
        let c = plan.counts();
        set_syncing(inner, id, Some(c.to_right + c.to_left + c.delete_left + c.delete_right));
        if !plan.is_empty() {
            let mut last_note = Instant::now();
            let mut progress = |p: &Progress| {
                if last_note.elapsed().as_millis() >= 500 {
                    last_note = Instant::now();
                    if let Some(l) = lock(&inner.live).get_mut(id) {
                        l.syncing = Some(p.rows_total.saturating_sub(p.rows_done));
                    }
                    inner.listener.changed();
                }
            };
            let trash = |p: &[PathBuf]| (inner.cfg.trash_local)(p);
            let bin = |p: &Path| (inner.cfg.bin_takes)(p);
            let never = || false;
            let mut ctl = Control { cancelled: &cancelled, paused: &never, progress: &mut progress, trash_local: &trash, bin_takes: &bin };
            match leaf_sync::run(&plan, &LocalFs, &remote, &state_dir, &mut ctl) {
                Ok(report) => {
                    summary = if let Some((path, why)) = report.failed.first() {
                        format!("{}; {path}: {why}", report.summary())
                    } else {
                        report.summary()
                    };
                    ok &= report.failed.is_empty();
                    if report.cancelled {
                        finish(inner, id, false, summary);
                        return;
                    }
                }
                Err(e) if is_refusal(&e) => {
                    finish(inner, id, false, e.message.clone());
                    inner.pause(id, &e.message);
                    tell(inner, id, HostState::Paused);
                    return;
                }
                Err(e) => {
                    finish(inner, id, false, e.to_string());
                    return;
                }
            }
        }
        // nothing to run is still a sync: the next one has to know what both sides had
        if plan.is_empty() {
            leaf_sync::record(&plan, &state_dir);
        }
        let conflicts = plan.rows.iter().filter(|r| r.action == Action::Conflict && !r.is_dir()).count() as u64;
        let (handled, kept) = resolve_conflicts(inner, &rec, &plan, &remote);
        // said at once: what follows may fail or be cut off, the file is renamed already
        if !kept.is_empty() {
            inner.kept_apart(id, &kept);
            if let Some(s) = inner.session(id) {
                inner.rt.block_on(s.tell_kept(kept.into_iter().take(10).collect()));
            }
        }
        ok &= handled == conflicts;
        if handled == 0 {
            break;
        }
        // (no round is left to copy them across)
        ok &= round < 2;
    }
    if summary.is_empty() {
        summary = if ok { "nothing to copy" } else { "not everything could be synced" }.into();
    }
    // (an empty plan has no report that says it)
    if let Some(first) = left_out.first() {
        summary = format!("{summary}; not synced, could not be read or used: {} ({first})", left_out.len());
    }
    finish(inner, id, ok, summary);
}

fn hash_local(p: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(p)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx.finish().as_ref().to_vec())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `report.docx` -> `report (not sent 2026-11-21).docx` (a number after the date when that is taken; a folder's name is kept
/// whole). A long name is cut before the mark, never in it: the mark is what keeps the copy out of the share ([`excludes`]).
pub fn own_name(name: &str, date: &str, n: u32, folder: bool) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && !folder && name.len() - i <= 16 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let tail = if n > 1 { format!(" {n}") } else { String::new() };
    let mark = format!(" (not sent {date}{tail}){ext}");
    // (`safe_local_name` cuts over 120 UTF-16 units, Linux takes 255 bytes; one of each is left for a `_` it may put in front)
    let mut room = 119usize.saturating_sub(mark.encode_utf16().count());
    let mut bytes = 254usize.saturating_sub(mark.len());
    let stem: String = stem
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= room && c.len_utf8() <= bytes;
            // (nothing shorter slips in after the first that did not fit)
            room = if fits { room - c.len_utf16() } else { 0 };
            bytes = bytes.saturating_sub(c.len_utf8());
            fits
        })
        .collect();
    names::safe_local_name(&format!("{stem}{mark}"))
}

/// Gives the friend's own files of a one-way share a name of their own, beside what is received. What cannot be renamed is not
/// replaced or removed either: returns how many that is.
fn put_aside(plan: &mut Plan, own: &[usize], remote: &RemoteFs, state_dir: &Path) -> usize {
    let date = today();
    let mut stuck = 0;
    for &i in own {
        let row = &plan.rows[i];
        let (replaced, folder) = (row.action == Action::ToRight, row.is_dir());
        let rp = row.right_rel.split('/').try_fold(plan.right_root.clone(), |p, part| names::vchild(&p, part));
        let name = row.right_rel.rsplit('/').next().unwrap_or(&row.right_rel).to_string();
        let done = rp.ok().and_then(|rp| {
            let parent = rp.parent()?;
            for n in 1..100 {
                let to = names::vchild(&parent, &own_name(&name, &date, n, folder)).ok()?;
                match remote.rename(&rp, &to, false) {
                    Ok(()) => return Some(()),
                    Err(FsError::Exists) => continue,
                    Err(e) => {
                        log::warn!("share: the friend's {name} could not be put aside: {e}");
                        return None;
                    }
                }
            }
            None
        });
        if done.is_some() {
            plan.moved_aside(i, state_dir);
        }
        let row = &mut plan.rows[i];
        match done {
            // the received file now takes a free name
            Some(()) if replaced => row.right = None,
            Some(()) => {}
            None => {
                row.action = Action::Skip;
                stuck += 1;
            }
        }
    }
    stuck
}

/// `report.docx` -> `report (conflict from Neo's PC 2026-11-21).docx` (a number after the date when that is taken).
pub fn conflict_name(name: &str, device: &str, date: &str, n: u32) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let device = names::safe_local_name(device);
    let tail = if n > 1 { format!(" {n}") } else { String::new() };
    names::safe_local_name(&format!("{stem} (conflict from {device} {date}{tail}){ext}"))
}

fn today() -> String {
    let (y, m, d) = crate::folder::civil(crate::now_ms().div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Files changed on both sides: the same bytes (only the times differ) are taken as one; otherwise the older one gets the conflict
/// name on its side. Returns how many were handled (another round copies them across), and a line for each file renamed.
fn resolve_conflicts(inner: &Inner, rec: &ShareRec, plan: &Plan, remote: &RemoteFs) -> (u64, Vec<String>) {
    let me = inner.cfg.name.clone();
    let peer = rec.peer.as_ref().map_or_else(|| "the other PC".to_string(), |p| p.name.clone());
    let date = today();
    let mut handled = 0;
    let mut kept = Vec::new();
    for row in plan.rows.iter().filter(|r| r.action == Action::Conflict && !r.is_dir()) {
        let (Some(l), Some(r)) = (row.left, row.right) else { continue };
        if l.link || r.link {
            continue;
        }
        let mut lp = rec.folder.clone();
        let mut bad = false;
        for part in row.left_rel.split('/') {
            match names::local_child(&lp, part) {
                Ok(p) => lp = p,
                Err(_) => bad = true,
            }
        }
        let rp = row.right_rel.split('/').try_fold(plan.right_root.clone(), |p, part| names::vchild(&p, part));
        let (false, Ok(rp)) = (bad, rp) else { continue };
        if l.size == r.size
            && let (Ok(a), Ok(b)) = (hash_local(&lp), remote.hash(&rp))
            && hex(&a) == b
        {
            if remote.set_meta(&rp, &MetaChange { modified_ms: Some(l.mtime_ms), mode: None }).is_ok() {
                handled += 1;
            }
            continue;
        }
        // the older one gives way (the same time: the friend's)
        let right_loses = r.mtime_ms <= l.mtime_ms;
        let name = row.rel.rsplit('/').next().unwrap_or(&row.rel).to_string();
        for n in 1..100 {
            let new_name = conflict_name(&name, if right_loses { &peer } else { &me }, &date, n);
            let r = if right_loses {
                let Some(parent) = rp.parent() else { break };
                match names::vchild(&parent, &new_name) {
                    Ok(to) => remote.rename(&rp, &to, false),
                    Err(_) => break,
                }
            } else {
                let Some(parent) = lp.parent() else { break };
                match names::local_child(parent, &new_name) {
                    Ok(to) => LocalFs.rename(&LocalFs::address(&lp), &LocalFs::address(&to), false),
                    Err(_) => break,
                }
            };
            match r {
                Ok(()) => {
                    handled += 1;
                    kept.push(format!("{}: the older version is kept as {new_name}", row.rel));
                    break;
                }
                Err(FsError::Exists) => continue,
                Err(e) => {
                    log::warn!("share: the conflict at {} could not be kept apart: {e}", row.rel);
                    break;
                }
            }
        }
    }
    (handled, kept)
}
