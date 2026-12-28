//! Folders that open in the Details list itself, with what is in them indented under them (setting `details_tree`, off by default).
//!
//! The items of the opened folders stand in `entries` after the folder's own, each with its folder in `parents`, as search results
//! have theirs: everything that goes by an item's path (opening, dragging, copying, deleting, tags, sizes) needs nothing new. Only the
//! order of the rows is made here ([`arrange`]), when a view is put in place.
//!
//! What goes by an item's NAME in the open folder (the watcher's patches, a selection kept over a reload) must not meet the items of
//! other folders. So the opened folders are taken out before such a change and put back after it: [`FolderView::tree_unmount`] and
//! [`FolderView::tree_mount`].

use super::*;

/// Indent of each level, in px.
const INDENT: f32 = 16.;
/// The room of the arrow before the icon; a file has it too, so that the names of one level stand under each other.
const ARROW: f32 = 16.;
/// The parent of an item of the open folder itself.
const NO_PARENT: u32 = u32::MAX;

/// An opened folder.
#[derive(Default)]
struct Branch {
    entries: Option<Vec<Entry>>,
    failed: bool,
    /// Being listed now; `again`: it changed meanwhile.
    reading: bool,
    again: bool,
    /// Has to be listed again (F5).
    stale: bool,
    watch: Option<rf_win::watch::DirWatch>,
}

#[derive(Default)]
pub(super) struct TreeRows {
    /// The folders that are open. Kept when the tab goes elsewhere: they are open again after Back.
    open: HashSet<PathBuf>,
    branches: HashMap<PathBuf, Branch>,
    /// How many of `entries` are the open folder's own, while the tree is in the list.
    roots: Option<usize>,
    /// The entry each item after those stands under, and how deep.
    up: Vec<u32>,
    depth: Vec<u16>,
    /// An answer for a folder of an earlier listing is thrown away.
    serial: u64,
    /// An item renamed in an opened folder: selected once it is listed under its new name.
    expect: Option<PathBuf>,
    changes: Option<mpsc::UnboundedSender<PathBuf>>,
    _pump: Option<Task<()>>,
}

/// What pointed at items of opened folders while those are out of the list.
#[derive(Default)]
pub(super) struct Kept {
    selected: HashSet<PathBuf>,
    cursor: Option<PathBuf>,
    anchor: Option<PathBuf>,
    renaming: Option<(PathBuf, RenameInput)>,
    /// A name was waiting to be selected: if it was found meanwhile, that is the selection now.
    waiting: bool,
}

/// Lists a folder (off the UI thread).
fn read(dir: &Path) -> Option<Vec<Entry>> {
    let mut out = Vec::new();
    rf_win::list_dir(dir, 4096, &|| false, &mut |batch| out.extend(batch)).ok()?;
    Some(out)
}

fn same_listing(a: &[Entry], b: &[Entry]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            // (a folder's size is the measured one once it is known)
            a.name == b.name && a.kind == b.kind && a.modified_ms == b.modified_ms && a.attrs == b.attrs && (a.size == b.size || a.is_dir()) && a.link == b.link && a.cloud == b.cloud && a.label == b.label
        })
}

