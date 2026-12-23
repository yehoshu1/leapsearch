//! Reference-oracle tests comparing the query engine against brute-force
//! matching over a synthetic multi-root snapshot.

use std::sync::Arc;
use std::time::Duration;

use leapsearch_index::IndexWriter;
use leapsearch_query::{
    Filter, QueryEngine, QueryOptions, ResultRow, SortKey, fuzzy_match, parse_query,
};
use leapsearch_types::{
    CancelToken, FileKind, ObjectId, ObjectMeta, PathFlags, PathId, RootId, RootRecord, ScanStats,
    ScannedEntry, ScannedRoot, Timestamp, ValidField, dev_from_major_minor, fold_bytes,
};

const BASE_SEC: i64 = 1_735_689_600; // 2025-01-01T00:00:00Z
const NOW_SEC: i64 = BASE_SEC + 31 * 86_400; // 2025-02-01T00:00:00Z

fn ts(sec: i64) -> Timestamp {
    Timestamp { sec, nsec: 0 }
}

fn meta(
    kind: FileKind,
    ino: u64,
    size: u64,
    mtime_sec: i64,
    ctime_sec: i64,
    uid: u32,
    gid: u32,
) -> ObjectMeta {
    ObjectMeta {
        dev: dev_from_major_minor(8, 1),
        ino,
        mode: if kind == FileKind::Dir { 0o755 } else { 0o644 },
        uid,
        gid,
        nlink: 1,
        kind,
        _pad: [0; 3],
        size,
        mtime: ts(mtime_sec),
        ctime: ts(ctime_sec),
        btime: Timestamp::default(),
        atime: ts(mtime_sec + 10),
        mount_id: 42,
        validity: ValidField::SIZE
            | ValidField::MTIME
            | ValidField::CTIME
            | ValidField::UID
            | ValidField::GID
            | ValidField::NLINK
            | ValidField::MOUNT_ID
            | ValidField::KIND
            | ValidField::MODE
            | ValidField::ATIME,
        fs_id: 0,
    }
}

fn entry(name: &[u8], parent: Option<usize>, meta: ObjectMeta) -> ScannedEntry {
    ScannedEntry {
        name: name.to_vec(),
        parent,
        meta,
        incomplete: false,
    }
}

fn scanned_root(path: &[u8], root_meta: ObjectMeta) -> ScannedRoot {
    ScannedRoot {
        path: path.to_vec(),
        root_meta,
        entries: Vec::new(),
        stats: ScanStats::default(),
        cancelled: false,
    }
}

struct Fixture {
    engine: Arc<QueryEngine>,
    entries: Vec<RefEntry>,
}

#[derive(Debug, Clone)]
struct RefEntry {
    path_id: PathId,
    object_id: ObjectId,
    name: Vec<u8>,
    path: Vec<u8>,
    size: Option<u64>,
    mtime: Option<i64>,
    ctime: Option<i64>,
    uid: Option<u32>,
    gid: Option<u32>,
}

