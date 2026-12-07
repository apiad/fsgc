use crate::{
    discovery::Item,
    files::{self, Entries, Root},
    venv::refuse,
};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    env,
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

pub const KIND: &str = "Detached uv package cache";
pub fn kind(root: &Root, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !matches!(
        name,
        "uv" | ".uv-cache" | ".uvcache" | "uv-cache" | "uvcache" | "cache"
    ) && !name.ends_with("-uv-cache")
        && !name.ends_with("-uv")
    {
        return false;
    }
    if !root
        .entry(&path.join("archive-v0"))
        .and_then(|f| f.metadata())
        .is_ok_and(|m| m.is_dir())
        || !root
            .entry(&path.join("wheels-v6"))
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.is_dir())
        || !root
            .entry(&path.join(".lock"))
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.is_file())
    {
        return false;
    }
    let Ok(parent) = root.entry(path) else {
        return false;
    };
    let Ok(tag) = files::open_regular(&parent, Path::new("CACHEDIR.TAG"), false) else {
        return false;
    };
    if !files::bytes(&tag, 4096).is_ok_and(|b| {
        b.split(|c| *c == b'\n').next()
            == Some(b"Signature: 8a477f597d28d172789f06886806bc55".as_slice())
    }) {
        return false;
    }
    // A Git store can contain checkouts or worktree registrations.
    let Ok(mut entries) = Entries::open(&parent) else {
        return false;
    };
    loop {
        match entries.next_with_type() {
            Ok(Some((entry, ty))) if recognized(Path::new(&entry), ty == libc::DT_DIR) => (),
            Ok(None) => break,
            _ => return false,
        }
    }
    let Some(home) = env::var_os("HOME") else {
        return false;
    };
    let default = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".cache"))
        .join("uv");
    std::iter::once(default)
        .chain(env::var_os("UV_CACHE_DIR").map(PathBuf::from))
        .all(|p| p != path)
}
pub fn candidate(item: &Item) -> bool {
    item.kind == KIND && item.blocks >= 1 << 20 && item.days > 0
}
pub fn recognized(path: &Path, is_dir: bool) -> bool {
    let mut parts = path.components();
    let Some(name) = parts.next().and_then(|c| c.as_os_str().to_str()) else {
        return false;
    };
    if matches!(name, "CACHEDIR.TAG" | ".gitignore" | ".lock") {
        return !is_dir && parts.next().is_none();
    }
    let Some((family, version)) = name.rsplit_once("-v") else {
        return false;
    };
    matches!(
        family,
        "archive" | "simple" | "wheels" | "sdists" | "builds" | "interpreter" | "environments"
    ) && !version.is_empty()
        && version.bytes().all(|c| c.is_ascii_digit())
        && (is_dir || parts.next().is_some())
        && !path.components().any(|c| {
            c.as_os_str().as_encoded_bytes().starts_with(b".fsgc-")
                || matches!(
                    c.as_os_str().to_str(),
                    Some(".git" | ".fsgc-pin" | "pyvenv.cfg")
                )
        })
}

