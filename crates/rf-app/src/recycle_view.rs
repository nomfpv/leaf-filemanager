//! Recycle Bin page: list deleted items, restore, empty. All shell work off the UI thread.
//! The list sorts by any column (a click on its header; again for the other direction) and
//! filters by a text typed in the search box (name or original location).
//! "Kalıcı olarak sil" removes the selected items from the bin for good (Delete or Shift+Delete, the
//! menu, the button) after a confirmation of ours; the bin's own settings open as a small dialog
//! (`recycle_settings_view`). Right click opens our menu.

use crate::t;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::format;
use leaf_sys::foldersize::{SizeBatch, SizeState};
use leaf_sys::recycle::RecycleItem;

use crate::actions::{ClearSelection, DeleteItems, DeletePermanently, ExtendNext, ExtendPrev, InvertSelection, OpenSelected, Properties, SelectAll, SelectFirst, SelectLast, SelectNext, SelectPrev, ShowContextMenu};
use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::menu_model::{Entry, MenuContext, Slot, Target, plan};
use crate::image_cache::ImageCache;
use crate::recycle_settings_view::{BinDialogEvent, BinSettingsDialog, Store};
use crate::recycle_text;
use crate::theme::{self, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Col {
    Name,
    Location,
    Deleted,
    Size,
}

/// The folder sizes being measured; stopped when dropped (the list was read again, or the page closed).
struct Measure {
    batch: Arc<SizeBatch>,
    _task: Task<()>,
}

impl Drop for Measure {
    fn drop(&mut self) {
        self.batch.cancel();
    }
}

/// The sizes of the rows added up; `None` while a folder among them has not been measured.
fn total_size<'a>(mut rows: impl Iterator<Item = &'a RecycleItem>, unmeasured: &HashSet<String>) -> Option<u64> {
    rows.try_fold(0u64, |sum, it| (!unmeasured.contains(&it.parsing_path)).then(|| sum + it.size))
}

fn size_words(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "—".to_string(), format::size)
}

pub struct RecycleView {
    items: Vec<RecycleItem>,
    /// Folders (by `parsing_path`) whose size is not known: the system's listing does not have it (Linux).
    unmeasured: HashSet<String>,
    measuring: Option<Measure>,
    /// The rows shown: indices into `items`, filtered and in sort order.
    order: Vec<usize>,
    /// Indices into `items`.
    selected: HashSet<usize>,
    /// The row a Shift+click counts from (the last row clicked plainly or with Ctrl).
    anchor: Option<usize>,
    sort: (Col, bool),
    /// The search box (made at the first draw: it needs the window).
    search: Option<Entity<InputState>>,
    _search_sub: Option<Subscription>,
    loading: bool,
    busy: bool,
    _task: Option<Task<()>>,
    /// The view takes the keyboard when it shows and whenever the folder list behind it would have it (see `take_keyboard`).
    focus: FocusHandle,
    took_focus: bool,
    /// The row the arrows are on: an index into `items`.
    cursor: Option<usize>,
    scroll: UniformListScrollHandle,
    /// The bin's epoch as of the listing shown (see [`bin_epoch`]).
    seen: u64,
    /// What the last command did, under the title; `true` = it is a problem.
    status: Option<(String, bool)>,
    /// The bin's settings dialog, while it is open.
    settings: Option<Entity<BinSettingsDialog>>,
    _settings_sub: Option<Subscription>,
    /// The shared cache of the shell's own icons: a row asks it for the picture of the item's stored copy.
    images: Entity<ImageCache>,
    _images_sub: Subscription,
    /// The page's width as last drawn (measured): the columns that do not fit are left out, the toolbar loses its words.
    width: Pixels,
}

/// The rows to show: those matching `query` (name or original location, case-insensitive), by
/// `col` (`desc` = the other way round; names break ties).
fn arrange(items: &[RecycleItem], query: &str, col: Col, desc: bool) -> Vec<usize> {
    let q = rf_core::entry::fold_case(query.trim());
    let mut v: Vec<usize> = (0..items.len())
        .filter(|&i| q.is_empty() || rf_core::entry::fold_case(&items[i].name).contains(&q) || rf_core::entry::fold_case(&items[i].original_location).contains(&q))
        .collect();
    v.sort_by(|&a, &b| {
        let (x, y) = (&items[a], &items[b]);
        let o = match col {
            Col::Name => std::cmp::Ordering::Equal,
            Col::Location => rf_core::sort::natural_cmp(&x.original_location, &y.original_location),
            Col::Deleted => x.deleted_ms.cmp(&y.deleted_ms),
            Col::Size => x.size.cmp(&y.size),
        }
        .then_with(|| rf_core::sort::natural_cmp(&x.name, &y.name));
        if desc { o.reverse() } else { o }
    });
    v
}

