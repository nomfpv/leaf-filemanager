//! The data of the copy engine's decisions: how copies are checked, a name that already exists, what to do with it, a job that was cut
//! off. The engines are the backends'.

use std::path::PathBuf;
use std::time::SystemTime;

use crate::fileops::Transfer;

/// How copies are checked after writing.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum Verify {
    #[default]
    Off,
    /// Same size and modification time.
    Quick,
    /// Same bytes, read back from the disk (not from the cache).
    Full,
}

/// Originals of a finished move that could not be removed: the copies are complete, but the move is not done.
#[derive(Clone, Debug, Default)]
pub struct Stayed {
    /// (original, its copy)
    pub files: Vec<(PathBuf, PathBuf)>,
    /// The source folders the move was to remove, parents first.
    pub dirs: Vec<PathBuf>,
    /// The journal of a resumed move that has nothing else left to do: it goes once nothing stays.
    pub journal: Option<PathBuf>,
}

impl std::fmt::Display for Stayed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (n, one, many, first) = match self.files.first() {
            Some((src, _)) => (self.files.len(), "original", "originals", src),
            None => match self.dirs.first() {
                Some(d) => (self.dirs.len(), "source folder", "source folders", d),
                None => return f.write_str("The originals could not be removed"),
            },
        };
        let what = if n == 1 { one } else { many };
        let at = first.parent().unwrap_or(first);
        write!(f, "{n} {what} could not be removed and stayed in {}. The copies are complete: close what is using them, then try again", at.display())
    }
}

impl std::error::Error for Stayed {}

/// A name that already exists at the destination.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_dir: bool,
    pub dst_dir: bool,
    pub src_size: u64,
    pub dst_size: u64,
    pub src_time: Option<SystemTime>,
    pub dst_time: Option<SystemTime>,
}

impl Conflict {
    /// A file against a folder (or the other way round): it can't replace, only skip or keep both.
    pub fn mismatched(&self) -> bool {
        self.src_dir != self.dst_dir
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resolve {
    Replace,
    Skip,
    KeepBoth,
}

/// A job that was cut off (the app closed or crashed while it ran).
#[derive(Clone, Debug)]
pub struct Interrupted {
    pub journal: PathBuf,
    pub kind: Transfer,
    pub verify: Verify,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    /// Jobs in the plan, and how many were recorded as finished.
    pub files: usize,
    pub done: usize,
}
