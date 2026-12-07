use crate::files::{self, Entries, Root};
use std::collections::VecDeque;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Item {
    pub path: PathBuf,
    pub kind: &'static str,
    pub blocks: u64,
    pub days: u64,
    pub keeper: Option<PathBuf>,
    pub meta: Metadata,
}
impl Item {
    pub fn score(&self) -> u128 {
        u128::from(self.blocks) * u128::from(self.days)
    }
}
fn direct_pin(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join(".fsgc-pin")) {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}
pub fn pinned(path: &Path) -> bool {
    path.ancestors().any(|dir| direct_pin(dir).unwrap_or(true))
}
pub fn allocated(meta: &Metadata) -> u64 {
    if meta.is_file() && meta.nlink() == 1 {
        meta.blocks().saturating_mul(512)
    } else {
        0
    }
}
fn original(name: &str) -> Option<String> {
    let (prefix, tail) = name.rsplit_once(" (")?;
    let (number, suffix) = tail.split_once(')')?;
    if prefix.is_empty()
        || prefix == "."
        || prefix == ".."
        || !number.parse::<u32>().is_ok_and(|n| n > 0)
        || !(suffix.is_empty() || suffix.starts_with('.'))
    {
        return None;
    }
    Some(format!("{prefix}{suffix}"))
}
fn family(path: &Path, root: &Root) -> Option<&'static str> {
    if root.entry(&path.join("pyvenv.cfg")).is_ok() {
        Some("Python environment")
    } else if path.ends_with("node_modules")
        && root.entry(&path.parent()?.join("package.json")).is_ok()
    {
        Some("Node dependencies")
    } else if let Some(kind) = crate::metadata_cache::kind(root, path) {
        Some(kind)
    } else if path.ends_with(".npm/_cacache") {
        Some("Package cache")
    } else if let Some(kind) = crate::cargo_cache::kind(root, path) {
        Some(kind)
    } else if path.ends_with("target")
        && root.entry(&path.parent()?.join("Cargo.toml")).is_ok()
        && root.entry(&path.join("CACHEDIR.TAG")).is_err()
        && !crate::cargo_cache::has_compiler_profile(root, path)
    {
        Some("Rust build")
    } else {
        None
    }
}

