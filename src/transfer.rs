//! Uploads and downloads: planning, the overwrite question, running and
//! cancelling them, and their progress.

use super::*;
use crate::local::local_mtime;
use crate::s3::Progress;
use std::sync::atomic::AtomicU8;

/// Where one file of a running transfer is, as Cancel needs to know.
const WAITING: u8 = 0;
const RUNNING: u8 = 1;
const FINISHED: u8 = 2;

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

enum TransferKind {
    Download { dest: PathBuf },
    Upload { prefix: String },
}

/// A planned upload or download, ready to run.
pub(crate) struct Transfer {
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

    /// Transfers every file, several at a time (see
    /// [`Remote::parallel_transfers`]). A file that fails is skipped and
    /// reported; Cancel stops the files in progress and leaves out the rest.
    async fn run(&self) -> Outcome {
        use futures_util::StreamExt;
        use futures_util::stream::FuturesUnordered;

        let job = Job::start(self.files.iter().map(|f| f.size).sum());
        let progress = |n| job.add(n);
        let state: Vec<AtomicU8> = self.files.iter().map(|_| AtomicU8::new(WAITING)).collect();
        let mut cancel = CANCEL.subscribe();
        let mut out = Outcome::default();
        // (index, error) of the files that failed, in the order they ended.
        let mut failed = Vec::new();

        let parallel = self.client.parallel_transfers();
        let mut running = FuturesUnordered::new();
        let mut started = 0;
        loop {
            // Topped up as files finish, so at most `parallel` are in flight.
            while running.len() < parallel && started < self.files.len() {
                running.push(self.transfer_one(started, &state[started], &progress));
                started += 1;
            }
            let next = tokio::select! {
                next = running.next() => next,
                _ = cancel.changed() => {
                    out.cancelled = true;
                    break;
                }
            };
            match next {
                Some((_, Ok(()))) => out.done += 1,
                Some((i, Err(e))) => failed.push((i, format!("{}: {e:#}", self.files[i].key))),
                None => break,
            }
        }
        // Stops the transfers still running before cleaning up after them.
        drop(running);
        if out.cancelled {
            for (f, s) in self.files.iter().zip(&state) {
                if s.load(Ordering::Relaxed) == RUNNING {
                    self.discard_partial(f).await;
                }
            }
        }
        // Report failures in the order of the list, not of completion.
        failed.sort_by_key(|(i, _)| *i);
        out.failed = failed.into_iter().map(|(_, e)| e).collect();
        out
    }

