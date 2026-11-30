//! Filestasher: a file explorer for S3, SFTP and FTP servers.
//!
//! All state lives on the UI thread in [`App`]. S3 work runs on a tokio
//! runtime and reports back through [`on_ui`].

// Release builds on Windows must not open a console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clip;
mod config;
mod editor;
mod ftp;
mod local;
mod remote;
mod s3;
mod servers;
mod sftp;
mod sort;
mod transfer;
mod util;
mod viewer;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use config::{Config, Protocol, ServerProfile};
use local::{LocalEntry, delete_local};
use remote::Remote;
use s3::{Entry, Page, Stat};
use servers::{ask_prompts, confirm_host};
use sort::{SortColumn, SortOrder};
use transfer::{CANCEL, Job, Transfer};
use util::{format_size, format_time, is_image, is_svg, parent_prefix, safe_join};
use viewer::{Editor, PreviewItem, PreviewSource, monospace_font};

slint::include_modules!();

struct Tab {
    id: u64,
    title: String,
    client: Remote,
    /// `None` shows the bucket list.
    bucket: Option<String>,
    prefix: String,
    entries: Vec<Entry>,
    selected: Vec<bool>,
    status: String,
    busy: bool,
    /// Continuation token when the folder has more entries to load.
    next_token: Option<String>,
    /// Search text; only entries whose name contains it are shown.
    filter: String,
    /// True until the first listing after connect arrives.
    connecting: bool,
    /// The tab is confined to its bucket: the profile names a default bucket,
    /// so the bucket list is not part of this tab.
    pinned_bucket: bool,
    /// Bumped on every load; results from older loads are dropped.
    generation: u64,
}

impl Tab {
    fn location(&self) -> String {
        match &self.bucket {
            None => "s3://".to_string(),
            Some(b) => self.client.uri(b, &self.prefix),
        }
    }

    /// The search text as compared: trimmed and lower case. Empty means no
    /// search. `filter` itself stays as typed, so the search box is not
    /// rewritten under the cursor.
    fn needle(&self) -> String {
        self.filter.trim().to_lowercase()
    }

    /// Whether there is a level above the current location.
    fn can_go_up(&self) -> bool {
        !self.prefix.is_empty() || (self.bucket.is_some() && !self.pinned_bucket)
    }

    /// Never keep a selection the user can no longer see.
    fn drop_unseen_selection(&mut self, hide_hidden: bool) {
        let needle = self.needle();
        for (e, sel) in self.entries.iter().zip(self.selected.iter_mut()) {
            if *sel && !shown(&e.name, &needle, hide_hidden) {
                *sel = false;
            }
        }
    }

    fn selected_entries(&self) -> Vec<Entry> {
        self.entries
            .iter()
            .zip(&self.selected)
            .filter(|(_, sel)| **sel)
            .map(|(e, _)| e.clone())
            .collect()
    }
}

/// Names starting with a dot are hidden by convention.
fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Whether a list shows `name`: it contains `needle` (lower case, empty for
/// no search), and it is not hidden while hidden files are left out.
fn shown(name: &str, needle: &str, hide_hidden: bool) -> bool {
    !(hide_hidden && is_hidden(name)) && (needle.is_empty() || name.to_lowercase().contains(needle))
}

enum Pending {
    /// Overwrite the edited file; then close the editor or keep it open.
    SaveEdit {
        close_after: bool,
    },
    /// An SSH host seen for the first time; the answer goes to the
    /// connection that waits for it. Dropping it answers no.
    TrustHost(tokio::sync::oneshot::Sender<bool>),
    DeleteServer(usize),
    DeleteObjects {
        tab_id: u64,
        bucket: String,
        items: Vec<Entry>,
    },
    DeleteBucket {
        tab_id: u64,
        name: String,
    },
    /// Files and folders of the local pane.
    DeleteLocal(Vec<PathBuf>),
}

/// What the name dialog asks for. The numbers are the UI's `name-mode`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NameMode {
    NewFolder = 0,
    Rename = 1,
    NewBucket = 2,
    LocalNewFolder = 3,
    LocalRename = 4,
}

