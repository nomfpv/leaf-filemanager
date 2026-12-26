//! Changed names below an index's folders, straight from inotify.
//!
//! One watch per indexed folder and only for what the index holds: names that come, go or move. (A general recursive watcher also
//! watches the folders that are left out, a home folder's caches alone can pass the user's limit of watches, and keeps every path
//! twice.) Of a folder only its name and its parent's watch are kept; the path is put together when something happens in it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct Changes {
    /// Folders whose list of names changed.
    pub listed: HashSet<PathBuf>,
    /// Folders that are new under their name: what the index knows below them is of another folder.
    pub replaced: HashSet<PathBuf>,
    /// The system dropped events: only a new walk finds what they said.
    pub lost: bool,
}

pub(crate) struct Watch {
    fd: OwnedFd,
    dirs: HashMap<i32, Dir>,
    /// The names of `dirs`, one after the other.
    names: Vec<u8>,
    /// Bytes in `names` that no folder uses any more.
    unused: usize,
    /// The folders above the one added last, with their watches: a walk goes from parent to child.
    trail: Vec<(PathBuf, i32)>,
    refused: bool,
}

#[derive(Clone, Copy)]
struct Dir {
    /// The watch of the folder it lies in, or [`TOP`]: the name is a whole path.
    parent: i32,
    at: u32,
    len: u16,
}

const TOP: i32 = -1;

const MASK: u32 = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_ONLYDIR | libc::IN_EXCL_UNLINK;

impl Watch {
    pub fn new() -> std::io::Result<Watch> {
        // SAFETY: no pointers; the descriptor is checked and owned from here on
        let fd = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        Ok(Watch { fd, dirs: HashMap::new(), names: Vec::new(), unused: 0, trail: Vec::new(), refused: false })
    }

    fn watch(&self, dir: &Path) -> std::io::Result<i32> {
        let c = CString::new(dir.as_os_str().as_bytes())?;
        // SAFETY: `c` is a C string that lives through the call
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), MASK) };
        if wd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(wd) }
    }

    /// Watches one folder (not what is below it). A folder that was moved keeps its watch and gets its new place.
    pub fn add(&mut self, dir: &Path) {
        let wd = match self.watch(dir) {
            Ok(wd) => wd,
            Err(e) => {
                if e.raw_os_error() == Some(libc::ENOSPC) && !self.refused {
                    self.refused = true;
                    log::warn!("indexer: no more folder watches after {} (fs.inotify.max_user_watches): changes in other folders are found at the next start", self.dirs.len());
                }
                return;
            }
        };
        let up = dir.parent();
        while self.trail.last().is_some_and(|(p, _)| Some(p.as_path()) != up) {
            self.trail.pop();
        }
        // (not on the way of this walk: watching the parent again answers the watch it has)
        let parent = self.trail.last().map(|(_, wd)| *wd).or_else(|| if self.dirs.is_empty() { None } else { self.watch(up?).ok() }).filter(|p| *p != wd && self.dirs.contains_key(p));
        let name = match (parent, dir.file_name()) {
            (Some(_), Some(n)) => n.as_bytes(),
            _ => dir.as_os_str().as_bytes(),
        };
        self.forget(wd);
        self.tidy();
        let (Ok(at), Ok(len)) = (u32::try_from(self.names.len()), u16::try_from(name.len())) else { return };
        self.names.extend_from_slice(name);
        self.dirs.insert(wd, Dir { parent: parent.unwrap_or(TOP), at, len });
        self.trail.push((dir.to_path_buf(), wd));
    }

    /// The next folders are not of the walk before: its folders may have moved since.
    pub fn new_walk(&mut self) {
        self.trail.clear();
    }

    fn forget(&mut self, wd: i32) {
        if let Some(d) = self.dirs.remove(&wd) {
            self.unused += d.len as usize;
        }
    }

    /// Writes the names anew when most of them are of folders that are gone.
    fn tidy(&mut self) {
        if self.unused < 1 << 20 || self.unused * 2 < self.names.len() {
            return;
        }
        let mut names = Vec::with_capacity(self.names.len() - self.unused);
        for d in self.dirs.values_mut() {
            let at = names.len() as u32;
            names.extend_from_slice(&self.names[d.at as usize..][..d.len as usize]);
            d.at = at;
        }
        self.names = names;
        self.unused = 0;
    }

    /// Where a watched folder is; `None` when a folder above it is gone.
    fn path(&self, wd: i32) -> Option<PathBuf> {
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut wd = wd;
        while wd != TOP {
            let d = self.dirs.get(&wd)?;
            parts.push(&self.names[d.at as usize..][..d.len as usize]);
            // (a path is at most 4096 bytes: more parts are a ring of moves not yet looked at)
            if parts.len() > 2048 {
                return None;
            }
            wd = d.parent;
        }
        Some(parts.iter().rev().map(|p| OsStr::from_bytes(p)).collect())
    }

    /// Takes what happened since the last call; does not wait.
    pub fn read(&mut self, out: &mut Changes) {
        const HEAD: usize = std::mem::size_of::<libc::inotify_event>();
        let mut buf = [0u8; 32 * 1024];
        loop {
            // SAFETY: the buffer is valid for its length
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return;
            }
            let mut rest = &buf[..n as usize];
            while rest.len() >= HEAD {
                // SAFETY: at least a whole event header is left; read without asking for alignment
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(rest.as_ptr().cast()) };
                let end = (HEAD + ev.len as usize).min(rest.len());
                let name = rest[HEAD..end].split(|&c| c == 0).next().unwrap_or_default();
                rest = &rest[end..];
                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    out.lost = true;
                } else if ev.mask & libc::IN_IGNORED != 0 {
                    self.forget(ev.wd);
                } else if let Some(dir) = Some(name).filter(|n| !n.is_empty()).and_then(|_| self.path(ev.wd)) {
                    if ev.mask & libc::IN_ISDIR != 0 && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                        out.replaced.insert(dir.join(OsStr::from_bytes(name)));
                    }
                    out.listed.insert(dir);
                }
            }
        }
    }
}
