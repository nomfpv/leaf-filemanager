//! Looking through a folder on a server and everything below it: the search, and the size of a folder.
//!
//! - An SSH server with a shell and GNU `find` is asked once: one `find`, whose NUL-separated output is matched here. Nothing
//!   the user typed is part of the command; the only value in it is the folder's path, quoted by `shell::sh_quote`.
//! - `du` measures a folder where the server has it.
//! - Every other place is walked through `Fs::list`, a few folders at a time.
//!
//! Links are never entered, leaf's trash (`.leaf-trash`) is left out, and both can be cancelled; a command that runs on the
//! server is stopped there too.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use leaf_vfs::copy::MAX_DEPTH;
use leaf_vfs::{Entry, EntryKind, Fs, FsError, VPath, names};
use rf_core::search_date::{self, DayRange};

use crate::conn;
use crate::server_copy::{kill_command, parse_pid, parse_size, server_path};
use crate::shell::sh_quote;
use crate::trash::TRASH_DIR;

/// A search stops after this many hits (said in the status line).
pub const MAX_HITS: usize = 50_000;
/// A walk stops after this many folders (said the same way).
pub const MAX_DIRS: usize = 100_000;
/// Folders listed at the same time.
const THREADS: usize = 4;

/// What a walk could not see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Walked {
    /// Folders the server would not list.
    pub unreadable: u64,
    /// Stopped at a limit (folders, depth, or the caller's).
    pub limited: bool,
}

/// Lists `root` and every folder below it, `THREADS` at a time; `on_dir` gets each folder's entries on the calling thread and
/// says whether to go on. Folders for which `enter` says no are not listed. Only the folder asked for itself has to be
/// readable; a connection that is gone ends the walk with its error.
pub fn walk(
    fs: &dyn Fs,
    root: &VPath,
    max_dirs: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
    enter: &dyn Fn(&Entry) -> bool,
    on_dir: &mut dyn FnMut(&VPath, Vec<Entry>) -> bool,
) -> Result<Walked, FsError> {
    type Listed = (VPath, usize, Result<Vec<Entry>, FsError>);
    let stop = AtomicBool::new(false);
    let (job_tx, job_rx) = mpsc::channel::<(VPath, usize)>();
    let (done_tx, done_rx) = mpsc::channel::<Listed>();
    let job_rx = Mutex::new(job_rx);
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            let (job_rx, done_tx, stop) = (&job_rx, done_tx.clone(), &stop);
            scope.spawn(move || {
                loop {
                    let job = job_rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((dir, depth)) = job else { break };
                    let mut entries = Vec::new();
                    let r = fs.list(&dir, 1024, &|| cancelled() || stop.load(Ordering::Relaxed), &mut |b| entries.extend(b));
                    if done_tx.send((dir, depth, r.map(|_| entries))).is_err() {
                        break;
                    }
                }
            });
        }
        let out = (|| {
            let mut walked = Walked::default();
            let mut todo = VecDeque::from([(root.clone(), 0usize)]);
            let (mut flying, mut seen) = (0usize, 0usize);
            loop {
                while flying < THREADS
                    && let Some(job) = todo.pop_front()
                {
                    if job_tx.send(job).is_ok() {
                        flying += 1;
                    }
                }
                if flying == 0 {
                    return Ok(walked);
                }
                let Ok((dir, depth, listed)) = done_rx.recv() else { return Ok(walked) };
                flying -= 1;
                if cancelled() {
                    return Err(FsError::Cancelled);
                }
                let mut entries = match listed {
                    Ok(e) => e,
                    Err(e @ (FsError::Cancelled | FsError::Offline(_) | FsError::Auth(_))) => return Err(e),
                    Err(e) if depth == 0 => return Err(e),
                    Err(_) => {
                        walked.unreadable += 1;
                        continue;
                    }
                };
                seen += 1;
                entries.retain(|e| !(e.is_dir() && &*e.name == TRASH_DIR));
                for e in entries.iter().filter(|e| e.is_dir() && !e.link && enter(e)) {
                    let Ok(child) = names::address_child(&dir, &e.name) else { continue };
                    if depth + 1 >= MAX_DEPTH || seen + todo.len() + flying >= max_dirs {
                        walked.limited = true;
                    } else {
                        todo.push_back((child, depth + 1));
                    }
                }
                if !on_dir(&dir, entries) {
                    walked.limited = true;
                    return Ok(walked);
                }
            }
        })();
        // the workers end: no more jobs, and a listing under way is told to stop
        stop.store(true, Ordering::Relaxed);
        drop(job_tx);
        out
    })
}