type Links = HashMap<PathBuf, PathBuf>;
fn resolve(start: &Path, links: &Links) -> Option<PathBuf> {
    let mut parts: VecDeque<OsString> = start
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let mut prefix = PathBuf::new();
    let mut hops = 0;
    while let Some(p) = parts.pop_front() {
        match Path::new(&p).components().next()? {
            Component::RootDir => prefix = PathBuf::from("/"),
            Component::ParentDir => {
                prefix.pop();
            }
            Component::CurDir => (),
            Component::Normal(n) => {
                prefix.push(n);
                if let Some(target) = links.get(&prefix) {
                    hops += 1;
                    if hops > 40 {
                        return None;
                    }
                    prefix.pop();
                    for c in target.components().rev() {
                        parts.push_front(c.as_os_str().to_owned());
                    }
                }
            }
            _ => return None,
        }
    }
    Some(prefix)
}
fn collect(root: &Root, mounts: &BTreeSet<PathBuf>, links: &mut Links) -> io::Result<()> {
    let mut todo = vec![root.path.clone()];
    while let Some(path) = todo.pop() {
        let dir = match root.entry(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            r => r?,
        };
        let mut entries = Entries::open(&dir)?;
        while let Some((name, mut kind)) = entries.next_with_type()? {
            if kind == libc::DT_UNKNOWN {
                let t = match fs::symlink_metadata(files::fd_path(&dir).join(&name)) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    r => r?.file_type(),
                };
                kind = if t.is_dir() {
                    libc::DT_DIR
                } else if t.is_symlink() {
                    libc::DT_LNK
                } else {
                    libc::DT_REG
                };
            }
            match kind {
                libc::DT_DIR => {
                    let child = path.join(name);
                    if !mounts.contains(&child) {
                        todo.push(child);
                    }
                }
                libc::DT_LNK => match fs::read_link(files::fd_path(&dir).join(&name)) {
                    Ok(target) => {
                        links.insert(path.join(name), target);
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                },
                _ => (),
            }
        }
    }
    Ok(())
}
pub fn lock(root: &Root, item: &Item, env: &Root) -> io::Result<Vec<fs::File>> {
    let dir = env.directory()?;
    let meta = dir.metadata()?;
    let p = std::ffi::CString::new(
        files::fd_path(&dir)
            .join(".")
            .as_os_str()
            .as_encoded_bytes(),
    )?;
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.gid() != unsafe { libc::getegid() }
        || meta.mode() & 0o7022 != 0
        || unsafe { libc::listxattr(p.as_ptr(), std::ptr::null_mut(), 0) } != 0
        || !kind(root, &item.path)
    {
        return Err(refuse(
            "detached cache ownership, permissions, or markers changed",
        ));
    }
    let mut locks = crate::metadata_cache::locks(crate::metadata_cache::UV, &dir)?;
    let prefix = Path::new("sdists-v9/path");
    let bucket = match env.entry(&env.path.join(prefix)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(locks),
        result => result?,
    };
    let mut entries = Entries::open(&bucket)?;
    while let Some(name) = entries.next()? {
        let rel = prefix.join(name).join(".lock");
        if !sdist_lock(&rel) {
            continue;
        }
        let parent = env.parent(&env.path.join(&rel))?;
        match crate::metadata_cache::locks(crate::metadata_cache::UV, &parent) {
            Ok(mut held) => locks.append(&mut held),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(locks)
}
pub fn sdist_lock(rel: &Path) -> bool {
    rel.starts_with("sdists-v9/path")
        && rel.components().count() == 4
        && rel.ends_with(".lock")
        && rel
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}
pub fn internal_link(cache: &Path, rel: &Path, target: &Path) -> io::Result<()> {
    let dst = cache
        .join(
            rel.parent()
                .ok_or_else(|| refuse("invalid cache symlink"))?,
        )
        .join(target);
    if !resolve(&dst, &Links::new()).is_some_and(|p| p.starts_with(cache)) {
        return Err(refuse(format!(
            "cache symlink points outside its store: {rel:?}"
        )));
    }
    Ok(())
}

struct MountSurvey {
    roots: Vec<PathBuf>,
    points: BTreeSet<PathBuf>,
    aliases: Links,
}
fn local_mounts() -> io::Result<MountSurvey> {
    let mut survey = MountSurvey {
        roots: Vec::new(),
        points: BTreeSet::new(),
        aliases: Links::new(),
    };
    let mut volumes = HashMap::<String, PathBuf>::new();
    let mut binds = Vec::new();
    for line in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        let (pre, post) = line
            .split_once(" - ")
            .ok_or_else(|| refuse("invalid mount table"))?;
        let fields: Vec<_> = pre.split_whitespace().take(5).collect();
        if fields.len() != 5 || fields[3..5].iter().any(|f| f.contains('\\')) {
            return Err(refuse("unsupported mount path in cache reference survey"));
        }
        let p = PathBuf::from(fields[4]);
        survey.points.insert(p.clone());
        if (p.starts_with("/sys") || p.starts_with("/proc") || p.starts_with("/dev"))
            && !p.starts_with("/dev/shm")
        {
            continue;
        }
        let ty = post.split_whitespace().next().unwrap_or("");
        if ty == "nsfs" {
            continue;
        }
        if !matches!(
            ty,
            "ext2"
                | "ext3"
                | "ext4"
                | "xfs"
                | "btrfs"
                | "bcachefs"
                | "f2fs"
                | "zfs"
                | "overlay"
                | "tmpfs"
                | "ramfs"
                | "squashfs"
                | "vfat"
        ) {
            return Err(refuse(format!(
                "unsupported mount type for cache reference survey: {ty}"
            )));
        }
        if fields[3] == "/" && fs::metadata(&p)?.is_dir() && !volumes.contains_key(fields[2]) {
            volumes.insert(fields[2].to_owned(), p.clone());
            survey.roots.push(p);
        } else {
            binds.push((p, fields[2].to_owned(), PathBuf::from(fields[3])));
        }
    }
    for (p, dev, subpath) in binds {
        let physical = volumes
            .get(&dev)
            .ok_or_else(|| refuse(format!("unresolved bind mount: {p:?}")))?;
        survey.aliases.insert(
            p,
            physical.join(subpath.strip_prefix("/").map_err(io::Error::other)?),
        );
    }
    Ok(survey)
}

struct Survey {
    links: Links,
}
impl Survey {
    fn inspect() -> io::Result<Self> {
        let mounts = local_mounts()?;
        let mut links = mounts.aliases;
        for p in mounts.roots {
            collect(&Root::open_no_symlinks(&p)?, &mounts.points, &mut links)?;
        }
        Ok(Self { links })
    }
    fn check(&self, cache: &Path, configured: &[PathBuf]) -> io::Result<()> {
        for active in configured {
            let path = std::path::absolute(active)?;
            if resolve(&path, &self.links).is_none_or(|p| p == cache || p.starts_with(cache)) {
                return Err(refuse("configured uv cache"));
            }
        }
        for (link, target) in &self.links {
            if !link.starts_with(cache)
                && link
                    .parent()
                    .and_then(|p| resolve(&p.join(target), &self.links))
                    .is_some_and(|p| p.starts_with(cache))
            {
                return Err(refuse(format!(
                    "external symlink references cache: {link:?}"
                )));
            }
        }
        Ok(())
    }
}
pub fn check_consumers(cache: &Path) -> io::Result<()> {
    static SURVEY: OnceLock<Result<Survey, String>> = OnceLock::new();
    let survey = SURVEY
        .get_or_init(|| Survey::inspect().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| refuse(format!("incomplete local cache reference survey: {e}")))?;
    let home = env::var_os("HOME").ok_or_else(|| refuse("home directory unknown"))?;
    let default = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".cache"))
        .join("uv");
    let configured: Vec<_> = std::iter::once(default)
        .chain(env::var_os("UV_CACHE_DIR").map(PathBuf::from))
        .collect();
    survey.check(cache, &configured)
}