impl RecycleView {
    pub fn new(images: Entity<ImageCache>, cx: &mut Context<Self>) -> Self {
        // (an icon arrives later than the row: the page draws again when the cache has news)
        let _images_sub = cx.observe(&images, |_, _, cx| cx.notify());
        let mut this = Self {
            items: Vec::new(),
            unmeasured: HashSet::new(),
            measuring: None,
            order: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            // newest deleted first, as before
            sort: (Col::Deleted, true),
            search: None,
            _search_sub: None,
            loading: true,
            busy: false,
            _task: None,
            focus: cx.focus_handle(),
            took_focus: false,
            cursor: None,
            scroll: UniformListScrollHandle::new(),
            seen: 0,
            status: None,
            settings: None,
            _settings_sub: None,
            images,
            _images_sub,
            width: px(1000.),
        };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        bin_changed();
        self.read(cx);
    }

    /// Reads the bin again, keeping what is selected. It tells nobody: the page does this when somebody else changed the bin,
    /// and two Trash pages side by side would otherwise set each other off for ever.
    fn read(&mut self, cx: &mut Context<Self>) {
        self.seen = bin_epoch();
        self.loading = true;
        let listed = cx.background_spawn(async move {
            leaf_sys::shell::ensure_com();
            leaf_sys::recycle::list()
        });
        // a bin that cannot be read is said so: it is not an empty one
        let work = cx.spawn(async move |this, cx| {
            listed.await.unwrap_or_else(|e| {
                log::warn!("recycle list: {e:#}");
                let _ = this.update(cx, |v, _| v.status = Some((format!("{}: {e:#}", t!("The Trash could not be read")), true)));
                Vec::new()
            })
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let items = work.await;
            let _ = this.update(cx, |v, cx| {
                let key = |it: &RecycleItem| it.parsing_path.clone();
                let selected: HashSet<String> = v.selected.iter().filter_map(|&i| v.items.get(i)).map(key).collect();
                let cursor = v.cursor.and_then(|i| v.items.get(i)).map(key);
                v.items = items;
                // (a read tells nobody: two Trash pages would make each other read for ever; `reload` and `ended_one` tell)
                v.selected = (0..v.items.len()).filter(|&i| selected.contains(&v.items[i].parsing_path)).collect();
                v.cursor = cursor.and_then(|c| v.items.iter().position(|it| it.parsing_path == c));
                v.anchor = v.cursor;
                v.measure(cx);
                v.rearrange(cx);
                v.loading = false;
                v.busy = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Measures the folders' sizes off the UI thread, where the listing has none (Windows' has them).
    fn measure(&mut self, cx: &mut Context<Self>) {
        self.measuring = None;
        let keys: Vec<String> = self.items.iter().filter(|i| !cfg!(windows) && i.is_dir).map(|i| i.parsing_path.clone()).collect();
        self.unmeasured = keys.iter().cloned().collect();
        if keys.is_empty() {
            return;
        }
        let batch = SizeBatch::start(keys.iter().map(PathBuf::from).collect());
        let watched = batch.clone();
        let task = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            // (asked before the look at the results, so the last one is not missed)
            let finished = watched.finished();
            let there = this.update(cx, |v, cx| {
                for (n, key) in keys.iter().enumerate() {
                    let SizeState::Done(size) = watched.state(n) else { continue };
                    if v.unmeasured.remove(key)
                        && let Some(it) = v.items.iter_mut().find(|it| &it.parsing_path == key)
                    {
                        it.size = size.bytes;
                    }
                }
                if v.sort.0 == Col::Size {
                    v.rearrange(cx);
                }
                cx.notify();
            });
            if finished || there.is_err() {
                break;
            }
        });
        self.measuring = Some(Measure { batch, _task: task });
    }

    fn rearrange(&mut self, cx: &App) {
        let query = self.search.as_ref().map(|s| s.read(cx).value().to_string()).unwrap_or_default();
        self.order = arrange(&self.items, &query, self.sort.0, self.sort.1);
        // an item filtered away is not acted on
        let shown: HashSet<usize> = self.order.iter().copied().collect();
        self.selected.retain(|i| shown.contains(i));
    }

    /// A click on a column's header: sorts by it; again for the other direction (dates and
    /// sizes start with the newest / biggest).
    fn sort_by(&mut self, col: Col, cx: &mut Context<Self>) {
        self.sort = if self.sort.0 == col { (col, !self.sort.1) } else { (col, matches!(col, Col::Deleted | Col::Size)) };
        self.rearrange(cx);
        cx.notify();
    }

    fn run(&mut self, cx: &mut Context<Self>, f: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
        self.run_forgetting(Vec::new(), cx, f)
    }

    /// [`Self::run`] for what may delete `items` for good: those that are gone afterwards lose their tags (items in the Trash keep
    /// theirs for the restore).
    fn run_forgetting(&mut self, items: Vec<RecycleItem>, cx: &mut Context<Self>, f: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
        self.busy = true;
        let tagged = tagged_among(items, cx);
        let work = cx.background_spawn(async move {
            leaf_sys::shell::ensure_com();
            let done = f();
            (done, gone_now(&tagged))
        });
        cx.spawn(async move |this, cx| {
            let (done, gone) = work.await;
            let _ = cx.update(|cx| crate::tags::forget(cx, &gone));
            let _ = this.update(cx, |v, cx| {
                // (a restore or an emptying that failed looks like nothing happened unless it is said)
                if let Err(e) = done {
                    log::warn!("recycle: {e:#}");
                    v.status = Some((format!("{e:#}"), true));
                }
                v.reload(cx)
            });
        })
        .detach();
        cx.notify();
    }

    /// The keyboard of the pane comes to this page: its arrows, Enter, Escape and Ctrl+A are then the page's own.
    pub(crate) fn keyboard(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Up, Down, Home and End; `extend` with Shift.
    fn step(&mut self, by: isize, extend: bool, cx: &mut Context<Self>) {
        let at = self.cursor.and_then(|c| self.order.iter().position(|&i| i == c));
        let Some(last) = self.order.len().checked_sub(1) else { return };
        let row = match at {
            Some(at) => at.saturating_add_signed(by).min(last),
            None if by > 0 => 0,
            None => last,
        };
        let i = self.order[row];
        (self.selected, self.anchor) = rf_core::recycle_bin::click_selection(&self.order, &self.selected, self.anchor, i, false, extend);
        self.cursor = Some(i);
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Enter and Alt+Enter: what is known of the deleted item (Explorer shows its properties).
    fn details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = rf_core::recycle_bin::command_targets(&self.order, &self.selected);
        let Some(it) = rows.first().and_then(|&i| self.items.get(i)) else { return };
        let size = total_size(std::iter::once(it), &self.unmeasured);
        let text = format!(
            "{}: {}\n{}: {}\n{}: {}",
            t!("Original location"),
            it.original_location,
            t!("Date deleted"),
            format::datetime(it.deleted_ms),
            t!("Size"),
            size_words(size)
        );
        crate::prompt::notice(it.name.clone(), text, window, cx);
    }

    /// Ctrl+F on the Trash page.
    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = &self.search {
            s.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    pub(crate) fn restore_selected(&mut self, cx: &mut Context<Self>) {
        // (a second click while the first restore runs would find the items gone and report a failure)
        if self.busy || self.settings.is_some() {
            return;
        }
        // (only rows that are shown: the same rule as the deletion's)
        let items: Vec<RecycleItem> = rf_core::recycle_bin::command_targets(&self.order, &self.selected).into_iter().filter_map(|i| self.items.get(i).cloned()).collect();
        if !items.is_empty() {
            self.status = None;
            self.run(cx, move || {
                // what this restore put back can be moved to the bin again with Ctrl+Z (before, a restore left no undo record and
                // Ctrl+Z after it undid something older or nothing: first Linux tester); only that: a file that already had the
                // name of one that could not be restored is not part of it
                let (back, r) = leaf_sys::recycle::restore_reporting(&items);
                if !back.is_empty() {
                    crate::undo::push(crate::undo::UndoOp::Restored { paths: back });
                }
                r
            });
        }
    }

    fn empty_bin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.settings.is_some() {
            return;
        }
        self.status = None;
        // Windows asks the user itself (confirm = true)
        #[cfg(windows)]
        {
            let _ = window;
            self.run_forgetting(self.items.clone(), cx, || emptied(leaf_sys::recycle::empty(true)));
        }
        // Linux has no system dialog: our own, then the call that does not ask
        #[cfg(not(windows))]
        {
            let me = cx.entity().downgrade();
            confirm_empty(
                move |cx| {
                    let _ = me.update(cx, |v, cx| v.run_forgetting(v.items.clone(), cx, || emptied(leaf_sys::recycle::empty(false))));
                },
                window,
                cx,
            );
        }
    }

    /// Delete, Shift+Delete and Ctrl+D reach the page also while the search box has the keyboard (the box does not take the
    /// two last ones); typing there is not a command on the rows, so it is ignored then.
    fn delete_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // (the action is handled here either way, so that it does not travel on to the folder list behind the page)
        cx.stop_propagation();
        if self.search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window)) {
            return;
        }
        self.delete_selected(window, cx);
    }

