//! In-memory derived search index built from an immutable snapshot.

use std::collections::HashMap;
use std::sync::OnceLock;

use leapsearch_index::{IndexSnapshot, PostingList, PrefixIndex, SortedColumn, TrigramIndex};
use leapsearch_types::{
    FileKind, ObjectId, PathFlags, PathId, Timestamp, ValidField, fold_bytes, is_valid_utf8,
};

use crate::page::{FastSortPolicy, ResultRow, SortKey};
use crate::rank::{compare_bytes, compare_optional, compare_timestamps};

/// Precomputed per-entry data used by exact verification and row building.
#[derive(Debug, Clone)]
pub(crate) struct EntryData {
    pub path_id: PathId,
    pub object_id: ObjectId,
    pub name: Vec<u8>,
    pub path: Vec<u8>,
    /// Caseless folded name (Unicode for valid UTF-8, ASCII for invalid).
    pub folded_name: Vec<u8>,
    /// Caseless, diacritic-insensitive folded name (lazy).
    pub folded_name_insensitive: OnceLock<Vec<u8>>,
    /// Canonical Unicode folded name even for ASCII bytes (fast ASCII off).
    pub folded_name_canonical: OnceLock<Vec<u8>>,
    /// Canonical diacritic-insensitive folded name (fast ASCII off).
    pub folded_name_insensitive_canonical: OnceLock<Vec<u8>>,
    /// Lazily computed caseless folded full path.
    pub folded_path_cache: OnceLock<Vec<u8>>,
    /// Lazily computed diacritic-insensitive folded full path.
    pub folded_path_insensitive: OnceLock<Vec<u8>>,
    /// Canonical Unicode folded path even for ASCII bytes (fast ASCII off).
    pub folded_path_canonical: OnceLock<Vec<u8>>,
    /// Canonical diacritic-insensitive folded path (fast ASCII off).
    pub folded_path_insensitive_canonical: OnceLock<Vec<u8>>,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub mtime: Option<Timestamp>,
    pub ctime: Option<Timestamp>,
    pub btime: Option<Timestamp>,
    pub atime: Option<Timestamp>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime_nanos: Option<i128>,
    pub ctime_nanos: Option<i128>,
    pub raw_ext: Option<Vec<u8>>,
    pub folded_ext: Option<Vec<u8>>,
    pub name_valid_utf8: bool,
    pub path_valid_utf8: bool,
}

impl EntryData {
    pub fn folded_path(&self) -> &[u8] {
        self.folded_path_cache
            .get_or_init(|| fold_bytes(&self.path, false))
    }

    /// Folded name for the selected diacritic and fast-ASCII policy.
    pub fn folded_name_for(&self, match_diacritics: bool, fast_ascii: bool) -> &[u8] {
        match (match_diacritics, fast_ascii) {
            (true, true) => &self.folded_name,
            (true, false) => self
                .folded_name_canonical
                .get_or_init(|| fold_bytes_canonical(&self.name, true)),
            (false, true) => self.folded_name_insensitive.get_or_init(|| {
                leapsearch_types::fold::fold_bytes_policy(&self.name, false, false)
            }),
            (false, false) => self
                .folded_name_insensitive_canonical
                .get_or_init(|| fold_bytes_canonical(&self.name, false)),
        }
    }

    /// Folded path for the selected diacritic and fast-ASCII policy.
    pub fn folded_path_for(&self, match_diacritics: bool, fast_ascii: bool) -> &[u8] {
        match (match_diacritics, fast_ascii) {
            (true, true) => self.folded_path(),
            (true, false) => self
                .folded_path_canonical
                .get_or_init(|| fold_bytes_canonical(&self.path, true)),
            (false, true) => self.folded_path_insensitive.get_or_init(|| {
                leapsearch_types::fold::fold_bytes_policy(&self.path, false, false)
            }),
            (false, false) => self
                .folded_path_insensitive_canonical
                .get_or_init(|| fold_bytes_canonical(&self.path, false)),
        }
    }

    pub fn to_row(&self) -> ResultRow {
        ResultRow {
            path_id: self.path_id,
            object_id: self.object_id,
            name: self.name.clone(),
            path: self.path.clone(),
            kind: self.kind,
            size: self.size,
            mtime: self.mtime,
            ctime: self.ctime,
            btime: self.btime,
            atime: self.atime,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
        }
    }
}