impl NameMode {
    fn from_index(index: i32) -> Option<NameMode> {
        Some(match index {
            0 => NameMode::NewFolder,
            1 => NameMode::Rename,
            2 => NameMode::NewBucket,
            3 => NameMode::LocalNewFolder,
            4 => NameMode::LocalRename,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct State {
    config: Config,
    /// The config file was read, or did not exist yet. When it could not be
    /// parsed, view settings are not written over it.
    config_loaded: bool,
    config_path: PathBuf,
    tabs: Vec<Tab>,
    active: Option<usize>,
    next_tab_id: u64,
    /// Job id -> (bytes done, bytes total).
    transfers: BTreeMap<u64, (u64, u64)>,
    /// Index of the profile being edited, `None` when adding.
    editing: Option<usize>,
    pending: Option<Pending>,
    /// Shown when no tab is open.
    global_status: String,
    /// Bumped per preview; results of older previews are dropped.
    preview_generation: u64,
    /// The images of the folder the preview was opened in, in list order,
    /// and the one on screen.
    preview_items: Vec<PreviewItem>,
    preview_pos: usize,
    /// Order of every tab's listing.
    sort: SortOrder,
    /// Transfer waiting for the answer to the overwrite question.
    pending_transfer: Option<Transfer>,
    /// Folder shown in the local pane, with its listing and selection.
    local_dir: PathBuf,
    local_entries: Vec<LocalEntry>,
    local_selected: Vec<bool>,
    local_status: String,
    local_sort: SortOrder,
    /// Bumped per local listing; older results are dropped.
    local_generation: u64,
    /// For each row on screen, its index in the active tab's entries. Differs
    /// from the identity while a search filter hides entries.
    visible: Vec<usize>,
    /// Row clicked last in each list, where a Shift+click range starts.
    anchor: usize,
    local_anchor: usize,
    editor: Option<Editor>,
    /// Files and folders put aside with Copy or Cut.
    clip: Option<clip::Clip>,
    /// Waits for the answers of the keyboard-interactive login dialog.
    prompt_answer: Option<tokio::sync::oneshot::Sender<Vec<String>>>,
}

impl State {
    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.active.and_then(|i| self.tabs.get(i))
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.active.and_then(|i| self.tabs.get_mut(i))
    }
}

struct App {
    ui: slint::Weak<MainWindow>,
    rt: tokio::runtime::Handle,
    state: RefCell<State>,
    entries: Rc<VecModel<FileEntry>>,
    local_rows: Rc<VecModel<FileEntry>>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Runs `f` on the UI thread. Must be called from the UI thread.
fn with_app(f: impl FnOnce(&Rc<App>)) {
    let app = APP.with(|a| a.borrow().clone());
    if let Some(app) = app {
        f(&app);
    }
}

/// Queues `f` to run on the UI thread, from any thread.
fn on_ui(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(f));
}

impl App {
    fn ui(&self) -> MainWindow {
        self.ui.unwrap()
    }

    // ---- UI sync ---------------------------------------------------------

    /// Everything about the active tab except its rows.
    fn sync_status(&self) {
        let st = self.state.borrow();
        let ui = self.ui();
        let titles: Vec<SharedString> = st.tabs.iter().map(|t| t.title.as_str().into()).collect();
        ui.set_tabs(ModelRc::new(VecModel::from(titles)));
        ui.set_active_tab(st.active.map_or(-1, |i| i as i32));
        ui.set_sort_column(st.sort.column_index());
        ui.set_sort_descending(st.sort.descending);
        match st.active_tab() {
            Some(t) => {
                ui.set_location(t.location().into());
                ui.set_status(t.status.as_str().into());
                ui.set_busy(t.busy);
                ui.set_in_bucket(t.bucket.is_some());
                ui.set_is_s3(matches!(t.client, Remote::S3(_)));
                ui.set_can_paste(st.clip.is_some() && t.bucket.is_some());
                ui.set_can_go_up(t.can_go_up());
                ui.set_has_more(t.next_token.is_some());
                ui.set_search_text(t.filter.as_str().into());
                // An active search is always visible. An empty box stays as
                // the user left it.
                if !t.filter.is_empty() {
                    ui.set_search_open(true);
                }
            }
            None => {
                ui.set_location(SharedString::new());
                ui.set_status(st.global_status.as_str().into());
                ui.set_busy(false);
                ui.set_in_bucket(false);
                ui.set_is_s3(false);
                ui.set_can_paste(false);
                ui.set_can_go_up(false);
                ui.set_has_more(false);
                ui.set_search_text(SharedString::new());
                ui.set_search_open(false);
            }
        }
    }

    /// Status and rows. Replaces the row model, so use it only when the
    /// listing itself changed.
    fn sync_view(&self) {
        self.sync_status();
        let (rows, info) = {
            let mut st = self.state.borrow_mut();
            let mut visible = Vec::new();
            let mut rows = Vec::new();
            let mut info = String::new();
            let hide = st.config.hide_hidden;
            if let Some(t) = st.active_tab() {
                let lowered = t.needle();
                for (i, (e, sel)) in t.entries.iter().zip(&t.selected).enumerate() {
                    if shown(&e.name, &lowered, hide) {
                        visible.push(i);
                        rows.push(file_row(e, t.bucket.is_some(), *sel));
                    }
                }
                if !lowered.is_empty() {
                    info = format!("{} of {}", rows.len(), t.entries.len());
                    if t.next_token.is_some() {
                        info.push_str(", searching…");
                    }
                }
            }
            st.visible = visible;
            (rows, info)
        };
        self.ui().set_search_info(info.into());
        self.entries.set_vec(rows);
    }

    /// Closes the search box when the active tab has no search. Called when
    /// the tab or the folder changes.
    fn reset_search_box(&self) {
        let searching = self
            .state
            .borrow()
            .active_tab()
            .is_some_and(|t| !t.filter.is_empty());
        self.ui().set_search_open(searching);
    }

    /// Entry index behind a row on screen.
    fn entry_index(&self, row: usize) -> Option<usize> {
        self.state.borrow().visible.get(row).copied()
    }

    /// Search box edited. While a search is active the remaining pages are
    /// loaded in the background, so the whole folder gets searched.
    fn search_changed(&self, text: &str) {
        {
            let mut st = self.state.borrow_mut();
            let hide = st.config.hide_hidden;
            let Some(t) = st.active_tab_mut() else { return };
            t.filter = text.to_string();
            t.drop_unseen_selection(hide);
        }
        self.sync_view();
        self.continue_search();
    }

    /// Ctrl+H: shows or leaves out hidden files in both lists, and remembers
    /// the choice.
    fn toggle_hidden(&self) {
        let saved = {
            let mut st = self.state.borrow_mut();
            st.config.hide_hidden = !st.config.hide_hidden;
            let hide = st.config.hide_hidden;
            for t in &mut st.tabs {
                t.drop_unseen_selection(hide);
            }
            if st.config_loaded {
                st.config.save_to(&st.config_path)
            } else {
                Ok(())
            }
        };
        self.ui()
            .set_show_hidden(!self.state.borrow().config.hide_hidden);
        self.sync_view();
        self.local_load();
        // The lists follow the choice even when it cannot be remembered.
        if let Err(e) = saved {
            self.notify(format!("Could not save the setting: {e:#}"));
        }
    }

    /// Loads the next page when the active tab has a search and more pages.
    fn continue_search(&self) {
        let searching = self
            .state
            .borrow()
            .active_tab()
            .is_some_and(|t| !t.needle().is_empty() && t.next_token.is_some());
        if searching {
            self.load_more();
        }
    }

    /// Sets the status of a tab, if it still exists.
    fn set_status(&self, tab_id: u64, msg: String) {
        if let Some(t) = self.state.borrow_mut().tab_mut(tab_id) {
            t.status = msg;
        }
        self.sync_status();
    }

    /// Status for the active tab, or the window when no tab is open.
    fn notify(&self, msg: String) {
        {
            let mut st = self.state.borrow_mut();
            match st.active_tab_mut() {
                Some(t) => t.status = msg,
                None => st.global_status = msg,
            }
        }
        self.sync_status();
    }

    // ---- Tabs and navigation ---------------------------------------------

    fn select_tab(&self, index: usize) {
        {
            let mut st = self.state.borrow_mut();
            if index >= st.tabs.len() {
                return;
            }
            st.active = Some(index);
        }
        self.reset_search_box();
        self.sync_view();
        self.continue_search();
    }

    fn close_tab(&self, index: usize) {
        {
            let mut st = self.state.borrow_mut();
            if index >= st.tabs.len() {
                return;
            }
            st.tabs.remove(index);
            st.active = match st.active {
                _ if st.tabs.is_empty() => None,
                Some(a) if a > index => Some(a - 1),
                Some(a) => Some(a.min(st.tabs.len() - 1)),
                None => None,
            };
            st.global_status.clear();
            // With no tab left, the servers panel is the only way forward.
            if st.tabs.is_empty() {
                self.ui().set_sidebar_open(true);
            }
        }
        self.reset_search_box();
        self.sync_view();
    }

    /// Reloads the listing of a tab at its current location.
    fn load(&self, tab_id: u64) {
        let (client, bucket, prefix, generation) = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.tab_mut(tab_id) else { return };
            t.generation += 1;
            t.busy = true;
            t.status = "Loading…".into();
            (
                t.client.clone(),
                t.bucket.clone(),
                t.prefix.clone(),
                t.generation,
            )
        };
        self.sync_view();
        self.rt.spawn(async move {
            let result = match &bucket {
                None => client.list_buckets().await.map(|entries| Page {
                    entries,
                    next: None,
                }),
                Some(b) => client.list_page(b, &prefix, None).await,
            };
            on_ui(move |app| app.loaded(tab_id, generation, result));
        });
    }

    fn loaded(&self, tab_id: u64, generation: u64, result: Result<Page>) {
        {
            let mut st = self.state.borrow_mut();
            let sort = st.sort;
            let Some(t) = st.tab_mut(tab_id) else { return };
            if t.generation != generation {
                return;
            }
            t.busy = false;
            // A connection that opened makes room for the files. A failed one
            // keeps the servers panel, since the profile likely needs editing.
            let connected = std::mem::take(&mut t.connecting) && result.is_ok();
            if connected {
                self.ui().set_sidebar_open(false);
            }
            match result {
                Ok(page) => {
                    t.selected = vec![false; page.entries.len()];
                    t.entries = page.entries;
                    sort.apply(&mut t.entries, &mut t.selected);
                    t.next_token = page.next;
                    t.status = count_status(t.entries.len(), t.next_token.is_some());
                }
                Err(e) => {
                    t.status = format!("Error: {e:#}");
                    t.entries.clear();
                    t.selected.clear();
                    t.next_token = None;
                }
            }
        }
        self.sync_view();
        self.continue_search();
    }

    /// Loads the next page of the active tab, if there is one. Called when
    /// the list is scrolled near its end.
    fn load_more(&self) {
        let (tab_id, client, bucket, prefix, token, generation) = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.active_tab_mut() else { return };
            // `busy` also covers a page that is already on its way.
            if t.busy {
                return;
            }
            let (Some(bucket), Some(token)) = (t.bucket.clone(), t.next_token.clone()) else {
                return;
            };
            t.busy = true;
            t.status = format!("{} item(s) loaded, loading more…", t.entries.len());
            (
                t.id,
                t.client.clone(),
                bucket,
                t.prefix.clone(),
                token,
                t.generation,
            )
        };
        self.sync_status();
        self.rt.spawn(async move {
            let result = client.list_page(&bucket, &prefix, Some(token)).await;
            on_ui(move |app| app.loaded_more(tab_id, generation, result));
        });
    }

    fn loaded_more(&self, tab_id: u64, generation: u64, result: Result<Page>) {
        let changed = {
            let mut st = self.state.borrow_mut();
            let sort = st.sort;
            let Some(t) = st.tab_mut(tab_id) else { return };
            // The tab navigated or reloaded while the page was loading.
            if t.generation != generation {
                return;
            }
            t.busy = false;
            match result {
                Ok(page) => {
                    t.selected
                        .extend(std::iter::repeat_n(false, page.entries.len()));
                    t.entries.extend(page.entries);
                    // New entries belong anywhere in the sorted order.
                    sort.apply(&mut t.entries, &mut t.selected);
                    t.next_token = page.next;
                    t.status = count_status(t.entries.len(), t.next_token.is_some());
                    true
                }
                Err(e) => {
                    // Keep the token so scrolling again retries.
                    t.status = format!("Error loading more: {e:#}");
                    false
                }
            }
        };
        if changed {
            self.sync_view();
            self.continue_search();
        } else {
            self.sync_status();
        }
    }

    /// Header click: a new column starts in its natural direction, the
    /// current column flips.
    fn sort_by(&self, column: SortColumn) {
        {
            let mut st = self.state.borrow_mut();
            st.sort = st.sort.clicked(column);
            let sort = st.sort;
            for t in &mut st.tabs {
                sort.apply(&mut t.entries, &mut t.selected);
            }
        }
        self.sync_view();
    }

    /// Reloads a tab only if it is still showing `bucket`/`prefix`.
    fn reload_if_at(&self, tab_id: u64, bucket: &str, prefix: &str) {
        let same = self
            .state
            .borrow_mut()
            .tab_mut(tab_id)
            .is_some_and(|t| t.bucket.as_deref() == Some(bucket) && t.prefix == prefix);
        if same {
            self.load(tab_id);
        }
    }

    fn refresh(&self) {
        let id = self.state.borrow().active_tab().map(|t| t.id);
        if let Some(id) = id {
            self.load(id);
        }
    }

    fn go_up(&self) {
        let id = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.active_tab_mut() else { return };
            if !t.can_go_up() {
                return;
            }
            if !t.prefix.is_empty() {
                t.prefix = parent_prefix(&t.prefix);
            } else {
                t.bucket = None;
            }
            t.filter.clear();
            t.id
        };
        self.reset_search_box();
        self.load(id);
    }