    /// "Kalıcı olarak sil": asks (our dialog: how many items, that it cannot be undone), then deletes exactly the selected, shown items.
    pub fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.settings.is_some() {
            return;
        }
        let rows = rf_core::recycle_bin::command_targets(&self.order, &self.selected);
        if rows.is_empty() {
            return;
        }
        let mut facts = rf_core::recycle_bin::delete_facts(rows.iter().map(|&i| (self.items[i].is_dir, self.items[i].size)));
        // (no size is said rather than one that leaves a folder out)
        if total_size(rows.iter().map(|&i| &self.items[i]), &self.unmeasured).is_none() {
            facts.bytes = 0;
        }
        let name = (rows.len() == 1).then(|| self.items[rows[0]].name.clone());
        let keys: Vec<String> = rows.iter().map(|&i| rf_core::recycle_bin::key_of(&self.items[i].parsing_path)).collect();
        let me = cx.entity().downgrade();
        crate::prompt::show(
            recycle_text::delete_title(),
            Some(recycle_text::delete_message(facts, name.as_deref())),
            None,
            vec![
                crate::prompt::Button::new(t!("Delete permanently"), crate::prompt::Kind::Danger, move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| v.delete_now(keys.clone(), cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    /// The deletion itself, off the UI thread; the list is read again and the status line says what happened (counted from the
    /// bin's listing before and after, not from the shell's answer alone).
    fn delete_now(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        self.busy = true;
        self.status = None;
        let asked: Vec<RecycleItem> = self.items.iter().filter(|it| keys.contains(&rf_core::recycle_bin::key_of(&it.parsing_path))).cloned().collect();
        let tagged = tagged_among(asked, cx);
        let work = cx.background_spawn(async move {
            let report = rf_core::recycle_bin::delete_through(&leaf_sys::recycle::ShellBin, &keys);
            let gone = gone_now(&tagged);
            (report, gone)
        });
        cx.spawn(async move |this, cx| {
            let (report, gone) = work.await;
            let _ = cx.update(|cx| crate::tags::forget(cx, &gone));
            // (nothing brings it back: Ctrl+Z must not reach past this to something older)
            if report.deleted > 0 {
                crate::undo::more::push_final(t!("Delete"));
            }
            if report.error.is_some() || report.collateral > 0 {
                log::warn!("recycle delete: requested {}, deleted {}, left {}, collateral {}, error {:?}", report.requested, report.deleted, report.left, report.collateral, report.error);
            }
            let _ = this.update(cx, |v, cx| {
                v.status = Some(recycle_text::delete_status(&report));
                v.reload(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        let store: Store = std::sync::Arc::new(leaf_sys::recycle_settings::SystemBinSettings);
        let dlg = cx.new(|cx| BinSettingsDialog::new(store, window, cx));
        self._settings_sub = Some(cx.subscribe_in(&dlg, window, |this, _, ev: &BinDialogEvent, window, cx| {
            let BinDialogEvent::Closed(saved) = ev;
            this.settings = None;
            this.status = match saved {
                Some(rf_core::recycle_bin::SaveOutcome::Saved { .. }) => Some((t!("Trash settings saved").to_string(), false)),
                Some(rf_core::recycle_bin::SaveOutcome::Unchanged) => Some((t!("No settings changed").to_string(), false)),
                None => this.status.take(),
            };
            window.focus(&this.focus, cx);
            cx.notify();
        }));
        self.settings = Some(dlg);
        cx.notify();
    }

    /// Our menu: on a row, for the rows selected; on the background, the bin's own commands.
    fn context_menu(&mut self, row: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        if let Some(i) = row {
            if !self.selected.contains(&i) {
                self.selected.clear();
                self.selected.insert(i);
            }
            cx.notify();
        }
        let has_sel = !rf_core::recycle_bin::command_targets(&self.order, &self.selected).is_empty() && !self.busy;
        let me = cx.entity().downgrade();
        // the rows come from `menu_model` (the same for a row and the background: Restore and Delete wait for a selection)
        let ctx = MenuContext { target: Target::RecycleItem, ..Default::default() };
        let items = plan(&ctx)
            .into_iter()
            // (only Windows' bin has settings of its own)
            .filter(|e| cfg!(windows) || !matches!(e, Entry::Row(p) if matches!(p.slot, Slot::BinSettings)))
            .map(|e| match e {
                Entry::Separator => Item::Separator,
                // (no row of this menu is in a group)
                Entry::Group(..) => unreachable!("no group here"),
                Entry::Row(p) => {
                    let (label, ic, me) = (p.label(&ctx), MenuIcon::Lucide(p.icon), me.clone());
                    let item = match p.slot {
                        Slot::BinRestore => Item::action(label, ic, move |_, cx| {
                            let _ = me.update(cx, |v, cx| v.restore_selected(cx));
                        })
                        .enabled(has_sel),
                        Slot::BinDelete => Item::action(label, ic, move |window, cx| {
                            let _ = me.update(cx, |v, cx| v.delete_selected(window, cx));
                        })
                        .enabled(has_sel),
                        Slot::Properties => Item::action(label, ic, move |window, cx| {
                            let _ = me.update(cx, |v, cx| v.details(window, cx));
                        })
                        .enabled(has_sel),
                        _ => Item::action(label, ic, move |window, cx| {
                            let _ = me.update(cx, |v, cx| v.open_settings(window, cx));
                        }),
                    };
                    if p.hint.is_empty() { item } else { item.hint(p.hint) }
                }
            })
            .collect();
        fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }
}

/// Our question before emptying, for a system that has no dialog of its own; `go` runs on a yes.
#[cfg(not(windows))]
fn confirm_empty(go: impl Fn(&mut App) + 'static, window: &mut Window, cx: &mut App) {
    crate::prompt::show(
        t!("Empty Trash"),
        Some(t!("Every item in the Trash will be deleted for good. This cannot be undone.").to_string()),
        None,
        vec![
            crate::prompt::Button::new(t!("Empty Trash"), crate::prompt::Kind::Danger, move |_, _, cx| {
                go(cx);
                Ok(())
            }),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}

/// "Empty Trash" away from the page (the sidebar's menu): asks, then empties off the UI thread; a failure is said in `window`.
pub(crate) fn empty_from_sidebar(window: &mut Window, cx: &mut App) {
    let at = window.window_handle();
    // (Windows asks the user itself)
    #[cfg(windows)]
    empty_in_background(true, at, cx);
    #[cfg(not(windows))]
    confirm_empty(move |cx| empty_in_background(false, at, cx), window, cx);
}

fn empty_in_background(confirm: bool, at: AnyWindowHandle, cx: &mut App) {
    // (the bin is listed first: what it holds and has a tag loses it once it is gone, as after emptying on the page)
    let listed = cx.background_spawn(async move {
        leaf_sys::shell::ensure_com();
        leaf_sys::recycle::list().unwrap_or_else(|e| {
            log::warn!("recycle list: {e:#}");
            Vec::new()
        })
    });
    cx.spawn(async move |cx| {
        let items = listed.await;
        let tagged = cx.update(|cx| tagged_among(items, cx));
        let work = cx.background_spawn(async move {
            leaf_sys::shell::ensure_com();
            let done = emptied(leaf_sys::recycle::empty(confirm));
            (done, gone_now(&tagged))
        });
        let (done, gone) = work.await;
        cx.update(|cx| {
            crate::tags::forget(cx, &gone);
            bin_changed();
            cx.refresh_windows();
            if let Err(e) = done {
                log::warn!("recycle: {e:#}");
                let _ = at.update(cx, |_, window, cx| crate::prompt::notice(t!("Empty Trash"), format!("{e:#}"), window, cx));
            }
        });
    })
    .detach();
}

/// The sidebar's "Trash settings…": the Trash page that draws next opens its dialog.
static SETTINGS_WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn want_settings() {
    SETTINGS_WANTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Which columns a page of this width has room for: the width of the location column (`None` = left out) and whether the
/// date column stays; the name and the size always do.
fn columns_for(width: f32) -> (Option<f32>, bool) {
    if width >= 730. {
        (Some(260.), true)
    } else if width >= 630. {
        (Some(170.), true)
    } else if width >= 470. {
        (None, true)
    } else {
        (None, false)
    }
}

pub(crate) fn button(id: &'static str, icon: L, label: &'static str, enabled: bool, compact: bool, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .bg(p.hover)
        .when(enabled, |d| d.hover(|s| s.bg(p.pressed)).cursor_pointer())
        .when(!enabled, |d| d.opacity(0.5))
        .child(Icon::new(icon).size(px(14.)))
        .when(!compact, |d| d.child(label))
        .when(compact, |d| d.tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(label).build(w, cx)))
}

/// The kind of a row by its name, for the glyph drawn until the shell's own icon has arrived (or when it cannot be had): a folder only
/// for a real folder, otherwise the file's own kind (a zip is an archive, not a folder).
fn row_category(it: &RecycleItem) -> crate::icons::Category {
    if it.is_dir {
        return crate::icons::Category::Folder;
    }
    let ext = it.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    crate::icons::category_for_ext(&ext)
}

fn row_icon(it: &RecycleItem) -> L {
    crate::icons::icon_for(row_category(it))
}

/// The shell's own icon for an item, asked of the shared cache for the item's stored copy in the bin (`$R...`, which keeps the
/// extension, so a zip gets the zip icon). `None` while it is being made, or when the item has no stored path.
fn bin_icon(images: &Entity<ImageCache>, it: &RecycleItem, cx: &mut Context<RecycleView>) -> Option<std::sync::Arc<RenderImage>> {
    let path = std::path::Path::new(&it.parsing_path);
    let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
    let kind = if it.is_dir { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
    let entry = rf_core::Entry::new(name, kind, 0, 0, 0, 0);
    images.update(cx, |c, cx| c.icon(dir, &entry, cx))
}

impl Render for RecycleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let total = size_words(total_size(self.items.iter(), &self.unmeasured));
        let has_sel = !self.selected.is_empty();
        let search = match &self.search {
            Some(s) => s.clone(),
            None => {
                let s = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Search the bin")));
                self._search_sub = Some(cx.subscribe(&s, |this, _, ev: &InputEvent, cx| {
                    if let InputEvent::Change = ev {
                        this.rearrange(cx);
                        cx.notify();
                    }
                }));
                self.search = Some(s.clone());
                s
            }
        };
        let filtered = self.order.len() != self.items.len();
        let (loc_w, show_del) = columns_for(f32::from(self.width));
        let compact = f32::from(self.width) < 700.;
        let this = cx.entity();
        let width_probe = canvas(
            move |bounds, window, cx| {
                let changed = this.update(cx, |v, cx| {
                    let changed = v.width != bounds.size.width;
                    if changed {
                        v.width = bounds.size.width;
                        cx.notify();
                    }
                    changed
                });
                if changed {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let (sort_col, sort_desc) = self.sort;
        let col_head = |id: &'static str, label: &'static str, col: Col| {
            h_flex()
                .id(id)
                .h_full()
                .gap_1()
                .items_center()
                .cursor_pointer()
                .hover(|s| s.text_color(p.text))
                .child(label)
                .when(sort_col == col, |d| d.child(Icon::new(if sort_desc { L::ChevronDown } else { L::ChevronUp }).size(px(12.))))
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by(col, cx)))
        };
        let columns = h_flex()
            .h(px(30.))
            .mx_1p5()
            .px_3()
            .gap_2()
            .items_center()
            .text_xs()
            .text_color(p.text_secondary)
            .border_b_1()
            .border_color(p.divider)
            // (the width of a row's icon)
            .child(div().w(px(16.)).flex_shrink_0())
            .child(col_head("rb-h-name", t!("Name"), Col::Name).flex_1().min_w_0())
            .children(loc_w.map(|w| col_head("rb-h-loc", t!("Original location"), Col::Location).w(px(w)).flex_shrink_0()))
            .children(show_del.then(|| col_head("rb-h-del", t!("Date deleted"), Col::Deleted).w(px(130.)).flex_shrink_0()))
            .child(col_head("rb-h-size", t!("Size"), Col::Size).w(px(90.)).flex_shrink_0().justify_end());
        let header = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .flex_wrap()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(Icon::new(L::Trash).size(px(18.)).text_color(p.text_secondary))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(140.))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Trash")))
                    .child(div().text_xs().text_color(p.text_secondary).child(if filtered {
                        format!("{} / {} · {}", self.order.len(), crate::i18n::items(self.items.len()), total)
                    } else {
                        format!("{} · {}", crate::i18n::items(self.items.len()), total)
                    }))
                    .children(self.status.as_ref().map(|(s, problem)| {
                        div().text_xs().text_color(if *problem { p.danger } else { p.text_secondary }).child(s.clone())
                    })),
            )
            .child(
                h_flex()
                    .w(px(if compact { 150. } else { 220. }))
                    .h(px(30.))
                    .px_2()
                    .gap_1()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.hover)
                    .child(Icon::new(L::Search).size(px(14.)).text_color(p.text_secondary))
                    .child(Input::new(&search).appearance(false).cleanable(true)),
            )
            .child(
                button("rb-restore", L::Undo2, t!("Restore"), has_sel && !self.busy, compact, &p)
                    .on_click(cx.listener(|this, _, _, cx| this.restore_selected(cx))),
            )
            .child(
                button("rb-delete", L::TrashOff, t!("Delete permanently"), has_sel && !self.busy, compact, &p)
                    .on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx))),
            )
            .child(
                button("rb-empty", L::Trash, t!("Empty Trash"), !self.items.is_empty() && !self.busy, compact, &p)
                    .on_click(cx.listener(|this, _, window, cx| this.empty_bin(window, cx))),
            )
            .children(cfg!(windows).then(|| {
                button("rb-settings", L::Settings, t!("Settings"), true, compact, &p).on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx)))
            }));

        let body: AnyElement = if self.loading && self.items.is_empty() {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("Loading…")).into_any_element()
        } else if self.items.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(L::Trash).size(px(40.)).text_color(p.text_tertiary))
                .child(div().text_color(p.text_secondary).child(if self.status.as_ref().is_some_and(|s| s.1) { t!("Nothing to show") } else { t!("The Trash is empty") }))
                .into_any_element()
        } else if self.order.is_empty() {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("No matching items")).into_any_element()
        } else {
            let n = self.order.len();
            let images = self.images.clone();
            uniform_list(
                "recycle-rows",
                n,
                cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                    let p = Palette::for_window(window);
                    range
                        .filter_map(|row| this.order.get(row).copied())
                        .map(|i| {
                            let it = &this.items[i];
                            let sel = this.selected.contains(&i);
                            let shell_icon = bin_icon(&images, it, cx);
                            h_flex()
                                .id(("rb", i))
                                .w_full()
                                .h(theme::ROW_H)
                                .px_3()
                                .gap_2()
                                .items_center()
                                .rounded(theme::RADIUS_SM)
                                .text_sm()
                                .when(sel, |d| d.bg(p.selection))
                                .when(!sel, |d| d.hover(|s| s.bg(p.hover)))
                                .child(match shell_icon {
                                    Some(im) => img(im).size(px(16.)).flex_shrink_0().into_any_element(),
                                    None => Icon::new(row_icon(it)).size(px(16.)).text_color(theme::kind_color(row_category(it), p.dark)).into_any_element(),
                                })
                                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(it.name.clone()))
                                .children(loc_w.map(|w| {
                                    div()
                                        .w(px(w))
                                        .flex_shrink_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_color(p.text_secondary)
                                        .child(it.original_location.clone())
                                }))
                                .children(show_del.then(|| div().w(px(130.)).flex_shrink_0().text_color(p.text_secondary).child(format::datetime(it.deleted_ms))))
                                .child(
                                    div()
                                        .w(px(90.))
                                        .flex_shrink_0()
                                        .flex()
                                        .justify_end()
                                        .text_color(p.text_secondary)
                                        .child(size_words(total_size(std::iter::once(it), &this.unmeasured))),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                        // the page's own right click (the background menu) must not open a second menu over this one
                                        cx.stop_propagation();
                                        window.focus(&this.focus, cx);
                                        this.context_menu(Some(i), window, cx);
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                        window.focus(&this.focus, cx);
                                        // plain, Ctrl (one more or one less) and Shift (the run from the last clicked row), as in the folder list
                                        let (selected, anchor) = rf_core::recycle_bin::click_selection(&this.order, &this.selected, this.anchor, i, ev.modifiers.control, ev.modifiers.shift);
                                        (this.selected, this.anchor) = (selected, anchor);
                                        this.cursor = Some(i);
                                        cx.notify();
                                    }),
                                )
                                .into_any_element()
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .p_1p5()
            .into_any_element()
        };
        if !self.took_focus {
            // once, when the view first shows: the keys of this page are its own
            self.took_focus = true;
            window.focus(&self.focus, cx);
        }
        // (after the page took the keyboard: the dialog then has it)
        if SETTINGS_WANTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            self.open_settings(window, cx);
        }
        // deleted or restored somewhere else (Undo, the other pane): read again
        if !self.loading && !self.busy && self.seen != bin_epoch() {
            self.read(cx);
        }
        v_flex()
            .id("recycle-view")
            .relative()
            .size_full()
            .track_focus(&self.focus)
            // the folder list's own Delete / Shift+Delete bindings reach here first, because the view has the focus
            .on_action(cx.listener(|this, _: &DeleteItems, window, cx| this.delete_key(window, cx)))
            .on_action(cx.listener(|this, _: &DeletePermanently, window, cx| this.delete_key(window, cx)))
            // Ctrl+A and "invert selection": every row that is shown (what the search box hides is left alone)
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.selected = this.order.iter().copied().collect();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &InvertSelection, _, cx| {
                this.selected = rf_core::recycle_bin::inverted(&this.order, &this.selected);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, false, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, false, cx)))
            .on_action(cx.listener(|this, _: &ExtendNext, _, cx| this.step(1, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendPrev, _, cx| this.step(-1, true, cx)))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.step(isize::MIN, false, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| this.step(isize::MAX, false, cx)))
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                this.selected.clear();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| this.details(window, cx)))
            .on_action(cx.listener(|this, _: &Properties, window, cx| this.details(window, cx)))
            .on_action(cx.listener(|this, _: &ShowContextMenu, window, cx| this.context_menu(None, window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.context_menu(None, window, cx);
                }),
            )
            .child(width_probe)
            .child(header)
            .when(!self.items.is_empty(), |d| d.child(columns))
            .child(body)
            .children(self.settings.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{Col, arrange, total_size};
    use leaf_sys::recycle::RecycleItem;

    fn item(name: &str, from: &str, deleted_ms: i64, size: u64) -> RecycleItem {
        RecycleItem { name: name.into(), original_location: from.into(), deleted_ms, size, parsing_path: String::new(), is_dir: false }
    }

    #[test]
    fn a_zip_in_the_bin_is_drawn_as_an_archive_and_a_folder_as_a_folder() {
        use super::row_icon;
        use gpui_kit::assets::IconName as L;
        let mut z = item("belgeler.zip", r"C:\x", 1, 1);
        assert!(matches!(row_icon(&z), L::FileArchive));
        z.name = "foto.JPG".into();
        assert!(matches!(row_icon(&z), L::FileImage));
        z.name = "README".into();
        assert!(matches!(row_icon(&z), L::File));
        z.name = "folders".into();
        z.is_dir = true;
        assert!(matches!(row_icon(&z), L::Folder));
    }

    #[test]
    fn a_folder_not_measured_yet_leaves_the_total_unsaid() {
        let mut folder = item("fotos", "/home/a", 1, 0);
        folder.is_dir = true;
        folder.parsing_path = "/t/files/fotos".into();
        let items = [folder, item("a.txt", "/home/a", 1, 7)];
        let waiting = std::iter::once(items[0].parsing_path.clone()).collect();
        assert_eq!(total_size(items.iter(), &waiting), None);
        assert_eq!(total_size(items.iter().skip(1), &waiting), Some(7));
        assert_eq!(total_size(items.iter(), &Default::default()), Some(7));
    }

    #[test]
    fn the_list_sorts_by_a_column_and_filters_by_name_or_location() {
        let items = [item("rapor 10.pdf", r"C:\Belgeler", 300, 5), item("Rapor 2.pdf", r"D:\İş", 100, 50), item("foto.jpg", r"C:\Resimler", 200, 500)];
        assert_eq!(arrange(&items, "", Col::Deleted, true), vec![0, 2, 1]);
        assert_eq!(arrange(&items, "", Col::Size, false), vec![0, 1, 2]);
        // names the natural way: 2 before 10, whatever the case
        assert_eq!(arrange(&items, "", Col::Name, false), vec![2, 1, 0]);
        assert_eq!(arrange(&items, "", Col::Location, false), vec![0, 2, 1]);
        assert_eq!(arrange(&items, "RAPOR", Col::Name, false), vec![1, 0]);
        // (the Turkish dotted İ of the location)
        assert_eq!(arrange(&items, "iş", Col::Name, false), vec![1]);
        assert!(arrange(&items, "yok", Col::Name, false).is_empty());
    }
}