/// Canonical Unicode fold path used when fast ASCII search is disabled.
///
/// ASCII input still takes the NFD/case-fold/NFC pipeline; invalid UTF-8
/// falls back to the ASCII-only fold.
pub(crate) fn fold_bytes_canonical(bytes: &[u8], match_diacritics: bool) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(text) if match_diacritics => leapsearch_types::fold::fold_str(text).into_bytes(),
        Ok(text) => leapsearch_types::fold::fold_str_diacritic_insensitive(text).into_bytes(),
        Err(_) => leapsearch_types::fold::ascii_fold_bytes(bytes),
    }
}

/// Case-policy-specific text index structures, built lazily on first use.
#[derive(Debug, Default)]
pub(crate) struct ModeIndex {
    pub prefix_name: OnceLock<PrefixIndex>,
    pub prefix_path: OnceLock<PrefixIndex>,
    pub trigram_name: OnceLock<TrigramIndex>,
    pub trigram_path: OnceLock<TrigramIndex>,
    pub ext: OnceLock<HashMap<Vec<u8>, PostingList>>,
}

/// Derived index over live non-root snapshot entries.
#[derive(Debug)]
pub(crate) struct DerivedIndex {
    pub entries: Vec<EntryData>,
    pub id_to_index: Vec<Option<usize>>,
    pub caseless: ModeIndex,
    pub sensitive: ModeIndex,
    pub size_col: SortedColumn,
    pub mtime_col: SortedColumn,
    pub ctime_col: SortedColumn,
    pub uid_col: SortedColumn,
    pub gid_col: SortedColumn,
    /// Lazily built rank maps for enabled fast-sort derived orders.
    fast_sort_ranks: [OnceLock<Vec<u32>>; 14],
}

impl DerivedIndex {
    /// Builds all derived tables from the snapshot's live entries.
    #[must_use]
    pub fn build(snapshot: &IndexSnapshot) -> Self {
        let mut entries: Vec<EntryData> = Vec::new();
        let mut full_paths: Vec<Option<Vec<u8>>> = Vec::new();
        for (path_id, entry) in snapshot.paths().iter_live() {
            let path_index = path_id.0 as usize;
            if full_paths.len() <= path_index {
                full_paths.resize(path_index + 1, None);
            }
            if entry.flags.contains(PathFlags::ROOT_RECORD) {
                if let Some(root) = snapshot.root_for_path_id(path_id) {
                    full_paths[path_index] = Some(root.path.clone());
                }
                continue;
            }
            let Some(name) = snapshot.names().get(entry.name_ref()) else {
                continue;
            };
            let Some(parent_path) = full_paths
                .get(entry.parent_id.0 as usize)
                .and_then(|p| p.as_ref())
            else {
                continue;
            };
            let mut path = parent_path.clone();
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            full_paths[path_index] = Some(path.clone());
            let meta = snapshot.objects().get(entry.object_id);
            let kind = kind_of(entry.flags, meta);
            let size = meta.filter(|m| m.has(ValidField::SIZE)).map(|m| m.size);
            let mtime = meta.filter(|m| m.has(ValidField::MTIME)).map(|m| m.mtime);
            let ctime = meta.filter(|m| m.has(ValidField::CTIME)).map(|m| m.ctime);
            let btime = meta.filter(|m| m.has(ValidField::BTIME)).map(|m| m.btime);
            let atime = meta.filter(|m| m.has(ValidField::ATIME)).map(|m| m.atime);
            let mode = meta.filter(|m| m.has(ValidField::MODE)).map(|m| m.mode);
            let uid = meta.filter(|m| m.has(ValidField::UID)).map(|m| m.uid);
            let gid = meta.filter(|m| m.has(ValidField::GID)).map(|m| m.gid);
            let raw_ext = extension_of(name).map(<[u8]>::to_vec);
            let folded_ext = raw_ext.as_deref().map(|ext| fold_bytes(ext, false));
            let name_valid_utf8 = is_valid_utf8(name);
            let path_valid_utf8 = is_valid_utf8(&path);
            entries.push(EntryData {
                path_id,
                object_id: entry.object_id,
                name: name.to_vec(),
                folded_name: fold_bytes(name, false),
                folded_name_insensitive: OnceLock::new(),
                folded_name_canonical: OnceLock::new(),
                folded_name_insensitive_canonical: OnceLock::new(),
                folded_path_cache: OnceLock::new(),
                folded_path_insensitive: OnceLock::new(),
                folded_path_canonical: OnceLock::new(),
                folded_path_insensitive_canonical: OnceLock::new(),
                path,
                kind,
                size,
                mtime,
                ctime,
                btime,
                atime,
                mode,
                uid,
                gid,
                mtime_nanos: mtime.map(timestamp_to_nanos),
                ctime_nanos: ctime.map(timestamp_to_nanos),
                raw_ext,
                folded_ext,
                name_valid_utf8,
                path_valid_utf8,
            });
        }

        let mut id_to_index: Vec<Option<usize>> = vec![None; snapshot.next_path_id() as usize];
        for (idx, entry) in entries.iter().enumerate() {
            if let Some(slot) = id_to_index.get_mut(entry.path_id.0 as usize) {
                *slot = Some(idx);
            }
        }
        let caseless = ModeIndex::default();
        let sensitive = ModeIndex::default();

        let size_col = SortedColumn::build(
            entries
                .iter()
                .filter_map(|e| e.size.map(|v| (i128::from(v), e.path_id))),
        );
        let mtime_col = SortedColumn::build(
            entries
                .iter()
                .filter_map(|e| e.mtime_nanos.map(|v| (v, e.path_id))),
        );
        let ctime_col = SortedColumn::build(
            entries
                .iter()
                .filter_map(|e| e.ctime_nanos.map(|v| (v, e.path_id))),
        );
        let uid_col = SortedColumn::build(
            entries
                .iter()
                .filter_map(|e| e.uid.map(|v| (i128::from(v), e.path_id))),
        );
        let gid_col = SortedColumn::build(
            entries
                .iter()
                .filter_map(|e| e.gid.map(|v| (i128::from(v), e.path_id))),
        );

        Self {
            entries,
            id_to_index,
            caseless,
            sensitive,
            size_col,
            mtime_col,
            ctime_col,
            uid_col,
            gid_col,
            fast_sort_ranks: std::array::from_fn(|_| OnceLock::new()),
        }
    }
}

