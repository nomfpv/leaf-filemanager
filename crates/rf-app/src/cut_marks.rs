//! The items cut with Ctrl+X that wait for a paste: the lists grey them and mark them "cut" (the mockups' cut rows).
//! Set when leaf puts a move on the clipboard, cleared by the next copy or cut, and by a paste (which moves them away). A cut made in
//! another program is not shown. This PC's items are marked by path, a server's by their address (which never holds a password):
//! the same path under another user or port is another item. There is one cut at a time, so setting either ends the other.

use parking_lot::Mutex;
use rf_core::vpath::VPath;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

enum Marks {
    Local(HashSet<PathBuf>),
    Server(HashSet<VPath>),
}

static MARKS: Mutex<Option<Marks>> = Mutex::new(None);
/// Read once per frame by every list: no lock while nothing is cut.
static ANY: AtomicBool = AtomicBool::new(false);

fn put(marks: Option<Marks>) {
    let mut m = MARKS.lock();
    *m = marks;
    ANY.store(m.is_some(), Ordering::Relaxed);
}

/// These items of this PC are now the ones cut (`paths` empty: none).
pub fn set(paths: &[PathBuf]) {
    put((!paths.is_empty()).then(|| Marks::Local(paths.iter().cloned().collect())));
}

/// These items on a server are now the ones cut (`items` empty: none).
pub fn set_server<'a>(items: impl IntoIterator<Item = &'a VPath>) {
    let items: HashSet<VPath> = items.into_iter().cloned().collect();
    put((!items.is_empty()).then_some(Marks::Server(items)));
}

pub fn clear() {
    put(None);
}

pub fn any() -> bool {
    ANY.load(Ordering::Relaxed)
}

pub fn contains(p: &Path) -> bool {
    matches!(&*MARKS.lock(), Some(Marks::Local(m)) if m.contains(p))
}

pub fn contains_server(v: &VPath) -> bool {
    matches!(&*MARKS.lock(), Some(Marks::Server(m)) if m.contains(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    // (one test: the marks are one static)
    #[test]
    fn server_items_are_marked_by_their_address_and_one_cut_ends_the_other() {
        let v = |s: &str| VPath::parse(s).unwrap();
        let cut = [v("sftp://me@host:22/srv/a.txt"), v("smb://host/share/dir")];
        set_server(&cut);
        assert!(any() && cut.iter().all(contains_server));
        for other in ["sftp://you@host:22/srv/a.txt", "sftp://me@host:2222/srv/a.txt", "sftp://me@other:22/srv/a.txt", "ftp://me@host:22/srv/a.txt", "sftp://me@host:22/srv/b.txt"] {
            assert!(!contains_server(&v(other)), "{other}");
        }
        let local = PathBuf::from("/srv/a.txt");
        set(std::slice::from_ref(&local));
        assert!(contains(&local) && !cut.iter().any(contains_server));
        set_server(&cut);
        assert!(!contains(&local) && contains_server(&cut[0]));
        set_server([]);
        assert!(!any() && !contains_server(&cut[0]));
    }
}
