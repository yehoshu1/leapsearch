//! Layout/memory benchmark for the path table, name arena and object
//! table.
//!
//! Generates a deterministic synthetic dataset, prints the memory layout
//! summary to stderr, and measures snapshot construction plus full-path
//! reconstruction.
//!
//! Environment variables:
//! - `LEAPSEARCH_BENCH_PATHS`: number of path entries (default `100_000`)
//! - `LEAPSEARCH_BENCH_DEPTH`: maximum parent-chain depth (default `8`)

use std::hint::black_box;
use std::mem::size_of;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use leapsearch_index::{
    arena::NameArena,
    snapshot::IndexSnapshot,
    tables::{ObjectTable, PathTable},
};
use leapsearch_types::{
    FileKind, ObjectMeta, PathEntry, PathFlags, PathId, SnapshotVersion, Timestamp, ValidField,
};

/// Small deterministic LCG so the dataset is reproducible without `rand`.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from(self.0 >> 33).expect("33-bit shift fits u32")
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_u32() as usize) % bound
    }

    fn chance(&mut self, numerator: u32, denominator: u32) -> bool {
        self.next_u32() % denominator < numerator
    }
}

const STEMS: &[&str] = &[
    "main",
    "index",
    "café",
    "naïve",
    "日本語",
    "render",
    "config",
    "data",
    "report",
    "photo",
    "module",
    "util",
    "test",
    "asset",
    "readme",
    "lib",
    "snapshot",
    "query",
    "parser",
    "layout",
];

const EXTENSIONS: &[&str] = &[".rs", ".txt", ".md", ".jpg", ".pdf", ".json", ""];

const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";

/// One planned directory entry, generated before timing so the benchmark
/// measures table/arena construction only.
struct PlanEntry {
    name: Vec<u8>,
    parent: Option<usize>,
    flags: PathFlags,
    kind: FileKind,
    size: u64,
    validity: ValidField,
}

fn kind_flags(kind: FileKind) -> PathFlags {
    match kind {
        FileKind::File => PathFlags::KIND_FILE,
        FileKind::Dir => PathFlags::KIND_DIR,
        FileKind::Symlink => PathFlags::KIND_SYMLINK,
        FileKind::Other => PathFlags::KIND_OTHER,
    }
}

/// Generates a realistic-ish name: 4..=80 bytes, mixed ASCII/UTF-8 stems,
/// several extensions, and occasional invalid UTF-8 bytes.
fn gen_name(rng: &mut Lcg, kind: FileKind) -> Vec<u8> {
    let target = 4 + rng.below(77);
    let stem = STEMS[rng.below(STEMS.len())];
    let extension = match kind {
        FileKind::Dir => "",
        FileKind::Symlink => ".link",
        _ => EXTENSIONS[rng.below(EXTENSIONS.len())],
    };

    let mut name = Vec::with_capacity(target.max(8));
    name.extend_from_slice(stem.as_bytes());
    if rng.chance(1, 2) {
        name.push(b'-');
    }
    while name.len() < target.saturating_sub(extension.len()) {
        name.push(ALNUM[rng.below(ALNUM.len())]);
    }
    if !extension.is_empty() {
        name.extend_from_slice(extension.as_bytes());
    }
    name.truncate(80);

    // A slice of entries carries raw non-UTF-8 bytes, as real filesystems do.
    if rng.chance(1, 50) {
        let position = rng.below(name.len());
        name[position] = 0xFF;
    }
    name
}

fn push_entry(
    plan: &mut Vec<PlanEntry>,
    name: Vec<u8>,
    parent: Option<usize>,
    kind: FileKind,
    rng: &mut Lcg,
) -> usize {
    let mut flags = PathFlags::LIVE | kind_flags(kind);
    if parent.is_none() {
        flags = flags | PathFlags::ROOT_RECORD;
    }
    if std::str::from_utf8(&name).is_err() {
        flags = flags | PathFlags::NAME_INVALID_UTF8;
    }
    if rng.chance(1, 100) {
        flags = flags | PathFlags::META_INCOMPLETE;
    }

    let size = match kind {
        FileKind::Dir => 4096,
        FileKind::Symlink => 8 + rng.below(32) as u64,
        _ => rng.below(1 << 20) as u64,
    };
    let validity = match rng.below(100) {
        0..=79 => {
            ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::KIND
                | ValidField::MODE
                | ValidField::UID
                | ValidField::GID
        }
        80..=94 => {
            ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::BTIME
                | ValidField::KIND
                | ValidField::MODE
                | ValidField::NLINK
        }
        _ => ValidField::KIND,
    };

    plan.push(PlanEntry {
        name,
        parent,
        flags,
        kind,
        size,
        validity,
    });
    plan.len() - 1
}

