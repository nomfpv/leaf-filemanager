//! Searching below a folder on a server (`Location::RemoteSearch`): the hits stream in with the folder each is in, and act as
//! items on the server do. The work is in `leaf_remote::walk`; leaving the page sets the pane's cancel flag, which stops the
//! search there too.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use leaf_remote::walk;
use rf_core::Entry;
use rf_core::vpath::VPath;

use crate::t;

/// Runs the search on the calling (worker) thread; `on_hits` gets entries and, one each, the folder each is in. `Ok`: how many
/// were found, and whether the search stopped at a limit. `Err`: the pane's text.
pub fn run(root: &VPath, query: &str, include_hidden: bool, cancel: &Arc<AtomicBool>, on_hits: &mut dyn FnMut(Vec<Entry>, Vec<VPath>)) -> Result<(usize, bool), String> {
    let Some(wanted) = walk::Wanted::new(query, include_hidden) else {
        return Err(t!("On a server, only names are searched (with kind: and modified:). Contents and tags are not.").to_string());
    };
    let mut found = 0usize;
    let cancelled = || cancel.load(Ordering::Relaxed);
    let r = walk::search(root, &wanted, &cancelled, &mut |hits| {
        found += hits.len();
        let (entries, dirs) = hits.into_iter().map(|h| (h.entry, h.dir)).unzip();
        on_hits(entries, dirs);
    });
    match r {
        Ok(w) => {
            if w.unreadable > 0 {
                log::info!("search: some folders below the searched one could not be read");
            }
            Ok((found, w.limited))
        }
        Err(leaf_vfs::FsError::Cancelled) => Err("Cancelled".into()),
        Err(e) => Err(crate::i18n::td(&e.to_string())),
    }
}

/// The folder of a hit as the list shows it: below the folder searched, or `.` for that folder itself.
pub fn shown_folder(root: &VPath, dir: &VPath) -> String {
    let below = dir.path().strip_prefix(root.path()).map_or(dir.path(), |r| r.trim_start_matches('/'));
    if below.is_empty() { ".".into() } else { below.to_string() }
}

/// Rows of a server search after leaf changed some of the items there: `now` says where each touched item is (`None`: gone).
/// The result: for each old row, its new index (`u32::MAX`: it leaves).
pub fn patch_rows(entries: &[Entry], dirs: &[VPath], touched: &[(VPath, Option<VPath>)]) -> (Vec<Entry>, Vec<VPath>, Vec<u32>) {
    let (mut es, mut ds, mut remap) = (Vec::with_capacity(entries.len()), Vec::with_capacity(entries.len()), Vec::with_capacity(entries.len()));
    for (e, dir) in entries.iter().zip(dirs) {
        let was = dir.join(&e.name);
        // the item itself, or a folder above it
        let hit = touched.iter().find(|(from, _)| was.starts_with(from));
        let now = match hit {
            None => Some(was.clone()),
            Some((from, to)) => to.as_ref().map(|to| {
                let rest = was.path().strip_prefix(from.path()).unwrap_or_default().trim_start_matches('/');
                if rest.is_empty() { to.clone() } else { to.join(rest) }
            }),
        };
        let Some((now, parent)) = now.and_then(|n| n.parent().map(|p| (n, p))) else {
            remap.push(u32::MAX);
            continue;
        };
        remap.push(es.len() as u32);
        let mut e = e.clone();
        if now.name() != &*e.name {
            let mut renamed = Entry::new(now.name(), e.kind, e.size, e.modified_ms, e.created_ms, e.attrs);
            renamed.link = e.link;
            e = renamed;
        }
        es.push(e);
        ds.push(parent);
    }
    (es, ds, remap)
}
