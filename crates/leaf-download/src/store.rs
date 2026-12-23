//! The download list that survives a restart: what was running, paused or waiting (to be started again, each resuming from its
//! own `.leaf-part.state`) and the last finished or failed ones. A small JSON file; addresses with a password never get here, nor
//! a browser's cookies or sign-in headers (see [`Saved::browser`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use serde::{Deserialize, Serialize};

/// Finished and failed downloads that are remembered.
pub const HISTORY: usize = 500;

/// A download that had not finished.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub key: u64,
    pub url: String,
    pub dest: PathBuf,
    /// The SHA-256 the file must have, when one was given.
    #[serde(default)]
    pub sha256: Option<String>,
    /// Read the checksum from `url.sha256` when the download starts.
    #[serde(default)]
    pub verify: bool,
    /// It was paused (it comes back paused; the others come back waiting for their turn).
    #[serde(default)]
    pub paused: bool,
    /// The Downloads page's "Pause all" held it: it comes back held, and "Resume all" lets it go.
    #[serde(default)]
    pub held: bool,
    /// It came from the browser with the browser's sign-in (Cookie / Authorization). Those are never written here: after a
    /// restart it has to be started from the browser again.
    #[serde(default)]
    pub browser: bool,
    /// Sorted into a category subfolder by the settings (the folder is the download folder).
    #[serde(default)]
    pub sort: bool,
    /// The subfolder of `dest` the file was put in (`""`: none), once known: a part file is looked for there when the download is
    /// taken up again, whatever the categories say by then.
    #[serde(default)]
    pub subfolder: Option<String>,
    /// This download's own VPN choice (none: the "Downloads through the VPN" setting decides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn: Option<bool>,
}

/// A download that ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Past {
    pub url: String,
    pub dest: PathBuf,
    pub ok: bool,
    /// Seconds since 1970.
    pub when: u64,
    /// The download's own VPN choice and checksum, for "Retry".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verify: bool,
}

struct Writer {
    pending: BTreeMap<PathBuf, Vec<u8>>,
    running: bool,
    writing: bool,
}

static WRITER: Mutex<Writer> = Mutex::new(Writer { pending: BTreeMap::new(), running: false, writing: false });
static WRITTEN: Condvar = Condvar::new();

/// Writes `bytes` to `path` (next to it first, then renamed over it) on the one thread that writes the saved lists, so two
/// saves never share a temporary file and an older one never lands after a newer one. Only the newest content of a path is
/// kept. Call it while still holding the lock the content was read under: the order of the calls is then the order of the
/// content.
pub fn save_soon(path: PathBuf, bytes: Vec<u8>) {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    w.pending.insert(path, bytes);
    if !w.running {
        w.running = std::thread::Builder::new().name("leaf-save".into()).spawn(write_pending).is_ok();
    }
    WRITTEN.notify_all();
}

/// Waits until everything given to [`save_soon`] is on the disk.
pub fn flush() {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    while w.running && (w.writing || !w.pending.is_empty()) {
        w = WRITTEN.wait(w).unwrap_or_else(|e| e.into_inner());
    }
}

fn write_pending() {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let Some((path, bytes)) = w.pending.pop_first() else {
            w = WRITTEN.wait(w).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        w.writing = true;
        drop(w);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = write_whole(&path, &bytes) {
            log::warn!("{} could not be saved: {e}", path.display());
        }
        w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        w.writing = false;
        WRITTEN.notify_all();
    }
}

fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // (a list that could not be read at the start is moved aside first, or nothing is written)
    rf_core::kept::before_write(path)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Reads one of the saved lists; what an earlier start could not read is put back with `merge` (see [`rf_core::kept`]). Before the
/// first [`save_soon`] of that file.
pub fn open_list<T: Default + Serialize + serde::de::DeserializeOwned>(path: &Path, merge: impl Fn(&mut T, T)) -> T {
    let parse = |t: &str| serde_json::from_str(t).map_err(|e| e.to_string());
    rf_core::kept::open(path, parse, merge, |all| write_whole(path, &serde_json::to_vec_pretty(all).map_err(std::io::Error::other)?))
}

/// The number new jobs of the list at `path` count on from when that list could not be read: far above those of the jobs in it, so
/// that no new job takes over the files of one of them.
pub fn first_key(path: Option<&Path>) -> u64 {
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_secs());
    if path.is_some_and(rf_core::kept::was_unread) { now() } else { 1 }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub active: Vec<Saved>,
    #[serde(default)]
    pub history: Vec<Past>,
}

impl Store {
    /// The file's content; an empty list when there is none or it cannot be read (it is not written over then).
    pub fn load(path: &Path) -> Store {
        open_list(path, Self::merge)
    }

    /// Adds the entries of `new`, a later list.
    fn merge(&mut self, new: Store) {
        for s in new.active {
            if !self.active.iter().any(|o| o.key == s.key) {
                self.active.push(s);
            }
        }
        let old = std::mem::replace(&mut self.history, new.history);
        for h in old {
            if !self.history.contains(&h) {
                self.history.push(h);
            }
        }
        self.history.truncate(HISTORY);
    }

    pub fn save(&self, path: &Path) {
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = write_whole(path, &bytes);
        }
    }

    /// Remembers a download that ended, newest first, the oldest beyond [`HISTORY`] forgotten.
    pub fn remember(&mut self, past: Past) {
        self.history.insert(0, past);
        self.history.truncate(HISTORY);
    }

    pub fn forget(&mut self, key: u64) {
        self.active.retain(|s| s.key != key);
    }
}