fn build_snapshot() -> Arc<leapsearch_index::IndexSnapshot> {
    let mut writer = IndexWriter::new();
    let mut ino = 10u64;

    // Root 0: trailing slash.
    let mut root0 = scanned_root(
        b"/home/me/",
        meta(FileKind::Dir, 1, 4096, BASE_SEC, BASE_SEC, 1000, 1000),
    );
    root0.entries.push(entry(
        b"Documents",
        None,
        meta(
            FileKind::Dir,
            2,
            4096,
            BASE_SEC + 100,
            BASE_SEC + 100,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"README.md",
        Some(0),
        meta(
            FileKind::File,
            3,
            2048,
            BASE_SEC + 3600,
            BASE_SEC + 3600,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"report.pdf",
        None,
        meta(
            FileKind::File,
            4,
            1234,
            BASE_SEC + 86_400,
            BASE_SEC + 86_400,
            1000,
            1000,
        ),
    ));
    // Hard link sharing inode 4 object metadata.
    let report_meta = root0.entries[2].meta;
    let mut hardlink_meta = report_meta;
    hardlink_meta.nlink = 2;
    root0
        .entries
        .push(entry(b"hardlink.pdf", None, hardlink_meta));
    root0.entries.push(entry(
        b"My Report.PDF",
        None,
        meta(
            FileKind::File,
            5,
            99,
            BASE_SEC + 2 * 86_400,
            BASE_SEC + 2 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "cafe\u{301}.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            6,
            10,
            BASE_SEC + 3 * 86_400,
            BASE_SEC + 3 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "Café.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            7,
            11,
            BASE_SEC + 4 * 86_400,
            BASE_SEC + 4 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "Straße.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            8,
            12,
            BASE_SEC + 5 * 86_400,
            BASE_SEC + 5 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"STRASSE.log",
        None,
        meta(
            FileKind::File,
            9,
            13,
            BASE_SEC + 6 * 86_400,
            BASE_SEC + 6 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "İstanbul.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            10,
            14,
            BASE_SEC + 7 * 86_400,
            BASE_SEC + 7 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"istanbul.TXT",
        None,
        meta(
            FileKind::File,
            11,
            15,
            BASE_SEC + 8 * 86_400,
            BASE_SEC + 8 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "ΟΣ.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            12,
            16,
            BASE_SEC + 9 * 86_400,
            BASE_SEC + 9 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "ος.txt".as_bytes(),
        None,
        meta(
            FileKind::File,
            13,
            17,
            BASE_SEC + 10 * 86_400,
            BASE_SEC + 10 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        "emoji-😀-file.md".as_bytes(),
        None,
        meta(
            FileKind::File,
            14,
            18,
            BASE_SEC + 11 * 86_400,
            BASE_SEC + 11 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"IMG_1234.jpg",
        None,
        meta(
            FileKind::File,
            15,
            19,
            BASE_SEC + 12 * 86_400,
            BASE_SEC + 12 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"img_12.jpg",
        None,
        meta(
            FileKind::File,
            16,
            20,
            BASE_SEC + 13 * 86_400,
            BASE_SEC + 13 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"photo.png",
        None,
        meta(
            FileKind::File,
            17,
            21,
            BASE_SEC + 14 * 86_400,
            BASE_SEC + 14 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b".bashrc",
        None,
        meta(
            FileKind::File,
            18,
            500,
            BASE_SEC + 15 * 86_400,
            BASE_SEC + 15 * 86_400,
            1001,
            1001,
        ),
    ));
    root0.entries.push(entry(
        b"archive.tar.gz",
        None,
        meta(
            FileKind::File,
            19,
            1024,
            BASE_SEC + 16 * 86_400,
            BASE_SEC + 16 * 86_400,
            1001,
            1001,
        ),
    ));
    root0.entries.push(entry(
        b"backup.tar.gz.bak",
        None,
        meta(
            FileKind::File,
            20,
            2048,
            BASE_SEC + 17 * 86_400,
            BASE_SEC + 17 * 86_400,
            1001,
            1001,
        ),
    ));
    root0.entries.push(entry(
        b"bad\xffname.bin",
        None,
        meta(
            FileKind::File,
            21,
            32,
            BASE_SEC + 18 * 86_400,
            BASE_SEC + 18 * 86_400,
            1002,
            1002,
        ),
    ));
    root0.entries.push(entry(
        b"rawbad\xff name.txt",
        None,
        meta(
            FileKind::File,
            22,
            33,
            BASE_SEC + 19 * 86_400,
            BASE_SEC + 19 * 86_400,
            1002,
            1002,
        ),
    ));
    root0.entries.push(entry(
        b"semi;colon.txt",
        None,
        meta(
            FileKind::File,
            23,
            34,
            BASE_SEC + 20 * 86_400,
            BASE_SEC + 20 * 86_400,
            1002,
            1002,
        ),
    ));
    root0.entries.push(entry(
        b"foo-bar-baz.txt",
        None,
        meta(
            FileKind::File,
            24,
            35,
            BASE_SEC + 21 * 86_400,
            BASE_SEC + 21 * 86_400,
            1002,
            1002,
        ),
    ));
    root0.entries.push(entry(
        b"foo_bar.txt",
        None,
        meta(
            FileKind::File,
            25,
            36,
            BASE_SEC + 22 * 86_400,
            BASE_SEC + 22 * 86_400,
            1002,
            1002,
        ),
    ));
    root0.entries.push(entry(
        b"dir with space",
        None,
        meta(
            FileKind::Dir,
            26,
            4096,
            BASE_SEC + 23 * 86_400,
            BASE_SEC + 23 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"inside space.txt",
        Some(25),
        meta(
            FileKind::File,
            27,
            37,
            BASE_SEC + 23 * 86_400,
            BASE_SEC + 23 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"node_modules",
        None,
        meta(
            FileKind::Dir,
            28,
            4096,
            BASE_SEC + 24 * 86_400,
            BASE_SEC + 24 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"package.json",
        Some(27),
        meta(
            FileKind::File,
            29,
            38,
            BASE_SEC + 24 * 86_400,
            BASE_SEC + 24 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"deep",
        Some(27),
        meta(
            FileKind::Dir,
            30,
            4096,
            BASE_SEC + 24 * 86_400,
            BASE_SEC + 24 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"secret.rs",
        Some(29),
        meta(
            FileKind::File,
            31,
            39,
            BASE_SEC + 24 * 86_400,
            BASE_SEC + 24 * 86_400,
            1000,
            1000,
        ),
    ));
    root0.entries.push(entry(
        b"link-to-report",
        None,
        meta(
            FileKind::Symlink,
            32,
            11,
            BASE_SEC + 25 * 86_400,
            BASE_SEC + 25 * 86_400,
            1000,
            1000,
        ),
    ));
    // Entries with missing metadata fields.
    let mut no_size = meta(
        FileKind::File,
        33,
        0,
        BASE_SEC + 26 * 86_400,
        BASE_SEC + 26 * 86_400,
        1003,
        1003,
    );
    no_size.validity = ValidField::from_bits(no_size.validity.bits() & !ValidField::SIZE.bits());
    root0.entries.push(entry(b"NoSize.bin", None, no_size));
    let mut no_mtime = meta(
        FileKind::File,
        34,
        44,
        BASE_SEC + 27 * 86_400,
        BASE_SEC + 27 * 86_400,
        1003,
        1003,
    );
    no_mtime.validity = ValidField::from_bits(no_mtime.validity.bits() & !ValidField::MTIME.bits());
    root0.entries.push(entry(b"NoMtime.bin", None, no_mtime));
    let mut no_uid = meta(
        FileKind::File,
        35,
        45,
        BASE_SEC + 28 * 86_400,
        BASE_SEC + 28 * 86_400,
        0,
        1003,
    );
    no_uid.validity = ValidField::from_bits(no_uid.validity.bits() & !ValidField::UID.bits());
    root0.entries.push(entry(b"NoUid.bin", None, no_uid));
    let mut no_ctime = meta(
        FileKind::File,
        36,
        46,
        BASE_SEC + 29 * 86_400,
        BASE_SEC + 29 * 86_400,
        1003,
        1003,
    );
    no_ctime.validity = ValidField::from_bits(no_ctime.validity.bits() & !ValidField::CTIME.bits());
    root0.entries.push(entry(b"NoCtime.bin", None, no_ctime));

    // Generated directory with 220 files for paging/sorting robustness.
    root0.entries.push(entry(
        b"generated",
        None,
        meta(FileKind::Dir, 40, 4096, BASE_SEC, BASE_SEC, 1000, 1000),
    ));
    let gen_parent = root0.entries.len() - 1;
    for i in 0..220u64 {
        ino += 1;
        let name = if i % 37 == 0 {
            let mut name = format!("gen_bad_{i:03}").into_bytes();
            name.push(0xff);
            name.extend_from_slice(b".dat");
            name
        } else {
            let ext = match i % 3 {
                0 => "rs",
                1 => "txt",
                _ => "md",
            };
            let stem = if i % 5 == 0 { "Alpha" } else { "item" };
            format!("{stem}_{i:03}.{ext}").into_bytes()
        };
        let size = i * 137 + 7;
        let mtime_sec = BASE_SEC + (i as i64 % 30) * 86_400 + i as i64 * 60;
        let ctime_sec = BASE_SEC + (i as i64 % 20) * 86_400 + i as i64 * 30;
        let uid = 1000 + (i as u32 % 3);
        let gid = 100 + (i as u32 % 2);
        root0.entries.push(entry(
            &name,
            Some(gen_parent),
            meta(
                FileKind::File,
                1000 + ino,
                size,
                mtime_sec,
                ctime_sec,
                uid,
                gid,
            ),
        ));
    }

    let root0_record = RootRecord::new(RootId(0), b"/home/me/".to_vec());
    let batch0 = writer.plan_root_scan(root0_record, &root0).unwrap();
    writer.apply_batch(&batch0).unwrap();

    // Root 1: path with spaces and Unicode, no trailing slash.
    let root1_path = "/srv/data/space and café".as_bytes().to_vec();
    let mut root1 = scanned_root(
        &root1_path,
        meta(FileKind::Dir, 300, 4096, BASE_SEC, BASE_SEC, 2000, 2000),
    );
    root1.entries.push(entry(
        b"a",
        None,
        meta(FileKind::Dir, 301, 4096, BASE_SEC, BASE_SEC, 2000, 2000),
    ));
    root1.entries.push(entry(
        b"one.rs",
        Some(0),
        meta(
            FileKind::File,
            302,
            100,
            BASE_SEC + 20 * 86_400,
            BASE_SEC + 20 * 86_400,
            2000,
            2000,
        ),
    ));
    root1.entries.push(entry(
        b"b",
        None,
        meta(FileKind::Dir, 303, 4096, BASE_SEC, BASE_SEC, 2000, 2000),
    ));
    root1.entries.push(entry(
        b"two.rs",
        Some(2),
        meta(
            FileKind::File,
            304,
            200,
            BASE_SEC + 21 * 86_400,
            BASE_SEC + 21 * 86_400,
            2000,
            2000,
        ),
    ));
    root1.entries.push(entry(
        b"notes.txt",
        None,
        meta(
            FileKind::File,
            305,
            300,
            BASE_SEC + 22 * 86_400,
            BASE_SEC + 22 * 86_400,
            2000,
            2000,
        ),
    ));
    root1.entries.push(entry(
        b"img_99.jpg",
        None,
        meta(
            FileKind::File,
            306,
            400,
            BASE_SEC + 23 * 86_400,
            BASE_SEC + 23 * 86_400,
            2000,
            2000,
        ),
    ));
    let root1_record = RootRecord::new(RootId(1), root1_path);
    let batch1 = writer.plan_root_scan(root1_record, &root1).unwrap();
    writer.apply_batch(&batch1).unwrap();

    // Root 2: raw invalid UTF-8 root path with trailing slash.
    let root2_path = b"/mnt/raw\xffroot/".to_vec();
    let mut root2 = scanned_root(
        &root2_path,
        meta(FileKind::Dir, 400, 4096, BASE_SEC, BASE_SEC, 3000, 3000),
    );
    root2.entries.push(entry(
        b"file.rs",
        None,
        meta(
            FileKind::File,
            401,
            500,
            BASE_SEC + 24 * 86_400,
            BASE_SEC + 24 * 86_400,
            3000,
            3000,
        ),
    ));
    root2.entries.push(entry(
        b"inner",
        None,
        meta(FileKind::Dir, 402, 4096, BASE_SEC, BASE_SEC, 3000, 3000),
    ));
    root2.entries.push(entry(
        b"alpha.txt",
        Some(1),
        meta(
            FileKind::File,
            403,
            600,
            BASE_SEC + 25 * 86_400,
            BASE_SEC + 25 * 86_400,
            3000,
            3000,
        ),
    ));
    let root2_record = RootRecord::new(RootId(2), root2_path);
    let batch2 = writer.plan_root_scan(root2_record, &root2).unwrap();
    writer.apply_batch(&batch2).unwrap();

    writer.snapshot()
}

fn reference_entries(snapshot: &leapsearch_index::IndexSnapshot) -> Vec<RefEntry> {
    let mut out = Vec::new();
    for (path_id, entry) in snapshot.paths().iter_live() {
        if entry.flags.contains(PathFlags::ROOT_RECORD) {
            continue;
        }
        let name = snapshot.names().get(entry.name_ref()).unwrap().to_vec();
        let mut path = Vec::new();
        snapshot.reconstruct_path(path_id, &mut path).unwrap();
        let meta = snapshot
            .objects()
            .get(entry.object_id)
            .copied()
            .unwrap_or_default();
        out.push(RefEntry {
            path_id,
            object_id: entry.object_id,
            name,
            path,
            size: meta.has(ValidField::SIZE).then_some(meta.size),
            mtime: meta.has(ValidField::MTIME).then_some(meta.mtime.sec),
            ctime: meta.has(ValidField::CTIME).then_some(meta.ctime.sec),
            uid: meta.has(ValidField::UID).then_some(meta.uid),
            gid: meta.has(ValidField::GID).then_some(meta.gid),
        });
    }
    out
}

fn fixture() -> Fixture {
    let snapshot = build_snapshot();
    let entries = reference_entries(&snapshot);
    let engine = Arc::new(QueryEngine::new(snapshot));
    Fixture { engine, entries }
}

fn options() -> QueryOptions {
    QueryOptions {
        now_unix_nanos: Some(i128::from(NOW_SEC) * 1_000_000_000),
        ..QueryOptions::default()
    }
}

fn search(fx: &Fixture, query: &str, options: QueryOptions) -> Vec<ResultRow> {
    let result = fx.engine.search(query, options).unwrap();
    assert!(result.complete, "query {query:?} unexpectedly incomplete");
    result.rows
}

fn ids(rows: &[ResultRow]) -> Vec<PathId> {
    rows.iter().map(|row| row.path_id).collect()
}

fn sorted_ids(mut entries: Vec<&RefEntry>) -> Vec<PathId> {
    entries.sort_by(|a, b| a.path.cmp(&b.path).then(a.path_id.cmp(&b.path_id)));
    entries.into_iter().map(|e| e.path_id).collect()
}

fn assert_query_matches<F>(fx: &Fixture, query: &str, opts: QueryOptions, predicate: F)
where
    F: Fn(&RefEntry) -> bool,
{
    let expected = sorted_ids(fx.entries.iter().filter(|e| predicate(e)).collect());
    let rows = search(fx, query, opts);
    assert_eq!(ids(&rows), expected, "query {query:?}");
}

fn entry_of(fx: &Fixture, path_id: PathId) -> &RefEntry {
    fx.entries.iter().find(|e| e.path_id == path_id).unwrap()
}

#[test]
fn fixture_covers_expected_shapes() {
    let fx = fixture();
    assert!(fx.entries.len() >= 250);
    let links: Vec<_> = fx
        .entries
        .iter()
        .filter(|e| e.name == b"report.pdf" || e.name == b"hardlink.pdf")
        .collect();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].object_id, links[1].object_id);
    assert!(fx.engine.generation() >= 1);
    assert!(fx.engine.snapshot().roots().len() == 3);
    // Roots themselves are excluded.
    assert!(fx.entries.iter().all(|e| !e.path.ends_with(b"/home/me/")));
    // No double slash at trailing-slash roots.
    assert!(
        fx.entries
            .iter()
            .all(|e| !e.path.windows(2).any(|w| w == b"//"))
    );
}

#[test]
fn empty_and_whitespace_queries_return_nothing() {
    let fx = fixture();
    for query in ["", "   ", "\t\n"] {
        let parsed = parse_query(query).unwrap();
        assert!(parsed.expr.is_none());
        assert_eq!(parsed.original, query);
        let result = fx.engine.search(query, options()).unwrap();
        assert!(result.rows.is_empty());
        assert!(result.complete);
        assert_eq!(result.total_matches, 0);
        let mut session = fx.engine.start_session(query, options()).unwrap();
        assert_eq!(session.total_matches(), 0);
        assert_eq!(session.page_count(), 0);
        let page = session.execute_page(0, &CancelToken::new()).unwrap();
        assert!(page.rows.is_empty());
        assert!(page.complete);
    }
}

#[test]
fn substring_and_prefix_oracle() {
    let fx = fixture();
    let opts = options();
    assert_query_matches(&fx, "report", opts.clone(), |e| {
        fold_bytes(&e.name, false)
            .windows(6)
            .any(|w| w == b"report")
    });
    assert_query_matches(&fx, "REPORT", opts.clone(), |e| {
        fold_bytes(&e.name, false)
            .windows(6)
            .any(|w| w == b"report")
    });
    assert_query_matches(&fx, "rep*", opts.clone(), |e| {
        fold_bytes(&e.name, false).starts_with(b"rep")
    });
    assert_query_matches(&fx, "name:hard*", opts.clone(), |e| {
        fold_bytes(&e.name, false).starts_with(b"hard")
    });
    assert_query_matches(&fx, "path:/srv/data", opts.clone(), |e| {
        fold_bytes(&e.path, false).starts_with(b"/srv/data")
    });
    assert_query_matches(&fx, "path:node_modules", opts.clone(), |e| {
        fold_bytes(&e.path, false)
            .windows(b"node_modules".len())
            .any(|w| w == b"node_modules")
    });
    // Case-sensitive substring/prefix are raw byte comparisons.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    assert_query_matches(&fx, "Report", cs.clone(), |e| {
        e.name.windows(6).any(|w| w == b"Report")
    });
    assert_query_matches(&fx, "Report*", cs.clone(), |e| {
        e.name.starts_with(b"Report")
    });
    assert_query_matches(&fx, "report", cs.clone(), |e| {
        e.name.windows(6).any(|w| w == b"report")
    });
    // Path with spaces via quoting.
    assert_query_matches(&fx, "\"dir with space\"", opts.clone(), |e| {
        fold_bytes(&e.name, false)
            .windows(b"dir with space".len())
            .any(|w| w == b"dir with space")
    });
    assert_query_matches(&fx, "path:\"space and café\"", opts.clone(), |e| {
        fold_bytes(&e.path, false)
            .windows("space and café".len())
            .any(|w| w == "space and café".as_bytes())
    });
    assert_query_matches(&fx, "path:\"dir with space\"", opts.clone(), |e| {
        fold_bytes(&e.path, false)
            .windows(b"dir with space".len())
            .any(|w| w == b"dir with space")
    });
}

#[test]
fn unicode_folding_oracle() {
    let fx = fixture();
    let opts = options();
    // Composed and decomposed accents both match.
    let rows = search(&fx, "café", opts.clone());
    let names: Vec<Vec<u8>> = rows.iter().map(|r| r.name.clone()).collect();
    assert!(names.iter().any(|n| n == "Café.txt".as_bytes()));
    assert!(names.iter().any(|n| n == "cafe\u{301}.txt".as_bytes()));
    // ß/SS and ẞ; path root with Unicode café.
    let hits = search(&fx, "strasse", opts.clone());
    let names: Vec<Vec<u8>> = hits.iter().map(|r| r.name.clone()).collect();
    assert!(names.contains(&"Straße.txt".as_bytes().to_vec()));
    assert!(names.contains(&b"STRASSE.log".to_vec()));
    // Turkish İ is distinct from i, but "İstanbul" matches its own fold.
    assert_query_matches(&fx, "i\u{307}stanbul", opts.clone(), |e| {
        fold_bytes(&e.name, false)
            .windows("i\u{307}stanbul".len())
            .any(|w| w == "i\u{307}stanbul".as_bytes())
    });
    assert!(
        search(&fx, "istanbul", opts.clone())
            .iter()
            .all(|r| r.name != "İstanbul.txt".as_bytes())
    );
    assert!(
        search(&fx, "istanbul", opts.clone())
            .iter()
            .any(|r| r.name == b"istanbul.TXT")
    );
    // Greek final sigma.
    let sigma_rows = search(&fx, "οσ", opts.clone());
    let names: Vec<Vec<u8>> = sigma_rows.iter().map(|r| r.name.clone()).collect();
    assert!(names.contains(&"ΟΣ.txt".as_bytes().to_vec()));
    assert!(names.contains(&"ος.txt".as_bytes().to_vec()));
    // Non-BMP.
    let emoji = search(&fx, "emoji-😀", opts.clone());
    assert_eq!(emoji.len(), 1);
    assert_eq!(emoji[0].name, "emoji-😀-file.md".as_bytes());
    // Invalid UTF-8 name: ASCII fold only; Unicode query does not match invalid bytes.
    assert_query_matches(&fx, "bad", opts.clone(), |e| {
        fold_bytes(&e.name, false).windows(3).any(|w| w == b"bad")
    });
    assert!(
        search(&fx, "badname", opts.clone())
            .iter()
            .all(|r| r.name != b"bad\xffname.bin")
    );
    let raw_hit = search(&fx, "BAD\\xffNAME", opts.clone());
    assert_eq!(raw_hit.len(), 1);
    assert_eq!(raw_hit[0].name, b"bad\xffname.bin");
    // Raw escape also matches case-sensitively.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    let raw_cs = search(&fx, "bad\\xffname", cs.clone());
    assert_eq!(raw_cs.len(), 1);
    assert!(
        !search(&fx, "bad\\xffNAME", cs)
            .iter()
            .any(|r| r.name == b"bad\xffname.bin")
    );
    // Root path with invalid bytes is matched via path scope raw bytes.
    assert_query_matches(&fx, "path:\"raw\\xffroot\"", opts, |e| {
        e.path
            .windows(b"raw\xffroot".len())
            .any(|w| w == b"raw\xffroot")
    });
}

#[test]
fn extension_filter_oracle() {
    let fx = fixture();
    let opts = options();
    let has_ext = |e: &RefEntry, exts: &[&[u8]]| -> bool {
        let Some(dot) = e.name.iter().rposition(|&b| b == b'.') else {
            return false;
        };
        if dot == 0 || dot + 1 >= e.name.len() {
            return false;
        }
        let ext = fold_bytes(&e.name[dot + 1..], false);
        exts.iter().any(|wanted| fold_bytes(wanted, false) == ext)
    };
    assert_query_matches(&fx, "ext:rs", opts.clone(), |e| has_ext(e, &[b"rs"]));
    assert_query_matches(&fx, "ext:.rs", opts.clone(), |e| has_ext(e, &[b"rs"]));
    assert_query_matches(&fx, "ext:rs,md", opts.clone(), |e| {
        has_ext(e, &[b"rs", b"md"])
    });
    assert_query_matches(&fx, "ext:TXT", opts.clone(), |e| has_ext(e, &[b"txt"]));
    // Dotfile .bashrc has no extension; archive.tar.gz is gz.
    let rs_rows = search(&fx, "ext:rs", opts.clone());
    assert!(rs_rows.iter().all(|r| r.name != b".bashrc"));
    let gz_rows = search(&fx, "ext:gz", opts.clone());
    assert!(gz_rows.iter().any(|r| r.name == b"archive.tar.gz"));
    assert!(gz_rows.iter().all(|r| r.name != b"backup.tar.gz.bak"));
    // Case-sensitive extension comparison.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    let cs_rows = search(&fx, "ext:TXT", cs.clone());
    assert!(cs_rows.iter().any(|r| r.name == b"istanbul.TXT"));
    assert!(
        cs_rows
            .iter()
            .all(|r| r.name != "cafe\u{301}.txt".as_bytes())
    );
    let missing_dot = parse_query("ext:").unwrap_err();
    assert_eq!(missing_dot.span.start, 4);
    assert!(missing_dot.span.end <= 4);
    assert!(parse_query("ext:rs,,md").is_err());
}

#[test]
fn size_filter_oracle() {
    let fx = fixture();
    let opts = options();
    let row_for = |name: &[u8]| fx.entries.iter().find(|e| e.name == name).unwrap();
    assert_eq!(row_for(b"report.pdf").size, Some(1234));
    assert_query_matches(&fx, "size:1234", opts.clone(), |e| e.size == Some(1234));
    assert_query_matches(&fx, "size:=1234", opts.clone(), |e| e.size == Some(1234));
    assert_query_matches(&fx, "size:>1K", opts.clone(), |e| {
        e.size.is_some_and(|s| s > 1024)
    });
    assert_query_matches(&fx, "size:>=1K", opts.clone(), |e| {
        e.size.is_some_and(|s| s >= 1024)
    });
    assert_query_matches(&fx, "size:<100", opts.clone(), |e| {
        e.size.is_some_and(|s| s < 100)
    });
    assert_query_matches(&fx, "size:<=100", opts.clone(), |e| {
        e.size.is_some_and(|s| s <= 100)
    });
    assert_query_matches(&fx, "size:1K..2K", opts.clone(), |e| {
        e.size.is_some_and(|s| (1024..=2048).contains(&s))
    });
    assert_query_matches(&fx, "size:..100", opts.clone(), |e| {
        e.size.is_some_and(|s| s <= 100)
    });
    assert_query_matches(&fx, "size:1M..", opts.clone(), |e| {
        e.size.is_some_and(|s| s >= 1_048_576)
    });
    // Missing size metadata never matches.
    let all = search(&fx, "size:>=0", opts.clone());
    assert!(all.iter().all(|r| r.name != b"NoSize.bin"));
    assert!(all.iter().any(|r| r.name == b"report.pdf"));
    // Suffix overflow and malformed values are QueryErrors.
    assert!(parse_query("size:999999999999999999999999999999999999999999T").is_err());
    assert!(parse_query("size:1k").is_err());
    assert!(parse_query("size:..").is_err());
}

#[test]
fn time_filters_oracle_with_fixed_now() {
    let fx = fixture();
    let opts = options();
    let now_nanos = i128::from(NOW_SEC) * 1_000_000_000;
    let nanos = |sec: i64| i128::from(sec) * 1_000_000_000;
    assert_query_matches(&fx, "mtime:now-7d..", opts.clone(), |e| {
        e.mtime
            .is_some_and(|sec| nanos(sec) >= now_nanos - 7 * 86_400 * 1_000_000_000)
    });
    assert_query_matches(&fx, "mtime:..now-7d", opts.clone(), |e| {
        e.mtime
            .is_some_and(|sec| nanos(sec) <= now_nanos - 7 * 86_400 * 1_000_000_000)
    });
    assert_query_matches(&fx, "mtime:now-30d..now-10d", opts.clone(), |e| {
        e.mtime.is_some_and(|sec| {
            let v = nanos(sec);
            v >= now_nanos - 30 * 86_400 * 1_000_000_000
                && v <= now_nanos - 10 * 86_400 * 1_000_000_000
        })
    });
    // RFC3339 with UTC and numeric offsets.
    assert_query_matches(&fx, "mtime:>2025-01-15T00:00:00Z", opts.clone(), |e| {
        e.mtime
            .is_some_and(|sec| nanos(sec) > nanos(BASE_SEC + 14 * 86_400))
    });
    assert_query_matches(
        &fx,
        "mtime:>=2025-01-15T02:00:00+02:00",
        opts.clone(),
        |e| {
            e.mtime
                .is_some_and(|sec| nanos(sec) >= nanos(BASE_SEC + 14 * 86_400))
        },
    );
    assert_query_matches(&fx, "mtime:2025-01-01", opts.clone(), |e| {
        e.mtime.is_some_and(|sec| nanos(sec) == nanos(BASE_SEC))
    });
    // ctime range and missing mtime/ctime non-match.
    assert_query_matches(&fx, "ctime:2025-01-10..2025-01-12", opts.clone(), |e| {
        e.ctime.is_some_and(|sec| {
            let v = nanos(sec);
            v >= nanos(BASE_SEC + 9 * 86_400) && v <= nanos(BASE_SEC + 11 * 86_400)
        })
    });
    assert!(
        search(&fx, "mtime:>=1970-01-01", opts.clone())
            .iter()
            .all(|r| r.name != b"NoMtime.bin")
    );
    assert!(
        search(&fx, "ctime:>=1970-01-01", opts.clone())
            .iter()
            .all(|r| r.name != b"NoCtime.bin")
    );
    // now offset units parse.
    assert!(parse_query("mtime:now-30m").is_ok());
    assert!(parse_query("mtime:now+1w").is_ok());
    assert!(parse_query("mtime:now-7y").is_err());
    assert!(parse_query("mtime:now-1é").is_err());
    assert!(parse_query("mtime:2025-13-01").is_err());
    assert!(parse_query("mtime:2025-01-01T00:00:00").is_err());
}

#[test]
fn uid_gid_filter_oracle() {
    let fx = fixture();
    let opts = options();
    assert_query_matches(&fx, "uid:1000", opts.clone(), |e| e.uid == Some(1000));
    assert_query_matches(&fx, "uid:>=1002", opts.clone(), |e| {
        e.uid.is_some_and(|u| u >= 1002)
    });
    assert_query_matches(&fx, "uid:1000..1001", opts.clone(), |e| {
        e.uid.is_some_and(|u| (1000..=1001).contains(&u))
    });
    assert_query_matches(&fx, "gid:<2000", opts.clone(), |e| {
        e.gid.is_some_and(|g| g < 2000)
    });
    assert_query_matches(&fx, "gid:100..100", opts.clone(), |e| e.gid == Some(100));
    assert!(parse_query("gid:100,").is_err());
    assert!(parse_query("uid:-1").is_err());
    assert!(parse_query("uid:4294967296").is_err());
    assert!(
        search(&fx, "uid:>=0", opts)
            .iter()
            .all(|r| r.name != b"NoUid.bin")
    );
}

#[test]
fn regex_oracle() {
    let fx = fixture();
    let opts = options();
    // Case-insensitive by default: matches both IMG_1234.jpg and img_12.jpg.
    let rows = search(&fx, "re:^IMG_\\d+\\.jpg$", opts.clone());
    let names: Vec<Vec<u8>> = rows.iter().map(|r| r.name.clone()).collect();
    assert!(names.contains(&b"IMG_1234.jpg".to_vec()));
    assert!(names.contains(&b"img_12.jpg".to_vec()));
    // Case-sensitive only exact uppercase.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    let rows = search(&fx, "re:^IMG_\\d+\\.jpg$", cs.clone());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, b"IMG_1234.jpg");
    // Path regex including root space/Unicode and grouping parentheses.
    let path_rows = search(
        &fx,
        "path:re:\"^/srv/data/(space and café)/[ab]/\"",
        opts.clone(),
    );
    assert_eq!(path_rows.len(), 2);
    assert!(
        path_rows
            .iter()
            .all(|r| r.path.starts_with("/srv/data/space and café/".as_bytes()))
    );
    // Quoted regex with spaces.
    let quoted = search(&fx, "path:re:\"space and café.*\\.rs$\"", opts.clone());
    assert_eq!(quoted.len(), 2);
    // Invalid UTF-8 entries use non-unicode byte regex.
    let raw_hit = search(&fx, "re:^bad\\xffname", opts.clone());
    assert_eq!(raw_hit.len(), 1);
    assert_eq!(raw_hit[0].name, b"bad\xffname.bin");
    // Non-unicode path regex on root with raw byte.
    let raw_path = search(&fx, "path:re:raw\\xffroot/inner/alpha", opts.clone());
    assert_eq!(raw_path.len(), 1);
    assert_eq!(raw_path[0].name, b"alpha.txt");
    // Compile error carries a span covering the pattern.
    let err = parse_query("re:[unclosed").unwrap_err();
    assert_eq!(&"re:[unclosed"[err.span.clone()], "[unclosed");
    assert!(fx.engine.search("re:[unclosed", options()).is_err());
    // A regex that fails unicode(false) compilation does not break valid entries.
    let unicode_only = search(&fx, "re:\\p{Greek}", opts.clone());
    assert!(unicode_only.iter().any(|r| r.name == "ΟΣ.txt".as_bytes()));
}

#[test]
fn fuzzy_oracle_and_ranking() {
    let fx = fixture();
    let opts = options();
    let ref_subseq = |pattern: &[u8], hay: &[u8], cs: bool| -> bool {
        let p = fold_bytes(pattern, cs);
        let h = fold_bytes(hay, cs);
        if std::str::from_utf8(pattern).is_ok() && std::str::from_utf8(hay).is_ok() {
            let p: Vec<char> = std::str::from_utf8(&p).unwrap().chars().collect();
            let h: Vec<char> = std::str::from_utf8(&h).unwrap().chars().collect();
            let mut pi = 0;
            for ch in h {
                if pi < p.len() && ch == p[pi] {
                    pi += 1;
                }
            }
            pi == p.len()
        } else {
            let mut pi = 0;
            for &byte in &h {
                if pi < p.len() && byte == p[pi] {
                    pi += 1;
                }
            }
            pi == p.len()
        }
    };
    let rows = search(&fx, "fuzzy:rprt", opts.clone());
    let expected: Vec<PathId> = {
        let mut v: Vec<&RefEntry> = fx
            .entries
            .iter()
            .filter(|e| ref_subseq(b"rprt", &e.name, false))
            .collect();
        v.sort_by_key(|a| a.path_id);
        v.into_iter().map(|e| e.path_id).collect()
    };
    let mut got = ids(&rows);
    got.sort();
    assert_eq!(got, expected);
    assert!(rows.iter().any(|r| r.name == b"report.pdf"));

    // Ranking: single fuzzy term scores descending, then span/start/path/id.
    let rows = search(&fx, "fuzzy:alpha", opts.clone());
    assert!(rows.len() > 1);
    let mut keyed: Vec<(i64, usize, usize, Vec<u8>, PathId)> = rows
        .iter()
        .map(|row| {
            let score = fuzzy_match(b"alpha", &row.name, false).unwrap();
            (
                score.score,
                score.span,
                score.start,
                row.path.clone(),
                row.path_id,
            )
        })
        .collect();
    keyed.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
            .then(a.4.cmp(&b.4))
    });
    let expected_order: Vec<PathId> = keyed.iter().map(|k| k.4).collect();
    assert_eq!(ids(&rows), expected_order);

    // Fuzzy on path scope.
    let path_hits = search(&fx, "path:fuzzy:srvdta", opts.clone());
    let expected: Vec<PathId> = {
        let mut v: Vec<&RefEntry> = fx
            .entries
            .iter()
            .filter(|e| ref_subseq(b"srvdta", &e.path, false))
            .collect();
        v.sort_by_key(|a| a.path_id);
        v.into_iter().map(|e| e.path_id).collect()
    };
    let mut got = ids(&path_hits);
    got.sort();
    assert_eq!(got, expected);

    // Mixed fuzzy and filter: filter remains a hard constraint.
    let rows = search(&fx, "fuzzy:item ext:rs", opts.clone());
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.name.ends_with(b".rs")));
    // Case-sensitive fuzzy is exact character subsequence.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    assert!(
        search(&fx, "fuzzy:REPORT", cs.clone())
            .iter()
            .all(|r| r.name != b"report.pdf")
    );
    assert!(
        search(&fx, "fuzzy:report", cs)
            .iter()
            .any(|r| r.name == b"report.pdf")
    );
}

#[test]
fn boolean_and_parser_oracle() {
    let fx = fixture();
    let opts = options();
    let has = |e: &RefEntry, needle: &[u8]| -> bool {
        fold_bytes(&e.name, false)
            .windows(needle.len())
            .any(|w| w == needle)
    };
    assert_query_matches(&fx, "report OR hardlink", opts.clone(), |e| {
        has(e, b"report") || has(e, b"hardlink")
    });
    assert_query_matches(&fx, "report hardlink", opts.clone(), |e| {
        has(e, b"report") && has(e, b"hardlink")
    });
    assert_query_matches(&fx, "report AND hardlink", opts.clone(), |e| {
        has(e, b"report") && has(e, b"hardlink")
    });
    assert_query_matches(
        &fx,
        "(report OR hardlink) NOT path:Documents",
        opts.clone(),
        |e| {
            (has(e, b"report") || has(e, b"hardlink"))
                && !fold_bytes(&e.path, false)
                    .windows(9)
                    .any(|w| w == b"documents")
        },
    );
    // Precedence: NOT > AND > OR.
    assert_query_matches(&fx, "report OR photo ext:png", opts.clone(), |e| {
        has(e, b"report") || (has(e, b"photo") && e.name.ends_with(b".png"))
    });
    assert_query_matches(&fx, "NOT report photo", opts.clone(), |e| {
        !has(e, b"report") && has(e, b"photo")
    });
    // - shorthand and NOT are equivalent.
    assert_query_matches(&fx, "-report photo", opts.clone(), |e| {
        !has(e, b"report") && has(e, b"photo")
    });
    assert_query_matches(&fx, "-(report OR photo)", opts.clone(), |e| {
        !(has(e, b"report") || has(e, b"photo"))
    });
    // Lowercase and/or/not are ordinary terms.
    let parsed = parse_query("report and photo").unwrap();
    assert!(matches!(parsed.expr, Some(leapsearch_query::Expr::And(_))));
    let rows = search(&fx, "report and photo", opts.clone());
    assert!(rows.is_empty());
    // Escaped keyword and leading dash.
    assert_query_matches(&fx, "\\-report", opts.clone(), |e| has(e, b"-report"));
    assert_query_matches(&fx, "\"-report\"", opts.clone(), |e| has(e, b"-report"));
    // Quoted escapes and \xNN raw bytes.
    assert_query_matches(&fx, "\"semi;colon\"", opts.clone(), |e| {
        has(e, b"semi;colon")
    });
    assert_query_matches(&fx, "rawbad\\xff", opts.clone(), |e| has(e, b"rawbad\xff"));
    assert_query_matches(&fx, "\"rawbad\\xff\"", opts.clone(), |e| {
        has(e, b"rawbad\xff")
    });
    assert_query_matches(&fx, "\\x66oo-bar", opts.clone(), |e| has(e, b"foo-bar"));
    // Quoted/escaped operators stay terms.
    assert_query_matches(&fx, "\"AND\"", opts.clone(), |e| has(e, b"and"));
    assert_query_matches(&fx, "\\OR", opts.clone(), |e| has(e, b"or"));
}

#[test]
fn paging_clamp_and_session_consistency() {
    let fx = fixture();
    let opts = QueryOptions {
        page_size: 7,
        ..options()
    };
    let expected_rows = search(&fx, "ext:rs", options());
    assert!(expected_rows.len() > 10);
    let mut session = fx.engine.start_session("ext:rs", opts.clone()).unwrap();
    assert_eq!(session.total_matches(), expected_rows.len());
    assert_eq!(session.page_size(), 7);
    assert_eq!(session.page_count(), expected_rows.len().div_ceil(7));
    let mut all_rows = Vec::new();
    let mut page_index = 0;
    let mut last_page: Option<leapsearch_query::ResultPage> = None;
    loop {
        let cancel = CancelToken::new();
        match session.next_page(&cancel) {
            Ok(page) => {
                assert_eq!(page.session_id, session.session_id());
                assert_eq!(page.generation, fx.engine.generation());
                assert_eq!(page.page_index, page_index);
                assert_eq!(page.page_size, 7);
                assert_eq!(page.total_matches, expected_rows.len());
                assert_eq!(page.total_estimate, expected_rows.len());
                assert!(page.complete);
                assert!(!page.budget_exhausted);
                assert!(page.incomplete_reason.is_none());
                all_rows.extend(page.rows.clone());
                last_page = Some(page);
                page_index += 1;
            }
            Err(_) => break,
        }
    }
    assert_eq!(page_index, session.page_count());
    assert_eq!(all_rows, expected_rows);
    assert_eq!(last_page.unwrap().page_index + 1, page_index);

    // Random access via execute_page returns identical rows and updates next cursor.
    let mut session2 = fx.engine.start_session("ext:rs", opts).unwrap();
    let page1 = session2.execute_page(1, &CancelToken::new()).unwrap();
    assert_eq!(page1.rows, expected_rows[7..14].to_vec());
    let next = session2.next_page(&CancelToken::new()).unwrap();
    assert_eq!(next.page_index, 2);
    assert_eq!(
        next.rows,
        expected_rows[14..21.min(expected_rows.len())].to_vec()
    );
    assert!(session2.execute_page(999, &CancelToken::new()).is_err());

    // Page size clamping: 0 -> 1, 10000 -> 500.
    let session_min = fx
        .engine
        .start_session(
            "ext:rs",
            QueryOptions {
                page_size: 0,
                ..options()
            },
        )
        .unwrap();
    assert_eq!(session_min.page_size(), 1);
    let session_max = fx
        .engine
        .start_session(
            "ext:rs",
            QueryOptions {
                page_size: 10_000,
                ..options()
            },
        )
        .unwrap();
    assert_eq!(session_max.page_size(), 500);
    // Page size 500 splits 500+ rows properly.
    let big = fx
        .engine
        .start_session(
            "size:>=0",
            QueryOptions {
                page_size: 500,
                ..options()
            },
        )
        .unwrap();
    assert!(big.total_matches() > 220);
    let p0 = {
        let mut s = fx
            .engine
            .start_session(
                "size:>=0",
                QueryOptions {
                    page_size: 500,
                    ..options()
                },
            )
            .unwrap();
        s.execute_page(0, &CancelToken::new()).unwrap()
    };
    assert_eq!(p0.rows.len(), 500.min(big.total_matches()));
}

#[test]
fn sorting_oracle() {
    let fx = fixture();
    let base = options();
    let rows = search(
        &fx,
        "size:>=0",
        QueryOptions {
            sort: SortKey::Name,
            ..base.clone()
        },
    );
    let mut expected: Vec<&RefEntry> = fx.entries.iter().filter(|e| e.size.is_some()).collect();
    expected.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.path.cmp(&b.path))
            .then(a.path_id.cmp(&b.path_id))
    });
    assert_eq!(
        ids(&rows),
        expected.iter().map(|e| e.path_id).collect::<Vec<_>>()
    );

    let rows = search(
        &fx,
        "size:>=0",
        QueryOptions {
            sort: SortKey::Name,
            descending: true,
            ..base.clone()
        },
    );
    expected.sort_by(|a, b| {
        b.name
            .cmp(&a.name)
            .then(a.path.cmp(&b.path))
            .then(a.path_id.cmp(&b.path_id))
    });
    assert_eq!(
        ids(&rows),
        expected.iter().map(|e| e.path_id).collect::<Vec<_>>()
    );

    let rows = search(
        &fx,
        "size:>=0",
        QueryOptions {
            sort: SortKey::Size,
            ..base.clone()
        },
    );
    let mut with_size: Vec<&RefEntry> = fx.entries.iter().filter(|e| e.size.is_some()).collect();
    with_size.sort_by(|a, b| {
        a.size
            .cmp(&b.size)
            .then(a.path.cmp(&b.path))
            .then(a.path_id.cmp(&b.path_id))
    });
    assert_eq!(
        ids(&rows),
        with_size.iter().map(|e| e.path_id).collect::<Vec<_>>()
    );

    let rows = search(
        &fx,
        "size:>=0",
        QueryOptions {
            sort: SortKey::Size,
            descending: true,
            ..base.clone()
        },
    );
    let mut with_size_desc: Vec<&RefEntry> =
        fx.entries.iter().filter(|e| e.size.is_some()).collect();
    with_size_desc.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then(a.path.cmp(&b.path))
            .then(a.path_id.cmp(&b.path_id))
    });
    assert_eq!(
        ids(&rows),
        with_size_desc.iter().map(|e| e.path_id).collect::<Vec<_>>()
    );

    let rows = search(
        &fx,
        "mtime:>=1970-01-01",
        QueryOptions {
            sort: SortKey::Modified,
            ..base.clone()
        },
    );
    let mut with_mtime: Vec<&RefEntry> = fx.entries.iter().filter(|e| e.mtime.is_some()).collect();
    with_mtime.sort_by(|a, b| {
        a.mtime
            .cmp(&b.mtime)
            .then(a.path.cmp(&b.path))
            .then(a.path_id.cmp(&b.path_id))
    });
    assert_eq!(
        ids(&rows),
        with_mtime.iter().map(|e| e.path_id).collect::<Vec<_>>()
    );
    // Missing metadata never appears for a metadata filter anyway; sorting
    // mixed rows only occurs with queries that allow missing fields.
    let rows = search(
        &fx,
        "NOT ext:zzz",
        QueryOptions {
            sort: SortKey::Size,
            ..base
        },
    );
    assert!(!rows.is_empty());
    let mut seen_none = false;
    let mut last_present: Option<u64> = None;
    for row in &rows {
        match row.size {
            Some(size) => {
                assert!(!seen_none);
                if let Some(prev) = last_present {
                    assert!(prev <= size);
                }
                last_present = Some(size);
            }
            None => seen_none = true,
        }
    }
}

#[test]
fn cancellation_and_budget_flag_incompleteness() {
    let fx = fixture();
    // Pre-cancelled token.
    let cancel = CancelToken::new();
    cancel.cancel();
    let result = fx.engine.search_all("ext:rs", options(), &cancel).unwrap();
    assert!(!result.complete);
    assert!(!result.budget_exhausted);
    assert!(result.rows.is_empty());
    assert_eq!(result.total_matches, 0);

    // Zero budget stops before scanning and never claims completeness.
    let zero = QueryOptions {
        budget: Some(Duration::ZERO),
        ..options()
    };
    let result = fx.engine.search("ext:rs", zero).unwrap();
    assert!(!result.complete);
    assert!(result.budget_exhausted);
    assert!(result.rows.is_empty());

    // Session started with zero budget flags every page incomplete.
    let zero = QueryOptions {
        budget: Some(Duration::ZERO),
        page_size: 10,
        ..options()
    };
    let mut session = fx.engine.start_session("ext:rs", zero).unwrap();
    assert_eq!(session.total_matches(), 0);
    assert_eq!(session.page_count(), 0);
    let page = session.execute_page(0, &CancelToken::new()).unwrap();
    assert!(!page.complete);
    assert!(page.budget_exhausted);
    assert!(page.incomplete_reason.is_some());

    // A cancelled execute_page returns an incomplete page rather than claiming
    // completeness.
    let mut session = fx
        .engine
        .start_session(
            "ext:rs",
            QueryOptions {
                page_size: 5,
                ..options()
            },
        )
        .unwrap();
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let page = session.execute_page(0, &cancelled).unwrap();
    assert!(!page.complete);
    assert!(page.rows.is_empty());
    assert_eq!(page.incomplete_reason.as_deref(), Some("cancelled"));

    // Generous budget completes normally.
    let generous = QueryOptions {
        budget: Some(Duration::from_secs(10)),
        ..options()
    };
    assert!(fx.engine.search("ext:rs", generous).unwrap().complete);
    // None disables budget.
    let unbounded = QueryOptions {
        budget: None,
        ..options()
    };
    assert!(fx.engine.search("ext:rs", unbounded).unwrap().complete);
}

#[test]
fn explain_notes_and_plan_sources() {
    let fx = fixture();
    let session = fx
        .engine
        .start_session("alpha ext:rs size:>1K", options())
        .unwrap();
    let explain = session.parse_plan_explain();
    assert!(!explain.is_empty());
    let joined = explain.join("\n");
    assert!(joined.contains("trigram"));
    assert!(joined.contains("ext postings"));
    assert!(joined.contains("size sorted column"));
    // No user paths or query patterns leak into explain output.
    assert!(!joined.contains('/'));
    assert!(!joined.contains("Alpha"));
    let neg = fx.engine.start_session("NOT ext:rs", options()).unwrap();
    let neg_explain = neg.parse_plan_explain().join("\n");
    assert!(neg_explain.contains("NOT"));
    assert!(!neg_explain.contains('/'));
    // Engine-level explain helper agrees.
    let direct = fx.engine.explain("alpha", &options()).unwrap();
    assert!(direct.join("\n").contains("trigram"));
}

#[test]
fn parser_error_spans_are_reported() {
    let cases: &[(&str, usize, usize)] = &[
        ("(foo", 0, 4),
        ("foo)", 3, 4),
        ("()", 0, 2),
        ("foo AND", 4, 7),
        ("foo OR", 4, 6),
        ("OR foo", 0, 2),
        ("foo AND OR bar", 4, 7),
        ("NOT", 0, 3),
        ("-", 0, 1),
        ("\"unterminated", 0, 13),
        ("\"\"", 1, 1),
        ("foo\\xZZ", 3, 7),
        ("*", 0, 1),
        ("re:[", 3, 4),
        ("size:abc", 5, 8),
        ("ext:", 4, 4),
        ("mtime:notatime", 6, 14),
        ("uid:", 4, 4),
    ];
    for &(input, expected_start, expected_end) in cases {
        let err = parse_query(input).unwrap_err();
        assert!(
            err.span.start <= err.span.end && err.span.end <= input.len(),
            "bad span for {input:?}: {err:?}"
        );
        assert_eq!(
            (err.span.start, err.span.end),
            (expected_start, expected_end),
            "span for {input:?}: {err:?}"
        );
        assert!(!err.message.is_empty());
        assert!(!err.to_string().is_empty());
    }
    // Valid edge syntax.
    assert!(parse_query("foo*").is_ok());
    assert!(parse_query("(foo OR bar) NOT path:node_modules").is_ok());
    assert!(parse_query("re:^IMG_\\d+\\.jpg$").is_ok());
    assert!(parse_query("fuzzy:lsp").is_ok());
    assert!(parse_query("ext:rs,md size:>1M mtime:now-7d..").is_ok());
    assert!(parse_query("\\-foo").is_ok());
    assert!(parse_query("\"foo bar\"").is_ok());
    assert!(parse_query("foo\\ bar").is_ok());
    // AST shape: precedence NOT > AND > OR.
    let parsed = parse_query("a b OR c").unwrap();
    match parsed.expr.unwrap() {
        leapsearch_query::Expr::Or(children) => {
            assert_eq!(children.len(), 2);
            assert!(matches!(children[0], leapsearch_query::Expr::And(_)));
            assert!(matches!(children[1], leapsearch_query::Expr::Text(_)));
        }
        other => panic!("unexpected AST {other:?}"),
    }
    match parse_query("ext:rs").unwrap().expr.unwrap() {
        leapsearch_query::Expr::Filter(Filter::Ext(items)) => {
            assert_eq!(items, vec![b"rs".to_vec()])
        }
        other => panic!("unexpected AST {other:?}"),
    }
}

#[test]
fn fold_vectors_end_to_end() {
    let fx = fixture();
    let opts = options();
    // Decomposed accented query matches composed and decomposed names.
    let rows = search(&fx, "cafe\u{301}", opts.clone());
    assert!(rows.len() >= 2);
    // Case-sensitive decomposed query only matches decomposed name.
    let cs = QueryOptions {
        case_sensitive: true,
        ..opts.clone()
    };
    let rows = search(&fx, "cafe\u{301}", cs);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "cafe\u{301}.txt".as_bytes());
    // Fold policy differences visible through matching.
    assert!(!search(&fx, "STRASSE", opts.clone()).is_empty());
    assert!(!search(&fx, "strasse", opts).is_empty());
}

