//! Lists that are read once and written after every change (saved servers, tags, the download queues): one that could not be read
//! at the start is never written over.
//!
//! - Locked or no access: leaf starts with an empty list and remembers that. Before the first save the file is moved to
//!   `<name>.unread-<ms>`; when even that fails nothing is written. The next start puts the two lists together again.
//! - Damaged: the file is moved to `<name>.corrupt-<ms>` for the user to repair; when that fails it is treated like a locked one.
//!
//! What went wrong is kept for the app to show ([`problems`]).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

const UNREAD: &str = "unread";
const CORRUPT: &str = "corrupt";

/// A list that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub path: PathBuf,
    pub reason: String,
    /// The file was damaged and now lies here. `None`: it is where it was, and its list comes back once it can be read.
    pub moved_to: Option<PathBuf>,
}

/// The files that must not be written over as they are, with the kind of name they are moved to.
static HELD: Mutex<BTreeMap<PathBuf, &'static str>> = Mutex::new(BTreeMap::new());
static PROBLEMS: Mutex<Vec<Problem>> = Mutex::new(Vec::new());

/// The lists that could not be read since the start.
pub fn problems() -> Vec<Problem> {
    PROBLEMS.lock().clone()
}

/// Whether the list at `path` could not be read at this start (what belongs to its entries must not be tidied away, and their
/// numbers must not be given out again).
pub fn was_unread(path: &Path) -> bool {
    PROBLEMS.lock().iter().any(|p| p.path == path)
}

/// Whether an earlier content of `path` lies beside it.
pub fn has_set_aside(path: &Path) -> bool {
    !set_aside(path, UNREAD).is_empty() || !set_aside(path, CORRUPT).is_empty()
}