    /// Transfers file `i`, keeping `state` up to date for Cancel.
    async fn transfer_one(
        &self,
        i: usize,
        state: &AtomicU8,
        progress: Progress<'_>,
    ) -> (usize, Result<()>) {
        let f = &self.files[i];
        state.store(RUNNING, Ordering::Relaxed);
        let result = match self.kind {
            TransferKind::Download { .. } => {
                self.client
                    .download_file(&self.bucket, &f.key, &f.local, progress)
                    .await
            }
            TransferKind::Upload { .. } => {
                self.client
                    .upload_file(&self.bucket, &f.key, &f.local, progress)
                    .await
            }
        };
        state.store(FINISHED, Ordering::Relaxed);
        (i, result)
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
pub(crate) static CANCEL: LazyLock<tokio::sync::watch::Sender<u64>> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// A running transfer shown in the status bar. Removed from the UI on drop.
pub(crate) struct Job {
    id: u64,
    done: AtomicU64,
    total: u64,
    last_push: Mutex<Instant>,
}

impl Job {
    pub(crate) fn start(total: u64) -> Arc<Job> {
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

    pub(crate) fn add(&self, bytes: u64) {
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

/// A file to upload: (local path, object key, size and modification time).
type Upload = (PathBuf, String, Stat);

/// Expands files and folders into uploads. Folders are walked recursively;
/// symlinked folders are not followed.
pub(crate) fn collect_uploads(paths: &[PathBuf], prefix: &str) -> Result<Vec<Upload>> {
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

impl App {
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

    pub(crate) fn upload(&self) {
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

    pub(crate) fn download(&self) {
        self.download_to(None);
    }

    /// Downloads the selected entries into `dest`, or into a folder the user
    /// picks when `dest` is `None`.
    pub(crate) fn download_to(&self, dest: Option<PathBuf>) {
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
    pub(crate) fn upload_paths(&self, paths: Vec<PathBuf>) {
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
    pub(crate) fn conflict_choice(&self, choice: i32) {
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

    /// Stops every running transfer.
    pub(crate) fn cancel_transfers(&self) {
        CANCEL.send_modify(|n| *n += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    /// Several files and the parts of a multipart upload go at once and
    /// arrive intact, and Cancel aborts the multipart upload:
    /// `S3_TEST_ENDPOINT=http://localhost:9000 S3_TEST_ACCESS_KEY=… \
    /// S3_TEST_SECRET_KEY=… cargo test s3_parallel -- --ignored`
    #[tokio::test]
    #[ignore = "needs an S3 server"]
    async fn s3_parallel_round_trip_and_cancel() {
        let env = |k| std::env::var(k).unwrap_or_default();
        let profile = ServerProfile {
            endpoint: env("S3_TEST_ENDPOINT"),
            access_key: env("S3_TEST_ACCESS_KEY"),
            secret_key: env("S3_TEST_SECRET_KEY"),
            region: "us-east-1".into(),
            path_style: true,
            ..Default::default()
        };
        let client = Remote::new(&profile);
        let Remote::S3(s3c) = &client else {
            unreachable!()
        };
        let bucket = format!("fstasher-test-{}", std::process::id());
        crate::s3::create_bucket(s3c, &bucket).await.unwrap();

        let src = tempfile::tempdir().unwrap();
        let mut names = vec!["index.html".to_string()];
        names.extend((1..=4).map(|i| format!("small-{i}.txt")));
        for (i, name) in names.iter().enumerate() {
            std::fs::write(src.path().join(name), format!("file {i}")).unwrap();
        }
        // 40 MiB of counters: three parts, and a part out of place shows.
        let big: Vec<u8> = (0..10 * 1024 * 1024u32)
            .flat_map(u32::to_le_bytes)
            .collect();
        std::fs::write(src.path().join("big.bin"), &big).unwrap();
        names.push("big.bin".into());

        let plan = |kind, files| Transfer {
            tab_id: 1,
            client: client.clone(),
            bucket: bucket.clone(),
            kind,
            files,
            skipped_unsafe: 0,
        };
        let file = |local: PathBuf, key: String| TransferFile {
            size: std::fs::metadata(&local).map_or(0, |m| m.len()),
            local,
            key,
            exists: false,
            unchanged: false,
        };

        let up: Vec<_> = names
            .iter()
            .map(|n| file(src.path().join(n), format!("up/{n}")))
            .collect();
        let out = plan(
            TransferKind::Upload {
                prefix: "up/".into(),
            },
            up,
        )
        .run()
        .await;
        assert_eq!(
            (out.done, out.failed.len()),
            (names.len(), 0),
            "{:?}",
            out.failed
        );

        let html = s3c
            .head_object()
            .bucket(&bucket)
            .key("up/index.html")
            .send()
            .await
            .unwrap();
        assert_eq!(html.content_type(), Some("text/html"));

        let dest = tempfile::tempdir().unwrap();
        let down: Vec<_> = names
            .iter()
            .map(|n| file(dest.path().join(n), format!("up/{n}")))
            .collect();
        let kind = TransferKind::Download {
            dest: dest.path().to_path_buf(),
        };
        let out = plan(kind, down).run().await;
        assert_eq!(
            (out.done, out.failed.len()),
            (names.len(), 0),
            "{:?}",
            out.failed
        );
        for n in &names {
            assert_eq!(
                std::fs::read(dest.path().join(n)).unwrap(),
                std::fs::read(src.path().join(n)).unwrap(),
                "{n}"
            );
        }

        // Cancelled during a large upload: no parts stay behind.
        let huge = src.path().join("huge.bin");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(1024 * 1024 * 1024)
            .unwrap();
        let up = vec![file(huge, "up/huge.bin".into())];
        let plan_huge = plan(
            TransferKind::Upload {
                prefix: "up/".into(),
            },
            up,
        );
        let (out, ()) = tokio::join!(plan_huge.run(), async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            CANCEL.send_modify(|n| *n += 1);
        });
        assert!(out.cancelled);
        // The abort is sent in the background.
        let mut left = usize::MAX;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let uploads = s3c
                .list_multipart_uploads()
                .bucket(&bucket)
                .send()
                .await
                .unwrap();
            left = uploads.uploads().len();
            if left == 0 {
                break;
            }
        }
        assert_eq!(left, 0, "multipart uploads left after cancel");
        assert!(!client.object_exists(&bucket, "up/huge.bin").await.unwrap());

        let keys: Vec<String> = names.iter().map(|n| format!("up/{n}")).collect();
        client.delete_keys(&bucket, &keys).await.unwrap();
        crate::s3::delete_bucket(s3c, &bucket).await.unwrap();
    }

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
}
