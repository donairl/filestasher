//! The local folder pane: listing, selection and file operations.

use super::*;

/// A file or folder in the local pane.
#[derive(Clone, Debug)]
pub(crate) struct LocalEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
    pub(crate) modified: Option<i64>,
}

/// Modification time of local metadata, in Unix seconds.
pub(crate) fn local_mtime(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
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
pub(crate) fn delete_local(path: &std::path::Path) -> Result<()> {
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

impl App {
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
    pub(crate) fn local_load(&self) {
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

    pub(crate) fn local_sort_by(&self, column: SortColumn) {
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

    pub(crate) fn local_up(&self) {
        let parent = self.state.borrow().local_dir.parent().map(PathBuf::from);
        if let Some(parent) = parent {
            self.local_open_dir(parent);
        }
    }

    pub(crate) fn local_choose(&self) {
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

    pub(crate) fn local_row_clicked(&self, index: usize, toggle: bool) {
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
    pub(crate) fn local_row_range(&self, index: usize) {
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
    pub(crate) fn local_row_context(&self, index: usize) {
        let already = self.state.borrow().local_selected.get(index) == Some(&true);
        if !already {
            self.local_row_clicked(index, false);
        }
    }

    pub(crate) fn local_row_activated(&self, index: usize) {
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

    pub(crate) fn local_row_edit(&self, index: usize) {
        let Some(entry) = self.state.borrow().local_entries.get(index).cloned() else {
            return;
        };
        if !entry.is_dir {
            self.open_editor(entry.name, entry.size, PreviewSource::Local(entry.path));
        }
    }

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
    pub(crate) fn local_op(&self, op: impl FnOnce() -> Result<String> + Send + 'static) {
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

    pub(crate) fn local_create_folder(&self, name: &str) {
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

    pub(crate) fn local_ask_rename(&self) {
        match &self.local_selected_entries()[..] {
            [one] => self.open_name_dialog(NameMode::LocalRename, &one.name),
            _ => self.local_message("Select one item to rename."),
        }
    }

    pub(crate) fn local_rename(&self, name: &str) {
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

    pub(crate) fn local_ask_delete(&self) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::collect_uploads;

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
