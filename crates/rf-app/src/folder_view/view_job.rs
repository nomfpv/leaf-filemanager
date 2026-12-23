//! Sorting and grouping a big folder, and taking over a changed listing of one, take longer than the UI thread has: both
//! are made on a background task from a snapshot, while the old list stays on screen and stays usable.
//!
//! Rows and entry indices mean a certain listing. A result is put in place only if nothing newer was asked for and the
//! entries it was made from are still the ones in the list; everything that holds an index (selection, cursor, anchor,
//! rename, rubber band) is carried over to the item it meant.

use super::*;

/// Up to this many entries a view is made at once: a click answers without a flash.
pub(super) const SYNC_MAX: usize = 2000;

#[derive(Default)]
pub(super) struct Jobs {
    view: Option<Task<()>>,
    swap: Option<Task<()>>,
    /// Watcher changes that came while a new listing was being made: applied after it, the latest per name.
    queued: Vec<(String, Option<Entry>)>,
    /// What the newest request and the listing's indices are numbered.
    stamp: Stamp,
    /// The view the listing thread made, when it arrived ahead of the end of the listing.
    pub listing_view: Option<View>,
    pub resort_again: bool,
}

impl Jobs {
    /// The list is about to change.
    pub fn busy(&self) -> bool {
        self.view.is_some() || self.swap.is_some()
    }

    pub fn sorting(&self) -> bool {
        self.view.is_some()
    }

    /// Another folder: nothing under way belongs to it.
    pub fn new_listing(&mut self) {
        let mut stamp = self.stamp;
        stamp.view += 1;
        stamp.list += 1;
        *self = Jobs { stamp, ..Jobs::default() };
    }
}

/// A change of the listing of the folder shown.
pub(super) enum Change {
    /// The watcher's: each changed name with what is there now.
    Patch(Vec<(String, Option<Entry>)>),
    /// Read again from the start, with the view the listing thread made of it.
    Relist(Vec<Entry>, Option<View>),
}

/// A new listing, ready to be put in place.
struct Swapped {
    entries: Arc<Vec<Entry>>,
    /// Old entry index to new (`GONE`).
    remap: Vec<u32>,
    sorted: Option<Arc<Vec<u32>>>,
    view: Option<View>,
}

type GroupOf = Box<dyn Fn(&[Entry], u32) -> (u32, String) + Send>;

impl FolderView {
    /// The groups of the keys an entry alone can't give, from a snapshot that can go to another thread.
    fn group_of(&self) -> GroupOf {
        let folders = || {
            if matches!(self.location(), Location::Shell { .. }) {
                sort_ext::Folders::Each(self.shell_items.iter().map(|c| c.fs_path.as_deref().and_then(std::path::Path::parent).unwrap_or(std::path::Path::new("")).into()).collect())
            } else if !self.parents.is_empty() {
                sort_ext::Folders::Each(self.parents.clone())
            } else if !self.remote_parents.is_empty() {
                sort_ext::Folders::Each(self.remote_parents.iter().map(|v| std::path::Path::new(v.path()).into()).collect())
            } else {
                sort_ext::Folders::Same(self.location().path().map(std::path::Path::to_path_buf).unwrap_or_default())
            }
        };
        match self.effective_group() {
            GroupBy::Tag => {
                let (tags, folders) = (self.tag_snap.clone(), folders());
                Box::new(move |es, i| es.get(i as usize).and_then(|e| tags.get(&folders.of(i as usize).join(&*e.name)).cloned()).unwrap_or((u32::MAX, "No tag".into())))
            }
            GroupBy::Property => self.props_group_snapshot(),
            GroupBy::Folder => {
                let folders = folders();
                Box::new(move |_, i| (0, folders.of(i as usize).to_string_lossy().into_owned()))
            }
            _ => Box::new(|_, _| (0, String::new())),
        }
    }