// ---------------------------------------------------------------------------------------------------------------- search

/// What is looked for: a name (with `*` and `?` the whole name), and the `modified:` and `kind:` words, as in a local search.
#[derive(Debug, Clone)]
pub struct Wanted {
    text: String,
    modified: Option<DayRange>,
    pictures: bool,
    hidden: bool,
}

impl Wanted {
    /// `None` for a query that is not about names (`content:`, `regex:`, `tag:`): a server is not searched for those.
    pub fn new(query: &str, include_hidden: bool) -> Option<Wanted> {
        let split = search_date::split(query, chrono::Local::now().date_naive());
        let text = rf_core::entry::fold_case(&split.text);
        if ["content:", "regex:", "tag:"].iter().any(|k| text.starts_with(k)) {
            return None;
        }
        Some(Wanted { text, modified: split.modified, pictures: split.pictures, hidden: include_hidden })
    }

    fn sees(&self, e: &Entry) -> bool {
        self.hidden || !(e.is_hidden() || e.name.starts_with('.'))
    }

    pub fn takes(&self, e: &Entry) -> bool {
        if !self.sees(e) || self.modified.is_some_and(|d| !d.contains_ms(e.modified_ms)) || (self.pictures && !search_date::is_picture(&e.name)) {
            return false;
        }
        if self.text.contains(['*', '?']) {
            // (`;` separates patterns in the filter; in a search it is part of the name)
            rf_core::entry::matches_patterns(&self.text.replace(';', "?"), &e.name)
        } else {
            self.text.is_empty() || rf_core::entry::fold_case(&e.name).contains(&self.text)
        }
    }
}

/// One thing found, with the folder it is in.
#[derive(Debug, Clone)]
pub struct Hit {
    pub dir: VPath,
    pub entry: Entry,
}

/// Searches below `root`; `on_hits` gets them as they are found.
pub fn search(root: &VPath, wanted: &Wanted, cancelled: &(dyn Fn() -> bool + Sync), on_hits: &mut dyn FnMut(Vec<Hit>)) -> Result<Walked, FsError> {
    if let Some(r) = find_search(root, wanted, cancelled, on_hits) {
        return r;
    }
    let fs = leaf_vfs::fs_for(root.scheme())?;
    search_walk(&*fs, root, wanted, cancelled, on_hits)
}

/// [`search`] through `Fs::list`, for places without a `find`.
pub fn search_walk(fs: &dyn Fs, root: &VPath, wanted: &Wanted, cancelled: &(dyn Fn() -> bool + Sync), on_hits: &mut dyn FnMut(Vec<Hit>)) -> Result<Walked, FsError> {
    let mut found = 0usize;
    walk(fs, root, MAX_DIRS, cancelled, &|e| wanted.sees(e), &mut |dir, entries| {
        let hits: Vec<Hit> = entries.into_iter().filter(|e| wanted.takes(e)).take(MAX_HITS - found).map(|entry| Hit { dir: dir.clone(), entry }).collect();
        found += hits.len();
        if !hits.is_empty() {
            on_hits(hits);
        }
        found < MAX_HITS
    })
}

/// The `find` of a search: type, size, time and the path below the folder, each ended by NUL.
fn find_command(root: &str, hidden: bool) -> Result<String, FsError> {
    let prune = if hidden { format!("-name {TRASH_DIR}") } else { format!("\\( -name {TRASH_DIR} -o -name '.?*' \\)") };
    Ok(format!("find {} -mindepth 1 {prune} -prune -o -printf '%y\\0%s\\0%T@\\0%P\\0'", sh_quote(root)?))
}