/// Puts the rows of a view in the tree's order: under each folder what is in it, in the sort's order. `up` is the entry each item
/// after the first `roots` stands under.
///
/// A folder that the filter leaves out is shown all the same when something in it is found, unless `may_show` says no (a hidden
/// folder). In groups it is the open folder's own items that are grouped and counted, and what is in them follows them: `regroup`
/// makes the groups of the items it is given, as the view's own were made before such a folder was back among them.
fn arrange(view: &mut View, roots: usize, up: &[u32], may_show: impl Fn(u32) -> bool, regroup: impl Fn(&dyn Fn(u32) -> bool) -> View) {
    let parent = |i: u32| (i as usize).checked_sub(roots).map_or(NO_PARENT, |n| up[n]);
    let mut shown = vec![false; view.len];
    for &i in &view.visible {
        shown[i as usize] = true;
    }
    for &i in &view.visible {
        let mut at = parent(i);
        while at != NO_PARENT && !shown[at as usize] && may_show(at) {
            shown[at as usize] = true;
            at = parent(at);
        }
    }
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut tops = Vec::new();
    for &i in view.sorted.iter().filter(|&&i| shown[i as usize]) {
        match parent(i) {
            NO_PARENT => tops.push(i),
            p => kids.entry(p).or_default().push(i),
        }
    }
    let mut out = Vec::with_capacity(view.visible.len());
    let put = |top: u32, out: &mut Vec<u32>| {
        let mut stack = vec![top];
        while let Some(i) = stack.pop() {
            out.push(i);
            if let Some(k) = kids.get(&i) {
                stack.extend(k.iter().rev());
            }
        }
    };
    if view.rows.is_empty() {
        for i in tops {
            put(i, &mut out);
        }
    } else {
        let mut groups: Vec<(SharedString, Vec<u32>)> = Vec::new();
        let own = regroup(&|i| parent(i) == NO_PARENT && shown[i as usize]);
        for r in &own.rows {
            match r {
                Row::Header(label, _) => groups.push((label.clone(), Vec::new())),
                Row::Item(vi) => {
                    if let Some((_, items)) = groups.last_mut() {
                        items.push(own.visible[*vi]);
                    }
                }
            }
        }
        let (mut rows, mut row_of_vi) = (Vec::new(), Vec::new());
        for (label, items) in groups {
            rows.push(Row::Header(label, items.len()));
            for i in items {
                let from = out.len();
                put(i, &mut out);
                for vi in from..out.len() {
                    row_of_vi.push(rows.len());
                    rows.push(Row::Item(vi));
                }
            }
        }
        view.rows = rows;
        view.row_of_vi = row_of_vi;
    }
    view.visible = out;
}

/// `items` without those that lie inside a folder that is one of them too: a delete or a move of the folder takes them with it.
fn outermost(items: Vec<u32>, parent: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let all: HashSet<u32> = items.iter().copied().collect();
    items.into_iter().filter(|&i| !std::iter::successors(parent(i), |&p| parent(p)).any(|p| all.contains(&p))).collect()
}

impl FolderView {
    /// Whether folders open in the list here: with the setting on, in the Details list of a real folder. Not in an Open/Save window,
    /// nor while two panes are compared (that goes by the names in the two folders).
    pub(super) fn tree_on(&self, cx: &App) -> bool {
        cx.global::<crate::settings::Settings>().details_tree
            && self.view_mode == ViewMode::Details
            && !self.picking
            && self.compare.is_none()
            && self.location().cloud_address().is_none()
            && matches!(self.location(), Location::Path(p)
                if !rf_win::ftp::is_remote(p) && rf_win::network::server_root(p).is_none() && !crate::nav_touch::may_hold_archive(p))
    }

    /// Whether entry `ei` is in an opened folder rather than in the open one itself.
    pub(crate) fn tree_child(&self, ei: u32) -> bool {
        self.tree.roots.is_some_and(|n| ei as usize >= n)
    }

    /// The entries for a job that finds each file from the open folder: what is in an opened folder goes by its path from here.
    pub(super) fn tree_entries_from_here(&self) -> Arc<Vec<Entry>> {
        let (Some(n), false, Some(here)) = (self.tree.roots, self.tree.up.is_empty(), self.location().path()) else { return self.entries.clone() };
        let mut all = (*self.entries).clone();
        for (e, dir) in all.iter_mut().zip(&self.parents).skip(n) {
            if let Ok(from_here) = dir.strip_prefix(here) {
                e.name = from_here.join(&*e.name).to_string_lossy().into();
            }
        }
        Arc::new(all)
    }

    /// The entries of the open folder itself.
    pub(super) fn own_entries(&self) -> &[Entry] {
        &self.entries[..self.tree.roots.unwrap_or(self.entries.len()).min(self.entries.len())]
    }