    /// Opens the location typed into the bar.
    fn go_to(&self, text: &str) {
        let id = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.active_tab_mut() else { return };
            let (bucket, prefix) = parse_location(text, matches!(t.client, Remote::S3(_)));
            if t.pinned_bucket && bucket != t.bucket {
                t.status = "This tab cannot leave its bucket.".into();
                None
            } else {
                t.bucket = bucket;
                t.prefix = prefix;
                t.filter.clear();
                Some(t.id)
            }
        };
        match id {
            Some(id) => {
                self.reset_search_box();
                self.load(id);
            }
            // Puts the real location back into the bar.
            None => self.sync_status(),
        }
    }

    /// Shows the active tab's selection in the rows on screen.
    fn sync_selection(&self) {
        let shown: Vec<bool> = {
            let st = self.state.borrow();
            let Some(t) = st.active_tab() else { return };
            st.visible.iter().map(|&i| t.selected[i]).collect()
        };
        for (i, sel) in shown.into_iter().enumerate() {
            if let Some(mut row) = self.entries.row_data(i)
                && row.selected != sel
            {
                row.selected = sel;
                self.entries.set_row_data(i, row);
            }
        }
    }

    fn row_clicked(&self, row: usize, toggle: bool) {
        let Some(index) = self.entry_index(row) else {
            return;
        };
        {
            let mut st = self.state.borrow_mut();
            st.anchor = row;
            let Some(t) = st.active_tab_mut() else { return };
            if index >= t.selected.len() {
                return;
            }
            if toggle {
                t.selected[index] = !t.selected[index];
            } else {
                for (i, sel) in t.selected.iter_mut().enumerate() {
                    *sel = i == index;
                }
            }
        }
        self.sync_selection();
    }

    /// Shift+click: selects the rows from the last clicked one to `row`.
    fn row_range(&self, row: usize) {
        {
            let mut st = self.state.borrow_mut();
            if row >= st.visible.len() {
                return;
            }
            let anchor = st.anchor.min(st.visible.len() - 1);
            let range = st.visible[anchor.min(row)..=anchor.max(row)].to_vec();
            let Some(t) = st.active_tab_mut() else { return };
            t.selected.fill(false);
            for i in range {
                t.selected[i] = true;
            }
        }
        self.sync_selection();
    }

    /// Enter: opens the selected row when exactly one is selected.
    fn activate_selected(&self, local: bool) {
        let rows: Vec<usize> = {
            let st = self.state.borrow();
            let selected = |i: &usize| match (local, st.active_tab()) {
                (true, _) => st.local_selected[*i],
                (false, Some(t)) => t.selected[st.visible[*i]],
                (false, None) => false,
            };
            let count = if local {
                st.local_selected.len()
            } else {
                st.visible.len()
            };
            (0..count).filter(selected).collect()
        };
        match rows[..] {
            [row] if local => self.local_row_activated(row),
            [row] => self.row_activated(row),
            _ => {}
        }
    }

    /// Right click: keeps a multi-selection that contains the row, otherwise
    /// selects just that row.
    fn row_context(&self, row: usize) {
        let Some(index) = self.entry_index(row) else {
            return;
        };
        let already = self
            .state
            .borrow()
            .active_tab()
            .is_some_and(|t| t.selected.get(index) == Some(&true));
        if !already {
            self.row_clicked(row, false);
        }
    }

    /// Copies the selected entries' paths to the clipboard, one per line:
    /// object keys, or `s3://bucket/key` URIs.
    fn copy_path(&self, as_uri: bool) {
        let text = {
            let st = self.state.borrow();
            let Some(t) = st.active_tab() else { return };
            let paths: Vec<String> = t
                .selected_entries()
                .iter()
                .map(|e| match (&t.bucket, as_uri) {
                    (Some(b), true) => t.client.uri(b, &e.key),
                    // In the bucket list the key is the bucket name.
                    (None, true) => format!("s3://{}", e.key),
                    (_, false) => t.client.path(&e.key),
                })
                .collect();
            if paths.is_empty() {
                return;
            }
            paths.join("\n")
        };
        let count = text.lines().count();
        self.ui().invoke_copy_to_clipboard(text.into());
        self.notify(format!("Copied {count} path(s) to the clipboard."));
    }

    fn row_activated(&self, row: usize) {
        let Some(index) = self.entry_index(row) else {
            return;
        };
        let id = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.active_tab_mut() else { return };
            let Some(entry) = t.entries.get(index) else {
                return;
            };
            if !entry.is_dir {
                let target = t
                    .bucket
                    .as_ref()
                    .map(|b| (t.client.clone(), b.clone(), entry.clone()));
                drop(st);
                if let Some((client, bucket, entry)) = target {
                    if is_image(&entry.name) {
                        self.preview_remote(index);
                    } else {
                        let source = PreviewSource::Remote {
                            client,
                            bucket,
                            key: entry.key,
                        };
                        self.open_editor(entry.name, entry.size, source);
                    }
                }
                return;
            }
            if t.bucket.is_none() {
                t.bucket = Some(entry.key.clone());
                t.prefix.clear();
            } else {
                t.prefix = entry.key.clone();
            }
            t.filter.clear();
            t.id
        };
        self.reset_search_box();
        self.load(id);
    }

    /// Remote, bucket and prefix of the active tab, when it is inside a bucket.
    fn active_target(&self) -> Option<(u64, Remote, String, String)> {
        let st = self.state.borrow();
        let t = st.active_tab()?;
        Some((t.id, t.client.clone(), t.bucket.clone()?, t.prefix.clone()))
    }

    // ---- Drag and drop ---------------------------------------------------

    /// Label that follows the pointer during a drag.
    fn drag_started(&self, from_local: bool) {
        let names: Vec<String> = {
            let st = self.state.borrow();
            if from_local {
                st.local_entries
                    .iter()
                    .zip(&st.local_selected)
                    .filter(|(_, sel)| **sel)
                    .map(|(e, _)| e.name.clone())
                    .collect()
            } else {
                st.active_tab()
                    .map(Tab::selected_entries)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| e.name)
                    .collect()
            }
        };
        let label = match names.as_slice() {
            [one] => one.clone(),
            many => format!("{} items", many.len()),
        };
        self.ui().set_drag_label(label.into());
    }

    /// Local rows dropped on the S3 list upload; S3 rows dropped on the local
    /// pane download into its folder.
    fn dropped(&self, from_local: bool) {
        if from_local {
            let paths: Vec<PathBuf> = {
                let st = self.state.borrow();
                st.local_entries
                    .iter()
                    .zip(&st.local_selected)
                    .filter(|(_, sel)| **sel)
                    .map(|(e, _)| e.path.clone())
                    .collect()
            };
            self.upload_paths(paths);
        } else {
            let dest = self.state.borrow().local_dir.clone();
            self.download_to(Some(dest));
        }
    }

    fn create_folder(&self, name: &str) {
        let name = name.trim();
        if name.is_empty() || name.contains('/') {
            return self.notify("Folder name must not be empty or contain \"/\".".into());
        }
        let Some((tab_id, client, bucket, prefix)) = self.active_target() else {
            return;
        };
        let key = format!("{prefix}{name}/");
        self.rt.spawn(async move {
            let result = client.create_folder(&bucket, &key).await;
            on_ui(move |app| match result {
                Ok(()) => app.reload_if_at(tab_id, &bucket, &prefix),
                Err(e) => app.set_status(tab_id, format!("Error: {e:#}")),
            });
        });
    }

    /// The entry to rename: the only selected one, inside a bucket.
    fn rename_target(&self) -> Option<Entry> {
        let st = self.state.borrow();
        let t = st.active_tab().filter(|t| t.bucket.is_some())?;
        match &t.selected_entries()[..] {
            [e] => Some(e.clone()),
            _ => None,
        }
    }

    fn ask_rename(&self) {
        let Some(entry) = self.rename_target() else {
            return self.notify("Select one item to rename.".into());
        };
        self.open_name_dialog(NameMode::Rename, &entry.name);
    }

    fn open_name_dialog(&self, mode: NameMode, name: &str) {
        let ui = self.ui();
        ui.set_newfolder_name(name.into());
        ui.set_name_mode(mode as i32);
        ui.set_newfolder_open(true);
    }

    /// The name dialog was confirmed.
    fn name_entered(&self, mode: i32, name: &str) {
        match NameMode::from_index(mode) {
            Some(NameMode::NewFolder) => self.create_folder(name),
            Some(NameMode::Rename) => self.rename(name),
            Some(NameMode::NewBucket) => self.create_bucket(name),
            Some(NameMode::LocalNewFolder) => self.local_create_folder(name),
            Some(NameMode::LocalRename) => self.local_rename(name),
            None => {}
        }
    }

    fn rename(&self, name: &str) {
        let name = name.trim();
        if name.is_empty() || name.contains('/') {
            return self.notify("Name must not be empty or contain \"/\".".into());
        }
        let Some(entry) = self.rename_target() else {
            return;
        };
        let Some((tab_id, client, bucket, prefix)) = self.active_target() else {
            return;
        };
        if name == entry.name {
            return;
        }
        let to = format!("{prefix}{name}{}", if entry.is_dir { "/" } else { "" });
        self.set_status(tab_id, format!("Renaming {}…", entry.name));
        self.rt.spawn(async move {
            let result = client.rename(&bucket, &entry.key, &to).await;
            on_ui(move |app| match result {
                Ok(()) => app.reload_if_at(tab_id, &bucket, &prefix),
                Err(e) => app.set_status(tab_id, format!("Error: {e:#}")),
            });
        });
    }

    fn ask_delete_selected(&self) {
        let in_bucket_list = self
            .state
            .borrow()
            .active_tab()
            .is_some_and(|t| t.bucket.is_none() && matches!(t.client, Remote::S3(_)));
        if in_bucket_list {
            return self.ask_delete_bucket();
        }
        let Some((tab_id, client, bucket, prefix)) = self.active_target() else {
            return;
        };
        let items = self
            .state
            .borrow()
            .active_tab()
            .map(Tab::selected_entries)
            .unwrap_or_default();
        if items.is_empty() {
            return self.notify("Select files or folders to delete first.".into());
        }
        let folders = items.iter().filter(|e| e.is_dir).count();
        let mut text = format!(
            "Delete {} item(s) from {}?",
            items.len(),
            client.uri(&bucket, &prefix)
        );
        if folders > 0 {
            text.push_str(&format!(
                "\n{folders} folder(s) will be deleted with everything inside."
            ));
        }
        text.push_str("\nThis cannot be undone.");
        self.state.borrow_mut().pending = Some(Pending::DeleteObjects {
            tab_id,
            bucket,
            items,
        });
        self.open_confirm("Confirm delete", "Delete", text);
    }

    /// Shows the confirm dialog. The question it answers is in `pending`.
    fn open_confirm(&self, title: &str, action: &str, text: String) {
        self.open_confirm_typed(title, action, text, "");
    }

    /// Like [`App::open_confirm`], but the button works only once `expect`
    /// is typed, when it is not empty.
    fn open_confirm_typed(&self, title: &str, action: &str, text: String, expect: &str) {
        let ui = self.ui();
        ui.set_confirm_title(title.into());
        ui.set_confirm_action(action.into());
        ui.set_confirm_text(text.into());
        ui.set_confirm_expect(expect.into());
        ui.set_confirm_input(SharedString::new());
        ui.set_confirm_open(true);
    }

    // ---- Buckets ---------------------------------------------------------

    fn create_bucket(&self, name: &str) {
        let name = name.trim().to_string();
        if let Some(msg) = s3::bucket_name_error(&name) {
            return self.notify(msg.into());
        }
        let Some((tab_id, client)) = self.bucket_list_tab() else {
            return;
        };
        self.set_status(tab_id, format!("Creating bucket {name}…"));
        self.rt.spawn(async move {
            let result = s3::create_bucket(&client, &name).await;
            on_ui(move |app| match result {
                Ok(()) => app.reload_bucket_list(tab_id),
                Err(e) => app.set_status(tab_id, format!("Error: {e:#}")),
            });
        });
    }

    fn ask_delete_bucket(&self) {
        let Some((tab_id, _)) = self.bucket_list_tab() else {
            return;
        };
        let selected = self
            .state
            .borrow()
            .active_tab()
            .map(Tab::selected_entries)
            .unwrap_or_default();
        let name = match &selected[..] {
            [one] => one.key.clone(),
            _ => return self.notify("Select one bucket to delete.".into()),
        };
        self.state.borrow_mut().pending = Some(Pending::DeleteBucket {
            tab_id,
            name: name.clone(),
        });
        self.open_confirm_typed(
            "Delete bucket",
            "Delete",
            format!(
                "Delete the bucket \"{name}\"? Only an empty bucket can be deleted.\n\
                 Type its name to confirm."
            ),
            &name,
        );
    }

    /// The active tab when it shows the S3 bucket list: id and client.
    fn bucket_list_tab(&self) -> Option<(u64, aws_sdk_s3::Client)> {
        let st = self.state.borrow();
        let t = st.active_tab().filter(|t| t.bucket.is_none())?;
        match &t.client {
            Remote::S3(c) => Some((t.id, c.clone())),
            _ => None,
        }
    }

    /// Reloads a tab if it still shows the bucket list.
    fn reload_bucket_list(&self, tab_id: u64) {
        let at_list = self
            .state
            .borrow_mut()
            .tab_mut(tab_id)
            .is_some_and(|t| t.bucket.is_none());
        if at_list {
            self.load(tab_id);
        }
    }

    // ---- Share links, copy and move ---------------------------------------

    /// Copies presigned download links to the selected files, one per line.
    fn share_link(&self, seconds: u64) {
        let Some((tab_id, client, bucket, _)) = self.active_target() else {
            return;
        };
        let Remote::S3(c) = client else {
            return self.notify("Share links exist only on S3.".into());
        };
        let keys: Vec<String> = self
            .state
            .borrow()
            .active_tab()
            .map(Tab::selected_entries)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.key)
            .collect();
        if keys.is_empty() {
            return self.notify("Select files to share; folders have no link.".into());
        }
        let expires = Duration::from_secs(seconds);
        self.rt.spawn(async move {
            let mut links = Vec::new();
            for key in &keys {
                match s3::presign_get(&c, &bucket, key, expires).await {
                    Ok(url) => links.push(url),
                    Err(e) => {
                        let msg = format!("Error: {e:#}");
                        return on_ui(move |app| app.set_status(tab_id, msg));
                    }
                }
            }
            on_ui(move |app| {
                app.ui().invoke_copy_to_clipboard(links.join("\n").into());
                app.set_status(
                    tab_id,
                    format!(
                        "Copied {} share link(s), valid for {}. Anyone with a link can download the file.",
                        links.len(),
                        expiry_text(seconds)
                    ),
                );
            });
        });
    }

    /// Ctrl+C / Ctrl+X: remembers the selection for a later paste.
    fn clip_copy(&self, cut: bool) {
        let msg = {
            let mut st = self.state.borrow_mut();
            let Some(t) = st.active_tab() else { return };
            let Some(bucket) = t.bucket.clone() else {
                return;
            };
            let items = t.selected_entries();
            if items.is_empty() {
                drop(st);
                return self.notify("Select files or folders first.".into());
            }
            let msg = format!(
                "{} {} item(s). Open the destination folder and paste.",
                if cut { "Cut" } else { "Copied" },
                items.len()
            );
            st.clip = Some(clip::Clip {
                tab_id: t.id,
                client: t.client.clone(),
                bucket,
                items,
                cut,
            });
            msg
        };
        self.notify(msg);
    }

    /// Ctrl+V: copies or moves the clipboard into the active folder.
    fn paste(&self) {
        let Some(clip) = self.state.borrow().clip.clone() else {
            return;
        };
        let Some((tab_id, client, bucket, prefix)) = self.active_target() else {
            return self.notify("Open a folder to paste into.".into());
        };
        let target = clip::Target {
            tab_id,
            client,
            bucket,
            prefix,
        };
        let verb = if clip.cut { "Moving" } else { "Copying" };
        self.set_status(tab_id, format!("{verb} {} item(s)…", clip.items.len()));
        self.rt.spawn(async move {
            let result = async {
                let plan = clip::plan(&clip, &target).await?;
                let job = Job::start(plan.total());
                let progress = |n| job.add(n);
                let mut cancel = CANCEL.subscribe();
                tokio::select! {
                    r = clip::run(&plan, &clip, &target, &progress) => r.map(|()| plan.count()),
                    _ = cancel.changed() => Err(anyhow::anyhow!("cancelled; what was copied so far stays")),
                }
            }
            .await;
            on_ui(move |app| {
                let done = if clip.cut { "Moved" } else { "Copied" };
                let msg = match &result {
                    Ok(n) => format!("{done} {n} item(s)."),
                    Err(e) => format!("Paste failed: {e:#}"),
                };
                // A cut is pasted once: the originals are gone afterwards.
                if clip.cut && result.is_ok() {
                    app.state.borrow_mut().clip = None;
                }
                app.set_status(target.tab_id, msg);
                // A failed paste may still have changed both places.
                app.reload_if_at(target.tab_id, &target.bucket, &target.prefix);
                if clip.cut {
                    for item in &clip.items {
                        app.reload_if_at(clip.tab_id, &clip.bucket, &parent_prefix(&item.key));
                    }
                }
            });
        });
    }

    // ---- Confirm dialog -------------------------------------------------

    /// Cancel in the confirm dialog. Dropping a host key question refuses
    /// the host.
    fn confirm_rejected(&self) {
        self.state.borrow_mut().pending = None;
    }

    fn confirm_accepted(&self) {
        let pending = self.state.borrow_mut().pending.take();
        match pending {
            None => {}
            Some(Pending::TrustHost(answer)) => {
                let _ = answer.send(true);
            }
            Some(Pending::SaveEdit { close_after }) => self.editor_write(close_after),
            Some(Pending::DeleteServer(index)) => {
                let saved = {
                    let mut st = self.state.borrow_mut();
                    if index >= st.config.servers.len() {
                        return;
                    }
                    let mut config = st.config.clone();
                    config.servers.remove(index);
                    config.save_to(&st.config_path).map(|()| st.config = config)
                };
                match saved {
                    Ok(()) => {
                        self.ui().set_selected_server(-1);
                        self.sync_servers();
                    }
                    Err(e) => self.notify(format!("Save failed: {e:#}")),
                }
            }
            Some(Pending::DeleteObjects {
                tab_id,
                bucket,
                items,
            }) => {
                let (client, prefix) = {
                    let mut st = self.state.borrow_mut();
                    let Some(t) = st.tab_mut(tab_id) else { return };
                    (t.client.clone(), t.prefix.clone())
                };
                self.set_status(tab_id, "Deleting…".into());
                self.rt.spawn(async move {
                    let result = client.delete_entries(&bucket, &items).await;
                    on_ui(move |app| {
                        app.set_status(
                            tab_id,
                            match &result {
                                Ok(n) => format!("Deleted {n} object(s)."),
                                Err(e) => format!("Delete failed: {e:#}"),
                            },
                        );
                        // A failed delete may still have removed some objects.
                        app.reload_if_at(tab_id, &bucket, &prefix);
                    });
                });
            }
            Some(Pending::DeleteBucket { tab_id, name }) => {
                let client = {
                    let mut st = self.state.borrow_mut();
                    let Some(t) = st.tab_mut(tab_id) else { return };
                    let Remote::S3(c) = &t.client else { return };
                    c.clone()
                };
                self.set_status(tab_id, format!("Deleting bucket {name}…"));
                self.rt.spawn(async move {
                    let result = s3::delete_bucket(&client, &name).await;
                    on_ui(move |app| match result {
                        Ok(()) => {
                            app.set_status(tab_id, format!("Deleted bucket {name}."));
                            app.reload_bucket_list(tab_id);
                        }
                        Err(e) => app.set_status(tab_id, format!("Error: {e:#}")),
                    });
                });
            }
            Some(Pending::DeleteLocal(paths)) => self.local_op(move || {
                let n = paths.len();
                for path in &paths {
                    delete_local(path)?;
                }
                Ok(format!("Deleted {n} item(s)."))
            }),
        }
    }
}