/// Takes the whole records off the front of `buf`: (type, size, seconds, path below the folder).
fn take_records(buf: &mut Vec<u8>) -> Vec<(u8, u64, i64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut used = 0;
    loop {
        let mut fields = [&buf[..0]; 4];
        let mut at = used;
        for f in &mut fields {
            let Some(len) = buf[at..].iter().position(|&b| b == 0) else {
                buf.drain(..used);
                return out;
            };
            *f = &buf[at..at + len];
            at += len + 1;
        }
        let number = |f: &[u8]| std::str::from_utf8(f).ok().and_then(|s| s.split('.').next()?.parse::<i64>().ok()).unwrap_or(0);
        out.push((fields[0].first().copied().unwrap_or(0), number(fields[1]).max(0) as u64, number(fields[2]), fields[3].to_vec()));
        used = at;
    }
}

/// A record of [`find_command`] as a hit below `root`; `None` for a path that is not text or cannot be an address.
fn record_hit(root: &VPath, (kind, size, secs, path): (u8, u64, i64, Vec<u8>)) -> Option<Hit> {
    let path = String::from_utf8(path).ok()?;
    let mut dir = root.clone();
    let mut parts = path.split('/').peekable();
    let name = loop {
        let part = parts.next()?;
        if parts.peek().is_none() {
            break part;
        }
        dir = names::address_child(&dir, part).ok()?;
    };
    names::address_child(&dir, name).ok()?;
    let ms = secs.saturating_mul(1000);
    let entry = match kind {
        b'd' => Entry::new(name, EntryKind::Dir, 0, ms, ms, rf_core::attrs::DIRECTORY),
        b'l' => {
            let mut e = Entry::new(name, EntryKind::File, 0, ms, ms, rf_core::attrs::REPARSE_POINT);
            e.link = true;
            e
        }
        _ => Entry::new(name, EntryKind::File, size, ms, ms, 0),
    };
    Some(Hit { dir, entry })
}

/// The search with the server's `find`; `None`: the server has none that leaf can use (nothing was done).
fn find_search(root: &VPath, wanted: &Wanted, cancelled: &dyn Fn() -> bool, on_hits: &mut dyn FnMut(Vec<Hit>)) -> Option<Result<Walked, FsError>> {
    if root.scheme() != "sftp" || !tools(root, cancelled).find {
        return None;
    }
    let fs = crate::sftp_backend();
    let command = fs.home(root).and_then(|home| find_command(&server_path(root.path(), home.path()), wanted.hidden));
    let command = match command {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let (mut buf, mut found, mut walked) = (Vec::new(), 0usize, Walked::default());
    let code = run_streamed(root, &command, cancelled, &mut |data| {
        buf.extend_from_slice(data);
        let hits: Vec<Hit> = take_records(&mut buf).into_iter().filter_map(|r| record_hit(root, r)).filter(|h| wanted.takes(&h.entry)).take(MAX_HITS - found).collect();
        found += hits.len();
        if !hits.is_empty() {
            on_hits(hits);
        }
        walked.limited = found >= MAX_HITS;
        !walked.limited
    });
    Some(code.map(|code| {
        // (`find` ends with an error when a folder below could not be read)
        walked.unreadable = u64::from(code.is_some_and(|c| c != 0));
        walked
    }))
}

// ----------------------------------------------------------------------------------------------------------------- sizes

/// The size of a folder on a server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measured {
    pub bytes: u64,
    /// Files and folders inside (`None`: `du` measured it, which does not count them).
    pub counts: Option<(u64, u64)>,
    /// Some of it could not be read, or a limit was reached: the size is at least this.
    pub partial: bool,
}