    fn tree_parent(&self, ei: u32) -> Option<u32> {
        let n = (ei as usize).checked_sub(self.tree.roots?)?;
        self.tree.up.get(n).copied().filter(|&p| p != NO_PARENT)
    }

    pub(super) fn tree_level(&self, ei: u32) -> u16 {
        self.tree.roots.and_then(|n| (ei as usize).checked_sub(n)).and_then(|n| self.tree.depth.get(n)).copied().unwrap_or(0)
    }

    /// How far the icon of entry `ei` stands to the right of where it does without the tree.
    pub(super) fn tree_room(&self, ei: u32) -> f32 {
        if self.tree.roots.is_some() { f32::from(self.tree_level(ei)) * INDENT + ARROW } else { 0. }
    }

    /// The same with the gap the row puts after it: what a row's fixed parts are wider by.
    pub(super) fn tree_chrome(&self, ei: u32, cx: &App) -> f32 {
        let gap = if cx.global::<crate::settings::Settings>().windows_file_explorer_theme { 6. } else { 8. };
        if self.tree.roots.is_some() { self.tree_room(ei) + gap } else { 0. }
    }

    pub(super) fn tree_shown(&self) -> bool {
        self.tree.roots.is_some()
    }

    /// A view about to be put in place gets the tree's order ([`arrange`]). `extra`: what it was grouped with.
    pub(super) fn tree_arrange(&self, view: &mut View, extra: Extra) {
        let Some(roots) = self.tree.roots.filter(|_| !self.tree.up.is_empty() && view.len == self.entries.len()) else { return };
        // (without what is typed and picked: only whether hidden items are shown)
        let shows = Filter { query: String::new(), picks: Default::default(), ..self.filter.clone() };
        let sorted = view.sorted.clone();
        let regroup = |keep: &dyn Fn(u32) -> bool| view_of_kept(&self.entries, sorted.clone(), Some(keep), &shows, self.sort, self.sort_then, self.group, extra);
        arrange(view, roots, &self.tree.up, |i| shows.accepts(&self.entries[i as usize]), regroup);
    }

    fn tree_path(&self, ei: u32) -> Option<PathBuf> {
        Some(self.parent_of(ei)?.join(&*self.entries.get(ei as usize)?.name))
    }

    pub(super) fn tree_is_open(&self, ei: u32) -> bool {
        self.tree.roots.is_some() && !self.tree.open.is_empty() && self.entries[ei as usize].is_dir() && self.tree_path(ei).is_some_and(|p| self.tree.open.contains(&p))
    }

    /// Whether what is in the opened folder `ei` could not be listed.
    pub(super) fn tree_failed(&self, ei: u32) -> bool {
        !self.tree.branches.is_empty() && self.tree_path(ei).and_then(|p| self.tree.branches.get(&p)).is_some_and(|b| b.failed)
    }

    /// The items a command acts on without those that go with a folder that is one of them.
    pub(super) fn tree_outermost(&self, items: Vec<u32>) -> Vec<u32> {
        if self.tree.up.is_empty() { items } else { outermost(items, |i| self.tree_parent(i)) }
    }

    /// The one opened folder all the selected items are in, when they are not in the open folder itself.
    pub(crate) fn tree_selection_dir(&self) -> Option<PathBuf> {
        let items = self.acted_on();
        let first = *items.first().filter(|&&i| self.tree_child(i))?;
        let dir = self.parent_of(first)?;
        items.iter().all(|&i| self.parent_of(i) == Some(dir)).then(|| dir.to_path_buf())
    }

    /// Whether an item in an opened folder is selected.
    pub(crate) fn tree_child_selected(&self) -> bool {
        self.selected.iter().any(|&i| self.tree_child(i))
    }

    /// An item in an opened folder is being renamed to `to`.
    pub(crate) fn tree_expect(&mut self, to: Option<PathBuf>) {
        self.tree.expect = to;
    }

    /// The tree is no longer that of the list (another folder is being listed). The folders stay open for the way back.
    pub(super) fn tree_forget(&mut self) {
        self.tree.serial += 1;
        self.tree.branches.clear();
        self.tree.roots = None;
        self.tree.up.clear();
        self.tree.depth.clear();
        self.tree.expect = None;
    }