/// "1 hour", "1 day", "7 days" and so on, for a share link's lifetime.
fn expiry_text(seconds: u64) -> String {
    let plural = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    match seconds {
        s if s % 86400 == 0 => plural(s / 86400, "day"),
        s if s % 3600 == 0 => plural(s / 3600, "hour"),
        s => plural(s.div_ceil(60), "minute"),
    }
}

fn file_row(e: &Entry, in_bucket: bool, selected: bool) -> FileEntry {
    FileEntry {
        name: e.name.as_str().into(),
        is_dir: e.is_dir,
        is_image: !e.is_dir && in_bucket && is_image(&e.name),
        is_svg: !e.is_dir && in_bucket && is_svg(&e.name),
        is_hidden: is_hidden(&e.name),
        size: if e.is_dir {
            SharedString::new()
        } else {
            format_size(e.size).into()
        },
        modified: e.modified.map(format_time).unwrap_or_default().into(),
        selected,
    }
}

/// What a typed location means: the bucket (`None` for the bucket list) and
/// the folder prefix. Takes `s3://bucket/folder`, `bucket/folder`,
/// `sftp://host/folder` or a plain `/folder`; SFTP and FTP have no bucket.
fn parse_location(text: &str, s3: bool) -> (Option<String>, String) {
    let path = match text.trim().split_once("://") {
        Some((_, rest)) if s3 => rest,
        // Drops the host.
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => text,
    };
    let path = path.trim().trim_matches('/');
    let folder = |p: &str| match p.trim_matches('/') {
        "" => String::new(),
        p => format!("{p}/"),
    };
    if !s3 {
        return (Some(String::new()), folder(path));
    }
    match path.split_once('/') {
        Some((bucket, rest)) => (Some(bucket.to_string()), folder(rest)),
        None if path.is_empty() => (None, String::new()),
        None => (Some(path.to_string()), String::new()),
    }
}

