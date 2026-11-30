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
mod remote;
mod s3;
mod sftp;
mod util;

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
use remote::Remote;
use s3::{Entry, Page, Stat};
use util::{format_size, format_time, is_image, is_svg, parent_prefix, safe_join};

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

/// A file or folder in the local pane.
#[derive(Clone, Debug)]
struct LocalEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<i64>,
}

/// One file of a transfer, in either direction.
struct TransferFile {
    local: PathBuf,
    key: String,
    size: u64,
    /// The destination already has this file.
    exists: bool,
    /// The destination's copy has the same size and is at least as new, so
    /// it is most likely the same file. Never set when `exists` is not.
    unchanged: bool,
}

/// Whether a destination file with `dest` metadata most likely already holds
/// `src`: same size, and written no earlier. A missing time counts as changed.
// ponytail: FTP listings give times in the server's zone, without saying
// which, so on a server ahead of UTC an FTP copy looks newer than it is. Use
// MDTM (always UTC) for the compared files if that bites.
fn is_unchanged(src: Stat, dest: Stat) -> bool {
    src.0 == dest.0 && matches!((src.1, dest.1), (Some(s), Some(d)) if d >= s)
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

/// Modification time of local metadata, in Unix seconds.
fn local_mtime(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

enum TransferKind {
    Download { dest: PathBuf },
    Upload { prefix: String },
}

/// A planned upload or download, ready to run.
struct Transfer {
    tab_id: u64,
    client: Remote,
    bucket: String,
    kind: TransferKind,
    files: Vec<TransferFile>,
    /// Keys left out of a download because they map to no safe local path.
    skipped_unsafe: usize,
}

impl Transfer {
    /// Question shown before overwriting.
    fn conflict_text(&self) -> String {
        let names: Vec<&str> = self
            .files
            .iter()
            .filter(|f| f.exists)
            .map(|f| match &self.kind {
                TransferKind::Download { .. } => f
                    .local
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&f.key),
                TransferKind::Upload { prefix } => f.key.strip_prefix(prefix).unwrap_or(&f.key),
            })
            .collect();
        let place = match &self.kind {
            TransferKind::Download { dest } => dest.display().to_string(),
            TransferKind::Upload { prefix } => self.client.uri(&self.bucket, prefix),
        };
        let mut text = format!(
            "{} of {} file(s) already exist in {place}:\n",
            names.len(),
            self.files.len()
        );
        for name in names.iter().take(5) {
            text.push_str(&format!("\n  {name}"));
        }
        if names.len() > 5 {
            text.push_str(&format!("\n  … and {} more", names.len() - 5));
        }
        let unchanged = self.unchanged_count();
        if unchanged > 0 {
            text.push_str(&format!(
                "\n\n{unchanged} of them have the same size and are not older than \
                 the file being transferred. Skip unchanged leaves those alone and \
                 overwrites the rest."
            ));
        }
        text
    }

    fn unchanged_count(&self) -> usize {
        self.files.iter().filter(|f| f.unchanged).count()
    }

    /// Transfers every file, in order. A file that fails is skipped and
    /// reported; Cancel stops the file in progress and leaves out the rest.
    async fn run(&self) -> Outcome {
        let job = Job::start(self.files.iter().map(|f| f.size).sum());
        let mut cancel = CANCEL.subscribe();
        let mut out = Outcome::default();
        for f in &self.files {
            let progress = |n| job.add(n);
            let one = async {
                match self.kind {
                    TransferKind::Download { .. } => {
                        self.client
                            .download_file(&self.bucket, &f.key, &f.local, &progress)
                            .await
                    }
                    TransferKind::Upload { .. } => {
                        self.client
                            .upload_file(&self.bucket, &f.key, &f.local, &progress)
                            .await
                    }
                }
            };
            let result = tokio::select! {
                r = one => r,
                _ = cancel.changed() => {
                    out.cancelled = true;
                    self.discard_partial(f).await;
                    break;
                }
            };
            match result {
                Ok(()) => out.done += 1,
                Err(e) => out.failed.push(format!("{}: {e:#}", f.key)),
            }
        }
        out
    }

    /// Removes what a cancelled transfer left of `f`.
    async fn discard_partial(&self, f: &TransferFile) {
        match self.kind {
            TransferKind::Download { .. } => {
                let _ = tokio::fs::remove_file(&f.local).await;
            }
            // S3 replaces an object only when its upload completes, so the
            // key still holds the old object, if any, and must stay. The
            // parts of a multipart upload are aborted by `s3::upload_file`.
            TransferKind::Upload { .. } if matches!(self.client, Remote::S3(_)) => {}
            // SFTP and FTP write in place: a half-written file is left.
            TransferKind::Upload { .. } => {
                let _ = self
                    .client
                    .delete_keys(&self.bucket, std::slice::from_ref(&f.key))
                    .await;
            }
        }
    }
}

/// How a transfer ended.
#[derive(Default)]
struct Outcome {
    done: usize,
    /// One line per file that failed: its key and the error.
    failed: Vec<String>,
    cancelled: bool,
}

impl Outcome {
    /// Tail of the status message; empty when every file went through.
    fn summary(&self, planned: usize) -> String {
        let mut text = String::new();
        if self.cancelled {
            let left = planned - self.done - self.failed.len();
            text.push_str(&format!(", cancelled with {left} left"));
        }
        if let Some(first) = self.failed.first() {
            text.push_str(&format!(", {} failed, first: {first}", self.failed.len()));
        }
        text
    }
}

/// Bumped by the Cancel button; every running transfer watches it.
// ponytail: cancels all running transfers at once. Give each job its own
// channel when transfers get a list with a button per row.
static CANCEL: LazyLock<tokio::sync::watch::Sender<u64>> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Where a previewed image comes from.
/// A file that is previewed or edited.
#[derive(Clone)]
enum PreviewSource {
    Remote {
        client: Remote,
        bucket: String,
        key: String,
    },
    Local(PathBuf),
}

/// An image the preview shows, or can step to.
#[derive(Clone)]
struct PreviewItem {
    name: String,
    size: u64,
    source: PreviewSource,
}

/// A decoded preview. SVG becomes an image only on the UI thread.
enum Decoded {
    Pixels(slint::SharedPixelBuffer<slint::Rgba8Pixel>, u32, u32),
    Svg(Vec<u8>),
}

/// The text file open in the editor.
struct Editor {
    name: String,
    source: PreviewSource,
    /// The file's bytes when it was opened or last saved, to notice a file
    /// that changed underneath.
    original: Vec<u8>,
    /// The text that matches `original`.
    saved: String,
    crlf: bool,
    lines: usize,
    read_only: bool,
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum SortColumn {
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SortOrder {
    column: SortColumn,
    descending: bool,
}

impl Default for SortOrder {
    /// Newest first.
    fn default() -> Self {
        SortOrder {
            column: SortColumn::Modified,
            descending: true,
        }
    }
}

/// What a listing row needs to be sorted: S3 entries and local files alike.
trait Sortable {
    fn is_dir(&self) -> bool;
    fn name(&self) -> &str;
    fn size(&self) -> u64;
    fn modified(&self) -> Option<i64>;
}

impl Sortable for Entry {
    fn is_dir(&self) -> bool {
        self.is_dir
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> Option<i64> {
        self.modified
    }
}

impl Sortable for LocalEntry {
    fn is_dir(&self) -> bool {
        self.is_dir
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> Option<i64> {
        self.modified
    }
}

impl SortOrder {
    /// Folders always come before files. Ties fall back to the name.
    fn compare<T: Sortable>(self, a: &T, b: &T) -> std::cmp::Ordering {
        let by_column = match self.column {
            SortColumn::Name => a.name().cmp(b.name()),
            SortColumn::Size => a.size().cmp(&b.size()),
            SortColumn::Modified => a.modified().cmp(&b.modified()),
        };
        let by_column = if self.descending {
            by_column.reverse()
        } else {
            by_column
        };
        b.is_dir()
            .cmp(&a.is_dir())
            .then(by_column)
            .then_with(|| a.name().cmp(b.name()))
    }

    /// Sorts a listing, keeping each entry's selection flag with it.
    fn apply<T: Sortable>(self, entries: &mut Vec<T>, selected: &mut Vec<bool>) {
        let mut rows: Vec<(T, bool)> = std::mem::take(entries)
            .into_iter()
            .zip(std::mem::take(selected))
            .collect();
        rows.sort_by(|a, b| self.compare(&a.0, &b.0));
        (*entries, *selected) = rows.into_iter().unzip();
    }

    /// Header click: a new column starts in its natural direction, the
    /// current column flips.
    fn clicked(self, column: SortColumn) -> SortOrder {
        SortOrder {
            column,
            descending: if self.column == column {
                !self.descending
            } else {
                column != SortColumn::Name
            },
        }
    }

    /// Column number used by the UI.
    fn column_index(self) -> i32 {
        match self.column {
            SortColumn::Name => 0,
            SortColumn::Size => 1,
            SortColumn::Modified => 2,
        }
    }
}

impl SortColumn {
    fn from_index(index: i32) -> SortColumn {
        match index {
            0 => SortColumn::Name,
            1 => SortColumn::Size,
            _ => SortColumn::Modified,
        }
    }
}

/// Larger images are not downloaded for preview.
const MAX_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;
/// Longest side of the decoded preview, in pixels.
const MAX_PREVIEW_SIDE: u32 = 2048;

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

/// A running transfer shown in the status bar. Removed from the UI on drop.
struct Job {
    id: u64,
    done: AtomicU64,
    total: u64,
    last_push: Mutex<Instant>,
}

impl Job {
    fn start(total: u64) -> Arc<Job> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let job = Arc::new(Job {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            done: AtomicU64::new(0),
            total,
            last_push: Mutex::new(Instant::now()),
        });
        job.push();
        job
    }

    fn add(&self, bytes: u64) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
        let mut last = self.last_push.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(100) {
            *last = Instant::now();
            drop(last);
            self.push();
        }
    }

    fn push(&self) {
        let (id, done, total) = (self.id, self.done.load(Ordering::Relaxed), self.total);
        on_ui(move |app| {
            app.state.borrow_mut().transfers.insert(id, (done, total));
            app.sync_transfers();
        });
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let id = self.id;
        on_ui(move |app| {
            app.state.borrow_mut().transfers.remove(&id);
            app.sync_transfers();
        });
    }
}

impl App {
    fn ui(&self) -> MainWindow {
        self.ui.unwrap()
    }

    // ---- UI sync ---------------------------------------------------------

    fn sync_servers(&self) {
        let st = self.state.borrow();
        let items: Vec<ServerItem> = st
            .config
            .servers
            .iter()
            .map(|s| ServerItem {
                name: s.name.as_str().into(),
                endpoint: match s.protocol {
                    Protocol::Sftp => format!("sftp://{}", s.host).into(),
                    Protocol::Ftp => format!("ftp://{}", s.host).into(),
                    Protocol::Ftps => format!("ftps://{}", s.host).into(),
                    Protocol::S3 if s.endpoint.is_empty() => format!("AWS {}", s.region).into(),
                    Protocol::S3 => s.endpoint.as_str().into(),
                },
            })
            .collect();
        let ui = self.ui();
        if ui.get_selected_server() >= items.len() as i32 {
            ui.set_selected_server(-1);
        }
        ui.set_servers(ModelRc::new(VecModel::from(items)));
    }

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

    fn sync_transfers(&self) {
        let st = self.state.borrow();
        let ui = self.ui();
        let count = st.transfers.len();
        let done: u64 = st.transfers.values().map(|t| t.0).sum();
        let total: u64 = st.transfers.values().map(|t| t.1).sum();
        ui.set_transfer_count(count as i32);
        ui.set_transfer_progress(if total == 0 {
            0.0
        } else {
            (done as f32 / total as f32).min(1.0)
        });
        ui.set_transfer_text(
            format!(
                "{count} transfer(s) · {} / {}",
                format_size(done),
                format_size(total)
            )
            .into(),
        );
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

    // ---- Servers ---------------------------------------------------------

    /// `duplicate` opens a copy of the profile at `index` as a new one.
    fn open_server_dialog(&self, index: Option<usize>, duplicate: bool) {
        let profile = {
            let mut st = self.state.borrow_mut();
            let mut profile = match index {
                Some(i) => match st.config.servers.get(i) {
                    Some(p) => p.clone(),
                    None => return,
                },
                None => ServerProfile {
                    region: "us-east-1".into(),
                    ..Default::default()
                },
            };
            if duplicate {
                profile.name.push_str(" copy");
            }
            st.editing = index.filter(|_| !duplicate);
            profile
        };
        let ui = self.ui();
        ui.set_server_dialog_title(
            if index.is_some() && !duplicate {
                "Edit server"
            } else {
                "Add server"
            }
            .into(),
        );
        ui.set_form_name(profile.name.into());
        ui.set_form_endpoint(profile.endpoint.into());
        ui.set_form_region(profile.region.into());
        ui.set_form_access_key(profile.access_key.into());
        ui.set_form_secret_key(profile.secret_key.into());
        ui.set_form_bucket(profile.bucket.into());
        ui.set_form_path_style(profile.path_style);
        ui.set_form_protocol(profile.protocol as i32);
        ui.set_form_host(profile.host.into());
        ui.set_form_password(profile.password.into());
        ui.set_form_key_file(profile.key_file.into());
        ui.set_form_jump(profile.jump.into());
        ui.set_form_jump_password(profile.jump_password.into());
        ui.set_form_message(SharedString::new());
        ui.set_server_dialog_open(true);
    }

    /// Reads and validates the server form.
    fn form_profile(&self) -> Result<ServerProfile, String> {
        let ui = self.ui();
        let p = ServerProfile {
            name: ui.get_form_name().trim().to_string(),
            endpoint: ui.get_form_endpoint().trim().to_string(),
            region: ui.get_form_region().trim().to_string(),
            access_key: ui.get_form_access_key().trim().to_string(),
            secret_key: ui.get_form_secret_key().trim().to_string(),
            path_style: ui.get_form_path_style(),
            bucket: ui.get_form_bucket().trim().to_string(),
            protocol: Protocol::from_index(ui.get_form_protocol()),
            host: ui.get_form_host().trim().to_string(),
            // Passwords may start or end with a space.
            password: ui.get_form_password().to_string(),
            key_file: ui.get_form_key_file().trim().to_string(),
            jump: ui.get_form_jump().trim().to_string(),
            jump_password: ui.get_form_jump_password().to_string(),
        };
        if p.name.is_empty() {
            return Err("Name is required.".into());
        }
        let default_port = match p.protocol {
            Protocol::S3 => 0,
            Protocol::Sftp => 22,
            Protocol::Ftp | Protocol::Ftps => 21,
        };
        if p.protocol != Protocol::S3 {
            if p.host.is_empty() {
                return Err("Host is required.".into());
            }
            // Jump hosts are an SFTP setting; FTP ignores them.
            let jumps = match p.protocol {
                Protocol::Sftp => p.jump.as_str(),
                _ => "",
            };
            let hosts = jumps.split(',').filter(|j| !j.trim().is_empty());
            for spec in hosts.chain([p.host.as_str()]) {
                // FTP without a user logs in as anonymous.
                if p.protocol.is_ftp() && !spec.contains('@') {
                    continue;
                }
                sftp::parse_host(spec, default_port).map_err(|e| format!("{e:#}."))?;
            }
            return Ok(p);
        }
        if !p.endpoint.is_empty()
            && !p.endpoint.starts_with("http://")
            && !p.endpoint.starts_with("https://")
        {
            return Err("Endpoint URL must start with http:// or https://".into());
        }
        if p.access_key.is_empty() || p.secret_key.is_empty() {
            return Err("Access key and secret key are required.".into());
        }
        Ok(p)
    }

    fn save_server(&self) {
        let ui = self.ui();
        let profile = match self.form_profile() {
            Ok(p) => p,
            Err(msg) => return ui.set_form_message(msg.into()),
        };
        let saved = {
            let mut st = self.state.borrow_mut();
            let mut config = st.config.clone();
            match st.editing {
                Some(i) if i < config.servers.len() => config.servers[i] = profile,
                _ => config.servers.push(profile),
            }
            // Keep the in-memory list unchanged when the write fails.
            config.save_to(&st.config_path).map(|()| st.config = config)
        };
        match saved {
            Ok(()) => {
                ui.set_server_dialog_open(false);
                self.sync_servers();
            }
            Err(e) => ui.set_form_message(format!("Save failed: {e:#}").into()),
        }
    }

    fn browse_key_file(&self) {
        self.rt.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("SSH private key");
            if let Some(ssh) = std::env::home_dir().map(|h| h.join(".ssh")) {
                dialog = dialog.set_directory(ssh);
            }
            if let Some(file) = dialog.pick_file().await {
                let path = file.path().display().to_string();
                on_ui(move |app| app.ui().set_form_key_file(path.into()));
            }
        });
    }

    fn test_server(&self) {
        let ui = self.ui();
        let profile = match self.form_profile() {
            Ok(p) => p,
            Err(msg) => return ui.set_form_message(msg.into()),
        };
        ui.set_form_message("Testing…".into());
        let _guard = self.rt.enter();
        let client = Remote::new(&profile);
        self.rt.spawn(async move {
            let msg = match client.test_connection(&profile.bucket).await {
                Ok(m) => m,
                Err(e) => format!("Connection failed: {e:#}"),
            };
            on_ui(move |app| app.ui().set_form_message(msg.into()));
        });
    }

    fn ask_delete_server(&self, index: usize) {
        let name = {
            let mut st = self.state.borrow_mut();
            let Some(p) = st.config.servers.get(index) else {
                return;
            };
            let name = p.name.clone();
            st.pending = Some(Pending::DeleteServer(index));
            name
        };
        self.open_confirm(
            "Confirm delete",
            "Delete",
            format!("Remove server \"{name}\" from the saved settings?"),
        );
    }

    fn connect(&self, index: usize) {
        let Some(profile) = self.state.borrow().config.servers.get(index).cloned() else {
            return;
        };
        let client = {
            let _guard = self.rt.enter();
            Remote::new(&profile)
        };
        let tab_client = client.clone();
        let id = {
            let mut st = self.state.borrow_mut();
            st.next_tab_id += 1;
            let id = st.next_tab_id;
            st.tabs.push(Tab {
                id,
                title: profile.name.clone(),
                client: tab_client,
                // SFTP and FTP have no buckets: one unnamed, pinned bucket
                // holds the whole remote file system.
                bucket: match profile.protocol {
                    Protocol::S3 => (!profile.bucket.is_empty()).then(|| profile.bucket.clone()),
                    _ => Some(String::new()),
                },
                prefix: String::new(),
                entries: Vec::new(),
                selected: Vec::new(),
                status: String::new(),
                busy: false,
                next_token: None,
                filter: String::new(),
                connecting: true,
                pinned_bucket: profile.protocol != Protocol::S3 || !profile.bucket.is_empty(),
                generation: 0,
            });
            st.active = Some(st.tabs.len() - 1);
            id
        };
        self.reset_search_box();
        if profile.protocol == Protocol::S3 {
            return self.load(id);
        }
        // The start folder is known only once connected.
        if let Some(t) = self.state.borrow_mut().tab_mut(id) {
            t.busy = true;
            t.status = "Connecting…".into();
        }
        self.sync_view();
        self.rt.spawn(async move {
            let start = client.start_prefix().await;
            on_ui(move |app| match start {
                Ok(prefix) => {
                    if let Some(t) = app.state.borrow_mut().tab_mut(id) {
                        t.prefix = prefix;
                    }
                    app.load(id);
                }
                Err(e) => app.loaded(id, 0, Err(e)),
            });
        });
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

    /// Previews the image at `index` of the active tab's entries; the
    /// other images on screen can be stepped to.
    fn preview_remote(&self, index: usize) {
        let (items, pos) = {
            let st = self.state.borrow();
            let Some(t) = st.active_tab() else { return };
            let Some(bucket) = &t.bucket else { return };
            let images = st
                .visible
                .iter()
                .map(|&i| (i, &t.entries[i]))
                .filter(|(_, e)| !e.is_dir && is_image(&e.name))
                .map(|(i, e)| {
                    let item = PreviewItem {
                        name: e.name.clone(),
                        size: e.size,
                        source: PreviewSource::Remote {
                            client: t.client.clone(),
                            bucket: bucket.clone(),
                            key: e.key.clone(),
                        },
                    };
                    (i, item)
                });
            preview_list(images, index)
        };
        self.open_preview(items, pos);
    }

    /// Like [`App::preview_remote`], for the local pane.
    fn preview_local(&self, index: usize) {
        let (items, pos) = {
            let st = self.state.borrow();
            let images = st
                .local_entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.is_dir && is_image(&e.name))
                .map(|(i, e)| {
                    let item = PreviewItem {
                        name: e.name.clone(),
                        size: e.size,
                        source: PreviewSource::Local(e.path.clone()),
                    };
                    (i, item)
                });
            preview_list(images, index)
        };
        self.open_preview(items, pos);
    }

    fn open_preview(&self, items: Vec<PreviewItem>, pos: usize) {
        if items.is_empty() {
            return;
        }
        {
            let mut st = self.state.borrow_mut();
            st.preview_items = items;
            st.preview_pos = pos;
        }
        self.show_preview();
    }

    /// Previous (-1) or next (1) image of the folder.
    fn preview_step(&self, delta: i32) {
        {
            let mut st = self.state.borrow_mut();
            let next = st.preview_pos as i64 + i64::from(delta);
            if next < 0 || next >= st.preview_items.len() as i64 {
                return;
            }
            st.preview_pos = next as usize;
        }
        self.show_preview();
    }

    /// Opens the preview overlay on the current item and loads the image in
    /// the background.
    fn show_preview(&self) {
        let (item, pos, count, generation) = {
            let mut st = self.state.borrow_mut();
            let Some(item) = st.preview_items.get(st.preview_pos).cloned() else {
                return;
            };
            st.preview_generation += 1;
            (
                item,
                st.preview_pos,
                st.preview_items.len(),
                st.preview_generation,
            )
        };
        let PreviewItem { name, size, source } = item;
        // "3 of 12 · " when there is more than one image.
        let place = if count > 1 {
            format!("{} of {count} · ", pos + 1)
        } else {
            String::new()
        };
        let ui = self.ui();
        ui.set_preview_title(name.as_str().into());
        ui.set_preview_info(format!("{place}{}", format_size(size)).into());
        ui.set_preview_image(slint::Image::default());
        ui.set_preview_has_prev(pos > 0);
        ui.set_preview_has_next(pos + 1 < count);
        ui.set_preview_open(true);
        if size > MAX_PREVIEW_BYTES {
            ui.set_preview_message("Too large to preview.".into());
            return;
        }
        ui.set_preview_message("Loading…".into());
        self.rt.spawn(async move {
            let result = load_preview(&name, source).await;
            on_ui(move |app| {
                let ui = app.ui();
                // Closed, or replaced by a newer preview.
                if app.state.borrow().preview_generation != generation || !ui.get_preview_open() {
                    return;
                }
                let image = result.and_then(|decoded| match decoded {
                    Decoded::Pixels(pixels, w, h) => Ok((slint::Image::from_rgba8(pixels), w, h)),
                    Decoded::Svg(bytes) => slint::Image::load_from_svg_data(&bytes)
                        .map(|img| {
                            let s = img.size();
                            (img, s.width, s.height)
                        })
                        .map_err(|_| anyhow::anyhow!("not a valid SVG drawing")),
                });
                match image {
                    Ok((image, width, height)) => {
                        ui.set_preview_image(image);
                        ui.set_preview_info(
                            format!("{place}{width} × {height} · {}", format_size(size)).into(),
                        );
                        ui.set_preview_message(SharedString::new());
                    }
                    Err(e) => ui.set_preview_message(format!("Cannot preview: {e:#}").into()),
                }
            });
        });
    }

    // ---- Text editor ----------------------------------------------------

    /// Opens a text file in the editor. Anything else is refused with a
    /// message in the status bar.
    /// A file larger than [`editor::MAX_BYTES`] opens read only, showing
    /// the whole lines of its start.
    fn open_editor(&self, name: String, size: u64, source: PreviewSource) {
        let partial = size > editor::MAX_BYTES;
        self.notify(format!("Opening {name}…"));
        self.rt.spawn(async move {
            let bytes = if partial {
                read_source_head(&source, editor::MAX_BYTES)
                    .await
                    .map(editor::whole_lines)
            } else {
                read_source(&source).await
            };
            let read_only = partial
                || match &source {
                    // Opening for writing changes nothing and answers the question.
                    PreviewSource::Local(path) => {
                        std::fs::OpenOptions::new().write(true).open(path).is_err()
                    }
                    // ponytail: a server only says so when the save fails.
                    PreviewSource::Remote { .. } => false,
                };
            on_ui(move |app| {
                let bytes = match bytes {
                    Ok(bytes) => bytes,
                    Err(e) => return app.notify(format!("Cannot open {name}: {e:#}")),
                };
                let doc = match editor::decode(&name, bytes.clone()) {
                    Ok(doc) => doc,
                    Err(why) => return app.notify(format!("{name} {why}")),
                };
                let path = match &source {
                    PreviewSource::Local(path) => path.display().to_string(),
                    PreviewSource::Remote {
                        client,
                        bucket,
                        key,
                    } => client.uri(bucket, key),
                };
                let lines = editor::line_count(&doc.text);
                let ui = app.ui();
                ui.set_editor_name(name.as_str().into());
                ui.set_editor_path(path.into());
                ui.set_editor_text(doc.text.as_str().into());
                ui.set_editor_lines(editor::line_numbers(lines).into());
                ui.set_editor_dirty(false);
                ui.set_editor_read_only(read_only);
                let message = if partial {
                    format!(
                        "Read only · first {} of {} shown",
                        format_size(bytes.len() as u64),
                        format_size(size)
                    )
                } else if read_only {
                    "Read only".to_string()
                } else {
                    String::new()
                };
                ui.set_editor_message(message.into());
                app.state.borrow_mut().editor = Some(Editor {
                    name: name.clone(),
                    source,
                    original: bytes,
                    saved: doc.text,
                    crlf: doc.crlf,
                    lines,
                    read_only,
                });
                app.notify(format!("Opened {name}."));
                ui.set_editor_open(true);
            });
        });
    }

    fn editor_edited(&self, text: &str) {
        let ui = self.ui();
        let mut st = self.state.borrow_mut();
        let Some(ed) = st.editor.as_mut() else { return };
        ui.set_editor_dirty(text != ed.saved);
        let lines = editor::line_count(text);
        if lines != ed.lines {
            ed.lines = lines;
            ui.set_editor_lines(editor::line_numbers(lines).into());
        }
    }

    /// Save was asked for: checks whether the file changed underneath, then
    /// asks before overwriting it.
    fn editor_save(&self, close_after: bool) {
        let (name, source, original) = {
            let st = self.state.borrow();
            match &st.editor {
                Some(ed) if !ed.read_only => {
                    (ed.name.clone(), ed.source.clone(), ed.original.clone())
                }
                _ => return,
            }
        };
        self.rt.spawn(async move {
            let warning = match read_source(&source).await {
                Ok(now) if now == original => String::new(),
                Ok(_) => "\n\nWarning: the file has changed since it was opened. \
                          Overwriting discards those changes."
                    .to_string(),
                Err(e) => format!("\n\nWarning: the file can no longer be read ({e:#})."),
            };
            on_ui(move |app| {
                app.state.borrow_mut().pending = Some(Pending::SaveEdit { close_after });
                app.open_confirm(
                    "Overwrite file",
                    "Overwrite",
                    format!("Overwrite {name}?{warning}"),
                );
            });
        });
    }

    /// The overwrite was confirmed.
    fn editor_write(&self, close_after: bool) {
        let ui = self.ui();
        let text = ui.get_editor_text().to_string();
        let (source, bytes) = {
            let st = self.state.borrow();
            let Some(ed) = &st.editor else { return };
            (ed.source.clone(), editor::encode(&text, ed.crlf))
        };
        ui.set_editor_message("Saving…".into());
        self.rt.spawn(async move {
            let result = write_source(&source, &bytes).await;
            on_ui(move |app| {
                let ui = app.ui();
                if let Err(e) = result {
                    // The editor stays open, so nothing typed is lost.
                    return ui.set_editor_message(format!("Save failed: {e:#}").into());
                }
                {
                    let mut st = app.state.borrow_mut();
                    let Some(ed) = st.editor.as_mut() else { return };
                    ui.set_editor_dirty(ui.get_editor_text() != text.as_str());
                    ed.original = bytes;
                    ed.saved = text;
                }
                ui.set_editor_message("Saved".into());
                // The listing shows the new size and time.
                match source {
                    PreviewSource::Local(_) => app.local_load(),
                    PreviewSource::Remote { .. } => app.refresh(),
                }
                if close_after {
                    app.editor_discard();
                }
            });
        });
    }

    /// Close was asked for: unsaved changes get a question first.
    fn editor_close(&self) {
        let ui = self.ui();
        if ui.get_editor_dirty() {
            ui.set_editor_close_open(true);
        } else {
            self.editor_discard();
        }
    }

    /// Closes the editor without saving.
    fn editor_discard(&self) {
        self.state.borrow_mut().editor = None;
        let ui = self.ui();
        ui.set_editor_open(false);
        ui.set_editor_text(SharedString::new());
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

    // ---- File operations -------------------------------------------------

    fn upload(&self) {
        if self.active_target().is_none() {
            return;
        }
        self.rt.spawn(async move {
            let Some(files) = rfd::AsyncFileDialog::new()
                .set_title("Upload files")
                .pick_files()
                .await
            else {
                return;
            };
            let paths: Vec<PathBuf> = files.iter().map(|f| f.path().to_path_buf()).collect();
            on_ui(move |app| app.upload_paths(paths));
        });
    }

    fn download(&self) {
        self.download_to(None);
    }

    /// Downloads the selected entries into `dest`, or into a folder the user
    /// picks when `dest` is `None`.
    fn download_to(&self, dest: Option<PathBuf>) {
        let Some((tab_id, client, bucket, _)) = self.active_target() else {
            return;
        };
        let items = self
            .state
            .borrow()
            .active_tab()
            .map(Tab::selected_entries)
            .unwrap_or_default();
        if items.is_empty() {
            return self.notify("Select files or folders to download first.".into());
        }
        self.rt.spawn(async move {
            let dest = match dest {
                Some(d) => d,
                None => {
                    let Some(dir) = rfd::AsyncFileDialog::new()
                        .set_title("Download to folder")
                        .pick_folder()
                        .await
                    else {
                        return;
                    };
                    dir.path().to_path_buf()
                }
            };
            let plan = plan_download(tab_id, client, bucket, &items, dest).await;
            on_ui(move |app| app.transfer_planned(tab_id, plan));
        });
    }

    /// Uploads local files and folders into the active tab's folder.
    fn upload_paths(&self, paths: Vec<PathBuf>) {
        let Some((tab_id, client, bucket, prefix)) = self.active_target() else {
            return self.notify("Open a bucket before uploading.".into());
        };
        if paths.is_empty() {
            return;
        }
        self.rt.spawn(async move {
            let plan = plan_upload(tab_id, client, bucket, prefix, paths).await;
            on_ui(move |app| app.transfer_planned(tab_id, plan));
        });
    }

    /// Starts a planned transfer, or asks first when it would overwrite files.
    fn transfer_planned(&self, tab_id: u64, plan: Result<Transfer>) {
        let plan = match plan {
            Ok(p) => p,
            Err(e) => return self.set_status(tab_id, format!("Error: {e:#}")),
        };
        if !plan.files.iter().any(|f| f.exists) {
            return self.run_transfer(plan, 0, "");
        }
        let text = plan.conflict_text();
        let unchanged = plan.unchanged_count() > 0;
        self.state.borrow_mut().pending_transfer = Some(plan);
        let ui = self.ui();
        ui.set_conflict_text(text.into());
        ui.set_conflict_can_skip_unchanged(unchanged);
        ui.set_conflict_open(true);
    }

    /// Answer to the overwrite question: 0 overwrite, 1 skip existing files,
    /// 3 skip unchanged files, anything else cancels.
    fn conflict_choice(&self, choice: i32) {
        let Some(mut plan) = self.state.borrow_mut().pending_transfer.take() else {
            return;
        };
        let before = plan.files.len();
        let why = match choice {
            0 => "",
            1 => {
                plan.files.retain(|f| !f.exists);
                "existing"
            }
            3 => {
                plan.files.retain(|f| !f.unchanged);
                "unchanged"
            }
            _ => return self.set_status(plan.tab_id, "Cancelled, nothing was transferred.".into()),
        };
        let skipped = before - plan.files.len();
        self.run_transfer(plan, skipped, why);
    }

    /// `skipped` files, left out because they are `why`, are only reported
    /// in the final status.
    fn run_transfer(&self, plan: Transfer, skipped: usize, why: &'static str) {
        self.rt.spawn(async move {
            let out = plan.run().await;
            on_ui(move |app| {
                let mut msg = match &plan.kind {
                    TransferKind::Download { dest } => {
                        format!("Downloaded {} file(s) to {}", out.done, dest.display())
                    }
                    TransferKind::Upload { .. } => format!("Uploaded {} file(s)", out.done),
                };
                msg.push_str(&out.summary(plan.files.len()));
                if skipped > 0 {
                    msg.push_str(&format!(", skipped {skipped} {why}"));
                }
                if plan.skipped_unsafe > 0 {
                    msg.push_str(&format!(
                        ", skipped {} with unsafe names",
                        plan.skipped_unsafe
                    ));
                }
                app.set_status(plan.tab_id, msg);
                // A failed batch may still have transferred some files.
                match &plan.kind {
                    TransferKind::Download { dest } => {
                        if app.state.borrow().local_dir == *dest {
                            app.local_load();
                        }
                    }
                    TransferKind::Upload { prefix } => {
                        app.reload_if_at(plan.tab_id, &plan.bucket, prefix);
                    }
                }
            });
        });
    }

    // ---- Local pane ------------------------------------------------------

    fn sync_local(&self) {
        let st = self.state.borrow();
        let ui = self.ui();
        ui.set_local_path(st.local_dir.display().to_string().into());
        ui.set_local_status(st.local_status.as_str().into());
        ui.set_local_sort_column(st.local_sort.column_index());
        ui.set_local_sort_descending(st.local_sort.descending);
        let rows: Vec<FileEntry> = st
            .local_entries
            .iter()
            .zip(&st.local_selected)
            .map(|(e, sel)| FileEntry {
                name: e.name.as_str().into(),
                is_dir: e.is_dir,
                is_image: !e.is_dir && is_image(&e.name),
                is_svg: !e.is_dir && is_svg(&e.name),
                is_hidden: is_hidden(&e.name),
                size: if e.is_dir {
                    SharedString::new()
                } else {
                    format_size(e.size).into()
                },
                modified: e.modified.map(format_time).unwrap_or_default().into(),
                selected: *sel,
            })
            .collect();
        self.local_rows.set_vec(rows);
    }

    /// Reads the local pane's folder in the background.
    fn local_load(&self) {
        self.local_load_with_status(None);
    }

    /// Like [`App::local_load`]; `status` replaces the item count, to keep
    /// the result of the operation that caused the reload.
    fn local_load_with_status(&self, status: Option<String>) {
        let (dir, generation, hide) = {
            let mut st = self.state.borrow_mut();
            st.local_generation += 1;
            (
                st.local_dir.clone(),
                st.local_generation,
                st.config.hide_hidden,
            )
        };
        self.rt.spawn_blocking(move || {
            // (entries, how many hidden ones were left out)
            let result = read_local_dir(&dir).map(|mut entries| {
                let before = entries.len();
                if hide {
                    entries.retain(|e| !is_hidden(&e.name));
                }
                let left_out = before - entries.len();
                (entries, left_out)
            });
            on_ui(move |app| {
                {
                    let mut st = app.state.borrow_mut();
                    if st.local_generation != generation {
                        return;
                    }
                    match result {
                        Ok((entries, left_out)) => {
                            st.local_status = status.unwrap_or_else(|| {
                                let mut s = format!("{} item(s)", entries.len());
                                if left_out > 0 {
                                    s.push_str(&format!(", {left_out} hidden"));
                                }
                                s
                            });
                            st.local_selected = vec![false; entries.len()];
                            st.local_entries = entries;
                            let st = &mut *st;
                            st.local_sort
                                .apply(&mut st.local_entries, &mut st.local_selected);
                        }
                        Err(e) => {
                            st.local_status = format!("Error: {e:#}");
                            st.local_entries.clear();
                            st.local_selected.clear();
                        }
                    }
                }
                app.sync_local();
            });
        });
    }

    fn local_sort_by(&self, column: SortColumn) {
        {
            let mut st = self.state.borrow_mut();
            let st = &mut *st;
            st.local_sort = st.local_sort.clicked(column);
            st.local_sort
                .apply(&mut st.local_entries, &mut st.local_selected);
        }
        self.sync_local();
    }

    fn local_open_dir(&self, dir: PathBuf) {
        self.state.borrow_mut().local_dir = dir;
        self.local_load();
    }

    fn local_up(&self) {
        let parent = self.state.borrow().local_dir.parent().map(PathBuf::from);
        if let Some(parent) = parent {
            self.local_open_dir(parent);
        }
    }

    fn local_choose(&self) {
        self.rt.spawn(async move {
            let Some(dir) = rfd::AsyncFileDialog::new()
                .set_title("Local folder")
                .pick_folder()
                .await
            else {
                return;
            };
            let dir = dir.path().to_path_buf();
            on_ui(move |app| app.local_open_dir(dir));
        });
    }

    /// Shows the local selection in the rows on screen.
    fn sync_local_selection(&self) {
        let selected = self.state.borrow().local_selected.clone();
        for (i, sel) in selected.into_iter().enumerate() {
            if let Some(mut row) = self.local_rows.row_data(i)
                && row.selected != sel
            {
                row.selected = sel;
                self.local_rows.set_row_data(i, row);
            }
        }
    }

    fn local_row_clicked(&self, index: usize, toggle: bool) {
        {
            let mut st = self.state.borrow_mut();
            if index >= st.local_selected.len() {
                return;
            }
            st.local_anchor = index;
            if toggle {
                st.local_selected[index] = !st.local_selected[index];
            } else {
                for (i, sel) in st.local_selected.iter_mut().enumerate() {
                    *sel = i == index;
                }
            }
        }
        self.sync_local_selection();
    }

    /// Shift+click: selects the rows from the last clicked one to `index`.
    fn local_row_range(&self, index: usize) {
        {
            let mut st = self.state.borrow_mut();
            if index >= st.local_selected.len() {
                return;
            }
            let anchor = st.local_anchor.min(st.local_selected.len() - 1);
            st.local_selected.fill(false);
            st.local_selected[anchor.min(index)..=anchor.max(index)].fill(true);
        }
        self.sync_local_selection();
    }

    /// Press without Ctrl: keeps a selection that contains the row.
    fn local_row_context(&self, index: usize) {
        let already = self.state.borrow().local_selected.get(index) == Some(&true);
        if !already {
            self.local_row_clicked(index, false);
        }
    }

    fn local_row_activated(&self, index: usize) {
        let Some(entry) = self.state.borrow().local_entries.get(index).cloned() else {
            return;
        };
        if entry.is_dir {
            self.local_open_dir(entry.path);
        } else if is_image(&entry.name) {
            self.preview_local(index);
        } else {
            self.open_editor(entry.name, entry.size, PreviewSource::Local(entry.path));
        }
    }

    /// "Edit as Text" on a server file.
    fn row_edit(&self, row: usize) {
        let Some(index) = self.entry_index(row) else {
            return;
        };
        let target = {
            let st = self.state.borrow();
            let Some(t) = st.active_tab() else { return };
            match (&t.bucket, t.entries.get(index)) {
                (Some(bucket), Some(e)) if !e.is_dir => Some((
                    e.name.clone(),
                    e.size,
                    PreviewSource::Remote {
                        client: t.client.clone(),
                        bucket: bucket.clone(),
                        key: e.key.clone(),
                    },
                )),
                _ => None,
            }
        };
        if let Some((name, size, source)) = target {
            self.open_editor(name, size, source);
        }
    }

    fn local_row_edit(&self, index: usize) {
        let Some(entry) = self.state.borrow().local_entries.get(index).cloned() else {
            return;
        };
        if !entry.is_dir {
            self.open_editor(entry.name, entry.size, PreviewSource::Local(entry.path));
        }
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

    // ---- Local file operations -------------------------------------------

    fn local_selected_entries(&self) -> Vec<LocalEntry> {
        let st = self.state.borrow();
        st.local_entries
            .iter()
            .zip(&st.local_selected)
            .filter(|(_, sel)| **sel)
            .map(|(e, _)| e.clone())
            .collect()
    }

    /// Runs a local file operation in the background, then shows its result
    /// and reloads the local pane.
    fn local_op(&self, op: impl FnOnce() -> Result<String> + Send + 'static) {
        self.rt.spawn_blocking(move || {
            let result = op();
            on_ui(move |app| {
                let msg = match result {
                    Ok(m) => m,
                    Err(e) => format!("Error: {e:#}"),
                };
                app.local_load_with_status(Some(msg));
            });
        });
    }

    fn local_create_folder(&self, name: &str) {
        let name = name.trim().to_string();
        if let Err(msg) = check_local_name(&name) {
            return self.local_message(msg);
        }
        let path = self.state.borrow().local_dir.join(&name);
        self.local_op(move || {
            std::fs::create_dir(&path)
                .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", path.display()))?;
            Ok(format!("Created folder {name}."))
        });
    }

    fn local_ask_rename(&self) {
        match &self.local_selected_entries()[..] {
            [one] => self.open_name_dialog(NameMode::LocalRename, &one.name),
            _ => self.local_message("Select one item to rename."),
        }
    }

    fn local_rename(&self, name: &str) {
        let name = name.trim().to_string();
        if let Err(msg) = check_local_name(&name) {
            return self.local_message(msg);
        }
        let [entry] = &self.local_selected_entries()[..] else {
            return;
        };
        if entry.name == name {
            return;
        }
        let from = entry.path.clone();
        self.local_op(move || {
            let to = rename_local(&from, &name)?;
            Ok(format!("Renamed to {}.", to.display()))
        });
    }

    fn local_ask_delete(&self) {
        let items = self.local_selected_entries();
        if items.is_empty() {
            return self.local_message("Select files or folders to delete first.");
        }
        let folders = items.iter().filter(|e| e.is_dir).count();
        let dir = self.state.borrow().local_dir.display().to_string();
        let mut text = format!(
            "Delete {} item(s) from {dir} on this computer?",
            items.len()
        );
        if folders > 0 {
            text.push_str(&format!(
                "\n{folders} folder(s) will be deleted with everything inside."
            ));
        }
        text.push_str("\nThis cannot be undone; nothing goes to the trash.");
        self.state.borrow_mut().pending = Some(Pending::DeleteLocal(
            items.into_iter().map(|e| e.path).collect(),
        ));
        self.open_confirm("Confirm delete", "Delete", text);
    }

    /// Shows a message in the local pane's status line.
    fn local_message(&self, msg: &str) {
        self.state.borrow_mut().local_status = msg.to_string();
        self.sync_local();
    }

    // ---- Keyboard-interactive login --------------------------------------

    /// Shows the questions of an SSH login and keeps where the answers go.
    fn open_prompts(
        &self,
        title: String,
        text: String,
        prompts: Vec<(String, bool)>,
        answer: tokio::sync::oneshot::Sender<Vec<String>>,
    ) {
        // A dialog still open is replaced; its login counts as cancelled.
        self.state.borrow_mut().prompt_answer = Some(answer);
        let fields: Vec<PromptField> = prompts
            .into_iter()
            .map(|(label, echo)| PromptField {
                label: label.trim().into(),
                secret: !echo,
                value: SharedString::new(),
            })
            .collect();
        let ui = self.ui();
        ui.set_prompt_title(title.into());
        ui.set_prompt_text(text.trim().into());
        ui.set_prompt_fields(ModelRc::new(VecModel::from(fields)));
        ui.set_prompt_open(true);
    }

    fn prompt_answered(&self, ok: bool) {
        let Some(answer) = self.state.borrow_mut().prompt_answer.take() else {
            return;
        };
        if ok {
            let fields = self.ui().get_prompt_fields();
            let _ = answer.send(fields.iter().map(|f| f.value.to_string()).collect());
        }
        // Dropping `answer` without sending cancels the login.
        self.ui()
            .set_prompt_fields(ModelRc::new(VecModel::<PromptField>::default()));
    }

    /// Stops every running transfer.
    fn cancel_transfers(&self) {
        CANCEL.send_modify(|n| *n += 1);
    }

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

/// A name for a new or renamed local file: one path component.
fn check_local_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("Name must not be empty.");
    }
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return Err("Name must not contain a path separator.");
    }
    Ok(())
}

/// Renames `from` within its folder. Refuses to replace anything.
fn rename_local(from: &std::path::Path, name: &str) -> Result<PathBuf> {
    let to = from.with_file_name(name);
    // `exists` follows links; a dangling link still takes the name.
    if std::fs::symlink_metadata(&to).is_ok() {
        anyhow::bail!("{} already exists", to.display());
    }
    std::fs::rename(from, &to)
        .map_err(|e| anyhow::anyhow!("cannot rename {}: {e}", from.display()))?;
    Ok(to)
}

/// Deletes a local file or a whole folder. A link is removed itself, never
/// what it points to.
fn delete_local(path: &std::path::Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    let result = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        // On Windows a link to a folder is removed like a folder.
        std::fs::remove_file(path).or_else(|e| match meta.is_symlink() {
            true => std::fs::remove_dir(path),
            false => Err(e),
        })
    };
    result.map_err(|e| anyhow::anyhow!("cannot delete {}: {e}", path.display()))
}

/// Installed as [`sftp::CONFIRM_HOST`]: shows the question in the confirm
/// dialog. Called from the connecting task.
fn confirm_host(question: String) -> tokio::sync::oneshot::Receiver<bool> {
    let (answer, asked) = tokio::sync::oneshot::channel();
    on_ui(move |app| {
        // Replaces a question that was still open, which then counts as
        // answered no.
        app.state.borrow_mut().pending = Some(Pending::TrustHost(answer));
        app.open_confirm("Unknown SSH host", "Trust", question);
    });
    asked
}

/// Installed as [`sftp::ASK_PROMPTS`]: shows the login questions. Called from
/// the connecting task.
fn ask_prompts(
    title: String,
    text: String,
    prompts: Vec<(String, bool)>,
) -> tokio::sync::oneshot::Receiver<Vec<String>> {
    let (answer, asked) = tokio::sync::oneshot::channel();
    on_ui(move |app| app.open_prompts(title, text, prompts, answer));
    asked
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

/// Lists a local folder, unsorted. Follows symlinks; entries that cannot be read
/// are skipped.
fn read_local_dir(dir: &std::path::Path) -> Result<Vec<LocalEntry>> {
    let mut out = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        // Follows symlinks; entries that cannot be read are skipped.
        let Ok(meta) = std::fs::metadata(item.path()) else {
            continue;
        };
        out.push(LocalEntry {
            name,
            path: item.path(),
            is_dir: meta.is_dir(),
            size: meta.len(),
            modified: local_mtime(&meta),
        });
    }
    Ok(out)
}

/// A file to upload: (local path, object key, size and modification time).
type Upload = (PathBuf, String, Stat);

/// Expands files and folders into uploads. Folders are walked recursively;
/// symlinked folders are not followed.
fn collect_uploads(paths: &[PathBuf], prefix: &str) -> Result<Vec<Upload>> {
    fn walk(path: &std::path::Path, key: String, out: &mut Vec<Upload>) -> Result<()> {
        if std::fs::symlink_metadata(path)?.is_dir() {
            for item in std::fs::read_dir(path)? {
                let item = item?;
                let name = item.file_name();
                let Some(name) = name.to_str() else {
                    anyhow::bail!("file name is not valid UTF-8: {}", item.path().display());
                };
                walk(&item.path(), format!("{key}/{name}"), out)?;
            }
        } else if let Ok(meta) = std::fs::metadata(path)
            && meta.is_file()
        {
            out.push((path.to_path_buf(), key, (meta.len(), local_mtime(&meta))));
        }
        Ok(())
    }

    let mut out = Vec::new();
    for p in paths {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            anyhow::bail!("file name is not valid UTF-8: {}", p.display());
        };
        walk(p, format!("{prefix}{name}"), &mut out)?;
    }
    Ok(out)
}

