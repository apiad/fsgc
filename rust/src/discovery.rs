use crate::files::{self, Root};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use std::fs::{self, File, Metadata, ReadDir};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;
const LARGE: u64 = 500 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Tier {
    Local,
    Public,
    GitHub,
    Downloads,
}

#[derive(Clone, Debug)]
pub enum Kind {
    Bytecode,
    Crate { name: String, version: String },
    Review(String),
}

#[derive(Debug)]
pub struct Item {
    pub path: PathBuf,
    pub tier: Tier,
    pub kind: Kind,
    pub blocks: u64,
    pub atime: i64,
    pub mtime: i64,
    pub pinned: bool,
    pub inode: u64,
    pub change: (i64, i64),
}

impl Item {
    pub fn eligibility(&self, now: i64) -> Result<(), &'static str> {
        if self.pinned {
            return Err("ancestor or cache pin (.fsgc-pin)");
        }
        let days = match self.kind {
            Kind::Bytecode => 2,
            Kind::Crate { .. } => 60,
            Kind::Review(_) => return Err("provider has no eviction proof"),
        };
        if self.atime <= 0 || self.mtime <= 0 {
            return Err("use recency unknown");
        }
        if now.saturating_sub(self.atime.max(self.mtime)) < days * DAY {
            return Err("recent access or modification");
        }
        Ok(())
    }

    pub fn rank(&self, now: i64) -> (Tier, bool, std::cmp::Reverse<u64>, i64) {
        let recent = self.atime.max(self.mtime);
        // Missing timestamps rank with recent items, even if the other clock is old.
        let age = if self.atime <= 0 || self.mtime <= 0 {
            0
        } else {
            now.saturating_sub(recent).clamp(0, 180 * DAY) as u64
        };
        let weight = 1 + age / DAY as u64;
        (
            self.tier,
            self.pinned,
            std::cmp::Reverse(self.blocks.saturating_mul(weight)),
            recent,
        )
    }

    pub fn label(&self) -> &str {
        match &self.kind {
            Kind::Bytecode => "CPython bytecode",
            Kind::Crate { .. } => "crates.io archive",
            Kind::Review(label) => label,
        }
    }
}

#[derive(Deserialize)]
struct Catalog {
    signatures: Vec<Signature>,
}

#[derive(Deserialize)]
struct Signature {
    name: String,
    pattern: String,
    recovery: String,
    #[serde(default)]
    sentinels: Vec<String>,
}

pub struct Signatures(Vec<(GlobMatcher, Tier, Signature)>);

impl Signatures {
    pub fn shipped() -> Self {
        let catalog: Catalog = serde_yaml::from_str(include_str!("../../src/fsgc/signatures.yaml"))
            .expect("bundled signature catalog");
        Self(
            catalog
                .signatures
                .into_iter()
                .map(|sig| {
                    let glob = matcher(&sig.pattern);
                    let tier = if sig.recovery == "network" {
                        Tier::Public
                    } else {
                        Tier::Local
                    };
                    (glob, tier, sig)
                })
                .collect(),
        )
    }

    fn classify(&self, path: &Path, on_disk: &Path) -> Option<(Tier, Kind)> {
        self.0.iter().find_map(|(glob, tier, sig)| {
            if !glob.is_match(path.strip_prefix("/").unwrap_or(path)) {
                return None;
            }
            if !sig.sentinels.is_empty() {
                let sentinels: Vec<_> = sig.sentinels.iter().map(|s| matcher(s)).collect();
                if !fs::read_dir(on_disk).ok()?.flatten().any(|entry| {
                    sentinels
                        .iter()
                        .any(|glob| glob.is_match(entry.file_name()))
                }) {
                    return None;
                }
            }
            Some((*tier, Kind::Review(sig.name.clone())))
        })
    }
}

fn matcher(pattern: &str) -> GlobMatcher {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .expect("bundled signature glob")
        .compile_matcher()
}

fn crate_archive(path: &Path) -> Option<Kind> {
    let registry = path.parent()?;
    if !matches!(
        registry.file_name()?.to_str()?,
        "index.crates.io-1949cf8c6b5b557f"
            | "index.crates.io-6f17d22bba15001f"
            | "github.com-1ecc6299db9ec823"
    ) || registry.parent()?.file_name()? != "cache"
        || registry.parent()?.parent()?.file_name()? != "registry"
    {
        return None;
    }
    let stem = path.file_name()?.to_str()?.strip_suffix(".crate")?;
    let split = stem.match_indices('-').find_map(|(i, _)| {
        let version = &stem[i + 1..];
        version.as_bytes().first()?.is_ascii_digit().then_some(i)
    })?;
    let (name, version) = (&stem[..split], &stem[split + 1..]);
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        || !version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
        || version.split('.').take(3).count() != 3
    {
        return None;
    }
    Some(Kind::Crate {
        name: name.into(),
        version: version.into(),
    })
}