#[test]
fn duplicate_hardlinks_and_kinds() {
    let fx = fixture();
    let rows = search(&fx, "report.pdf", options());
    assert_eq!(rows.len(), 2); // report.pdf and My Report.PDF (case-insensitive)
    let rows = search(&fx, "ext:pdf", options());
    assert_eq!(rows.len(), 3); // report.pdf, hardlink.pdf, My Report.PDF
    let by_name = |name: &[u8]| rows.iter().find(|r| r.name == name).unwrap();
    assert_eq!(
        by_name(b"report.pdf").object_id,
        by_name(b"hardlink.pdf").object_id
    );
    assert_ne!(
        by_name(b"report.pdf").path_id,
        by_name(b"hardlink.pdf").path_id
    );
    let link = search(&fx, "link-to-report", options());
    assert_eq!(link.len(), 1);
    assert_eq!(link[0].kind, FileKind::Symlink);
    let dirs = search(&fx, "generated", options());
    let dir = dirs
        .iter()
        .find(|r| r.name == b"generated")
        .expect("directory is a result");
    assert_eq!(dir.kind, FileKind::Dir);
    // Root records themselves are never returned even if matched by path.
    assert!(
        search(&fx, "path:/home/me", options())
            .iter()
            .all(|r| !r.path.ends_with(b"/home/me"))
    );
    // Result rows carry metadata and raw bytes intact.
    let row = search(&fx, "rawbad", options()).remove(0);
    assert_eq!(row.name, b"rawbad\xff name.txt");
    let _ = entry_of(&fx, row.path_id);
}

