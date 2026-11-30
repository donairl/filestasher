//! Sort order of the file lists.

use super::*;
use crate::local::LocalEntry;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SortColumn {
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SortOrder {
    pub(crate) column: SortColumn,
    pub(crate) descending: bool,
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
pub(crate) trait Sortable {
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
    pub(crate) fn apply<T: Sortable>(self, entries: &mut Vec<T>, selected: &mut Vec<bool>) {
        let mut rows: Vec<(T, bool)> = std::mem::take(entries)
            .into_iter()
            .zip(std::mem::take(selected))
            .collect();
        rows.sort_by(|a, b| self.compare(&a.0, &b.0));
        (*entries, *selected) = rows.into_iter().unzip();
    }

    /// Header click: a new column starts in its natural direction, the
    /// current column flips.
    pub(crate) fn clicked(self, column: SortColumn) -> SortOrder {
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
    pub(crate) fn column_index(self) -> i32 {
        match self.column {
            SortColumn::Name => 0,
            SortColumn::Size => 1,
            SortColumn::Modified => 2,
        }
    }
}

impl SortColumn {
    pub(crate) fn from_index(index: i32) -> SortColumn {
        match index {
            0 => SortColumn::Name,
            1 => SortColumn::Size,
            _ => SortColumn::Modified,
        }
    }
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
}