    /// Makes the view of the entries again (filter, sort or grouping changed). The newest request is the one that counts.
    pub(super) fn rebuild_visible(&mut self, cx: &mut Context<Self>) {
        self.jobs.stamp.view += 1;
        self.jobs.view = None;
        self.jobs.resort_again = false;
        let entries = self.entries.clone();
        let (filter, sort, group) = (self.filter.clone(), self.sort, self.effective_group());
        // the same entries in the same order: only the filter or grouping changed
        let cached = self.sorted_cache.as_ref().filter(|(s, g, v)| *s == sort && *g == self.entries_gen && v.len() == entries.len()).map(|c| c.2.clone());
        // (ranks for a sort by tag or path; None for every other key)
        let ranks = if cached.is_none() { self.sortx_ranks() } else { None };
        let group_of = self.group_of();
        let generation = self.entries_gen;
        let big = entries.len() > SYNC_MAX;
        let build = move || {
            let key = |i: u32| group_of(&entries, i);
            let extra: Extra = if group.needs_extra() { Some(&key) } else { None };
            match cached {
                Some(sorted) => view_from_sorted(&entries, sorted, &filter, sort, group, extra),
                None => compute_view_ranked(&entries, &filter, sort, group, extra, ranks.as_deref().map(|r| r.as_slice())),
            }
        };
        if !big {
            let view = build();
            self.install_view(view, generation);
            return;
        }
        let stamp = self.jobs.stamp;
        let work = cx.background_spawn(async move { build() });
        self.jobs.view = Some(cx.spawn(async move |this, cx| {
            let view = work.await;
            let _ = this.update(cx, |v, cx| {
                if !stamp.current(v.jobs.stamp) {
                    return;
                }
                v.jobs.view = None;
                v.install_view(view, generation);
                if std::mem::take(&mut v.jobs.resort_again) {
                    v.rebuild_visible(cx);
                }
                v.apply_reselect(cx);
                cx.notify();
            });
        }));
    }

    /// Uses a view computed elsewhere if it still matches the current entries and settings.
    pub(super) fn try_install_view(&mut self, view: Option<View>, cx: &mut Context<Self>) -> bool {
        match view {
            // (a grouping that needs the tag store or the parents was not computed off this thread)
            Some(v) if v.len == self.entries.len() && v.spec == (self.filter.clone(), self.sort, self.effective_group()) && !self.effective_group().needs_extra() => {
                // (and whatever was still being made is older than this)
                self.jobs.stamp.view += 1;
                self.jobs.view = None;
                self.install_view(v, self.entries_gen);
                cx.notify();
                true
            }
            _ => false,
        }
    }

    /// Puts a view in place. `generation`: of the entries it was made from (their sizes may have moved on since).
    fn install_view(&mut self, view: View, generation: u64) {
        // the cursor and the range anchor are rows: they go with their entry to its new row, or Enter would open whatever
        // the sort, filter or grouping put where the selected file stood
        let cursor_was = self.cursor.and_then(|c| self.visible.get(c).copied());
        let anchor_was = self.anchor.and_then(|c| self.visible.get(c).copied());
        self.sorted_cache = Some((view.spec.1, generation, view.sorted));
        self.rows = view.rows;
        self.row_of_vi = view.row_of_vi;
        self.visible = view.visible;
        self.unfolded = None;
        self.fold_groups();
        self.settle(cursor_was, anchor_was);
    }

    /// A group was folded or unfolded: the rows are edited, nothing is sorted.
    pub(super) fn refold(&mut self) {
        let cursor_was = self.cursor.and_then(|c| self.visible.get(c).copied());
        let anchor_was = self.anchor.and_then(|c| self.visible.get(c).copied());
        if let Some((visible, rows)) = self.unfolded.take() {
            self.row_of_vi = row_of_vi(&rows);
            (self.visible, self.rows) = (visible, rows);
        }
        self.fold_groups();
        self.settle(cursor_was, anchor_was);
    }

    /// Folded groups: their header stays, their items are not in the list.
    fn fold_groups(&mut self) {
        if self.collapsed.is_empty() || self.rows.is_empty() || !matches!(self.shown_mode(), ViewMode::Details | ViewMode::Grid) {
            return;
        }
        let (visible, rows) = (std::mem::take(&mut self.visible), std::mem::take(&mut self.rows));
        (self.visible, self.rows) = fold(&visible, &rows, &self.collapsed);
        self.row_of_vi = row_of_vi(&self.rows);
        self.unfolded = Some((visible, rows));
    }