#[test]
fn options_defaults() {
    let opts = QueryOptions::default();
    assert!(!opts.case_sensitive);
    assert_eq!(opts.sort, SortKey::Path);
    assert!(!opts.descending);
    assert_eq!(opts.page_size, 100);
    assert_eq!(opts.budget, Some(Duration::from_millis(250)));
    assert_eq!(opts.now_unix_nanos, None);
}

#[test]
fn whole_word_diacritics_precedence_kind_and_sort_features() {
    let fx = fixture();
    let base = options();

    // Whole-word matching: "repo" is not a whole word inside "report".
    let whole = QueryOptions {
        whole_word: true,
        ..base.clone()
    };
    assert!(search(&fx, "repo", base.clone()).len() >= 2);
    assert!(search(&fx, "repo", whole.clone()).is_empty());
    let report_whole = search(&fx, "report", whole);
    let names: Vec<Vec<u8>> = report_whole.iter().map(|r| r.name.clone()).collect();
    assert!(names.iter().any(|n| n == b"report.pdf"));
    assert!(names.iter().any(|n| n == b"My Report.PDF"));

    // Diacritic-insensitive matching is the Linux/Everything default.
    let insensitive = QueryOptions {
        match_diacritics: false,
        ..base.clone()
    };
    let rows = search(&fx, "cafe", insensitive.clone());
    let names: Vec<Vec<u8>> = rows.iter().map(|r| r.name.clone()).collect();
    assert!(names.iter().any(|n| n == "Café.txt".as_bytes()));
    assert!(names.iter().any(|n| n == "cafe\u{301}.txt".as_bytes()));
    let sensitive = QueryOptions {
        match_diacritics: true,
        ..base.clone()
    };
    assert!(search(&fx, "cafe", sensitive).is_empty());
    // Canonical composed/decomposed accents still match when diacritics matter.
    assert!(search(&fx, "café", base.clone()).len() >= 2);

    // Operator precedence: OR > AND (Everything) vs AND > OR (leapsearch).
    let and_then_or = QueryOptions {
        operator_precedence: leapsearch_query::OperatorPrecedence::AndThenOr,
        ..base.clone()
    };
    let or_then_and = QueryOptions {
        operator_precedence: leapsearch_query::OperatorPrecedence::OrThenAnd,
        ..base.clone()
    };
    let query = "report OR hardlink hardlink.pdf";
    let default_rows = search(&fx, query, and_then_or);
    let everything_rows = search(&fx, query, or_then_and);
    assert!(default_rows.len() > everything_rows.len());
    assert_eq!(everything_rows.len(), 1);
    assert_eq!(everything_rows[0].name, b"hardlink.pdf");

    // Linux file-kind filter (Folder filter maps to kind:dir).
    let dirs = search(&fx, "kind:dir", base.clone());
    assert!(!dirs.is_empty());
    assert!(dirs.iter().all(|r| r.kind == FileKind::Dir));
    let pdfs = search(&fx, "kind:file ext:pdf", base.clone());
    assert!(pdfs.iter().all(|r| r.kind == FileKind::File));
    assert!(pdfs.iter().any(|r| r.name == b"report.pdf"));

    // Extension / type / created sort keys are deterministic.
    let ext_sort = QueryOptions {
        sort: SortKey::Extension,
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", ext_sort);
    let exts: Vec<Vec<u8>> = rows
        .iter()
        .map(|r| {
            r.name
                .iter()
                .rposition(|b| *b == b'.')
                .filter(|pos| *pos > 0 && *pos + 1 < r.name.len())
                .map(|pos| r.name[pos + 1..].to_vec())
                .unwrap_or_default()
        })
        .collect();
    let mut sorted = exts.clone();
    sorted.sort();
    assert_eq!(exts, sorted);
    let created_sort = QueryOptions {
        sort: SortKey::Created,
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", created_sort);
    assert!(!rows.is_empty());
    let accessed_sort = QueryOptions {
        sort: SortKey::Accessed,
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", accessed_sort);
    let atimes: Vec<(i64, u32)> = rows
        .iter()
        .filter_map(|row| row.atime.map(|ts| (ts.sec, ts.nsec)))
        .collect();
    let mut sorted_atimes = atimes.clone();
    sorted_atimes.sort();
    assert_eq!(atimes, sorted_atimes);
    let attributes_sort = QueryOptions {
        sort: SortKey::Attributes,
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", attributes_sort);
    let modes: Vec<u32> = rows.iter().filter_map(|row| row.mode).collect();
    let mut sorted_modes = modes.clone();
    sorted_modes.sort();
    assert_eq!(modes, sorted_modes);

    // Run metadata sorting is supplied by the caller, keyed by raw path bytes.
    let mut run_map = std::collections::HashMap::new();
    let all_files = search(&fx, "kind:file", base.clone());
    if let Some(first) = all_files.first() {
        run_map.insert(
            first.path.clone(),
            leapsearch_query::RunMeta {
                count: 99,
                last_run_unix: 9_999,
            },
        );
    }
    let run_opts = QueryOptions {
        sort: SortKey::RunCount,
        run_metadata: std::sync::Arc::new(run_map.clone()),
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", run_opts);
    assert_eq!(
        rows.first().map(|row| row.path.clone()),
        all_files.first().map(|row| row.path.clone())
    );
    let date_opts = QueryOptions {
        sort: SortKey::DateRun,
        run_metadata: std::sync::Arc::new(run_map),
        ..base.clone()
    };
    let rows = search(&fx, "kind:file", date_opts);
    assert_eq!(
        rows.first().map(|row| row.path.clone()),
        all_files.first().map(|row| row.path.clone())
    );
}

#[test]
fn configurable_search_syntax_wildcards_and_separator_scope() {
    let fx = fixture();
    let base = options();

    // Wildcards: whole-filename matching vs substring wildcard matching.
    let whole = QueryOptions {
        whole_filename_wildcards: true,
        ..base.clone()
    };
    let anywhere = QueryOptions {
        whole_filename_wildcards: false,
        ..base.clone()
    };
    assert!(search(&fx, "*port.pd", whole.clone()).is_empty());
    let loose = search(&fx, "*port.pd", anywhere);
    assert!(loose.iter().any(|row| row.name == b"report.pdf"));
    assert!(loose.iter().any(|row| row.name == b"My Report.PDF"));
    // '?' matches exactly one byte in both modes.
    let rows = search(&fx, "report?pdf", whole.clone());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, b"report.pdf");
    assert!(!search(&fx, "*.pdf", whole).is_empty());

    // Bare terms containing '/' default to path scope only when enabled.
    let separator = QueryOptions {
        match_path_with_separator: true,
        ..base.clone()
    };
    let names_only = QueryOptions {
        match_path_with_separator: false,
        ..base.clone()
    };
    assert!(!search(&fx, "srv/data", separator).is_empty());
    assert!(search(&fx, "srv/data", names_only).is_empty());

    // Literal operators: AND/OR/NOT become ordinary text terms.
    let parse_opts = leapsearch_query::ParseOptions::default();
    let grouped =
        leapsearch_query::parse_query_with_options("report AND README", 0, parse_opts).unwrap();
    let literal = leapsearch_query::parse_query_with_options(
        "report AND README",
        0,
        leapsearch_query::ParseOptions {
            allow_literal_operators: true,
            ..parse_opts
        },
    )
    .unwrap();
    assert!(
        matches!(grouped.expr, Some(leapsearch_query::Expr::And(ref items)) if items.len() == 2)
    );
    assert!(
        matches!(literal.expr, Some(leapsearch_query::Expr::And(ref items)) if items.len() == 3)
    );

    // Round-bracket grouping can be disabled so parentheses stay literal.
    let no_groups = leapsearch_query::parse_query_with_options(
        "report (pdf)",
        0,
        leapsearch_query::ParseOptions {
            allow_round_bracket_grouping: false,
            ..parse_opts
        },
    )
    .unwrap();
    let debug = format!("{:?}", no_groups.expr);
    assert!(
        debug.contains("40, 112, 100, 102, 41"),
        "parentheses should stay in the literal term: {debug}"
    );

    // Environment variable expansion is opt-in and limited to query text.
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let expanded = leapsearch_query::parse_query_with_options(
            "$HOME/${HOME}",
            0,
            leapsearch_query::ParseOptions {
                expand_environment_variables: true,
                ..parse_opts
            },
        )
        .unwrap();
        assert_eq!(expanded.original, format!("{home}/{home}"));
        let unexpanded =
            leapsearch_query::parse_query_with_options("$HOME", 0, parse_opts).unwrap();
        assert_eq!(unexpanded.original, "$HOME");
    }
}

#[test]
fn fast_ascii_backslash_separator_and_fast_sort_policy() {
    let fx = fixture();
    let base = options();

    // Backslash as path separator: "home\\me" behaves like "home/me" in path
    // scope, while syntax escapes like "\ " remain escapes.
    let backslash = QueryOptions {
        backslash_as_separator: true,
        match_path_with_separator: true,
        ..base.clone()
    };
    let slash_rows = search(&fx, "home/me", base.clone());
    assert!(!slash_rows.is_empty());
    let backslash_rows = search(&fx, "home\\me", backslash.clone());
    assert_eq!(ids(&backslash_rows), ids(&slash_rows));
    assert!(search(&fx, "home\\me", base.clone()).is_empty());
    let prefixed = search(&fx, "path:home\\me", backslash.clone());
    assert_eq!(ids(&prefixed), ids(&slash_rows));
    let escaped_space = search(&fx, "My\\ Report", backslash);
    assert_eq!(escaped_space.len(), 1);
    assert_eq!(escaped_space[0].name, b"My Report.PDF");

    // Fast ASCII disabled uses the canonical Unicode folding path (same
    // results for ASCII, observable in explain notes, Unicode still matches).
    let nofast = QueryOptions {
        fast_ascii_search: false,
        ..base.clone()
    };
    assert_eq!(
        search(&fx, "report", nofast.clone()),
        search(&fx, "report", base.clone())
    );
    let note_fast = fx.engine.explain("report", &base).unwrap().join("\n");
    let note_slow = fx.engine.explain("report", &nofast).unwrap().join("\n");
    assert!(!note_fast.contains("fast ASCII disabled"), "{note_fast}");
    assert!(note_slow.contains("fast ASCII disabled"), "{note_slow}");
    let nofast_insensitive = QueryOptions {
        fast_ascii_search: false,
        match_diacritics: false,
        ..base.clone()
    };
    let cafe_rows = search(&fx, "cafe", nofast_insensitive);
    assert!(
        cafe_rows
            .iter()
            .any(|row| row.name == "Café.txt".as_bytes())
    );

    // Each fast-sort flag toggles between the derived rank order and the
    // comparison fallback while producing identical deterministic ordering.
    type Toggle = fn(&mut leapsearch_query::FastSortPolicy);
    let sort_cases: [(SortKey, Toggle); 7] = [
        (SortKey::Size, |p| p.size = false),
        (SortKey::Created, |p| p.date_created = false),
        (SortKey::Modified, |p| p.date_modified = false),
        (SortKey::Accessed, |p| p.date_accessed = false),
        (SortKey::Attributes, |p| p.attributes = false),
        (SortKey::Path, |p| p.path = false),
        (SortKey::Extension, |p| p.extension = false),
    ];
    for (sort, disable) in sort_cases {
        for descending in [false, true] {
            let fast = QueryOptions {
                sort,
                descending,
                ..base.clone()
            };
            let mut policy = leapsearch_query::FastSortPolicy::default();
            disable(&mut policy);
            assert!(!policy.allows(sort));
            let slow = QueryOptions {
                sort,
                descending,
                fast_sorts: policy,
                ..base.clone()
            };
            let fast_rows = search(&fx, "kind:file", fast.clone());
            let slow_rows = search(&fx, "kind:file", slow.clone());
            assert_eq!(fast_rows, slow_rows, "sort {sort:?} desc={descending}");
            let fast_note = fx.engine.explain("kind:file", &fast).unwrap().join("\n");
            let slow_note = fx.engine.explain("kind:file", &slow).unwrap().join("\n");
            assert!(fast_note.contains("derived fast order"), "{fast_note}");
            assert!(slow_note.contains("comparison fallback"), "{slow_note}");
        }
    }
}