fn count_status(count: usize, has_more: bool) -> String {
    if has_more {
        format!("{count} item(s) loaded, scroll down for more")
    } else {
        format!("{count} item(s)")
    }
}

// ---- Background work -------------------------------------------------------

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ui = MainWindow::new()?;

    let mut state = State::default();
    match config::config_path() {
        Ok(path) => {
            match Config::load_from(&path) {
                Ok(cfg) => {
                    if cfg.has_locked_secrets() {
                        state.global_status = "Some saved passwords cannot be decrypted \
                            (servers.key is missing or changed). Edit those servers and \
                            enter the passwords again."
                            .into();
                    }
                    state.config = cfg;
                    state.config_loaded = true;
                }
                Err(e) => state.global_status = format!("Config error: {e:#}"),
            }
            state.config_path = path;
        }
        Err(e) => state.global_status = format!("Config error: {e:#}"),
    }

    ui.set_show_hidden(!state.config.hide_hidden);
    let entries = Rc::new(VecModel::<FileEntry>::default());
    ui.set_editor_font(monospace_font().into());
    ui.set_entries(ModelRc::from(entries.clone()));
    let local_rows = Rc::new(VecModel::<FileEntry>::default());
    ui.set_local_entries(ModelRc::from(local_rows.clone()));
    state.local_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    let app = Rc::new(App {
        ui: ui.as_weak(),
        rt: runtime.handle().clone(),
        state: RefCell::new(state),
        entries,
        local_rows,
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.sync_servers();
    app.sync_view();
    app.local_load();

    ui.on_connect_server(|i| with_app(|a| a.connect(i as usize)));
    ui.on_add_server(|| with_app(|a| a.open_server_dialog(None, false)));
    ui.on_edit_server(|i| with_app(|a| a.open_server_dialog(Some(i as usize), false)));
    ui.on_duplicate_server(|i| with_app(|a| a.open_server_dialog(Some(i as usize), true)));
    ui.on_browse_key_file(|| with_app(|a| a.browse_key_file()));
    ui.on_editor_edited(|text| with_app(|a| a.editor_edited(&text)));
    ui.on_editor_save(|close_after| with_app(|a| a.editor_save(close_after)));
    ui.on_editor_close(|| with_app(|a| a.editor_close()));
    ui.on_editor_discard(|| with_app(|a| a.editor_discard()));
    ui.on_editor_find(|text, needle, from, forward| {
        match editor::find(&text, &needle, from.max(0) as usize, forward) {
            Some((start, end)) => FindRange {
                start: start as i32,
                end: end as i32,
            },
            None => FindRange { start: -1, end: -1 },
        }
    });
    ui.on_go_to(|text| with_app(|a| a.go_to(&text)));
    ui.on_row_range(|i| with_app(|a| a.row_range(i as usize)));
    ui.on_local_row_range(|i| with_app(|a| a.local_row_range(i as usize)));
    ui.on_activate_selected(|local| with_app(|a| a.activate_selected(local)));
    ui.on_ask_rename(|| with_app(|a| a.ask_rename()));
    ui.on_name_entered(|mode, name| with_app(|a| a.name_entered(mode, &name)));
    ui.on_share_link(|seconds| with_app(|a| a.share_link(seconds.max(1) as u64)));
    ui.on_clip_copy(|cut| with_app(|a| a.clip_copy(cut)));
    ui.on_paste(|| with_app(|a| a.paste()));
    ui.on_local_ask_rename(|| with_app(|a| a.local_ask_rename()));
    ui.on_local_delete_selected(|| with_app(|a| a.local_ask_delete()));
    ui.on_prompt_answered(|ok| with_app(|a| a.prompt_answered(ok)));
    ui.on_delete_server(|i| with_app(|a| a.ask_delete_server(i as usize)));
    ui.on_save_server(|| with_app(|a| a.save_server()));
    ui.on_test_server(|| with_app(|a| a.test_server()));
    ui.on_select_tab(|i| with_app(|a| a.select_tab(i as usize)));
    ui.on_close_tab(|i| with_app(|a| a.close_tab(i as usize)));
    ui.on_go_up(|| with_app(|a| a.go_up()));
    ui.on_refresh(|| with_app(|a| a.refresh()));
    ui.on_load_more(|| with_app(|a| a.load_more()));
    ui.on_search_changed(|text| with_app(|a| a.search_changed(&text)));
    ui.on_toggle_hidden(|| with_app(|a| a.toggle_hidden()));
    ui.on_sort_by(|column| with_app(|a| a.sort_by(SortColumn::from_index(column))));
    ui.on_local_sort_by(|column| with_app(|a| a.local_sort_by(SortColumn::from_index(column))));
    ui.on_upload(|| with_app(|a| a.upload()));
    ui.on_download(|| with_app(|a| a.download()));
    ui.on_download_local(|| {
        with_app(|a| {
            let dest = a.state.borrow().local_dir.clone();
            a.download_to(Some(dest));
        })
    });
    ui.on_delete_selected(|| with_app(|a| a.ask_delete_selected()));
    ui.on_row_clicked(|i, toggle| with_app(|a| a.row_clicked(i as usize, toggle)));
    ui.on_row_activated(|i| with_app(|a| a.row_activated(i as usize)));
    ui.on_row_edit(|i| with_app(|a| a.row_edit(i as usize)));
    ui.on_preview_step(|delta| with_app(|a| a.preview_step(delta)));
    ui.on_copy_path(|as_uri| with_app(|a| a.copy_path(as_uri)));
    ui.on_row_context(|i| with_app(|a| a.row_context(i as usize)));
    ui.on_local_up(|| with_app(|a| a.local_up()));
    ui.on_local_refresh(|| with_app(|a| a.local_load()));
    ui.on_local_choose(|| with_app(|a| a.local_choose()));
    ui.on_local_row_clicked(|i, toggle| with_app(|a| a.local_row_clicked(i as usize, toggle)));
    ui.on_local_row_context(|i| with_app(|a| a.local_row_context(i as usize)));
    ui.on_local_row_activated(|i| with_app(|a| a.local_row_activated(i as usize)));
    ui.on_local_row_edit(|i| with_app(|a| a.local_row_edit(i as usize)));
    ui.on_drag_started(|from_local| with_app(|a| a.drag_started(from_local)));
    ui.on_dropped(|from_local| with_app(|a| a.dropped(from_local)));
    ui.on_conflict_choice(|choice| with_app(|a| a.conflict_choice(choice)));
    ui.on_confirm_accepted(|| with_app(|a| a.confirm_accepted()));
    ui.on_confirm_rejected(|| with_app(|a| a.confirm_rejected()));
    ui.on_cancel_transfers(|| with_app(|a| a.cancel_transfers()));
    let _ = sftp::CONFIRM_HOST.set(confirm_host);
    let _ = sftp::ASK_PROMPTS.set(ask_prompts);

    ui.run()?;
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_files_and_search() {
        assert!(shown(".env", "", false));
        assert!(!shown(".env", "", true));
        assert!(shown("Readme.md", "", true));
        // The search is case-insensitive; the needle is already lower case.
        assert!(shown("Readme.md", "read", true));
        assert!(!shown("Readme.md", "env", false));
        assert!(!shown(".env", "env", true));
        assert!(shown(".env", "env", false));
    }

    #[test]
    fn typed_locations() {
        let s3 = |t| parse_location(t, true);
        assert_eq!(s3("s3://"), (None, String::new()));
        assert_eq!(s3("s3://data"), (Some("data".into()), String::new()));
        assert_eq!(
            s3(" data/logs//2024 "),
            (Some("data".into()), "logs//2024/".into())
        );
        let ssh = |t| parse_location(t, false);
        assert_eq!(
            ssh("sftp://me@box:22/var/log/"),
            (Some(String::new()), "var/log/".into())
        );
        assert_eq!(ssh("/var/log"), (Some(String::new()), "var/log/".into()));
        assert_eq!(ssh("sftp://me@box"), (Some(String::new()), String::new()));
        assert_eq!(ssh("/"), (Some(String::new()), String::new()));
    }

    #[test]
    fn share_link_lifetimes() {
        assert_eq!(expiry_text(3600), "1 hour");
        assert_eq!(expiry_text(86400), "1 day");
        assert_eq!(expiry_text(604800), "7 days");
        assert_eq!(expiry_text(7200), "2 hours");
        assert_eq!(expiry_text(90), "2 minutes");
    }

    #[test]
    fn name_modes_match_the_ui() {
        for mode in [
            NameMode::NewFolder,
            NameMode::Rename,
            NameMode::NewBucket,
            NameMode::LocalNewFolder,
            NameMode::LocalRename,
        ] {
            assert_eq!(NameMode::from_index(mode as i32), Some(mode));
        }
        assert_eq!(NameMode::from_index(9), None);
    }
}