/// Bumped whenever leaf's own work may have changed the Recycle Bin (an operation ended, the page re-read the bin); the
/// sidebar's count re-asks at once when it sees a new value, the 15-second timer stays for changes from outside.
static BIN_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The path a bin item was deleted from.
fn original_path(it: &RecycleItem) -> std::path::PathBuf {
    let dir = std::path::Path::new(&it.original_location);
    // Windows names the item as Explorer shows it, without the extension where those are hidden; the file in the bin keeps it
    #[cfg(windows)]
    if let Some(ext) = std::path::Path::new(&it.parsing_path).extension().and_then(|e| e.to_str())
        && !it.name.to_lowercase().ends_with(&format!(".{}", ext.to_lowercase()))
    {
        return dir.join(format!("{}.{ext}", it.name));
    }
    dir.join(&it.name)
}

/// Those of `items` whose original path (or something below it) has a tag.
fn tagged_among(items: Vec<RecycleItem>, cx: &App) -> Vec<RecycleItem> {
    let store = &cx.global::<crate::tags::Tags>().0;
    items.into_iter().filter(|it| store.follows(&[(original_path(it), std::path::PathBuf::new())])).collect()
}

/// The original paths of `asked` that are gone for good now. Reads the bin and the disk: for a worker thread.
fn gone_now(asked: &[RecycleItem]) -> Vec<std::path::PathBuf> {
    if asked.is_empty() {
        return Vec::new();
    }
    match leaf_sys::recycle::list() {
        // (only "there is nothing" counts: a path that cannot be looked at keeps its tags)
        Ok(left) => gone_for_good(asked, &left, |p| !matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)),
        Err(e) => {
            log::warn!("recycle list: {e:#}");
            Vec::new()
        }
    }
}