/// Plans an upload of files and whole folders under `prefix`, and finds
/// which objects already exist.
async fn plan_upload(
    tab_id: u64,
    client: Remote,
    bucket: String,
    prefix: String,
    paths: Vec<PathBuf>,
) -> Result<Transfer> {
    let (uploads, tops) = {
        let prefix = prefix.clone();
        tokio::task::spawn_blocking(move || {
            // Top-level targets: (key, is a folder).
            let tops: Vec<(String, bool)> = paths
                .iter()
                .filter_map(|p| {
                    let name = p.file_name()?.to_str()?;
                    Some((format!("{prefix}{name}"), p.is_dir()))
                })
                .collect();
            collect_uploads(&paths, &prefix).map(|u| (u, tops))
        })
        .await??
    };
    // One request per top-level item: a listing for folders, a HEAD for files.
    let mut existing = std::collections::HashMap::new();
    for (key, is_dir) in tops {
        if is_dir {
            let under = client.list_all(&bucket, &format!("{key}/")).await?;
            existing.extend(under.into_iter().map(|(k, size, t)| (k, (size, t))));
        } else if let Some(stat) = client.stat(&bucket, &key).await? {
            existing.insert(key, stat);
        }
    }
    let files = uploads
        .into_iter()
        .map(|(local, key, src)| {
            let dest = existing.get(&key);
            TransferFile {
                exists: dest.is_some(),
                unchanged: dest.is_some_and(|&d| is_unchanged(src, d)),
                local,
                key,
                size: src.0,
            }
        })
        .collect();
    Ok(Transfer {
        tab_id,
        client,
        bucket,
        kind: TransferKind::Upload { prefix },
        files,
        skipped_unsafe: 0,
    })
}

