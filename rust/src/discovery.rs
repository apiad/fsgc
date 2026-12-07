use crate::files::{self, Root};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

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
    Download,
    Bytecode,
    Crate {
        name: String,
        version: String,
    },
    Hub {
        cache: PathBuf,
        model: String,
        revision: String,
        filename: String,
    },
    Review(String),
}

#[derive(Debug)]
pub struct Item {
    pub path: PathBuf,
    pub tier: Tier,
    pub kind: Kind,
    pub blocks: u64,
    pub use_known: bool,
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
            Kind::Download => 30,
            Kind::Crate { .. } | Kind::Hub { .. } => 60,
            Kind::Review(_) => return Err("provider has no eviction proof"),
        };
        if !self.use_known {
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
        let age = if !self.use_known {
            0
        } else {
            now.saturating_sub(recent).clamp(0, 180 * DAY) as u64
        };
        let weight = 1 + age / DAY as u64;
        (
            self.tier,
            self.pinned,
            std::cmp::Reverse(self.blocks.saturating_mul(weight)),
            if self.use_known { recent } else { i64::MAX },
        )
    }

    pub fn label(&self) -> &str {
        match &self.kind {
            Kind::Bytecode => "CPython bytecode",
            Kind::Download => "Large download",
            Kind::Crate { .. } => "crates.io archive",
            Kind::Hub { .. } => "Hugging Face snapshot copy",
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

struct Rule {
    pattern: GlobMatcher,
    tier: Tier,
    signature: Signature,
    wildcards: Vec<GlobMatcher>,
}

pub struct Signatures(Vec<Rule>);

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
                    let wildcards = sig
                        .sentinels
                        .iter()
                        .filter(|s| s.contains('*'))
                        .map(|s| matcher(s))
                        .collect();
                    Rule {
                        pattern: glob,
                        tier,
                        signature: sig,
                        wildcards,
                    }
                })
                .collect(),
        )
    }

    fn classify(&self, path: &Path, file: &File, witness: Option<&OsStr>) -> Option<(Tier, Kind)> {
        self.0.iter().find_map(|rule| {
            if !rule
                .pattern
                .is_match(path.strip_prefix("/").unwrap_or(path))
            {
                return None;
            }
            let sig = &rule.signature;
            let matched = if let Some(name) = witness {
                rule.wildcards.iter().any(|glob| glob.is_match(name))
            } else {
                sig.sentinels.is_empty()
                    || sig
                        .sentinels
                        .iter()
                        .filter(|s| !s.contains('*'))
                        .any(|s| files::open_entry(file, Path::new(s)).is_ok())
            };
            matched.then(|| (rule.tier, Kind::Review(sig.name.clone())))
        })
    }

    fn needs_witness(&self, path: &Path) -> bool {
        self.0.iter().any(|rule| {
            !rule.wildcards.is_empty()
                && rule
                    .pattern
                    .is_match(path.strip_prefix("/").unwrap_or(path))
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

fn hub_snapshot(path: &Path) -> Option<Kind> {
    let allowed = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    };
    let snapshots = path
        .ancestors()
        .skip(2)
        .find(|p| p.file_name() == Some(OsStr::new("snapshots")))?;
    let repo = snapshots.parent()?;
    let key = repo.file_name()?.to_str()?.strip_prefix("models--")?;
    let (owner, model) = key.split_once("--")?;
    if !allowed(owner) || !allowed(model) || model.contains("--") {
        return None;
    }
    let relative = path.strip_prefix(snapshots).ok()?;
    let (revision, filename) = relative.to_str()?.split_once('/')?;
    if revision.len() != 40
        || !revision
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        || !filename.split('/').all(allowed)
    {
        return None;
    }
    Some(Kind::Hub {
        cache: repo.parent()?.to_owned(),
        model: format!("{owner}/{model}"),
        revision: revision.into(),
        filename: filename.into(),
    })
}

fn classify(
    root: &Root,
    path: &Path,
    file: &File,
    meta: &Metadata,
    sigs: &Signatures,
    now: i64,
    download_min_bytes: u64,
) -> Option<(Tier, Kind)> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if meta.is_dir() {
        if let Ok(git) = files::open_entry(file, Path::new(".git")).and_then(|git| git.metadata())
            && (git.is_dir() || git.is_file())
        {
            let label = if git.is_file() {
                "Git linked checkout"
            } else {
                "Git checkout"
            };
            return Some((Tier::GitHub, Kind::Review(label.into())));
        }
        if name == "node_modules"
            && path != root.path
            && root
                .entry(&path.parent()?.join("package.json"))
                .and_then(|f| f.metadata())
                .is_ok_and(|m| m.is_file())
        {
            return Some((Tier::Public, Kind::Review("Node Dependencies".into())));
        }
        return sigs.classify(path, file, None);
    }
    if !meta.is_file() {
        return None;
    }
    if name.ends_with(".pyc") && path.parent()?.file_name()? == "__pycache__" {
        return Some((Tier::Local, Kind::Bytecode));
    }
    if let Some(kind) = crate_archive(path).or_else(|| hub_snapshot(path)) {
        return Some((Tier::Public, kind));
    }
    if meta.len() >= download_min_bytes
        && !path.ancestors().skip(1).any(|p| {
            p.file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b".fsgc-quarantine-"))
        })
        && path
            .ancestors()
            .skip(1)
            .any(|p| p.file_name().is_some_and(|n| n == "Downloads"))
    {
        return Some((Tier::Downloads, Kind::Download));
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
    sigs.classify(path, file, None)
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

const OPEN_DEPTH: usize = 16;
const MAX_HINT_BYTES: u64 = 64 * 1024;
const MAX_HINTS: usize = 128;
const MAX_RANKED: usize = 16_384;
const MAX_SHARED: usize = 16_384;
const SEEDS: &[&str] = &[
    "__pycache__",
    "target",
    "build",
    "dist",
    "node_modules",
    ".venv",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".cargo/registry/cache/index.crates.io-1949cf8c6b5b557f",
    ".cargo/registry/cache/index.crates.io-6f17d22bba15001f",
    ".cargo/registry/cache/github.com-1ecc6299db9ec823",
    ".cargo/registry",
    ".npm",
    ".cache/pip",
    ".cache/uv",
    ".cache/go-build",
    ".cache/huggingface",
    ".cache/torch",
    ".local/share/Trash/files",
    "Downloads",
];

struct Frame {
    cursor: Option<(File, files::Entries)>,
    offset: libc::c_long,
    meta: Metadata,
    measured: Option<usize>,
    blocks: u64,
    pinned: bool,
    needs_witness: bool,
}

struct Shared {
    ancestor: PathBuf,
    seen: u64,
    links: u64,
    blocks: u64,
    change: (i64, i64),
    consistent: bool,
}

impl Shared {
    fn observe(&mut self, path: &Path, meta: &Metadata, pinned: bool) {
        while !path.starts_with(&self.ancestor) {
            self.ancestor.pop();
        }
        self.seen += 1;
        self.consistent &= !pinned
            && self.links == meta.nlink()
            && self.blocks == meta.blocks()
            && self.change == (meta.ctime(), meta.ctime_nsec());
    }
}

pub struct Scan {
    pub items: Vec<Item>,
    pub candidates: usize,
    pub skipped: usize,
    pub mounts: usize,
    pub unranked: usize,
    pub shared_limit: bool,
    pub hints_rejected: usize,
    pub hints_limited: bool,
}

struct Discovery<'a> {
    root: &'a Root,
    sigs: Signatures,
    now: i64,
    records_access: bool,
    download_min_bytes: u64,
    announced: HashMap<PathBuf, (u64, (i64, i64), Tier, String)>,
    shared: HashMap<u64, Shared>,
    scan: Scan,
}