/// Of the items asked to be deleted, the original paths that nothing can bring back: the item has left the bin, the bin holds no
/// other one from that path, and nothing exists there now. Pure.
fn gone_for_good(asked: &[RecycleItem], left: &[RecycleItem], exists: impl Fn(&std::path::Path) -> bool) -> Vec<std::path::PathBuf> {
    let key = |p: &std::path::Path| rf_core::pathkey::path_key(p);
    let kept: HashSet<String> = left.iter().map(|it| key(&original_path(it))).collect();
    asked
        .iter()
        .filter(|a| !left.iter().any(|l| leaf_sys::recycle::same_key(&l.parsing_path, &a.parsing_path)))
        .map(original_path)
        .filter(|p| !kept.contains(&key(p)) && !exists(p))
        .collect()
}

#[cfg(test)]
mod forget_tests {
    use std::path::Path;

    use super::{RecycleItem, gone_for_good};

    fn item(name: &str, bin: &str) -> RecycleItem {
        RecycleItem { name: name.into(), original_location: "home".into(), deleted_ms: 0, size: 0, parsing_path: bin.into(), is_dir: false }
    }

    #[test]
    fn only_what_nothing_can_bring_back_loses_its_tags() {
        let asked = [item("gone.txt", "1.txt"), item("still-there.txt", "2.txt"), item("twice.txt", "3.txt"), item("failed.txt", "4.txt")];
        // another "twice.txt" from the same folder stays in the bin, and one deletion failed
        let left = [item("twice.txt", "5.txt"), item("failed.txt", "4.txt")];
        let exists = |p: &Path| p.ends_with("still-there.txt");
        assert_eq!(gone_for_good(&asked, &left, exists), [Path::new("home").join("gone.txt")]);
    }

    #[cfg(windows)]
    #[test]
    fn a_name_shown_without_its_extension_gets_it_back() {
        assert_eq!(super::original_path(&item("report", "$R1.docx")), Path::new("home").join("report.docx"));
        assert_eq!(super::original_path(&item("Report.DOCX", "$R1.docx")), Path::new("home").join("Report.DOCX"));
        assert_eq!(super::original_path(&item("folder", "$R2")), Path::new("home").join("folder"));
    }
}

/// The end of an "Empty Trash": nothing brings it back, so Ctrl+Z must not reach past it to something older.
fn emptied<T, E>(r: Result<T, E>) -> Result<T, E> {
    if r.is_ok() {
        crate::undo::more::push_final(t!("Empty Trash"));
    }
    r
}

pub fn bin_changed() {
    BIN_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn bin_epoch() -> u64 {
    BIN_EPOCH.load(std::sync::atomic::Ordering::Relaxed)
}