/// Plans a download of entries into `dest`, folders recursively, and finds
/// which local files already exist.
async fn plan_download(
    tab_id: u64,
    client: Remote,
    bucket: String,
    items: &[Entry],
    dest: PathBuf,
) -> Result<Transfer> {
    // (key, path relative to dest, size and modification time)
    let mut found: Vec<(String, String, Stat)> = Vec::new();
    for item in items {
        if !item.is_dir {
            found.push((
                item.key.clone(),
                item.name.clone(),
                (item.size, item.modified),
            ));
            continue;
        }
        for (key, size, modified) in client.list_all(&bucket, &item.key).await? {
            // Folder marker objects have nothing to download.
            if key.ends_with('/') {
                continue;
            }
            let rest = key.strip_prefix(&item.key).unwrap_or(&key);
            found.push((
                key.clone(),
                format!("{}/{rest}", item.name),
                (size, modified),
            ));
        }
    }
    let base = dest.clone();
    let (files, skipped_unsafe) = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut skipped = 0;
        for (key, rel, src) in found {
            let Some(local) = safe_join(&base, &rel) else {
                skipped += 1;
                continue;
            };
            // Follows links, as writing the file will.
            let dest = std::fs::metadata(&local).ok();
            files.push(TransferFile {
                exists: local.exists(),
                unchanged: dest
                    .is_some_and(|m| m.is_file() && is_unchanged(src, (m.len(), local_mtime(&m)))),
                local,
                key,
                size: src.0,
            });
        }
        (files, skipped)
    })
    .await?;
    Ok(Transfer {
        tab_id,
        client,
        bucket,
        kind: TransferKind::Download { dest },
        files,
        skipped_unsafe,
    })
}