pub enum Event<'a> {
    Visit(&'a Path),
    Found(&'a Path, &'static str),
    Batch(Vec<Item>),
    Recovery(PathBuf),
}
#[derive(Default)]
pub struct Coverage {
    pub skipped: usize,
    pub first_error: Option<(PathBuf, io::Error)>,
}
impl Coverage {
    fn skip(&mut self, path: &Path, e: io::Error) {
        self.skipped += 1;
        if self.first_error.is_none() {
            self.first_error = Some((path.to_owned(), e));
        }
    }
    fn pinned_or_inaccessible(&mut self, path: &Path) -> bool {
        direct_pin(path).unwrap_or_else(|e| {
            self.skip(path, e);
            true
        })
    }
}
fn entries(
    root: &Root,
    path: &Path,
    coverage: &mut Coverage,
    mut handle: impl FnMut(PathBuf, Metadata),
) -> io::Result<()> {
    let dir = root.entry(path)?;
    let mut list = Entries::open(&dir)?;
    while let Some(name) = list.next()? {
        match files::open_entry(&dir, Path::new(&name)).and_then(|f| f.metadata()) {
            Ok(meta) => handle(path.join(name), meta),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV | libc::ELOOP)) => (),
            Err(e) => coverage.skip(&path.join(name), e),
        }
    }
    Ok(())
}
pub fn scan(root: &Root, mut emit: impl FnMut(Event) -> io::Result<bool>) -> io::Result<Coverage> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let mut queue = VecDeque::from([root.path.clone()]);
    let mut measures = VecDeque::new();
    let mut coverage = Coverage::default();
    if root
        .path
        .ancestors()
        .skip(1)
        .any(|p| coverage.pinned_or_inaccessible(p))
    {
        return Ok(coverage);
    }
    while let Some(dir) = queue.pop_front() {
        emit(Event::Visit(&dir))?;
        let mut batch = Vec::new();
        let mut found = Vec::new();
        let mut recovery = Vec::new();
        if coverage.pinned_or_inaccessible(&dir) {
            continue;
        }
        let result = entries(root, &dir, &mut coverage, |path, meta| {
            let age = meta.mtime().max(meta.atime());
            let days = if age > 0 {
                now.saturating_sub(age as u64) / 86400
            } else {
                0
            };
            if path.file_name().is_some_and(|n| {
                n.as_encoded_bytes().starts_with(b".fsgc-stage-")
                    || n.as_encoded_bytes().starts_with(b".fsgc-venv-")
                    || n.as_encoded_bytes().starts_with(b".fsgc-cache-")
            }) {
                return;
            }
            if files::recovery_name(files::name(&path).as_os_str()) {
                if meta.is_dir() {
                    recovery.push(path);
                }
            } else if meta.is_dir() {
                if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    ["archive-v", "wheels-v", "sdists-v", "git-v"]
                        .iter()
                        .any(|prefix| {
                            n.strip_prefix(prefix).is_some_and(|v| {
                                !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
                            })
                        })
                }) && dir.join("CACHEDIR.TAG").is_file()
                    || path.ends_with(".git")
                    || path.ends_with("overlay2")
                    || path.ends_with("io.containerd.snapshotter.v1.overlayfs")
                {
                    return;
                }
                if let Some(kind) = family(&path, root) {
                    found.push((path.clone(), kind));
                    measures.push_back(Item {
                        path,
                        meta,
                        kind,
                        days,
                        blocks: 0,
                        keeper: None,
                    });
                } else if path.ends_with("Downloads") || path.ends_with(".cache") {
                    queue.push_front(path);
                } else {
                    queue.push_back(path);
                }
            } else if dir.ends_with("Downloads") && meta.is_file() && meta.len() >= (1 << 20) {
                let keeper = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(original)
                    .filter(|s| original(s).is_none())
                    .map(|n| dir.join(n))
                    .filter(|p| {
                        root.entry(p).and_then(|f| f.metadata()).is_ok_and(|m| {
                            m.is_file() && m.len() == meta.len() && !files::same_inode(&m, &meta)
                        })
                    });
                batch.push(Item {
                    blocks: allocated(&meta),
                    path,
                    meta,
                    days,
                    keeper,
                    kind: "Download",
                });
            }
        });
        if let Err(e) = result {
            if dir == root.path {
                return Err(io::Error::other(format!(
                    "cannot enumerate scan root {dir:?}: {e}"
                )));
            }
            coverage.skip(&dir, e);
        }
        for path in recovery {
            emit(Event::Recovery(path))?;
        }
        for (path, kind) in found {
            emit(Event::Found(&path, kind))?;
        }
        batch.sort_by_key(|i| std::cmp::Reverse(i.score()));
        if !batch.is_empty() && emit(Event::Batch(batch))? {
            return Ok(coverage);
        }
    }
    let mut ranked = Vec::new();
    for mut item in measures {
        let mut linked = std::collections::HashMap::<(u64, u64), (u64, u64, u64)>::new();
        let mut latest = crate::venv::project_time(&item.path).max(item.meta.mtime());
        let mut pending = vec![item.path.clone()];
        while let Some(path) = pending.pop() {
            emit(Event::Visit(&path))?;
            if coverage.pinned_or_inaccessible(&path) {
                continue;
            }
            if let Err(e) = entries(root, &path, &mut coverage, |p, m| {
                latest = latest.max(m.mtime());
                if m.is_dir() && !files::recovery_name(files::name(&p).as_os_str()) {
                    pending.push(p);
                } else if m.is_file() && m.nlink() > 1 {
                    let group = linked.entry((m.dev(), m.ino())).or_insert((
                        0,
                        m.nlink(),
                        m.blocks().saturating_mul(512),
                    ));
                    group.0 += 1;
                    group.1 = group.1.max(m.nlink());
                } else {
                    item.blocks = item.blocks.saturating_add(allocated(&m));
                }
            }) {
                coverage.skip(&path, e);
            }
        }
        for (observed, links, bytes) in linked.into_values() {
            if observed == links {
                item.blocks = item.blocks.saturating_add(bytes);
            }
        }
        if matches!(
            item.kind,
            "Python environment"
                | crate::cargo_cache::DEPS
                | crate::cargo_cache::INCREMENTAL
                | crate::metadata_cache::UV
                | crate::metadata_cache::MYPY
        ) {
            item.days = now.saturating_sub(latest.max(0) as u64) / 86400;
        }
        ranked.push(item);
    }
    ranked.sort_by(|a, b| b.score().cmp(&a.score()).then_with(|| a.path.cmp(&b.path)));
    if !ranked.is_empty() {
        emit(Event::Batch(ranked))?;
    }
    Ok(coverage)
}