    /// Puts the tree in the list or takes it out, as the setting and the layout ask now (at every paint).
    pub(super) fn tree_sync(&mut self, cx: &mut Context<Self>) {
        let on = !self.loading && self.error.is_none() && self.tree_on(cx);
        if on && self.tree.roots.is_none() {
            self.tree_mount(Kept::default(), cx);
        } else if !on && self.tree.roots.is_some() {
            self.tree_unmount();
            self.tree_forget();
            self.rebuild_visible();
        }
    }

    /// Takes the items of the opened folders out of the list. `None`: there is no tree in it.
    pub(super) fn tree_unmount(&mut self) -> Option<Kept> {
        let n = self.tree.roots?;
        let mut kept = Kept { waiting: self.reselect.is_some() || self.reselect_many.is_some(), ..Default::default() };
        if self.entries.len() > n {
            let child = |v: &Self, vi: Option<usize>| vi.and_then(|c| v.visible.get(c)).copied().filter(|&i| v.tree_child(i)).and_then(|i| v.tree_path(i));
            kept.cursor = child(self, self.cursor);
            kept.anchor = child(self, self.anchor);
            kept.selected = self.selected.iter().filter(|&&i| self.tree_child(i)).filter_map(|&i| self.tree_path(i)).collect();
            self.selected.retain(|&i| (i as usize) < n);
            if let Some((ei, input)) = self.renaming.take() {
                match self.tree_child(ei).then(|| self.tree_path(ei)).flatten() {
                    Some(p) => kept.renaming = Some((p, input)),
                    None => self.renaming = Some((ei, input)),
                }
            }
            // (these hold entry numbers for a moment: a number may be another item's afterwards)
            self.slow_click = None;
            self.hover_pick = None;
            self.marquee = None;
            Arc::make_mut(&mut self.entries).truncate(n);
            self.parents.clear();
            // the open folder's own items keep their order: nothing is sorted again
            match self.sorted_cache.take() {
                Some((sort, generation, s)) if generation == self.entries_gen => {
                    self.entries_gen += 1;
                    let own: Vec<u32> = s.iter().copied().filter(|&i| (i as usize) < n).collect();
                    self.sorted_cache = Some((sort, self.entries_gen, Arc::new(own)));
                }
                _ => self.entries_gen += 1,
            }
        }
        self.tree.roots = None;
        self.tree.up.clear();
        self.tree.depth.clear();
        self.rebuild_visible();
        Some(kept)
    }