/// Reads and decodes an image. Returns the pixels and the original size;
/// large images are scaled down to [`MAX_PREVIEW_SIDE`].
/// A monospace font for the editor. The toolkit wants a real family name,
/// so on Linux fontconfig is asked which one "monospace" means.
// ponytail: fixed names elsewhere; make it a setting if someone asks.
fn monospace_font() -> String {
    if cfg!(windows) {
        return "Consolas".into();
    }
    if cfg!(target_os = "macos") {
        return "Menlo".into();
    }
    std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", "monospace"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .filter(|family| !family.trim().is_empty())
        .unwrap_or_else(|| "DejaVu Sans Mono".into())
}

async fn read_source(source: &PreviewSource) -> Result<Vec<u8>> {
    Ok(match source {
        PreviewSource::Remote {
            client,
            bucket,
            key,
        } => client.get_bytes(bucket, key).await?,
        PreviewSource::Local(path) => tokio::fs::read(path).await?,
    })
}

/// At most the first `limit` bytes of the file.
async fn read_source_head(source: &PreviewSource, limit: u64) -> Result<Vec<u8>> {
    Ok(match source {
        PreviewSource::Remote {
            client,
            bucket,
            key,
        } => client.get_head(bucket, key, limit).await?,
        PreviewSource::Local(path) => {
            use tokio::io::AsyncReadExt;
            let mut out = Vec::new();
            tokio::fs::File::open(path)
                .await?
                .take(limit)
                .read_to_end(&mut out)
                .await?;
            out
        }
    })
}