// uv writes an empty .git file at the top of the sdist bucket to stop Git's
// upward repository search. A checkout or worktree pointer has other evidence.
pub fn sdist_boundary(path: &Path, meta: &fs::Metadata) -> bool {
    path == Path::new("sdists-v9/.git") && meta.is_file() && meta.len() == 0 && meta.nlink() == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn archived_cache_requires_signed_layout_and_no_external_link() {
        let scratch = tempfile::tempdir().unwrap();
        let other = scratch.path().join("consumer");
        let cache = scratch.path().join("sandbox-uv-cache");
        let archive = cache.join("archive-v0/wheel");
        fs::create_dir_all(&archive).unwrap();
        fs::create_dir_all(cache.join("wheels-v6")).unwrap();
        fs::write(cache.join(".lock"), b"").unwrap();
        fs::write(
            cache.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(archive.join("library"), b"local wheel").unwrap();
        symlink("../archive-v0/wheel", cache.join("wheels-v6/index")).unwrap();
        let root = Root::open_no_symlinks(scratch.path()).unwrap();
        assert!(kind(&root, &cache));
        let entry = cache.join("sdists-v9/path/0123456789abcdef");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join(".lock"), b"").unwrap();
        let store = Root::open_no_symlinks(&cache).unwrap();
        let item = Item {
            path: cache.clone(),
            kind: KIND,
            meta: fs::metadata(&cache).unwrap(),
            days: 30,
            blocks: 2 << 20,
            keeper: None,
        };
        let held =
            crate::metadata_cache::locks(crate::metadata_cache::UV, &root.entry(&entry).unwrap())
                .unwrap();
        assert!(lock(&root, &item, &store).is_err());
        drop(held);
        assert_eq!(lock(&root, &item, &store).unwrap().len(), 2);
        let survey = || {
            let mut links = Links::new();
            collect(&root, &BTreeSet::new(), &mut links).unwrap();
            Survey { links }
        };
        survey().check(&cache, &[]).unwrap();
        assert!(
            survey()
                .check(&cache, std::slice::from_ref(&cache))
                .is_err()
        );
        internal_link(
            &cache,
            Path::new("wheels-v6/index"),
            Path::new("../archive-v0/wheel"),
        )
        .unwrap();
        assert!(
            internal_link(
                &cache,
                Path::new("wheels-v6/index"),
                Path::new("../../other")
            )
            .is_err()
        );
        symlink("sandbox-uv-cache/wheels-v6/index/library", &other).unwrap();
        assert!(survey().check(&cache, &[]).is_err());
        fs::create_dir(cache.join("git-v0")).unwrap();
        assert!(!kind(&root, &cache));
        let sentinel = scratch.path().join("sentinel");
        fs::write(&sentinel, b"").unwrap();
        let rel = Path::new("sdists-v9/.git");
        assert!(sdist_boundary(rel, &sentinel.metadata().unwrap()));
        fs::write(&sentinel, b"gitdir: elsewhere").unwrap();
        assert!(!sdist_boundary(rel, &sentinel.metadata().unwrap()));
        assert!(!recognized(Path::new("sdists-v9/project/.git"), true));
        assert!(!recognized(Path::new("archive-v0/pkg/.fsgc-pin"), false));
    }
}