/// Reads the list at `path` (a missing file is an empty list) and puts back what an earlier start could not read: `merge` adds the
/// entries of the second list to the first, `save` writes the result.
pub fn open<T: Default>(path: &Path, parse: impl Fn(&str) -> Result<T, String>, merge: impl Fn(&mut T, T), save: impl Fn(&T) -> io::Result<()>) -> T {
    let main = match crate::read_config(path) {
        Ok(text) => match parse(text.trim_start_matches('\u{feff}')) {
            Ok(list) => Some(list),
            Err(e) => {
                damaged(path, e);
                None
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        // (not text at all)
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            damaged(path, e.to_string());
            None
        }
        Err(e) => {
            hold(path, UNREAD, e.to_string());
            return T::default();
        }
    };
    if HELD.lock().contains_key(path) {
        return T::default();
    }
    let mut back = Vec::new();
    let mut all: Option<T> = None;
    let mut add = |list: T| match &mut all {
        Some(a) => merge(a, list),
        None => all = Some(list),
    };
    // (oldest first: what was there before is the list the later entries are added to)
    for file in set_aside(path, UNREAD) {
        match crate::read_config(&file).map(|t| parse(t.trim_start_matches('\u{feff}'))) {
            Ok(Ok(list)) => {
                add(list);
                back.push(file);
            }
            Ok(Err(e)) => log::warn!("{} is damaged ({e}); left where it is", file.display()),
            Err(e) => log::warn!("{} cannot be read yet: {e}", file.display()),
        }
    }
    if let Some(list) = main {
        add(list);
    }
    let all = all.unwrap_or_default();
    if !back.is_empty() {
        match save(&all) {
            Ok(()) => {
                for f in back {
                    let _ = std::fs::remove_file(f);
                }
            }
            Err(e) => log::warn!("{} could not be saved with what was put back: {e}", path.display()),
        }
    }
    all
}

/// Call this right before the file at `path` is replaced. A file that could not be read is moved aside first; an error means that
/// it is still there and must not be written over.
pub fn before_write(path: &Path) -> io::Result<()> {
    let mut held = HELD.lock();
    let Some(kind) = held.get(path).copied() else { return Ok(()) };
    match move_aside(path, kind) {
        Ok(to) => log::warn!("{} could not be read at the start; kept as {}", path.display(), to.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io::Error::new(e.kind(), format!("the file could not be read at the start and is not written over ({e})"))),
    }
    held.remove(path);
    Ok(())
}

fn damaged(path: &Path, reason: String) {
    match move_aside(path, CORRUPT) {
        Ok(to) => {
            log::warn!("{} is damaged ({reason}); kept as {}", path.display(), to.display());
            PROBLEMS.lock().push(Problem { path: path.into(), reason, moved_to: Some(to) });
        }
        Err(_) => hold(path, CORRUPT, reason),
    }
}

fn hold(path: &Path, kind: &'static str, reason: String) {
    log::warn!("{} cannot be read: {reason}", path.display());
    HELD.lock().insert(path.into(), kind);
    PROBLEMS.lock().push(Problem { path: path.into(), reason, moved_to: None });
}

fn move_aside(path: &Path, kind: &str) -> io::Result<PathBuf> {
    let mut ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let to = loop {
        let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(format!(".{kind}-{ms}"));
        let to = path.with_file_name(name);
        if to.symlink_metadata().is_err() {
            break to;
        }
        ms += 1;
    };
    std::fs::rename(path, &to).map(|()| to)
}

/// The files `<name>.<kind>-<ms>` beside `path`, oldest first.
fn set_aside(path: &Path, kind: &str) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { return Vec::new() };
    let start = format!("{name}.{kind}-");
    let mut all: Vec<(u128, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.strip_prefix(&start)?.parse().ok()?, e.path())))
        .collect();
    all.sort();
    all.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("leaf-kept-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn save(path: &Path, list: &[String]) -> io::Result<()> {
        before_write(path)?;
        std::fs::write(path, list.join("\n"))
    }

    /// One entry per line; a line "?" stands for damage.
    fn load(path: &Path) -> Vec<String> {
        let parse = |t: &str| if t.contains('?') { Err("a question mark".to_string()) } else { Ok(t.lines().map(String::from).collect::<Vec<_>>()) };
        let merge = |a: &mut Vec<String>, b: Vec<String>| {
            for x in b {
                if !a.contains(&x) {
                    a.push(x);
                }
            }
        };
        open(path, parse, merge, |l| save(path, l))
    }

    fn names(d: &Path) -> usize {
        std::fs::read_dir(d).unwrap().count()
    }

    /// Nobody can read or move the file while the answer lives (on Unix a folder in its place stands for that).
    #[cfg(windows)]
    fn lock(path: &Path, share: u32) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new().read(true).share_mode(share).open(path).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_list_is_not_written_over_and_comes_back() {
        let d = dir("locked");
        let f = d.join("list.txt");
        std::fs::write(&f, "one\ntwo").unwrap();
        let held = lock(&f, 0);
        assert!(load(&f).is_empty());
        assert!(was_unread(&f) && problems().iter().any(|p| p.path == f && p.moved_to.is_none()));
        assert!(save(&f, &["three".into()]).is_err(), "still locked: refused");
        drop(held);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\ntwo");
        // the lock is gone: the first save moves the old list aside, the second one is an ordinary save
        save(&f, &["three".into()]).unwrap();
        save(&f, &["three".into(), "two".into()]).unwrap();
        assert!(has_set_aside(&f) && names(&d) == 2);
        // the next start
        assert_eq!(load(&f), ["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\ntwo\nthree");
        assert!(!has_set_aside(&f));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only reading is refused (as with a file this user has no rights on): the first save moves it away.
    #[cfg(windows)]
    #[test]
    fn a_list_that_may_be_moved_but_not_read_is_kept() {
        const DELETE: u32 = 4;
        let d = dir("moved");
        let f = d.join("list.txt");
        std::fs::write(&f, "one").unwrap();
        let held = lock(&f, DELETE);
        assert!(load(&f).is_empty());
        save(&f, &["two".into()]).unwrap();
        assert_eq!(load(&f), ["two"], "what was set aside is still locked: it waits");
        assert!(has_set_aside(&f));
        drop(held);
        assert_eq!(load(&f), ["one", "two"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_list_without_rights_is_kept_and_comes_back() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("rights");
        let f = d.join("list.txt");
        std::fs::write(&f, "one").unwrap();
        std::fs::set_permissions(&f, PermissionsExt::from_mode(0)).unwrap();
        if std::fs::read(&f).is_ok() {
            return; // (root reads everything)
        }
        assert!(load(&f).is_empty() && was_unread(&f));
        save(&f, &["two".into()]).unwrap();
        assert_eq!(load(&f), ["two"]);
        let old = set_aside(&f, UNREAD).remove(0);
        std::fs::set_permissions(&old, PermissionsExt::from_mode(0o600)).unwrap();
        assert_eq!(load(&f), ["one", "two"]);
        assert!(!has_set_aside(&f));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_list_is_set_aside_and_a_missing_one_is_no_problem() {
        let d = dir("damaged");
        let f = d.join("list.txt");
        assert!(load(&f).is_empty());
        assert!(!was_unread(&f) && !has_set_aside(&f));
        std::fs::write(&f, "one\n?").unwrap();
        assert!(load(&f).is_empty() && !f.exists());
        let moved = problems().into_iter().find(|p| p.path == f).unwrap().moved_to.unwrap();
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "one\n?");
        save(&f, &["two".into()]).unwrap();
        assert_eq!(load(&f), ["two"]);
        assert!(moved.exists(), "the damaged one stays for the user");
        let _ = std::fs::remove_dir_all(&d);
    }
}
