//! Deterministic synthetic filesystem tree generator for scan benchmarks.
//!
//! Usage:
//!
//! ```text
//! cargo run -p leapsearch-fs --example gen_dataset -- <root> <count> [depth] [max_name] [--force]
//! ```
//!
//! Creates nested directories up to `depth`, `count` regular files with varied
//! names/extensions/lengths (including non-UTF-8 names), hard links, symlinks
//! and a few empty files. Existing content is never deleted; without
//! `--force` a non-empty root is refused.

use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: gen_dataset <root> <count> [depth] [max_name] [--force]";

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

const EXTENSIONS: &[&str] = &[
    ".rs", ".txt", ".md", ".jpg", ".pdf", ".json", ".toml", ".png", "",
];

const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";

/// Small deterministic LCG so runs are reproducible without extra crates.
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

struct Args {
    root: PathBuf,
    count: usize,
    depth: usize,
    max_name: usize,
    force: bool,
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut positional = Vec::new();
    let mut force = false;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("--force") => force = true,
            Some("--help" | "-h") => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            Some(flag) if flag.starts_with("--") => {
                return Err(format!("unknown flag `{flag}`\n{USAGE}").into());
            }
            _ => positional.push(arg),
        }
    }

    if positional.len() < 2 || positional.len() > 4 {
        return Err(USAGE.into());
    }

    let root = PathBuf::from(&positional[0]);
    let count = parse_usize(&positional[1], "count")?;
    let depth = match positional.get(2) {
        Some(value) => parse_usize(value, "depth")?,
        None => 8,
    };
    let max_name = match positional.get(3) {
        Some(value) => parse_usize(value, "max_name")?,
        None => 80,
    };

    Ok(Args {
        root,
        count,
        depth,
        max_name,
        force,
    })
}