/// Overwrites the file with `bytes`.
async fn write_source(source: &PreviewSource, bytes: &[u8]) -> Result<()> {
    match source {
        PreviewSource::Local(path) => Ok(tokio::fs::write(path, bytes).await?),
        // Uploads go from a file, so the text takes a detour through one
        // that only this user can read.
        PreviewSource::Remote {
            client,
            bucket,
            key,
        } => {
            let tmp = tempfile::NamedTempFile::new()?;
            tokio::fs::write(tmp.path(), bytes).await?;
            client.upload_file(bucket, key, tmp.path(), &|_| {}).await
        }
    }
}

async fn load_preview(name: &str, source: PreviewSource) -> Result<Decoded> {
    let bytes = read_source(&source).await?;
    if is_svg(name) {
        return Ok(Decoded::Svg(bytes));
    }
    tokio::task::spawn_blocking(move || {
        let img = image::load_from_memory(&bytes)?;
        let (width, height) = (img.width(), img.height());
        let img = if width.max(height) > MAX_PREVIEW_SIDE {
            img.thumbnail(MAX_PREVIEW_SIDE, MAX_PREVIEW_SIDE)
        } else {
            img
        };
        let rgba = img.to_rgba8();
        let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
        );
        Ok(Decoded::Pixels(pixels, width, height))
    })
    .await?
}