    /// Puts what is in the opened folders into the list (after the open folder's own entries) and lists those not listed yet.
    pub(super) fn tree_mount(&mut self, mut kept: Kept, cx: &mut Context<Self>) {
        if !self.tree_on(cx) {
            self.tree_forget();
            return;
        }
        let Some(here) = self.location().path().map(Path::to_path_buf) else { return };
        let n = self.entries.len();
        // the names of the open folders by the folder they are in
        let mut open: HashMap<&Path, HashSet<&str>> = HashMap::new();
        for p in &self.tree.open {
            if let (Some(dir), Some(name)) = (p.parent(), p.file_name().and_then(|n| n.to_str())) {
                open.entry(dir).or_default().insert(name);
            }
        }
        let (mut more, mut parents, mut up, mut depth) = (Vec::<Entry>::new(), Vec::<Arc<Path>>::new(), Vec::new(), Vec::new());
        let (mut reached, mut unread) = (HashSet::new(), Vec::new());
        let mut level = vec![(here.clone(), 0..n, 0u16)];
        while let Some((dir, items, deep)) = level.pop() {
            let Some(names) = open.get(dir.as_path()) else { continue };
            for i in items {
                let e = if i < n { &self.entries[i] } else { &more[i - n] };
                if !e.is_dir() || !names.contains(&*e.name) {
                    continue;
                }
                let path = dir.join(&*e.name);
                let branch = self.tree.branches.get(&path);
                if branch.is_none_or(|b| b.stale) {
                    unread.push(path.clone());
                }
                if let Some(es) = branch.and_then(|b| b.entries.as_ref()) {
                    let from = n + more.len();
                    let parent: Arc<Path> = path.as_path().into();
                    more.extend(es.iter().cloned());
                    parents.extend(std::iter::repeat_n(parent, es.len()));
                    up.extend(std::iter::repeat_n(i as u32, es.len()));
                    depth.extend(std::iter::repeat_n(deep + 1, es.len()));
                    level.push((path.clone(), from..n + more.len(), deep + 1));
                }
                reached.insert(path);
            }
        }
        // (a folder that is gone, or in one that was closed, is watched no more)
        self.tree.branches.retain(|p, _| reached.contains(p));
        self.tree.roots = Some(n);
        if !more.is_empty() {
            let own = self.sorted_cache.take().filter(|(sort, generation, s)| *sort == self.sort && *generation == self.entries_gen && s.len() == n);
            Arc::make_mut(&mut self.entries).extend(more);
            let root: Arc<Path> = here.as_path().into();
            self.parents = std::iter::repeat_n(root, n).chain(parents).collect();
            self.tree.up = up;
            self.tree.depth = depth;
            self.entries_gen += 1;
            self.apply_dir_sizes(cx.global::<crate::settings::Settings>().folder_size_on_disk);
            // Only the order inside each folder counts (`arrange`), so the new items are sorted by themselves and come after the open
            // folder's own. (By tag or path the ranks come a moment later, `sortx_ensure`: by name until then.)
            if let Some((sort, _, own)) = own {
                let mut order: Vec<u32> = (n as u32..self.entries.len() as u32).collect();
                let by = if sort.key.needs_ranks() { SortSpec { key: SortKey::Name, ..sort } } else { sort };
                by.sort_indices_then(&self.sort_then, &self.entries, &mut order);
                let all = own.iter().copied().chain(order).collect();
                self.sorted_cache = Some((sort, self.entries_gen, Arc::new(all)));
            }
            self.rebuild_visible();
        }
        // what was selected in the opened folders is again, unless a name that was waited for has come and is the selection now
        if kept.waiting && self.reselect.is_none() && self.reselect_many.is_none() {
            kept.selected.clear();
            kept.cursor = None;
            kept.anchor = None;
        }
        let had_renaming = kept.renaming.is_some();
        let expect = self.tree.expect.take();
        let mut expected = None;
        let (mut cursor, mut anchor) = (None, None);
        for i in n as u32..self.entries.len() as u32 {
            if kept.selected.is_empty() && kept.cursor.is_none() && kept.renaming.is_none() && expect.is_none() {
                break;
            }
            let Some(p) = self.tree_path(i) else { continue };
            if kept.selected.contains(&p) {
                self.selected.insert(i);
            }
            if kept.cursor.as_ref() == Some(&p) {
                cursor = Some(i);
            }
            if kept.anchor.as_ref() == Some(&p) {
                anchor = Some(i);
            }
            if expect.as_ref() == Some(&p) {
                expected = Some(i);
            }
            if kept.renaming.as_ref().is_some_and(|(r, _)| *r == p) {
                self.renaming = kept.renaming.take().map(|(_, input)| (i, input));
            }
        }
        if had_renaming && self.renaming.is_none() {
            // (the item whose name was being typed is gone)
            self._rename_sub = None;
        }
        retain_visible_selection(&mut self.selected, &self.visible);
        let place = |v: &Self, ei: Option<u32>| ei.and_then(|ei| v.visible.iter().position(|&i| i == ei));
        self.cursor = place(self, cursor).or(self.cursor);
        self.anchor = place(self, anchor).or(self.anchor);
        self.bump_selection();
        match (expected, expect) {
            // (not when the user has gone on to another item meanwhile)
            (Some(ei), _) if self.selected.is_empty() && self.renaming.is_none() => {
                if let Some(vi) = place(self, Some(ei)) {
                    self.select_only(vi);
                }
            }
            (None, waiting) => self.tree.expect = waiting,
            _ => {}
        }
        for dir in unread {
            self.tree_read(dir, cx);
        }
        self.props_entries_changed(cx);
        self.sortx_ensure(cx);
        cx.notify();
    }