fn parse_usize(value: &OsString, label: &str) -> Result<usize, Box<dyn Error>> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{label} must be valid UTF-8"))?;
    Ok(text
        .parse()
        .map_err(|_| format!("invalid {label} `{text}`"))?)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gen_dataset: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;

    if args.root.exists() {
        if !args.root.is_dir() {
            return Err(format!("{} exists and is not a directory", args.root.display()).into());
        }
        if !args.force {
            let mut entries = fs::read_dir(&args.root)?;
            if entries.next().is_some() {
                return Err(format!(
                    "{} is not empty; pass --force to add to it",
                    args.root.display()
                )
                .into());
            }
        }
    } else {
        fs::create_dir_all(&args.root)?;
    }

    let mut rng = Lcg::new(0x1234_5678_9ABC_DEF0);
    let max_depth = args.depth.max(1);
    let mut name_bytes = 0_usize;

    // `dirs` holds every directory with its depth; the root is depth 0.
    let mut dirs: Vec<(PathBuf, usize)> = vec![(args.root.clone(), 0)];

    // A spine guarantees nested directories all the way to `depth`.
    let mut chain = args.root.clone();
    for level in 1..=max_depth {
        let name = format!("level-{level}");
        chain.push(&name);
        ensure_dir(&chain)?;
        name_bytes += name.len();
        dirs.push((chain.clone(), level));
    }

    // Spread the remaining directories over random parents below max depth.
    let dirs_target = (args.count / 8).max(1);
    let mut eligible: Vec<usize> = dirs
        .iter()
        .enumerate()
        .filter(|(_, (_, depth))| *depth < max_depth)
        .map(|(index, _)| index)
        .collect();
    while dirs.len() < dirs_target && !eligible.is_empty() {
        let parent_index = eligible[rng.below(eligible.len())];
        let (parent, parent_depth) = dirs[parent_index].clone();
        let child_depth = parent_depth + 1;
        let name = format!("d{}-{}", dirs.len(), STEMS[rng.below(STEMS.len())]);
        let path = parent.join(&name);
        ensure_dir(&path)?;
        name_bytes += name.len();
        dirs.push((path, child_depth));
        if child_depth < max_depth {
            eligible.push(dirs.len() - 1);
        }
    }

    // Regular files: varied names, sizes, extensions and invalid UTF-8.
    let mut files: Vec<PathBuf> = Vec::with_capacity(args.count);
    for index in 0..args.count {
        let parent = &dirs[rng.below(dirs.len())].0;
        let base = file_name(&mut rng, index, args.max_name);
        let path = unique_path(parent, &base);
        name_bytes += path.file_name().map_or(0, |name| name.as_bytes().len());

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let size = pick_size(&mut rng);
        if size > 0 {
            write_pattern(&mut file, size, u32::try_from(index).unwrap_or(u32::MAX))?;
        }
        files.push(path);
    }

    // Hard links share an object between two path entries.
    let mut links = 0_usize;
    if !files.is_empty() {
        let link_count = (args.count / 1000).clamp(3, 200);
        for index in 0..link_count {
            let target = &files[rng.below(files.len())];
            let parent = &dirs[rng.below(dirs.len())].0;
            let path = unique_path(parent, format!("hardlink-{index}").as_bytes());
            name_bytes += path.file_name().map_or(0, |name| name.as_bytes().len());
            fs::hard_link(target, &path)?;
            links += 1;
        }
    }

    // Symlinks point at files or directories; directory links are never
    // followed by the scanner.
    let mut symlinks = 0_usize;
    let symlink_count = (args.count / 1000).clamp(3, 100);
    for index in 0..symlink_count {
        let parent = &dirs[rng.below(dirs.len())].0;
        let target = if !files.is_empty() && index % 2 == 0 {
            files[rng.below(files.len())].clone()
        } else {
            dirs[rng.below(dirs.len())].0.clone()
        };
        // Prefer a relative target so the tree is movable.
        let relative = target
            .strip_prefix(parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| target.clone());
        let path = unique_path(parent, format!("symlink-{index}").as_bytes());
        name_bytes += path.file_name().map_or(0, |name| name.as_bytes().len());
        symlink(&relative, &path)?;
        symlinks += 1;
    }

    println!("root: {}", args.root.display());
    println!("dirs: {}", dirs.len() - 1);
    println!("files: {}", files.len());
    println!("links: {links}");
    println!("symlinks: {symlinks}");
    println!("name bytes: {name_bytes}");
    Ok(())
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Finds a free name by appending `-<n>` to `base` while keeping raw bytes.
fn unique_path(parent: &Path, base: &[u8]) -> PathBuf {
    let mut suffix = 0_u32;
    loop {
        let mut bytes = base.to_vec();
        if suffix > 0 {
            bytes.extend_from_slice(format!("-{suffix}").as_bytes());
        }
        let candidate = parent.join(OsString::from_vec(bytes));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        suffix += 1;
    }
}

/// Builds a name of 4..=`max_name` bytes with a stem, numeric tag, random
/// filler and an extension; every 500th name (plus random ones) gets invalid
/// UTF-8 bytes.
fn file_name(rng: &mut Lcg, index: usize, max_name: usize) -> Vec<u8> {
    let max_name = max_name.clamp(4, 255);
    let target = 4 + rng.below(max_name - 3);
    let stem = STEMS[rng.below(STEMS.len())];
    let extension = EXTENSIONS[rng.below(EXTENSIONS.len())];

    let mut name = Vec::with_capacity(max_name);
    name.extend_from_slice(stem.as_bytes());
    name.push(b'_');
    name.extend_from_slice(index.to_string().as_bytes());
    while name.len() < target.saturating_sub(extension.len()) {
        name.push(ALNUM[rng.below(ALNUM.len())]);
    }
    if name.len() + extension.len() <= max_name {
        name.extend_from_slice(extension.as_bytes());
    }
    name.truncate(max_name);

    if index.is_multiple_of(500) || rng.chance(1, 200) {
        let position = rng.below(name.len());
        name[position] = 0xFF;
        if name.len() > 8 {
            let second = rng.below(name.len());
            name[second] = 0x80;
        }
    }
    name
}

fn pick_size(rng: &mut Lcg) -> usize {
    match rng.below(100) {
        0..=4 => 0,
        5..=89 => 1 + rng.below(256),
        _ => 257 + rng.below(3840),
    }
}

fn write_pattern(file: &mut File, size: usize, seed: u32) -> io::Result<()> {
    let mut buffer = vec![0_u8; size];
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    for byte in &mut buffer {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = u8::try_from(state >> 24).expect("top byte fits u8");
    }
    file.write_all(&buffer)
}
