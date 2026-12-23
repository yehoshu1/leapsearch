//! Criterion baseline over a generated snapshot (default 50k entries; override
//! with `LEAPSEARCH_BENCH_PATHS`).

use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use leapsearch_index::IndexWriter;
use leapsearch_query::{QueryEngine, QueryOptions};
use leapsearch_types::{
    FileKind, ObjectMeta, RootId, RootRecord, ScanStats, ScannedEntry, ScannedRoot, Timestamp,
    ValidField, dev_from_major_minor,
};
use std::time::{SystemTime, UNIX_EPOCH};

fn entry_count() -> usize {
    std::env::var("LEAPSEARCH_BENCH_PATHS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn token(mut value: u64) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(6);
    for _ in 0..6 {
        out.push(ALPHABET[(value % 36) as usize] as char);
        value = value / 36 + 7;
    }
    out
}

fn build_engine() -> Arc<QueryEngine> {
    let entry_count = entry_count();
    let trace = std::env::var_os("LEAPSEARCH_BENCH_TRACE").is_some();
    if trace {
        eprintln!("bench: generating {entry_count} entries");
    }
    let base = now_secs();
    let root_meta = ObjectMeta {
        dev: dev_from_major_minor(8, 1),
        ino: 1,
        mode: 0o755,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        kind: FileKind::Dir,
        _pad: [0; 3],
        size: 4096,
        mtime: Timestamp { sec: base, nsec: 0 },
        ctime: Timestamp { sec: base, nsec: 0 },
        btime: Timestamp::default(),
        atime: Timestamp { sec: base, nsec: 0 },
        mount_id: 1,
        validity: ValidField::SIZE
            | ValidField::MTIME
            | ValidField::CTIME
            | ValidField::UID
            | ValidField::GID
            | ValidField::KIND
            | ValidField::MODE,
        fs_id: 0,
    };
    let mut entries = Vec::with_capacity(entry_count);
    let stems = ["report", "alpha", "notes", "project"];
    let exts = ["rs", "txt", "md", "jpg", "png", "log"];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for i in 0..entry_count {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let stem = match i % 8 {
            0 => stems[0],
            1 => stems[1],
            2 => stems[2],
            _ => stems[3],
        };
        let ext = exts[i % exts.len()];
        let name = format!("{stem}_{i:05}_{}.{ext}", token(x));
        let meta = ObjectMeta {
            dev: root_meta.dev,
            ino: 1000 + i as u64,
            mode: 0o644,
            uid: 1000 + (i as u32 % 3),
            gid: 1000 + (i as u32 % 2),
            nlink: 1,
            kind: FileKind::File,
            _pad: [0; 3],
            size: (i as u64) * 137 + 7,
            mtime: Timestamp {
                sec: base - ((i as i64) % 365) * 86_400 + (i as i64) * 17,
                nsec: 0,
            },
            ctime: Timestamp {
                sec: base - ((i as i64) % 200) * 86_400 + (i as i64) * 11,
                nsec: 0,
            },
            btime: Timestamp::default(),
            atime: Timestamp {
                sec: base - ((i as i64) % 100) * 86_400,
                nsec: 0,
            },
            mount_id: 1,
            validity: ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::UID
                | ValidField::GID
                | ValidField::KIND
                | ValidField::MODE
                | ValidField::ATIME,
            fs_id: 0,
        };
        entries.push(ScannedEntry {
            name: name.into_bytes(),
            parent: None,
            meta,
            incomplete: false,
        });
    }
    if trace {
        eprintln!("bench: entries generated");
    }
    let scanned = ScannedRoot {
        path: b"/bench/data".to_vec(),
        root_meta,
        entries,
        stats: ScanStats::default(),
        cancelled: false,
    };
    let mut writer = IndexWriter::new();
    let root = RootRecord::new(RootId(0), b"/bench/data".to_vec());
    let batch = writer.plan_root_scan(root, &scanned).unwrap();
    writer.apply_batch(&batch).unwrap();
    let snapshot = writer.snapshot();
    if trace {
        eprintln!("bench: snapshot built");
    }
    // Drop the index writer, mutation batch, and scanned input before
    // building derived query structures so 2M-entry runs avoid holding
    // both representations in memory at once.
    drop(batch);
    drop(writer);
    drop(scanned);
    if trace {
        eprintln!("bench: building derived query engine");
    }
    let engine = Arc::new(QueryEngine::new(snapshot));
    if trace {
        eprintln!("bench: derived query engine ready");
    }
    engine
}

fn bench_queries(c: &mut Criterion) {
    let engine = build_engine();
    // Benchmarks measure full evaluations; the interactive 250 ms soft budget
    // would intentionally cut off larger datasets and panic the warm-up check.
    let options = QueryOptions {
        budget: None,
        ..QueryOptions::default()
    };
    let queries: [(&str, &str); 7] = [
        ("substring_name", "report"),
        ("substring_path", "path:report_"),
        ("prefix_name", "rep*"),
        ("prefix_path", "path:/bench/data/alpha*"),
        ("ext", "ext:rs"),
        ("regex", "re:^report_[0-9]{5}_[a-z0-9]{6}\\.rs$"),
        ("fuzzy", "fuzzy:rprt"),
    ];
    // Warm up caches and index-derived structures.
    for (_, query) in &queries {
        let result = engine.search(query, options.clone()).unwrap();
        assert!(result.complete, "warm-up query {query:?} incomplete");
    }
    let mut group = c.benchmark_group("query");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    for (name, query) in queries {
        group.bench_function(name, |b| {
            b.iter(|| {
                let result = engine.search(black_box(query), options.clone()).unwrap();
                assert!(result.complete);
                black_box(result);
            });
        });
    }
    group.finish();

    // Parity features added for the Everything/Linux port: kind filter,
    // whole-word, diacritic-insensitive full scan and metadata/run sorting.
    let mut features = c.benchmark_group("features");
    features.sample_size(10);
    features.warm_up_time(Duration::from_millis(500));
    features.measurement_time(Duration::from_secs(2));
    let kind_options = options.clone();
    features.bench_function("kind_filter", |b| {
        b.iter(|| {
            let result = engine
                .search(black_box("kind:file ext:rs"), kind_options.clone())
                .unwrap();
            assert!(result.complete);
            black_box(result);
        });
    });
    let whole_word = QueryOptions {
        whole_word: true,
        ..options.clone()
    };
    features.bench_function("whole_word", |b| {
        b.iter(|| {
            let result = engine
                .search(black_box("report"), whole_word.clone())
                .unwrap();
            assert!(result.complete);
            black_box(result);
        });
    });
    let insensitive = QueryOptions {
        match_diacritics: false,
        ..options.clone()
    };
    features.bench_function("diacritics_insensitive", |b| {
        b.iter(|| {
            let result = engine
                .search(black_box("report"), insensitive.clone())
                .unwrap();
            assert!(result.complete);
            black_box(result);
        });
    });
    let sort_accessed = QueryOptions {
        sort: leapsearch_query::SortKey::Accessed,
        descending: true,
        ..options.clone()
    };
    features.bench_function("sort_accessed", |b| {
        b.iter(|| {
            let result = engine
                .search(black_box("ext:rs"), sort_accessed.clone())
                .unwrap();
            assert!(result.complete);
            black_box(result);
        });
    });
    features.finish();
}

criterion_group!(benches, bench_queries);
criterion_main!(benches);