    /// The opened folders changed: the list is made again, and the row at its top stays where it is.
    fn tree_remount(&mut self, cx: &mut Context<Self>) {
        let y = -self.scroll.0.borrow().base_handle.offset().y;
        let rh = self.row_h();
        let first = (y / rh).floor().max(0.) as usize;
        let top = (y > px(0.5) && !self.grouped()).then(|| self.visible.get(first).and_then(|&ei| self.tree_path(ei))).flatten();
        let Some(kept) = self.tree_unmount() else { return };
        self.tree_mount(kept, cx);
        if let Some(top) = top
            && let Some(ei) = self.visible.iter().copied().find(|&ei| self.parent_of(ei) == top.parent() && self.tree_path(ei).as_ref() == Some(&top))
        {
            self.put_row_at(ei, rh * first as f32 - y);
        }
    }

    /// Every opened folder is to be listed again (F5).
    pub(super) fn tree_stale(&mut self) {
        self.tree.branches.values_mut().for_each(|b| b.stale = true);
    }

    /// Lists an opened folder and, the first time, starts to watch it: before the listing, so that no change falls between the two.
    fn tree_read(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let changes = self.tree_changes(cx);
        let branch = self.tree.branches.entry(dir.clone()).or_default();
        branch.stale = false;
        if branch.reading {
            branch.again = true;
            return;
        }
        branch.reading = true;
        let watched = branch.watch.is_some();
        let serial = self.tree.serial;
        let at = dir.clone();
        let work = cx.background_spawn(async move {
            let watch = (!watched)
                .then(|| {
                    let changed = at.clone();
                    rf_win::watch::watch_dir_changes(&at, Duration::from_millis(300), move |_| {
                        let _ = changes.unbounded_send(changed.clone());
                    })
                    .map_err(|e| log::warn!("details tree: {at:?} is not watched: {e}"))
                    .ok()
                })
                .flatten();
            (watch, read(&at))
        });
        cx.spawn(async move |this, cx| {
            let (watch, found) = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.tree.serial != serial {
                    return;
                }
                // (closed meanwhile)
                let Some(b) = v.tree.branches.get_mut(&dir) else { return };
                b.reading = false;
                if watch.is_some() {
                    b.watch = watch;
                }
                let failed = found.is_none();
                let found = found.unwrap_or_default();
                let same = b.failed == failed && b.entries.as_ref().is_some_and(|old| same_listing(old, &found));
                b.failed = failed;
                b.entries = Some(found);
                let again = std::mem::take(&mut b.again);
                if !same {
                    v.tree_remount(cx);
                }
                if again && v.tree.branches.contains_key(&dir) {
                    v.tree_read(dir, cx);
                }
            });
        })
        .detach();
    }

    /// Where the watchers of the opened folders say what changed.
    fn tree_changes(&mut self, cx: &mut Context<Self>) -> mpsc::UnboundedSender<PathBuf> {
        if let Some(tx) = &self.tree.changes {
            return tx.clone();
        }
        let (tx, mut rx) = mpsc::unbounded::<PathBuf>();
        self.tree.changes = Some(tx.clone());
        self.tree._pump = Some(cx.spawn(async move |this, cx| {
            while let Some(dir) = rx.next().await {
                let told = this.update(cx, |v, cx| {
                    if v.tree.branches.contains_key(&dir) {
                        v.tree_read(dir, cx);
                    }
                });
                if told.is_err() {
                    break;
                }
            }
        }));
        tx
    }

    /// An operation of ours is over: the opened folders it changed are listed again where no notice of that can be relied on (as
    /// `reread_touched` does for the open folder).
    pub(super) fn tree_touched(&mut self, touched: &rf_core::touched::Touched, cx: &mut Context<Self>) {
        let dirs: Vec<PathBuf> = self
            .tree
            .branches
            .iter()
            .filter(|(dir, b)| touched.changed(dir).is_some_and(|remote| remote || b.watch.is_none()))
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in dirs {
            self.tree_read(dir, cx);
        }
    }

    /// Folders are about to be renamed, moved or deleted: those `goes` says yes to are closed, as their watchers hold them (issue 1236).
    pub(crate) fn tree_release(&mut self, goes: impl Fn(&Path) -> bool, cx: &mut Context<Self>) {
        let before = self.tree.open.len();
        self.tree.open.retain(|p| !goes(p));
        if self.tree.open.len() != before {
            self.tree_remount(cx);
        }
    }

    /// Opens or closes folder `ei` in the list.
    pub(super) fn tree_toggle(&mut self, ei: u32, cx: &mut Context<Self>) {
        if self.tree.roots.is_none() || !self.entries.get(ei as usize).is_some_and(|e| e.is_dir()) {
            return;
        }
        let Some(path) = self.tree_path(ei) else { return };
        if !self.tree.open.remove(&path) {
            self.tree.open.insert(path);
            self.tree_remount(cx);
            return;
        }
        // the cursor or a selected item was in it: the folder is selected instead, so that the keyboard has a place
        let inside = |v: &Self, i: u32| std::iter::successors(v.tree_parent(i), |&p| v.tree_parent(p)).any(|p| p == ei);
        let lost = self.selected.iter().any(|&i| inside(self, i)) || self.cursor.and_then(|c| self.visible.get(c)).is_some_and(|&i| inside(self, i));
        if lost && let Some(vi) = self.visible.iter().position(|&i| i == ei) {
            self.select_only(vi);
        }
        self.tree_remount(cx);
    }

    /// The Left and Right arrows, as in Explorer's folder tree: Right (`open`) opens the folder under the cursor, then goes to its first
    /// item; Left closes it, or goes to the folder the item is in.
    pub(super) fn tree_arrow(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.tree.roots.is_none() {
            return;
        }
        let Some(vi) = self.cursor else { return };
        let Some(&ei) = self.visible.get(vi) else { return };
        let is_open = self.tree_is_open(ei);
        if open != is_open && self.entries[ei as usize].is_dir() {
            self.tree_toggle(ei, cx);
            return;
        }
        let to = if open {
            self.visible.get(vi + 1).filter(|&&next| self.tree_parent(next) == Some(ei)).map(|_| vi + 1)
        } else {
            self.tree_parent(ei).and_then(|p| self.visible.iter().position(|&i| i == p))
        };
        if let Some(to) = to {
            self.select_only(to);
            let line = self.scroll_line(to);
            self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    /// The row's indent and its arrow (a file has the arrow's room), before the icon. `None`: the list is no tree.
    pub(super) fn tree_arrow_cell(&self, ei: u32, p: &Palette, cx: &Context<Self>) -> Option<AnyElement> {
        self.tree.roots?;
        let cell = h_flex().flex_shrink_0().h_full().w(px(self.tree_room(ei))).items_center().justify_end();
        if !self.entries[ei as usize].is_dir() {
            return Some(cell.into_any_element());
        }
        let look = if self.tree_is_open(ei) {
            L::ChevronDown
        } else if gpui::layout_rtl() {
            L::ChevronLeft
        } else {
            L::ChevronRight
        };
        let arrow = h_flex()
            .id(("tree-arrow", ei as usize))
            .w(px(ARROW))
            .h_full()
            .items_center()
            .justify_center()
            .text_color(p.text_secondary)
            .hover(|s| s.text_color(p.text))
            .child(Icon::new(look).size(icon::XS))
            // (the press is the arrow's alone: it neither selects the row nor starts a drag or a double click)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let path = this.tree_path(ei);
                    this.commit_rename_if_open(window, cx);
                    window.focus(&this.focus, cx);
                    if this.tree_path(ei) == path {
                        this.tree_toggle(ei, cx);
                    }
                }),
            )
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        Some(cell.child(arrow).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    // (not `super::*`: GPUI's own `test` would come with it)
    use super::{Entry, Filter, GroupBy, Row, SortSpec, SortThen, View, arrange, compute_view, outermost, view_of_kept};

    fn entry(name: &str, dir: bool) -> Entry {
        let kind = if dir { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
        Entry { name: name.into(), ext: "".into(), kind, size: 0, modified_ms: 0, created_ms: 0, attrs: 0, label: None, link: false, cloud: false }
    }

    /// b (open: z, c (open: deep.txt)), a.txt; the open folder's own two first.
    fn sample() -> (Vec<Entry>, Vec<u32>) {
        let entries = vec![entry("b", true), entry("a.txt", false), entry("z.txt", false), entry("c", true), entry("deep.txt", false)];
        (entries, vec![0, 0, 3])
    }

    fn names(entries: &[Entry], query: &str, group: GroupBy, may_show: bool) -> (Vec<String>, View) {
        let filter = Filter { query: query.into(), ..Default::default() };
        let mut view = compute_view(entries, &filter, SortSpec::default(), SortThen::default(), group, None);
        let sorted = view.sorted.clone();
        let regroup = |keep: &dyn Fn(u32) -> bool| view_of_kept(entries, sorted.clone(), Some(keep), &Filter::default(), SortSpec::default(), SortThen::default(), group, None);
        arrange(&mut view, 2, &sample().1, |_| may_show, regroup);
        (view.visible.iter().map(|&i| entries[i as usize].name.to_string()).collect(), view)
    }

    #[test]
    fn what_is_in_a_folder_follows_it_in_the_sorts_order() {
        let (entries, _) = sample();
        assert_eq!(names(&entries, "", GroupBy::None, true).0, ["b", "c", "deep.txt", "z.txt", "a.txt"]);
    }

    #[test]
    fn a_found_item_brings_the_folders_it_is_in() {
        let (entries, _) = sample();
        assert_eq!(names(&entries, "deep", GroupBy::None, true).0, ["b", "c", "deep.txt"]);
        // (a hidden folder is not shown for what is in it)
        assert!(names(&entries, "deep", GroupBy::None, false).0.is_empty());
    }

    #[test]
    fn groups_count_the_folders_own_items_and_keep_the_opened_ones_together() {
        let (entries, _) = sample();
        let (shown, view) = names(&entries, "", GroupBy::Name, true);
        assert_eq!(shown.len(), 5);
        let at = shown.iter().position(|n| n == "b").unwrap();
        assert_eq!(shown[at..at + 4], ["b", "c", "deep.txt", "z.txt"]);
        let heads: Vec<usize> = view.rows.iter().filter_map(|r| if let Row::Header(_, n) = r { Some(*n) } else { None }).collect();
        assert_eq!(heads, [1, 1], "one own item under A and one under B, no group for what is inside");
        for (vi, &r) in view.row_of_vi.iter().enumerate() {
            assert!(matches!(view.rows[r], Row::Item(i) if i == vi));
        }
    }

    /// The folder that is back for what was found in it is in its group too: it had none, and the found item was not shown.
    #[test]
    fn in_groups_a_found_item_brings_the_folders_it_is_in() {
        let (entries, _) = sample();
        let (shown, view) = names(&entries, "deep", GroupBy::Name, true);
        assert_eq!(shown, ["b", "c", "deep.txt"]);
        assert!(matches!(view.rows[..], [Row::Header(_, 1), Row::Item(0), Row::Item(1), Row::Item(2)]));
        assert_eq!(view.row_of_vi, [1, 2, 3]);
        assert!(names(&entries, "deep", GroupBy::Name, false).0.is_empty());
    }

    #[test]
    fn a_selected_folder_stands_for_what_is_in_it() {
        let (_, up) = sample();
        let parent = |i: u32| (i as usize).checked_sub(2).map(|n| up[n]);
        assert_eq!(outermost(vec![0, 3, 4, 1], parent), [0, 1]);
        assert_eq!(outermost(vec![4, 2], parent), [4, 2]);
        assert_eq!(outermost(vec![3, 4], parent), [3]);
    }
}