/// Builds a tree-shaped dataset: a spine of directories down to `depth`, then
/// entries attached to random directories so parent links are always real.
fn make_plan(n: usize, depth: usize) -> Vec<PlanEntry> {
    let n = n.max(1);
    let depth = depth.clamp(1, n.saturating_sub(1).max(1));
    let mut rng = Lcg::new(0x5EED_1234_5678_9ABC);
    let mut plan = Vec::with_capacity(n);
    let mut dir_at_depth: Vec<Option<usize>> = vec![None; depth + 1];

    let root = push_entry(
        &mut plan,
        b"bench-root".to_vec(),
        None,
        FileKind::Dir,
        &mut rng,
    );
    dir_at_depth[0] = Some(root);

    for level in 1..=depth {
        if plan.len() >= n {
            break;
        }
        let parent = dir_at_depth[level - 1].expect("spine parent exists");
        let name = gen_name(&mut rng, FileKind::Dir);
        let id = push_entry(&mut plan, name, Some(parent), FileKind::Dir, &mut rng);
        dir_at_depth[level] = Some(id);
    }

    while plan.len() < n {
        // Parent at depth `d`, child at `d + 1`, so the tree never exceeds
        // `depth` levels below the root record.
        let parent_depth = rng.below(depth);
        let parent = dir_at_depth[parent_depth].expect("spine guarantees a directory");
        let kind = match rng.below(100) {
            0..=11 => FileKind::Dir,
            12..=14 => FileKind::Symlink,
            15..=16 => FileKind::Other,
            _ => FileKind::File,
        };
        let name = gen_name(&mut rng, kind);
        let id = push_entry(&mut plan, name, Some(parent), kind, &mut rng);
        if kind == FileKind::Dir {
            dir_at_depth[parent_depth + 1] = Some(id);
        }
    }

    plan
}

fn object_meta(entry: &PlanEntry, index: usize) -> ObjectMeta {
    let (mode, nlink) = match entry.kind {
        FileKind::Dir => (0o040_755, 2),
        FileKind::Symlink => (0o120_777, 1),
        FileKind::Other => (0o010_644, 1),
        FileKind::File => (0o100_644, 1),
    };
    let mtime_sec = 1_700_000_000_i64 + (index as i64 % 100_000);
    ObjectMeta {
        dev: 0x1234,
        ino: index as u64 + 1,
        mode,
        uid: 1000,
        gid: 1000,
        nlink,
        kind: entry.kind,
        _pad: [0; 3],
        size: entry.size,
        mtime: Timestamp {
            sec: mtime_sec,
            nsec: (index % 1_000_000_000) as u32,
        },
        ctime: Timestamp {
            sec: mtime_sec - 60,
            nsec: 0,
        },
        btime: if entry.validity.contains(ValidField::BTIME) {
            Timestamp {
                sec: mtime_sec - 3600,
                nsec: 0,
            }
        } else {
            Timestamp::default()
        },
        atime: Timestamp {
            sec: mtime_sec - 120,
            nsec: 0,
        },
        mount_id: 42,
        validity: entry.validity,
        fs_id: 0,
    }
}

fn build_snapshot(plan: &[PlanEntry]) -> IndexSnapshot {
    let mut names = NameArena::new();
    let mut paths = PathTable::new();
    let mut objects = ObjectTable::new();

    for (index, entry) in plan.iter().enumerate() {
        let name = names.intern(&entry.name).expect("synthetic name is valid");
        let object = objects.push(object_meta(entry, index));
        let parent = entry
            .parent
            .map_or(PathId::NONE, |parent| PathId(parent as u32));
        paths.push(PathEntry::new(
            parent,
            object,
            name.offset,
            name.len,
            entry.flags,
        ));
    }

    IndexSnapshot::new(SnapshotVersion(1), paths, objects, names)
}

fn print_summary(label: &str, entries: usize, snapshot: &IndexSnapshot) {
    let path_bytes = entries * size_of::<PathEntry>();
    let name_bytes = snapshot.names().len_bytes();
    let object_bytes = entries * size_of::<ObjectMeta>();
    let total = path_bytes + name_bytes + object_bytes;

    eprintln!("layout summary [{label}]: {entries} entries, depth-limited tree");
    eprintln!("  {:<16}{:>12} bytes", "path table", path_bytes);
    eprintln!("  {:<16}{:>12} bytes", "name arena", name_bytes);
    eprintln!("  {:<16}{:>12} bytes", "object table", object_bytes);
    eprintln!("  {:<16}{:>12} bytes", "total payload", total);
    eprintln!(
        "  {:<16}{:>12.1} bytes",
        "bytes/entry",
        total as f64 / entries as f64
    );
    eprintln!(
        "  record sizes: PathEntry={} ObjectMeta={}",
        size_of::<PathEntry>(),
        size_of::<ObjectMeta>()
    );
}

fn sample_path_ids(n: usize) -> Vec<PathId> {
    let mut rng = Lcg::new(0xDEAD_BEEF);
    let last = u32::try_from(n - 1).expect("benchmark dataset fits the path ID space");
    let mut ids = vec![PathId(0), PathId(last)];
    for _ in 0..14 {
        ids.push(PathId(rng.below(n) as u32));
    }
    ids
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn bench_layout(c: &mut Criterion) {
    let entries = env_usize("LEAPSEARCH_BENCH_PATHS", 100_000).max(1);
    let depth = env_usize("LEAPSEARCH_BENCH_DEPTH", 8);
    let plan = make_plan(entries, depth);
    let snapshot = build_snapshot(&plan);
    print_summary("build", entries, &snapshot);

    let sample = sample_path_ids(entries);

    let mut group = c.benchmark_group("layout");
    group.sample_size(10);

    group.throughput(Throughput::Elements(entries as u64));
    group.bench_with_input(BenchmarkId::new("build", entries), &plan, |b, plan| {
        b.iter(|| black_box(build_snapshot(black_box(plan))));
    });

    group.throughput(Throughput::Elements(sample.len() as u64));
    group.bench_function(BenchmarkId::new("path_reconstruct", sample.len()), |b| {
        let mut out = Vec::new();
        b.iter(|| {
            for &id in &sample {
                snapshot
                    .reconstruct_path(id, &mut out)
                    .expect("synthetic path reconstructs");
            }
            black_box(out.len());
        });
    });

    group.finish();
}

criterion_group!(benches, bench_layout);
criterion_main!(benches);