fn name_key(entry: &EntryData, case_sensitive: bool) -> &[u8] {
    if case_sensitive {
        &entry.name
    } else {
        &entry.folded_name
    }
}

fn path_key(entry: &EntryData, case_sensitive: bool) -> &[u8] {
    if case_sensitive {
        &entry.path
    } else {
        entry.folded_path()
    }
}

impl DerivedIndex {
    /// Prefix index over folded (or raw) names, built on first use.
    pub fn prefix_name(&self, case_sensitive: bool) -> &PrefixIndex {
        let DerivedIndex {
            entries,
            caseless,
            sensitive,
            ..
        } = self;
        let mode = if case_sensitive { sensitive } else { caseless };
        mode.prefix_name.get_or_init(|| {
            PrefixIndex::build(
                entries
                    .iter()
                    .map(|entry| (name_key(entry, case_sensitive).to_vec(), entry.path_id)),
            )
        })
    }

    /// Prefix index over full paths, built on first use.
    pub fn prefix_path(&self, case_sensitive: bool) -> &PrefixIndex {
        let DerivedIndex {
            entries,
            caseless,
            sensitive,
            ..
        } = self;
        let mode = if case_sensitive { sensitive } else { caseless };
        mode.prefix_path.get_or_init(|| {
            PrefixIndex::build(
                entries
                    .iter()
                    .map(|entry| (path_key(entry, case_sensitive).to_vec(), entry.path_id)),
            )
        })
    }

    /// Trigram index over names, built on first use.
    pub fn trigram_name(&self, case_sensitive: bool) -> &TrigramIndex {
        let DerivedIndex {
            entries,
            caseless,
            sensitive,
            ..
        } = self;
        let mode = if case_sensitive { sensitive } else { caseless };
        mode.trigram_name.get_or_init(|| {
            TrigramIndex::build(
                entries
                    .iter()
                    .map(|entry| (entry.path_id, name_key(entry, case_sensitive))),
            )
        })
    }

    /// Trigram index over paths, built on first use.
    pub fn trigram_path(&self, case_sensitive: bool) -> &TrigramIndex {
        let DerivedIndex {
            entries,
            caseless,
            sensitive,
            ..
        } = self;
        let mode = if case_sensitive { sensitive } else { caseless };
        mode.trigram_path.get_or_init(|| {
            TrigramIndex::build(
                entries
                    .iter()
                    .map(|entry| (entry.path_id, path_key(entry, case_sensitive))),
            )
        })
    }

