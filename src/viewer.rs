//! The image preview and the text editor pop-ups, and reading and writing
//! the files they show.

use super::*;

/// Where a previewed image comes from.
/// A file that is previewed or edited.
#[derive(Clone)]
pub(crate) enum PreviewSource {
    Remote {
        client: Remote,
        bucket: String,
        key: String,
    },
    Local(PathBuf),
}

/// An image the preview shows, or can step to.
#[derive(Clone)]
pub(crate) struct PreviewItem {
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
pub(crate) struct Editor {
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

/// Larger images are not downloaded for preview.
const MAX_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;

/// Longest side of the decoded preview, in pixels.
const MAX_PREVIEW_SIDE: u32 = 2048;

/// Reads and decodes an image. Returns the pixels and the original size;
/// large images are scaled down to [`MAX_PREVIEW_SIDE`].
/// A monospace font for the editor. The toolkit wants a real family name,
/// so on Linux fontconfig is asked which one "monospace" means.
// ponytail: fixed names elsewhere; make it a setting if someone asks.
pub(crate) fn monospace_font() -> String {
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

impl App {
    /// Previews the image at `index` of the active tab's entries; the
    /// other images on screen can be stepped to.
    pub(crate) fn preview_remote(&self, index: usize) {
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
    pub(crate) fn preview_local(&self, index: usize) {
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
    pub(crate) fn preview_step(&self, delta: i32) {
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

    /// Opens a text file in the editor. Anything else is refused with a
    /// message in the status bar.
    /// A file larger than [`editor::MAX_BYTES`] opens read only, showing
    /// the whole lines of its start.
    pub(crate) fn open_editor(&self, name: String, size: u64, source: PreviewSource) {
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

    pub(crate) fn editor_edited(&self, text: &str) {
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
    pub(crate) fn editor_save(&self, close_after: bool) {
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
    pub(crate) fn editor_write(&self, close_after: bool) {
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
    pub(crate) fn editor_close(&self) {
        let ui = self.ui();
        if ui.get_editor_dirty() {
            ui.set_editor_close_open(true);
        } else {
            self.editor_discard();
        }
    }

    /// Closes the editor without saving.
    pub(crate) fn editor_discard(&self) {
        self.state.borrow_mut().editor = None;
        let ui = self.ui();
        ui.set_editor_open(false);
        ui.set_editor_text(SharedString::new());
    }

    /// "Edit as Text" on a server file.
    pub(crate) fn row_edit(&self, row: usize) {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