/// Measures `dir` with everything in it: the server's `du`, else a walk. `progress` gets the bytes a walk has added up.
pub fn measure(dir: &VPath, cancelled: &(dyn Fn() -> bool + Sync), progress: &mut dyn FnMut(u64)) -> Result<Measured, FsError> {
    if dir.scheme() == "sftp" && tools(dir, cancelled).du {
        let home = crate::sftp_backend().home(dir)?;
        let command = format!("du -sk -- {}", sh_quote(&server_path(dir.path(), home.path()))?);
        let mut out = Vec::new();
        let code = run_streamed(dir, &command, cancelled, &mut |d| {
            out.extend_from_slice(&d[..d.len().min(4096usize.saturating_sub(out.len()))]);
            true
        })?;
        if let Some(bytes) = parse_size(&String::from_utf8_lossy(&out)) {
            return Ok(Measured { bytes, counts: None, partial: code.is_some_and(|c| c != 0) });
        }
    }
    let fs = leaf_vfs::fs_for(dir.scheme())?;
    measure_walk(&*fs, dir, cancelled, progress)
}

/// [`measure`] through `Fs::list`: the sizes of the files (links are not followed).
pub fn measure_walk(fs: &dyn Fs, dir: &VPath, cancelled: &(dyn Fn() -> bool + Sync), progress: &mut dyn FnMut(u64)) -> Result<Measured, FsError> {
    let (mut bytes, mut files, mut dirs) = (0u64, 0u64, 0u64);
    let walked = walk(fs, dir, MAX_DIRS, cancelled, &|_| true, &mut |_, entries| {
        for e in entries {
            if e.is_dir() && !e.link {
                dirs += 1;
            } else {
                files += 1;
                bytes = bytes.saturating_add(e.size);
            }
        }
        progress(bytes);
        true
    })?;
    Ok(Measured { bytes, counts: Some((files, dirs)), partial: walked.limited || walked.unreadable > 0 })
}

// ------------------------------------------------------------------------------------------------------------ the server

#[derive(Debug, Clone, Copy, Default)]
struct Tools {
    /// `find -printf` (GNU).
    find: bool,
    du: bool,
}

/// Which of the two the server has, asked once per server. A server that runs no commands has neither.
fn tools(v: &VPath, cancelled: &dyn Fn() -> bool) -> Tools {
    static KNOWN: OnceLock<Mutex<HashMap<String, Tools>>> = OnceLock::new();
    const PROBE: &str = "find / -maxdepth 0 -printf 'leaf-find\\n' 2>/dev/null; command -v du >/dev/null 2>&1 && echo leaf-du; echo leaf-probed";
    let known = KNOWN.get_or_init(Mutex::default);
    if let Some(t) = known.lock().unwrap_or_else(|e| e.into_inner()).get(v.authority()) {
        return *t;
    }
    match crate::sftp_backend().exec(v, PROBE, Duration::from_secs(8), cancelled) {
        Ok(out) => {
            let has = |w: &str| out.stdout.lines().any(|l| l.trim() == w);
            let t = Tools { find: has("leaf-probed") && has("leaf-find"), du: has("leaf-probed") && has("leaf-du") };
            known.lock().unwrap_or_else(|e| e.into_inner()).insert(v.authority().to_string(), t);
            t
        }
        // (not remembered: the connection may just be gone; the walk says so)
        Err(_) => Tools::default(),
    }
}