    /// After the rows changed: what is selected is shown, and cursor and anchor are on their items.
    fn settle(&mut self, cursor_was: Option<u32>, anchor_was: Option<u32>) {
        if !self.selected.is_empty() {
            let mut shown = vec![false; self.entries.len()];
            for &i in &self.visible {
                if let Some(s) = shown.get_mut(i as usize) {
                    *s = true;
                }
            }
            self.selected.retain(|&i| shown.get(i as usize).copied().unwrap_or(false));
        }
        self.cursor = row_of(&self.visible, cursor_was);
        self.anchor = row_of(&self.visible, anchor_was);
        self.grid_hover = None;
        self.grid_units_for = Default::default();
        self.jobs.stamp.rows += 1;
    }

    /// Which set of rows is in place: a click on a row painted before the newest one is not taken (it would hit what
    /// stands there now).
    pub(super) fn rows_stamp(&self) -> u64 {
        self.jobs.stamp.rows
    }

    /// Takes over a changed listing of the folder shown, keeping the selection, the cursor and a rename on their items.
    pub(super) fn swap_in(&mut self, change: Change, cx: &mut Context<Self>) {
        // (the side columns' copy of this folder is old now)
        if let Some(p) = self.history.current().path() {
            self.column_cache.remove(p);
        }
        let change = match change {
            Change::Patch(found) if self.jobs.swap.is_some() => {
                let names: HashSet<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
                self.jobs.queued.retain(|(n, _)| !names.contains(n.as_str()));
                self.jobs.queued.extend(found);
                return;
            }
            // (read again from the start: newer than anything under way)
            Change::Relist(..) => {
                self.jobs.swap = None;
                self.jobs.queued.clear();
                change
            }
            change => change,
        };
        // rows an extension asked to keep painted: the entries that went are put back, as ghosts, for the time asked
        let change = if crate::ext::keeping_rows() || !self.ghosts.is_empty() {
            let (mut new, view) = match change {
                Change::Patch(found) => (patch_entries(&self.entries, found).entries, None),
                Change::Relist(new, view) => (new, view),
            };
            let kept = self.ghosts_to_keep(&new, cx);
            let view = view.filter(|_| kept.is_empty());
            new.extend(kept);
            Change::Relist(new, view)
        } else {
            change
        };
        let old = self.entries.clone();
        let (filter, sort, group) = (self.filter.clone(), self.sort, self.effective_group());
        let sorted_old = self.sorted_cache.as_ref().filter(|(s, g, v)| *s == sort && *g == self.entries_gen && v.len() == old.len()).map(|c| c.2.clone());
        // (a sort by tag keeps the ranks of the changed files, so that a modified tagged file stays where it was)
        let old_ranks = self.sortx_fresh_ranks();
        let big = old.len() > SYNC_MAX || matches!(&change, Change::Relist(new, _) if new.len() > SYNC_MAX);
        let build = move || {
            let (entries, remap, sorted, view) = match change {
                Change::Patch(found) => {
                    let Patched { entries, remap, kept } = patch_entries(&old, found);
                    let sorted = sorted_old.and_then(|s| {
                        if sort.key.needs_ranks() {
                            // a sort by tag or path: the order is patched from the ranks of the old entries (the new
                            // ones come in by their rank); new ranks are made right after
                            old_ranks.map(|r| patch_ranks(&sort, &old, &entries, kept, &s, &remap, &r))
                        } else {
                            Some(patch_order(&sort, &entries, kept, &s, &remap))
                        }
                    });
                    (entries, remap, sorted.map(Arc::new), None)
                }
                Change::Relist(entries, view) => {
                    let remap = remap_by_name(&old, &entries);
                    let view = view.filter(|v: &View| v.len == entries.len() && v.spec == (filter.clone(), sort, group));
                    (entries, remap, None, view)
                }
            };
            // (a grouping by tag, folder or property is made after, from the view's own data)
            let view = view.or_else(|| {
                if group.needs_extra() {
                    None
                } else if let Some(s) = &sorted {
                    Some(view_from_sorted(&entries, s.clone(), &filter, sort, group, None))
                } else {
                    (!sort.key.needs_ranks()).then(|| compute_view(&entries, &filter, sort, group, None))
                }
            });
            Swapped { entries: Arc::new(entries), remap, sorted, view }
        };
        if !big {
            let swapped = build();
            self.install_swap(swapped, cx);
            return;
        }
        let list = self.jobs.stamp.list;
        let work = cx.background_spawn(async move { build() });
        self.jobs.swap = Some(cx.spawn(async move |this, cx| {
            let swapped = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.jobs.stamp.list != list {
                    return;
                }
                v.jobs.swap = None;
                v.install_swap(swapped, cx);
            });
        }));
    }

    /// Puts new rows in place in a list of several folders (see `virtual_rows`).
    pub(super) fn install_rows(&mut self, rows: super::virtual_rows::Rows, cx: &mut Context<Self>) {
        self.soft_started = Instant::now();
        self.parents = rows.parents;
        self.install_swap(Swapped { entries: Arc::new(rows.entries), remap: rows.remap, sorted: None, view: None }, cx);
    }

    fn install_swap(&mut self, new: Swapped, cx: &mut Context<Self>) {
        let (was_selected, applying) = (self.selected.len(), Instant::now());
        let view = new.view.filter(|v| v.spec == (self.filter.clone(), self.sort, self.effective_group()));
        // (a grouping by a property keeps its groups until the new ones are made)
        self.props_before_swap();
        if new.sorted.is_none() {
            self.sortx_before_swap();
        }
        self.after_delete_check();
        let remap = new.remap;
        let to_new = |i: u32| remap.get(i as usize).copied().filter(|&j| j != GONE);
        let old_cursor = self.cursor;
        let cursor_was = self.cursor.and_then(|c| self.visible.get(c).copied()).and_then(to_new);
        let anchor_was = self.anchor.and_then(|c| self.visible.get(c).copied()).and_then(to_new);
        if !self.selected.is_empty() {
            self.selected = self.selected.iter().copied().filter_map(to_new).collect::<HashSet<u32>>().into();
        }
        if let Some(m) = self.marquee.as_mut() {
            m.base = m.base.iter().copied().filter_map(to_new).collect();
        }
        if let Some(i) = self.renaming.as_ref().map(|r| r.0) {
            match to_new(i) {
                Some(j) => {
                    if let Some(r) = self.renaming.as_mut() {
                        r.0 = j
                    }
                }
                None => {
                    self.renaming = None;
                    self._rename_sub = None;
                }
            }
        }
        self.hover_pick = None;
        self.slow_click = None;
        self.drag_origin = None;
        // until its view is in, the old rows stand for the same items in the new listing
        if view.is_none() {
            let (visible, rows) = keep_rows(&self.visible, &self.rows, &remap);
            self.row_of_vi = row_of_vi(&rows);
            (self.visible, self.rows) = (visible, rows);
        }
        self.unfolded = None;
        self.entries = new.entries;
        self.entries_gen += 1;
        // (what was being made from the old entries is of no use now)
        self.jobs.stamp.list += 1;
        self.jobs.stamp.view += 1;
        self.jobs.view = None;
        self.refresh_overlays_soon(cx);
        if let Some(s) = new.sorted {
            self.sorted_cache = Some((self.sort, self.entries_gen, s));
        }
        match view {
            Some(v) => {
                // (the rows still held are indices of the old listing: nothing is read from them on the way)
                self.visible.clear();
                self.cursor = None;
                self.anchor = None;
                self.sorted_cache = Some((v.spec.1, self.entries_gen, v.sorted));
                (self.visible, self.rows, self.row_of_vi) = (v.visible, v.rows, v.row_of_vi);
                self.fold_groups();
                self.settle(cursor_was, anchor_was);
            }
            None => {
                self.settle(cursor_was, anchor_was);
                self.rebuild_visible(cx);
            }
        }
        // the cursor's file renamed or deleted in the background: keep the place, not lose it
        if self.cursor.is_none() && !self.visible.is_empty() {
            self.cursor = old_cursor.map(|c| c.min(self.visible.len() - 1));
        }
        // measured folder sizes go back into the fresh entries
        self.resort_for_sizes(cx);
        if trace_live() {
            log::info!(
                "live: update of {} entries, relisted in {} ms, applied in {} ms; selected {} of {}, cursor {:?}",
                self.entries.len(),
                self.soft_started.elapsed().as_millis(),
                applying.elapsed().as_millis(),
                self.selected.len(),
                was_selected,
                self.cursor
            );
        }
        self.apply_reselect(cx);
        // a sort or grouping by a property column is made again for the new entries
        self.props_entries_changed(cx);
        self.sortx_ensure(cx);
        self.refresh_ignored(cx);
        cx.notify();
        let queued = std::mem::take(&mut self.jobs.queued);
        if !queued.is_empty() {
            self.apply_patch(queued, cx);
        }
    }
}