    /// Extension postings, built on first use.
    pub fn ext(&self, case_sensitive: bool) -> &HashMap<Vec<u8>, PostingList> {
        let DerivedIndex {
            entries,
            caseless,
            sensitive,
            ..
        } = self;
        let mode = if case_sensitive { sensitive } else { caseless };
        mode.ext.get_or_init(|| {
            let mut builder: HashMap<Vec<u8>, Vec<PathId>> = HashMap::new();
            for entry in entries {
                let ext = if case_sensitive {
                    entry.raw_ext.as_ref()
                } else {
                    entry.folded_ext.as_ref()
                };
                if let Some(ext) = ext {
                    builder.entry(ext.clone()).or_default().push(entry.path_id);
                }
            }
            builder
                .into_iter()
                .map(|(ext, ids)| (ext, PostingList::from_unsorted(ids)))
                .collect()
        })
    }
}

/// Returns the slot for a fast-sort-capable key/direction.
fn fast_sort_slot(sort: SortKey, descending: bool) -> Option<usize> {
    let base = match sort {
        SortKey::Size => 0,
        SortKey::Created => 1,
        SortKey::Modified => 2,
        SortKey::Accessed => 3,
        SortKey::Attributes => 4,
        SortKey::Path => 5,
        SortKey::Extension => 6,
        SortKey::Name | SortKey::Type | SortKey::RunCount | SortKey::DateRun => return None,
    };
    Some(base * 2 + usize::from(descending))
}

impl DerivedIndex {
    /// Builds or returns the cached full-result sort rank per entry index.
    pub fn fast_sort_ranks(&self, sort: SortKey, descending: bool) -> Option<&[u32]> {
        let slot = fast_sort_slot(sort, descending)?;
        Some(
            self.fast_sort_ranks[slot]
                .get_or_init(|| build_fast_sort_ranks(&self.entries, sort, descending))
                .as_slice(),
        )
    }

    /// Plan/explain note for the selected sort path.
    pub fn fast_sort_explain(
        &self,
        sort: SortKey,
        descending: bool,
        policy: FastSortPolicy,
    ) -> Option<String> {
        let slot = fast_sort_slot(sort, descending)?;
        let direction = if descending { "desc" } else { "asc" };
        Some(if policy.allows(sort) {
            format!("sort: derived fast order {sort:?} {direction} -> cached rank {slot}")
        } else {
            format!("sort: comparison fallback {sort:?} {direction} (fast sort disabled)")
        })
    }
}

fn build_fast_sort_ranks(entries: &[EntryData], sort: SortKey, descending: bool) -> Vec<u32> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&left, &right| {
        let a = &entries[left];
        let b = &entries[right];
        let primary = match sort {
            SortKey::Size => compare_optional(&a.size, &b.size, descending),
            SortKey::Created => compare_timestamps(&a.btime, &b.btime, descending),
            SortKey::Modified => compare_timestamps(&a.mtime, &b.mtime, descending),
            SortKey::Accessed => compare_timestamps(&a.atime, &b.atime, descending),
            SortKey::Attributes => compare_optional(&a.mode, &b.mode, descending),
            SortKey::Path => compare_bytes(&a.path, &b.path, descending),
            SortKey::Extension => compare_bytes(
                a.raw_ext.as_deref().unwrap_or(b""),
                b.raw_ext.as_deref().unwrap_or(b""),
                descending,
            ),
            SortKey::Name | SortKey::Type | SortKey::RunCount | SortKey::DateRun => {
                std::cmp::Ordering::Equal
            }
        };
        primary
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.path_id.cmp(&b.path_id))
    });
    let mut ranks = vec![u32::MAX; entries.len()];
    for (rank, &entry_index) in order.iter().enumerate() {
        ranks[entry_index] = u32::try_from(rank).unwrap_or(u32::MAX);
    }
    ranks
}

fn kind_of(flags: PathFlags, meta: Option<&leapsearch_types::ObjectMeta>) -> FileKind {
    if flags.contains(PathFlags::KIND_DIR) {
        FileKind::Dir
    } else if flags.contains(PathFlags::KIND_SYMLINK) {
        FileKind::Symlink
    } else if flags.contains(PathFlags::KIND_OTHER) {
        FileKind::Other
    } else if flags.contains(PathFlags::KIND_FILE) {
        FileKind::File
    } else {
        meta.map_or(FileKind::File, |m| m.kind)
    }
}

fn timestamp_to_nanos(timestamp: Timestamp) -> i128 {
    i128::from(timestamp.sec) * 1_000_000_000 + i128::from(timestamp.nsec)
}

/// Extracts the filename extension after the final dot. Leading-dot names
/// (`.bashrc`) and trailing dots have no extension.
pub(crate) fn extension_of(name: &[u8]) -> Option<&[u8]> {
    let dot = name.iter().rposition(|&byte| byte == b'.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some(&name[dot + 1..])
}