fn classify(
    path: &Path,
    on_disk: &Path,
    meta: &Metadata,
    sigs: &Signatures,
    now: i64,
) -> Option<(Tier, Kind)> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if meta.is_dir() {
        if let Ok(git) = fs::symlink_metadata(on_disk.join(".git"))
            && (git.is_dir() || git.is_file())
        {
            let label = if git.is_file() {
                "Git linked checkout"
            } else {
                "Git checkout"
            };
            return Some((Tier::GitHub, Kind::Review(label.into())));
        }
        return sigs.classify(path, on_disk);
    }
    if !meta.is_file() {
        return None;
    }
    if name.ends_with(".pyc") && path.parent()?.file_name()? == "__pycache__" {
        return Some((Tier::Local, Kind::Bytecode));
    }
    if let Some(kind) = crate_archive(path) {
        return Some((Tier::Public, kind));
    }
    if meta.len() >= LARGE
        && path
            .ancestors()
            .skip(1)
            .any(|p| p.file_name().is_some_and(|n| n == "Downloads"))
    {
        return Some((Tier::Downloads, Kind::Review("Large download".into())));
    }
    let age = now.saturating_sub(meta.mtime());
    if age >= 180 * DAY
        && meta.len() >= LARGE
        && [
            ".pt",
            ".pth",
            ".safetensors",
            ".bin",
            ".gguf",
            ".ckpt",
            ".onnx",
            ".h5",
        ]
        .iter()
        .any(|ext| name.ends_with(ext))
    {
        return Some((Tier::Public, Kind::Review("Old large model weights".into())));
    }
    if age >= 90 * DAY
        && [
            ".zip",
            ".tar.gz",
            ".tar.xz",
            ".tgz",
            ".dmg",
            ".iso",
            ".deb",
            ".AppImage",
            ".pkg",
            ".msi",
        ]
        .iter()
        .any(|ext| name.ends_with(ext))
    {
        return Some((Tier::Downloads, Kind::Review("Old archive".into())));
    }
    sigs.classify(path, on_disk)
}

pub fn pinned(path: &Path) -> bool {
    path.ancestors()
        .any(|dir| match fs::symlink_metadata(dir.join(".fsgc-pin")) {
            Ok(_) => true,
            Err(e) => !matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ),
        })
}

pub fn allocated(meta: &Metadata) -> u64 {
    if meta.is_file() && meta.nlink() == 1 {
        meta.blocks().saturating_mul(512)
    } else {
        0
    }
}

struct Frame {
    path: PathBuf,
    dir: File,
    entries: ReadDir,
    item: Option<Item>,
    blocks: u64,
    pinned: bool,
}

fn item(
    path: PathBuf,
    disk: &Path,
    meta: &Metadata,
    sigs: &Signatures,
    now: i64,
    pinned: bool,
) -> Option<Item> {
    let (tier, kind) = classify(&path, disk, meta, sigs, now)?;
    Some(Item {
        path,
        tier,
        kind,
        blocks: allocated(meta),
        atime: meta.atime(),
        mtime: meta.mtime(),
        pinned,
        inode: meta.ino(),
        change: (meta.ctime(), meta.ctime_nsec()),
    })
}

fn directory(
    path: PathBuf,
    dir: File,
    sigs: &Signatures,
    now: i64,
    inherited_pin: bool,
) -> io::Result<Frame> {
    let disk = files::fd_path(&dir);
    let pinned = inherited_pin
        || match fs::symlink_metadata(disk.join(".fsgc-pin")) {
            Ok(_) => true,
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        };
    Ok(Frame {
        entries: fs::read_dir(&disk)?,
        item: item(path.clone(), &disk, &dir.metadata()?, sigs, now, pinned),
        path,
        dir,
        blocks: 0,
        pinned,
    })
}

// A stack of anchored directory iterators bounds the traversal frontier by depth, not width.
pub fn walk(
    root: &Root,
    now: i64,
    mut candidate: impl FnMut(&Item),
    mut measured: impl FnMut(Item),
) -> io::Result<usize> {
    let sigs = Signatures::shipped();
    let mut skipped = 0;
    let dir = root.directory()?;
    let dev = dir.metadata()?.dev();
    let first = directory(root.path.clone(), dir, &sigs, now, pinned(&root.path))?;
    if let Some(item) = &first.item {
        candidate(item);
    }
    let mut stack = vec![first];
    while let Some(frame) = stack.last_mut() {
        let Some(entry) = frame.entries.next() else {
            let frame = stack.pop().unwrap();
            if let Some(mut item) = frame.item {
                item.blocks = frame.blocks;
                measured(item);
            }
            if let Some(parent) = stack.last_mut() {
                parent.blocks = parent.blocks.saturating_add(frame.blocks);
            }
            continue;
        };
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let disk = entry.path();
        let Ok(meta) = fs::symlink_metadata(&disk) else {
            skipped += 1;
            continue;
        };
        if meta.dev() != dev || meta.is_symlink() {
            continue;
        }
        let path = frame.path.join(&name);
        if meta.is_dir() {
            let child = files::open_directory(&frame.dir, Path::new(&name))
                .and_then(|dir| directory(path, dir, &sigs, now, frame.pinned));
            match child {
                Ok(child) if stack.len() < 128 => {
                    if let Some(item) = &child.item {
                        candidate(item);
                    }
                    stack.push(child);
                }
                _ => skipped += 1,
            }
        } else {
            frame.blocks = frame.blocks.saturating_add(allocated(&meta));
            if let Some(item) = item(path, &disk, &meta, &sigs, now, frame.pinned) {
                candidate(&item);
                measured(item);
            }
        }
    }
    Ok(skipped)
}