impl Discovery<'_> {
    fn item(&self, path: &Path, meta: &Metadata, pinned: bool, class: (Tier, Kind)) -> Item {
        Item {
            path: path.into(),
            tier: class.0,
            kind: class.1,
            blocks: allocated(meta),
            atime: meta.atime(),
            mtime: meta.mtime(),
            pinned,
            use_known: self.records_access
                && meta.atime() > 0
                && meta.mtime() > 0
                && meta.atime() <= self.now
                && meta.mtime() <= self.now,
            inode: meta.ino(),
            change: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    fn announce(
        &mut self,
        item: Item,
        candidate: &mut impl FnMut(&Item) -> io::Result<()>,
    ) -> io::Result<Option<usize>> {
        let prior = self.announced.remove(&item.path);
        if !matches!(prior, Some((ino, change, tier, label))
            if ino == item.inode && change == item.change && tier == item.tier && label == item.label())
        {
            candidate(&item)?;
        }
        self.scan.candidates += 1;
        if self.scan.items.len() == MAX_RANKED {
            self.scan.unranked += 1;
            return Ok(None);
        }
        let index = self.scan.items.len();
        self.scan.items.push(item);
        Ok(Some(index))
    }

    fn preview(
        &mut self,
        path: &Path,
        file: &File,
        meta: &Metadata,
        candidate: &mut impl FnMut(&Item) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.announced.contains_key(path) {
            return Ok(());
        }
        if let Some(class) = classify(
            self.root,
            path,
            file,
            meta,
            &self.sigs,
            self.now,
            self.download_min_bytes,
        ) {
            let item = self.item(path, meta, pinned(path), class);
            candidate(&item)?;
            self.announced.insert(
                path.into(),
                (item.inode, item.change, item.tier, item.label().into()),
            );
        }
        Ok(())
    }

    fn prioritize(
        &mut self,
        hints: Option<&Path>,
        candidate: &mut impl FnMut(&Item) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Some(hints) = hints {
            let file = files::open_hints(hints)?;
            let mut bytes = Vec::new();
            file.take(MAX_HINT_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_HINT_BYTES {
                self.scan.hints_limited = true;
                bytes.truncate(MAX_HINT_BYTES as usize);
                bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
            }
            for (index, line) in bytes
                .strip_suffix(b"\n")
                .unwrap_or(&bytes)
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .enumerate()
            {
                if index == MAX_HINTS {
                    self.scan.hints_limited = true;
                    break;
                }
                let relative = Path::new(OsStr::from_bytes(line));
                if line.is_empty()
                    || !relative
                        .components()
                        .all(|c| matches!(c, Component::Normal(n) if n != ".git" && !files::recovery_name(n)))
                {
                    self.scan.hints_rejected += 1;
                    continue;
                }
                let path = self.root.path.join(relative);
                let Ok((meta, file)) = self
                    .root
                    .entry(&path)
                    .and_then(|file| Ok((file.metadata()?, file)))
                else {
                    self.scan.hints_rejected += 1;
                    continue;
                };
                self.preview(&path, &file, &meta, candidate)?;
                if meta.is_dir() {
                    self.preview_children(&path, &file, candidate)?;
                }
            }
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.starts_with(&self.root.path) && p != &self.root.path);
        for base in std::iter::once(&self.root.path).chain(home.iter()) {
            for seed in SEEDS {
                let path = base.join(seed);
                let Ok(file) = self.root.entry(&path) else {
                    continue;
                };
                let Ok(meta) = file.metadata() else { continue };
                if meta.is_dir() {
                    self.preview(&path, &file, &meta, candidate)?;
                    self.preview_children(&path, &file, candidate)?;
                }
            }
        }
        Ok(())
    }

    fn preview_children(
        &mut self,
        path: &Path,
        dir: &File,
        candidate: &mut impl FnMut(&Item) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Ok(mut entries) = files::Entries::open(dir, 0) {
            for _ in 0..32 {
                let Ok(Some(name)) = entries.next() else {
                    break;
                };
                if files::recovery_name(&name) {
                    continue;
                }
                if name == ".git" {
                    continue;
                }
                let Ok(file) = files::open_entry(dir, Path::new(&name)) else {
                    continue;
                };
                if let Ok(meta) = file.metadata() {
                    self.preview(&path.join(name), &file, &meta, candidate)?;
                }
            }
        }
        Ok(())
    }

    fn frame(
        &mut self,
        path: &Path,
        dir: File,
        meta: Metadata,
        inherited_pin: bool,
        candidate: &mut impl FnMut(&Item) -> io::Result<()>,
    ) -> io::Result<Frame> {
        let pinned = inherited_pin
            || match files::open_entry(&dir, Path::new(".fsgc-pin")) {
                Ok(_) => true,
                Err(e) => e.kind() != io::ErrorKind::NotFound,
            };
        let class = classify(
            self.root,
            path,
            &dir,
            &meta,
            &self.sigs,
            self.now,
            self.download_min_bytes,
        );
        let needs_witness = class.is_none() && self.sigs.needs_witness(path);
        let measured = class
            .map(|class| self.announce(self.item(path, &meta, pinned, class), candidate))
            .transpose()?
            .flatten();
        let cursor = match files::Entries::open(&dir, 0) {
            Ok(entries) => Some((dir, entries)),
            Err(_) => {
                self.scan.skipped += 1;
                None
            }
        };
        Ok(Frame {
            cursor,
            offset: 0,
            meta,
            measured,
            blocks: 0,
            pinned,
            needs_witness,
        })
    }

    fn record_shared(&mut self, path: &Path, meta: &Metadata, pinned: bool) {
        if let Some(shared) = self.shared.get_mut(&meta.ino()) {
            shared.observe(path, meta, pinned);
        } else if self.shared.len() < MAX_SHARED {
            self.shared.insert(
                meta.ino(),
                Shared {
                    ancestor: path.parent().unwrap().into(),
                    seen: 1,
                    links: meta.nlink(),
                    blocks: meta.blocks(),
                    change: (meta.ctime(), meta.ctime_nsec()),
                    consistent: !pinned,
                },
            );
        } else {
            self.scan.shared_limit = true;
        }
    }

    fn credit_shared(&mut self) {
        let indices: HashMap<_, _> = self
            .scan
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.pinned)
            .map(|(index, item)| (item.path.clone(), index))
            .collect();
        for shared in self.shared.values() {
            if shared.consistent && shared.seen == shared.links {
                for path in shared.ancestor.ancestors() {
                    if let Some(&index) = indices.get(path) {
                        let item = &mut self.scan.items[index];
                        item.blocks = item
                            .blocks
                            .saturating_add(shared.blocks.saturating_mul(512));
                    }
                }
            }
        }
    }
}

pub fn walk(
    root: &Root,
    now: i64,
    hints: Option<&Path>,
    download_min_bytes: u64,
    mut candidate: impl FnMut(&Item) -> io::Result<()>,
    mut quarantine: impl FnMut(PathBuf),
    mut visit: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<Scan> {
    let mut discovery = Discovery {
        root,
        sigs: Signatures::shipped(),
        now,
        records_access: root.records_access()?,
        download_min_bytes,
        announced: HashMap::new(),
        shared: HashMap::new(),
        scan: Scan {
            items: Vec::new(),
            candidates: 0,
            skipped: 0,
            mounts: 0,
            unranked: 0,
            shared_limit: false,
            hints_rejected: 0,
            hints_limited: false,
        },
    };
    visit(&root.path)?;
    discovery.prioritize(hints, &mut candidate)?;
    let dir = root.directory()?;
    let mut path = root.path.clone();
    let mut stack = vec![discovery.frame(
        &path,
        dir.try_clone()?,
        dir.metadata()?,
        pinned(&path),
        &mut candidate,
    )?];
    let mut open = usize::from(stack[0].cursor.is_some());
    while let Some(frame) = stack.last_mut() {
        if frame.cursor.is_none() && frame.offset != 0 {
            let resumed = root.entry(&path).and_then(|dir| {
                let meta = dir.metadata()?;
                if !files::same_inode(&meta, &frame.meta) {
                    return Err(io::Error::other("directory moved during scan"));
                }
                let entries = files::Entries::open(&dir, frame.offset)?;
                Ok((dir, entries))
            });
            frame.offset = 0;
            match resumed {
                Ok(cursor) => {
                    frame.cursor = Some(cursor);
                    open += 1;
                }
                Err(_) => discovery.scan.skipped += 1,
            }
        }
        let next = frame
            .cursor
            .as_mut()
            .map_or(Ok(None), |(_, entries)| entries.next());
        let name = match next {
            Ok(Some(name)) => name,
            end => {
                discovery.scan.skipped += usize::from(end.is_err());
                let frame = stack.pop().unwrap();
                open -= usize::from(frame.cursor.is_some());
                if let Some(index) = frame.measured {
                    discovery.scan.items[index].blocks = frame.blocks;
                }
                if let Some(parent) = stack.last_mut() {
                    if !frame.pinned {
                        parent.blocks = parent.blocks.saturating_add(frame.blocks);
                    }
                    path.pop();
                }
                continue;
            }
        };
        if name.as_bytes().starts_with(files::QUARANTINE.as_bytes()) {
            quarantine(path.join(&name));
            continue;
        }
        if name == ".git" || files::recovery_name(&name) {
            continue;
        }
        let (dir, entries) = frame.cursor.as_ref().unwrap();
        let entry =
            files::open_entry(dir, Path::new(&name)).and_then(|file| Ok((file.metadata()?, file)));
        let (meta, file) = match entry {
            Ok(entry) => entry,
            Err(e) => {
                match e.raw_os_error() {
                    Some(libc::EXDEV) => discovery.scan.mounts += 1,
                    Some(libc::ELOOP) => (),
                    _ => discovery.scan.skipped += 1,
                }
                continue;
            }
        };
        if frame.needs_witness
            && let Some(class) = discovery.sigs.classify(&path, dir, Some(&name))
        {
            frame.measured = discovery.announce(
                discovery.item(&path, &frame.meta, frame.pinned, class),
                &mut candidate,
            )?;
            frame.needs_witness = false;
        }
        path.push(&name);
        if meta.is_dir() {
            if open == OPEN_DEPTH {
                // Continuing without a cookie would silently lose siblings.
                frame.offset = entries.offset()?;
                frame.cursor = None;
                open -= 1;
            }
            visit(&path)?;
            let child = discovery.frame(&path, file, meta, frame.pinned, &mut candidate)?;
            open += usize::from(child.cursor.is_some());
            stack.push(child);
            continue;
        }
        frame.blocks = frame.blocks.saturating_add(allocated(&meta));
        if meta.is_file() && meta.nlink() > 1 {
            discovery.record_shared(&path, &meta, frame.pinned);
        }
        if let Some(class) = classify(
            root,
            &path,
            &file,
            &meta,
            &discovery.sigs,
            now,
            download_min_bytes,
        ) {
            discovery.announce(
                discovery.item(&path, &meta, frame.pinned, class),
                &mut candidate,
            )?;
        }
        path.pop();
    }
    discovery.credit_shared();
    Ok(discovery.scan)
}

// Claims represent disjoint paths. Ancestor claims replace earlier descendant claims.
pub fn incremental(item: &Item, claims: &mut BTreeMap<PathBuf, u64>) -> u64 {
    if item.pinned || item.path.ancestors().any(|path| claims.contains_key(path)) {
        return 0;
    }
    let covered: Vec<_> = claims
        .range(item.path.clone()..)
        .take_while(|(path, _)| path.starts_with(&item.path))
        .map(|(path, bytes)| (path.clone(), *bytes))
        .collect();
    let mut remaining = item.blocks;
    for (path, bytes) in covered {
        claims.remove(&path);
        remaining = remaining.saturating_sub(bytes);
    }
    claims.insert(item.path.clone(), item.blocks);
    remaining
}
