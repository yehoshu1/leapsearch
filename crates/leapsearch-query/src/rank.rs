//! Deterministic result ordering and fuzzy aggregate ranking.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::fuzzy::FuzzyScore;
use crate::page::{ResultRow, RunMeta, SortKey};

/// One verified match with its optional aggregate fuzzy score.
#[derive(Debug, Clone)]
pub(crate) struct MatchRow {
    pub row: ResultRow,
    pub fuzzy: FuzzyScore,
}

/// Sorts verified matches deterministically.
pub(crate) fn sort_matches(
    matches: &mut [MatchRow],
    sort: SortKey,
    descending: bool,
    fuzzy_mode: bool,
    run_metadata: &HashMap<Vec<u8>, RunMeta>,
) {
    if fuzzy_mode {
        matches.sort_by(|a, b| {
            b.fuzzy
                .score
                .cmp(&a.fuzzy.score)
                .then_with(|| a.fuzzy.span.cmp(&b.fuzzy.span))
                .then_with(|| a.fuzzy.start.cmp(&b.fuzzy.start))
                .then_with(|| a.row.path.cmp(&b.row.path))
                .then_with(|| a.row.path_id.cmp(&b.row.path_id))
        });
        return;
    }
    matches.sort_by(|a, b| {
        let primary = match sort {
            SortKey::Name => compare_bytes(&a.row.name, &b.row.name, descending),
            SortKey::Path => compare_bytes(&a.row.path, &b.row.path, descending),
            SortKey::Size => compare_optional(&a.row.size, &b.row.size, descending),
            SortKey::Modified => compare_timestamps(&a.row.mtime, &b.row.mtime, descending),
            SortKey::Created => compare_timestamps(&a.row.btime, &b.row.btime, descending),
            SortKey::Accessed => compare_timestamps(&a.row.atime, &b.row.atime, descending),
            SortKey::Attributes => compare_optional(&a.row.mode, &b.row.mode, descending),
            SortKey::RunCount => compare_optional(
                &run_metadata.get(&a.row.path).map(|meta| meta.count),
                &run_metadata.get(&b.row.path).map(|meta| meta.count),
                descending,
            ),
            SortKey::DateRun => compare_optional(
                &run_metadata.get(&a.row.path).map(|meta| meta.last_run_unix),
                &run_metadata.get(&b.row.path).map(|meta| meta.last_run_unix),
                descending,
            ),
            SortKey::Extension => compare_bytes(
                extension_of(&a.row.name).unwrap_or(b""),
                extension_of(&b.row.name).unwrap_or(b""),
                descending,
            ),
            SortKey::Type => compare_bytes(
                &type_category(a.row.kind, &a.row.name, false),
                &type_category(b.row.kind, &b.row.name, false),
                descending,
            ),
        };
        primary
            .then_with(|| a.row.path.cmp(&b.row.path))
            .then_with(|| a.row.path_id.cmp(&b.row.path_id))
    });
}

/// Returns the raw extension bytes (without the dot) for a filename.
pub(crate) fn extension_of(name: &[u8]) -> Option<&[u8]> {
    let pos = name.iter().rposition(|&b| b == b'.')?;
    if pos == 0 || pos + 1 >= name.len() {
        return None;
    }
    Some(&name[pos + 1..])
}

/// Coarse type category label used for the Type sort column.
pub(crate) fn type_category(
    kind: leapsearch_types::FileKind,
    name: &[u8],
    _is_dir: bool,
) -> Vec<u8> {
    use leapsearch_types::FileKind;
    match kind {
        FileKind::Dir => return b"0-folder".to_vec(),
        FileKind::Symlink => return b"2-symlink".to_vec(),
        FileKind::Other => return b"3-special".to_vec(),
        FileKind::File => {}
    }
    let ext = extension_of(name)
        .map(|bytes| bytes.to_ascii_lowercase())
        .unwrap_or_default();
    let category: &[u8] = match ext.as_slice() {
        b"jpg" | b"jpeg" | b"png" | b"gif" | b"webp" | b"bmp" | b"svg" | b"tiff" | b"avif" => {
            b"1-image"
        }
        b"mp3" | b"flac" | b"ogg" | b"wav" | b"m4a" | b"opus" | b"aac" => b"1-audio",
        b"mp4" | b"mkv" | b"webm" | b"avi" | b"mov" | b"m4v" => b"1-video",
        b"pdf" | b"txt" | b"md" | b"doc" | b"docx" | b"odt" | b"log" | b"csv" | b"rst" => {
            b"1-document"
        }
        b"zip" | b"tar" | b"gz" | b"xz" | b"bz2" | b"7z" | b"rar" | b"zst" => b"1-archive",
        b"rs" | b"c" | b"h" | b"cpp" | b"py" | b"js" | b"ts" | b"sh" | b"go" | b"java" => {
            b"1-source"
        }
        _ => b"1-file",
    };
    category.to_vec()
}