/// The images of a list, each with its index in the list, collected for the
/// preview, and the position of the one at `index` among them.
fn preview_list(
    images: impl Iterator<Item = (usize, PreviewItem)>,
    index: usize,
) -> (Vec<PreviewItem>, usize) {
    let mut items = Vec::new();
    let mut pos = 0;
    for (i, item) in images {
        if i == index {
            pos = items.len();
        }
        items.push(item);
    }
    (items, pos)
}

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

    fn entry(name: &str, is_dir: bool, size: u64, modified: Option<i64>) -> Entry {
        Entry {
            name: name.into(),
            key: name.into(),
            is_dir,
            size,
            modified,
        }
    }

    fn sorted(column: SortColumn, descending: bool) -> (Vec<String>, Vec<bool>) {
        let mut entries = vec![
            entry("b.txt", false, 30, Some(100)),
            entry("zdir", true, 0, None),
            entry("a.txt", false, 10, Some(300)),
            entry("c.txt", false, 20, Some(200)),
            entry("adir", true, 0, None),
        ];
        // Only "a.txt" is selected.
        let mut selected = vec![false, false, true, false, false];
        SortOrder { column, descending }.apply(&mut entries, &mut selected);
        (entries.into_iter().map(|e| e.name).collect(), selected)
    }

    #[test]
    fn local_listing_and_upload_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docs/sub")).unwrap();
        std::fs::write(root.join("b.txt"), b"12345").unwrap();
        std::fs::write(root.join("A.txt"), b"1").unwrap();
        std::fs::write(root.join(".hidden"), b"x").unwrap();
        std::fs::write(root.join("docs/one.md"), b"12").unwrap();
        std::fs::write(root.join("docs/sub/two.md"), b"123").unwrap();

        let mut listing = read_local_dir(root).unwrap();
        let mut selected = vec![false; listing.len()];
        SortOrder {
            column: SortColumn::Name,
            descending: false,
        }
        .apply(&mut listing, &mut selected);
        let names: Vec<&str> = listing.iter().map(|e| e.name.as_str()).collect();
        // Folders first, dotfiles and regular files sorted by name ascending.
        assert_eq!(names, ["docs", ".hidden", "A.txt", "b.txt"]);
        assert!(listing[0].is_dir);
        assert_eq!(listing[1].size, 1);
        assert_eq!(listing[3].size, 5);
        assert!(listing[3].modified.is_some());

        let mut uploads =
            collect_uploads(&[root.join("docs"), root.join("b.txt")], "base/").unwrap();
        uploads.sort_by(|a, b| a.1.cmp(&b.1));
        assert!(uploads.iter().all(|u| u.2.1.is_some()));
        let keys: Vec<(&str, u64)> = uploads.iter().map(|u| (u.1.as_str(), u.2.0)).collect();
        assert_eq!(
            keys,
            [
                ("base/b.txt", 5),
                ("base/docs/one.md", 2),
                ("base/docs/sub/two.md", 3)
            ]
        );
    }

    #[test]
    fn conflict_question() {
        let file = |key: &str, exists, unchanged| TransferFile {
            local: PathBuf::from("/src").join(key),
            key: format!("base/{key}"),
            size: 1,
            exists,
            unchanged,
        };
        let plan = Transfer {
            tab_id: 1,
            client: Remote::new(&ServerProfile::default()),
            bucket: "bkt".into(),
            kind: TransferKind::Upload {
                prefix: "base/".into(),
            },
            files: vec![
                file("a.txt", true, false),
                file("d/b.txt", true, false),
                file("c.txt", false, false),
            ],
            skipped_unsafe: 0,
        };
        assert_eq!(
            plan.conflict_text(),
            "2 of 3 file(s) already exist in s3://bkt/base/:\n\n  a.txt\n  d/b.txt"
        );

        let mut plan = plan;
        plan.files[1].unchanged = true;
        assert_eq!(plan.unchanged_count(), 1);
        assert!(
            plan.conflict_text().ends_with(
                "\n\n1 of them have the same size and are not older than the file \
                 being transferred. Skip unchanged leaves those alone and overwrites \
                 the rest."
            ),
            "{}",
            plan.conflict_text()
        );
    }

    #[test]
    fn preview_steps_through_the_images_of_a_list() {
        let item = |name: &str| PreviewItem {
            name: name.into(),
            size: 1,
            source: PreviewSource::Local(PathBuf::from(name)),
        };
        // Rows 0 and 2 are not images and were filtered out by the caller.
        let images = [(1, item("a.png")), (3, item("b.svg")), (4, item("c.jpg"))];
        let (items, pos) = preview_list(images.into_iter(), 3);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["a.png", "b.svg", "c.jpg"]);
        assert_eq!(pos, 1);
    }

    #[tokio::test]
    async fn large_text_opens_with_its_first_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        // 3 MB of 100-byte lines.
        let line = format!("{}\n", "x".repeat(99));
        std::fs::write(&path, line.repeat(30_000)).unwrap();
        let head = read_source_head(&PreviewSource::Local(path), editor::MAX_BYTES)
            .await
            .unwrap();
        assert_eq!(head.len() as u64, editor::MAX_BYTES);
        let head = editor::whole_lines(head);
        assert_eq!(head.len() % 100, 0);
        assert!(editor::decode("big.log", head).is_ok());
    }

    #[test]
    fn svg_drawings_load() {
        let img = slint::Image::load_from_svg_data(include_bytes!("../ui/icons/eye.svg")).unwrap();
        assert_eq!((img.size().width, img.size().height), (24, 24));
        assert!(slint::Image::load_from_svg_data(b"not svg").is_err());
    }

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
    fn unchanged_means_same_size_and_not_older() {
        assert!(is_unchanged((5, Some(100)), (5, Some(100))));
        assert!(is_unchanged((5, Some(100)), (5, Some(200))));
        // Older at the destination: the source may hold newer edits.
        assert!(!is_unchanged((5, Some(200)), (5, Some(100))));
        assert!(!is_unchanged((5, Some(100)), (6, Some(200))));
        // Without both times nothing can be told.
        assert!(!is_unchanged((5, None), (5, Some(200))));
        assert!(!is_unchanged((5, Some(100)), (5, None)));
    }

    /// A failed file does not stop the batch, and Cancel removes the partial
    /// file: `FTP_TEST_HOST=… FTP_TEST_PASSWORD=… cargo test
    /// transfer_failure_and_cancel -- --ignored`
    #[tokio::test]
    #[ignore = "needs an FTP server"]
    async fn transfer_failure_and_cancel() {
        let env = |k| std::env::var(k).unwrap_or_default();
        let client = Remote::new(&ServerProfile {
            protocol: Protocol::Ftp,
            host: env("FTP_TEST_HOST"),
            password: env("FTP_TEST_PASSWORD"),
            ..Default::default()
        });
        let base = client.start_prefix().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        std::fs::write(&small, b"hello").unwrap();
        let big = dir.path().join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(2 * 1024 * 1024 * 1024)
            .unwrap();
        let file = |local: &PathBuf, name: &str| TransferFile {
            local: local.clone(),
            key: format!("{base}{name}"),
            size: 0,
            exists: false,
            unchanged: false,
        };
        let plan = |kind, files| Transfer {
            tab_id: 1,
            client: client.clone(),
            bucket: String::new(),
            kind,
            files,
            skipped_unsafe: 0,
        };

        // The middle file cannot be read; the ones around it still go.
        let up = TransferKind::Upload {
            prefix: base.clone(),
        };
        let files = vec![
            file(&small, "one.txt"),
            file(&dir.path().join("missing"), "two.txt"),
            file(&small, "three.txt"),
        ];
        let out = plan(up, files).run().await;
        assert_eq!((out.done, out.failed.len(), out.cancelled), (2, 1, false));
        assert!(out.failed[0].contains("two.txt"), "{:?}", out.failed);
        assert!(
            client
                .object_exists("", &format!("{base}three.txt"))
                .await
                .unwrap()
        );

        // Cancelled mid-file: the partial upload is removed, the rest is left out.
        let up = TransferKind::Upload {
            prefix: base.clone(),
        };
        let files = vec![file(&big, "big.bin"), file(&small, "after.txt")];
        let plan = plan(up, files);
        let (out, ()) = tokio::join!(plan.run(), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            CANCEL.send_modify(|n| *n += 1);
        });
        assert_eq!((out.done, out.failed.len(), out.cancelled), (0, 0, true));
        assert_eq!(out.summary(2), ", cancelled with 2 left");
        for name in ["big.bin", "after.txt"] {
            assert!(
                !client
                    .object_exists("", &format!("{base}{name}"))
                    .await
                    .unwrap()
            );
        }
        let keys = [format!("{base}one.txt"), format!("{base}three.txt")];
        client.delete_keys("", &keys).await.unwrap();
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

    /// Saving from the editor replaces the file itself and keeps CRLF.
    #[tokio::test]
    async fn editor_overwrites_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, b"one\r\ntwo\r\n").unwrap();
        let source = PreviewSource::Local(path.clone());
        let doc = editor::decode("note.txt", read_source(&source).await.unwrap()).unwrap();
        let edited = doc.text.replace("two", "dua");
        write_source(&source, &editor::encode(&edited, doc.crlf))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one\r\ndua\r\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn outcome_summary() {
        let mut out = Outcome {
            done: 3,
            ..Default::default()
        };
        assert_eq!(out.summary(3), "");
        out.failed = vec!["a.txt: denied".into(), "b.txt: denied".into()];
        assert_eq!(out.summary(5), ", 2 failed, first: a.txt: denied");
        out.cancelled = true;
        assert_eq!(
            out.summary(9),
            ", cancelled with 4 left, 2 failed, first: a.txt: denied"
        );
    }

    #[test]
    fn default_is_newest_first() {
        let order = SortOrder::default();
        let (names, selected) = sorted(order.column, order.descending);
        assert_eq!(names, ["adir", "zdir", "a.txt", "c.txt", "b.txt"]);
        // The selection flag moved with its entry.
        assert_eq!(selected, [false, false, true, false, false]);
    }

    #[test]
    fn sort_columns() {
        let names = |c, d| sorted(c, d).0;
        assert_eq!(
            names(SortColumn::Modified, false),
            ["adir", "zdir", "b.txt", "c.txt", "a.txt"]
        );
        assert_eq!(
            names(SortColumn::Name, false),
            ["adir", "zdir", "a.txt", "b.txt", "c.txt"]
        );
        assert_eq!(
            names(SortColumn::Name, true),
            ["zdir", "adir", "c.txt", "b.txt", "a.txt"]
        );
        assert_eq!(
            names(SortColumn::Size, true),
            ["adir", "zdir", "b.txt", "c.txt", "a.txt"]
        );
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

    #[test]
    fn local_file_operations() {
        assert!(check_local_name("notes.txt").is_ok());
        assert!(check_local_name("").is_err());
        assert!(check_local_name("..").is_err());
        assert!(check_local_name("a/b").is_err());

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "x").unwrap();
        std::fs::write(dir.path().join("b.txt"), "y").unwrap();
        // Renaming never replaces a file.
        let err = rename_local(&a, "b.txt").unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        let c = rename_local(&a, "c.txt").unwrap();
        assert_eq!(c, dir.path().join("c.txt"));
        assert!(!a.exists() && c.exists());

        let sub = dir.path().join("sub");
        std::fs::create_dir_all(sub.join("deep")).unwrap();
        std::fs::write(sub.join("deep/f"), "z").unwrap();
        delete_local(&c).unwrap();
        delete_local(&sub).unwrap();
        assert!(!c.exists() && !sub.exists());
        assert!(delete_local(&sub).is_err());
    }

    /// Deleting a link to a folder removes the link and keeps the folder.
    #[cfg(unix)]
    #[test]
    fn local_delete_keeps_link_targets() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "k").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        delete_local(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target.join("keep").exists());
    }
}