/// Runs `command` on the server and hands its output on as it arrives, until it ends (its exit code) or `on_data` says
/// enough. Cancel and "enough" stop it there, by the process group the first line names.
fn run_streamed(v: &VPath, command: &str, cancelled: &dyn Fn() -> bool, on_data: &mut dyn FnMut(&[u8]) -> bool) -> Result<Option<u32>, FsError> {
    let c = crate::sftp_backend().connection(v, cancelled)?;
    c.busy.fetch_add(1, Ordering::Relaxed);
    let r = conn::rt().block_on(async {
        let mut ch = c.open_exec(&format!("echo leaf-pid $$; exec {command} 2>/dev/null")).await?;
        let (mut pid, mut head, mut code) = (None, Vec::new(), None);
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut enough = false;
        while !(cancelled() || enough) {
            let msg = tokio::select! {
                m = ch.wait() => m,
                _ = tick.tick() => continue,
            };
            match msg {
                Some(russh::ChannelMsg::Data { data }) if pid.is_some() => enough = !on_data(&data),
                Some(russh::ChannelMsg::Data { data }) => {
                    head.extend_from_slice(&data);
                    // (whole lines only; what comes before the pid line, a login banner, is dropped)
                    while pid.is_none()
                        && let Some(end) = head.iter().position(|&b| b == b'\n')
                    {
                        pid = parse_pid(&String::from_utf8_lossy(&head[..=end]));
                        head.drain(..=end);
                    }
                    if pid.is_some() {
                        enough = !on_data(&std::mem::take(&mut head));
                    } else if head.len() > 64 * 1024 {
                        head.clear();
                    }
                }
                Some(russh::ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status),
                Some(russh::ChannelMsg::Close) | None => {
                    return match code {
                        Some(_) => Ok(code),
                        None => Err(FsError::Offline("the connection ended before the server was done".into())),
                    };
                }
                _ => {}
            }
        }
        if let Some(pid) = pid {
            let _ = c.exec_raw(&kill_command(pid), Duration::from_secs(5)).await;
        }
        let _ = ch.close().await;
        if enough { Ok(None) } else { Err(FsError::Cancelled) }
    });
    c.busy.fetch_sub(1, Ordering::Relaxed);
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaf_vfs::MemFs;

    fn tree() -> (MemFs, VPath) {
        let fs = MemFs::new();
        let root = VPath::parse("mem://walk/top").unwrap();
        for d in ["", "a", "a/b", ".hidden", TRASH_DIR] {
            fs.put_dir(&if d.is_empty() { root.clone() } else { root.join(d) }, 1);
        }
        for f in ["one.txt", "a/two.TXT", "a/b/three.jpg", ".hidden/four.txt"] {
            fs.put_file(&root.join(f), b"1234".to_vec(), 1);
        }
        fs.put_file(&root.join(TRASH_DIR).join("gone.txt"), b"1234".to_vec(), 1);
        (fs, root)
    }

    fn names(fs: &MemFs, root: &VPath, query: &str, hidden: bool) -> Vec<String> {
        let mut out = Vec::new();
        let w = Wanted::new(query, hidden).unwrap();
        search_walk(fs, root, &w, &|| false, &mut |h| out.extend(h.into_iter().map(|h| h.dir.join(&h.entry.name).path().to_string()))).unwrap();
        out.sort();
        out
    }

    #[test]
    fn walk_searches_below_and_leaves_the_trash_out() {
        let (fs, root) = tree();
        assert_eq!(names(&fs, &root, "*.txt", false), ["/top/a/two.TXT", "/top/one.txt"]);
        assert_eq!(names(&fs, &root, "*.txt", true), ["/top/.hidden/four.txt", "/top/a/two.TXT", "/top/one.txt"]);
        assert_eq!(names(&fs, &root, "kind:pictures", false), ["/top/a/b/three.jpg"]);
        assert!(Wanted::new("content:x", false).is_none());
        let m = measure_walk(&fs, &root, &|| false, &mut |_| {}).unwrap();
        assert_eq!((m.bytes, m.counts, m.partial), (16, Some((4, 3)), false));
        assert_eq!(walk(&fs, &root, MAX_DIRS, &|| true, &|_| true, &mut |_, _| true), Err(FsError::Cancelled));
    }

    #[test]
    fn find_output_is_read_across_pieces() {
        let root = VPath::parse("sftp://u@example.com/srv").unwrap();
        let out = b"d\x004096\x001700000000.5\x00sub\x00f\x0012\x001700000001.0\x00sub/a b\x00l\x003\x001\x00../x\x00";
        let (mut buf, mut recs) = (Vec::new(), Vec::new());
        for piece in out.chunks(3) {
            buf.extend_from_slice(piece);
            recs.extend(take_records(&mut buf));
        }
        let hits: Vec<Hit> = recs.into_iter().filter_map(|r| record_hit(&root, r)).collect();
        // a path that leads up is no hit
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[1].dir.path(), &*hits[1].entry.name, hits[1].entry.size), ("/srv/sub", "a b", 12));
        let c = find_command("/srv/it's $(x)", false).unwrap();
        assert!(c.contains(&sh_quote("/srv/it's $(x)").unwrap()));
    }
}