pub(crate) fn compare_bytes(a: &[u8], b: &[u8], descending: bool) -> Ordering {
    if descending { b.cmp(a) } else { a.cmp(b) }
}

pub(crate) fn compare_optional<T: Ord>(a: &Option<T>, b: &Option<T>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(left), Some(right)) => compare_ordering(left.cmp(right), descending),
        // Missing metadata always sorts after present values.
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub(crate) fn compare_timestamps(
    a: &Option<leapsearch_types::Timestamp>,
    b: &Option<leapsearch_types::Timestamp>,
    descending: bool,
) -> Ordering {
    let key = |ts: &leapsearch_types::Timestamp| (ts.sec, ts.nsec);
    match (a, b) {
        (Some(left), Some(right)) => compare_ordering(key(left).cmp(&key(right)), descending),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_ordering(ordering: Ordering, descending: bool) -> Ordering {
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::{FileKind, ObjectId, PathId, Timestamp};

    fn row(id: u32, name: &[u8], path: &[u8], size: Option<u64>, mtime: Option<i64>) -> MatchRow {
        MatchRow {
            row: ResultRow {
                path_id: PathId(id),
                object_id: ObjectId(id),
                name: name.to_vec(),
                path: path.to_vec(),
                kind: FileKind::File,
                size,
                mtime: mtime.map(|sec| Timestamp { sec, nsec: 0 }),
                ctime: None,
                btime: None,
                atime: None,
                mode: None,
                uid: None,
                gid: None,
            },
            fuzzy: FuzzyScore::default(),
        }
    }

    #[test]
    fn default_path_sort_is_raw_bytes_then_id() {
        let mut rows = vec![
            row(3, b"b", b"/b", None, None),
            row(1, b"a", b"/a", None, None),
            row(2, b"a", b"/a", None, None),
        ];
        sort_matches(&mut rows, SortKey::Path, false, false, &HashMap::new());
        assert_eq!(
            rows.iter().map(|m| m.row.path_id).collect::<Vec<_>>(),
            vec![PathId(1), PathId(2), PathId(3)]
        );
    }

    #[test]
    fn descending_reverses_primary_only_and_missing_last() {
        let mut rows = vec![
            row(1, b"a", b"/b", None, None),
            row(2, b"b", b"/a", Some(10), Some(5)),
            row(3, b"c", b"/c", Some(30), Some(9)),
            row(4, b"d", b"/d", Some(20), None),
        ];
        sort_matches(&mut rows, SortKey::Size, true, false, &HashMap::new());
        assert_eq!(
            rows.iter().map(|m| m.row.path_id).collect::<Vec<_>>(),
            vec![PathId(3), PathId(4), PathId(2), PathId(1)]
        );
        sort_matches(&mut rows, SortKey::Size, false, false, &HashMap::new());
        assert_eq!(
            rows.iter().map(|m| m.row.path_id).collect::<Vec<_>>(),
            vec![PathId(2), PathId(4), PathId(3), PathId(1)]
        );
        sort_matches(&mut rows, SortKey::Name, true, false, &HashMap::new());
        assert_eq!(
            rows.iter().map(|m| m.row.path_id).collect::<Vec<_>>(),
            vec![PathId(4), PathId(3), PathId(2), PathId(1)]
        );
    }

    #[test]
    fn fuzzy_scores_override_column_sort() {
        let mut rows = vec![
            row(1, b"x", b"/z", None, None),
            row(2, b"y", b"/a", None, None),
        ];
        rows[0].fuzzy = FuzzyScore {
            score: 50,
            span: 3,
            start: 0,
        };
        rows[1].fuzzy = FuzzyScore {
            score: 80,
            span: 5,
            start: 2,
        };
        sort_matches(&mut rows, SortKey::Name, false, true, &HashMap::new());
        assert_eq!(rows[0].row.path_id, PathId(2));
        rows[0].fuzzy.score = 80;
        rows[1].fuzzy.score = 80;
        // Equal score -> shorter span wins.
        rows[0].fuzzy.span = 5;
        rows[1].fuzzy.span = 3;
        sort_matches(&mut rows, SortKey::Name, false, true, &HashMap::new());
        assert_eq!(rows[0].row.path_id, PathId(1));
    }
}
