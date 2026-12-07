use crate::{
    cargo_cache,
    discovery::{Item, pinned},
    executor::Attempt,
    files::{self, Lease, Root},
    metadata_cache, uv_cache,
    venv::{self, Inventory, refuse},
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

struct Member {
    meta: Metadata,
    target: Option<PathBuf>,
    hash: Option<Vec<u8>>,
    keep_link: bool,
}
type Manifest = BTreeMap<PathBuf, Member>;

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    files::same_inode(a, b)
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.mode() == b.mode()
        && a.len() == b.len()
}
fn digest(mut f: impl Read) -> io::Result<Vec<u8>> {
    let mut sha = Sha256::new();
    io::copy(&mut f, &mut sha)?;
    Ok(sha.finalize().to_vec())
}
fn snapshot(
    env: &Root,
    inv: Option<&Inventory>,
    kind: &str,
    held_locks: &BTreeSet<(u64, u64)>,
    shared_outputs: &BTreeSet<PathBuf>,
) -> io::Result<Manifest> {
    let mut manifest = Manifest::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let dir = env.entry(&env.path.join(&rel))?;
        let mut entries = files::Entries::open(&dir)?;
        while let Some(name) = entries.next()? {
            let path = rel.join(&name);
            let anchored = files::fd_path(&dir).join(&name);
            let meta = fs::symlink_metadata(&anchored)?;
            // uv creates this empty coordination file with mode 0666. The
            // transaction already holds its exclusive flock.
            let uv_control = ((inv.is_some_and(|i| i.uses_uv_lock) || kind == uv_cache::KIND)
                && path == Path::new(".lock"))
                || (kind == uv_cache::KIND && uv_cache::sdist_lock(&path));
            let uv_lock = uv_control
                && held_locks.contains(&(meta.dev(), meta.ino()))
                && meta.is_file()
                && meta.len() == 0
                && meta.nlink() == 1;
            if (uv_control && !uv_lock)
                || (kind == uv_cache::KIND
                    && !uv_cache::recognized(&path, meta.is_dir())
                    && !uv_cache::sdist_boundary(&path, &meta))
                || name == ".fsgc-pin"
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.gid() != unsafe { libc::getegid() }
                || meta.mode() & 0o7000 != 0
                || (!uv_lock && !meta.file_type().is_symlink() && meta.mode() & 0o002 != 0)
            {
                return Err(refuse(format!("protected or unsupported entry: {path:?}")));
            }
            let c = CString::new(anchored.as_os_str().as_bytes())?;
            if unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) } != 0 {
                return Err(refuse(format!("extended metadata: {path:?}")));
            }
            let mut target = None;
            let mut hash = None;
            if meta.is_dir() {
                env.entry(&env.path.join(&path))?;
                pending.push(path.clone());
            } else {
                if !inv.map_or_else(
                    || {
                        (shared_outputs.contains(&path)
                            || cargo_cache::generated(kind, &path)
                            || metadata_cache::generated(kind, &path))
                            && meta.is_file()
                            || kind == uv_cache::KIND
                    },
                    |i| i.generated(&path) || i.empty_staging_copy(&path, &meta),
                ) {
                    return Err(refuse(format!("outside package inventory: {path:?}")));
                }
                if meta.file_type().is_symlink() {
                    target = Some(fs::read_link(&anchored)?);
                    if inv
                        .and_then(|i| i.expected.get(&path))
                        .is_some_and(Option::is_some)
                    {
                        return Err(refuse(format!(
                            "package file replaced by symlink: {path:?}"
                        )));
                    }
                } else if meta.is_file() {
                    let f = files::open_regular(&dir, Path::new(&name), false)?;
                    if !unchanged(&meta, &f.metadata()?) {
                        return Err(refuse("installation changed during inventory"));
                    }
                    if kind == cargo_cache::DEPS && cargo_cache::staged_rmeta(&path) {
                        use std::os::unix::fs::FileExt;
                        let mut header = [0; 8];
                        f.read_exact_at(&mut header, 0)?;
                        if header != *b"rust\0\0\0\x0a" {
                            return Err(refuse(format!(
                                "unrecognized compiler metadata: {path:?}"
                            )));
                        }
                    }
                    let value = digest(&f)?;
                    if inv
                        .and_then(|i| i.expected.get(&path))
                        .and_then(Option::as_ref)
                        .is_some_and(|want| want != &value)
                    {
                        return Err(refuse(format!("modified installed file: {path:?}")));
                    }
                    hash = Some(value);
                } else {
                    return Err(refuse(format!("special file: {path:?}")));
                }
            }
            manifest.insert(
                path,
                Member {
                    meta,
                    target,
                    hash,
                    keep_link: false,
                },
            );
        }
    }
    for p in inv.into_iter().flat_map(|i| i.expected.keys()) {
        if !manifest.contains_key(p) && p.extension() != Some(std::ffi::OsStr::new("pyc")) {
            return Err(refuse(format!("installed file is missing: {p:?}")));
        }
    }
    let mut links = BTreeMap::<(u64, u64), u64>::new();
    for m in manifest
        .values()
        .filter(|m| m.meta.is_file() && m.meta.nlink() > 1)
    {
        *links.entry((m.meta.dev(), m.meta.ino())).or_default() += 1;
    }
    for m in manifest.values_mut() {
        m.keep_link = m.meta.is_file()
            && links
                .get(&(m.meta.dev(), m.meta.ino()))
                .is_some_and(|n| *n < m.meta.nlink());
    }
    Ok(manifest)
}
struct LimitedFile<'a> {
    file: &'a File,
    remaining: u64,
}
impl Write for LimitedFile<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(refuse(
                "recovery archive exceeds available space or expected savings",
            ));
        }
        let n = self.file.write(data)?;
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
fn archive(env: &Root, manifest: &Manifest, out: &File, limit: u64) -> io::Result<()> {
    let mut tar = tar::Builder::new(GzEncoder::new(
        LimitedFile {
            file: out,
            remaining: limit,
        },
        Compression::fast(),
    ));
    let mut top = tar::Header::new_gnu();
    top.set_metadata(&env.directory()?.metadata()?);
    top.set_size(0);
    top.set_cksum();
    tar.append_data(&mut top, files::name(&env.path), io::empty())?;
    let mut link_targets = BTreeMap::new();
    for (p, member) in manifest {
        if member.keep_link {
            continue;
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&member.meta);
        let path = files::name(&env.path).join(p);
        if let Some(target) = &member.target {
            header.set_size(0);
            tar.append_link(&mut header, &path, target)?;
        } else if member.meta.is_dir() {
            header.set_size(0);
            tar.append_data(&mut header, path, io::empty())?;
        } else if let Some(first) = earlier_link(&mut link_targets, &member.meta, &path) {
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            tar.append_link(&mut header, path, first)?;
        } else {
            let f = files::open_regular(&env.parent(&env.path.join(p))?, files::name(p), false)?;
            if !unchanged(&member.meta, &f.metadata()?) {
                return Err(refuse("installation changed before archiving"));
            }
            tar.append_data(&mut header, path, f)?;
        }
    }
    tar.into_inner()?.finish()?.file.sync_all()
}
fn earlier_link(
    seen: &mut BTreeMap<(u64, u64), PathBuf>,
    m: &Metadata,
    path: &Path,
) -> Option<PathBuf> {
    if !m.is_file() || m.nlink() < 2 {
        return None;
    }
    let key = (m.dev(), m.ino());
    if let Some(first) = seen.get(&key) {
        return Some(first.clone());
    }
    seen.insert(key, path.to_owned());
    None
}
fn verify_archive(path: &Path, top: &Path, manifest: &Manifest) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    let mut link_targets = BTreeMap::new();
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(path)?));
    for e in archive.entries()? {
        let mut e = e?;
        let entry = e.path()?.into_owned();
        if entry == top {
            continue;
        }
        let rel = entry.strip_prefix(top).map_err(io::Error::other)?;
        let m = manifest
            .get(rel)
            .filter(|m| !m.keep_link)
            .ok_or_else(|| refuse("unexpected archive member"))?;
        let h = e.header();
        let ty = h.entry_type();
        let earlier = earlier_link(&mut link_targets, &m.meta, &entry);
        let correct = if let Some(target) = &m.target {
            ty.is_symlink() && e.link_name()?.as_deref() == Some(target)
        } else if let Some(first) = &earlier {
            ty.is_hard_link() && e.link_name()?.as_deref() == Some(first.as_path()) && e.size() == 0
        } else if m.meta.is_dir() {
            ty.is_dir()
        } else {
            ty.is_file() && e.size() == m.meta.len()
        };
        if !correct || h.mode()? & 0o7777 != m.meta.mode() & 0o7777 || !seen.insert(rel.to_owned())
        {
            return Err(refuse("archive metadata verification failed"));
        }
        if earlier.is_none()
            && let Some(hash) = &m.hash
            && digest(&mut e)? != *hash
        {
            return Err(refuse("archive content verification failed"));
        }
    }
    // Consume the gzip footer so a truncated or corrupt trailer also fails.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    if seen.len() != manifest.values().filter(|m| !m.keep_link).count() {
        return Err(refuse("incomplete recovery archive"));
    }
    Ok(())
}
fn purge(stage: &Root, manifest: &Manifest) -> io::Result<()> {
    let mut after_unlink = BTreeMap::new();
    let retained: BTreeSet<&Path> = manifest
        .iter()
        .filter(|(_, m)| m.keep_link)
        .flat_map(|(p, _)| p.ancestors())
        .collect();
    for (path, m) in manifest.iter().rev() {
        let parent = stage.parent(&stage.path.join(path))?;
        let current = files::fd_path(&parent).join(files::name(path));
        let meta = fs::symlink_metadata(&current)?;
        let key = (m.meta.dev(), m.meta.ino());
        let expected = after_unlink.get(&key).unwrap_or(&m.meta);
        if !files::same_inode(&meta, expected) || (!meta.is_dir() && !unchanged(&meta, expected)) {
            return Err(refuse(format!("staged entry changed: {path:?}")));
        }
        if retained.contains(path.as_path()) {
            continue;
        }
        if meta.is_dir() {
            fs::remove_dir(&current)?;
        } else if meta.is_file() && path != Path::new(".lock") {
            let f = files::open_regular(&parent, files::name(path), false)?;
            let lease = Lease::acquire(&f, false)?;
            if !unchanged(expected, &f.metadata()?) || !lease.intact() {
                return Err(refuse("staged file is active"));
            }
            fs::remove_file(current)?;
            if meta.nlink() > 1 {
                after_unlink.insert(key, f.metadata()?);
            }
        } else {
            fs::remove_file(current)?;
        }
    }
    if retained.is_empty() {
        fs::remove_dir(&stage.path)?;
    }
    Ok(())
}

pub fn clean(root: &Root, item: &Item, attempt: &Attempt<'_>) -> io::Result<PathBuf> {
    let project = item.path.parent().unwrap();
    let cargo = cargo_cache::candidate(item);
    let metadata_cache = metadata_cache::candidate(item);
    let uv = uv_cache::candidate(item);
    let cache = cargo || metadata_cache || uv;
    if !(venv::candidate(item) || cache) || pinned(&item.path) {
        return Err(refuse("pinned or outside a disposable worktree"));
    }
    let parent = root.parent(&item.path)?;
    let parent_meta = parent.metadata()?;
    let sticky = uv && parent_meta.uid() == 0 && parent_meta.mode() & libc::S_ISVTX != 0;
    if !sticky
        && (parent_meta.uid() != unsafe { libc::geteuid() } || parent_meta.mode() & 0o022 != 0)
    {
        return Err(refuse("worktree has other writers"));
    }
    let env = Root::open_no_symlinks(&item.path)?;
    if !files::same_inode(&item.meta, &env.directory()?.metadata()?)
        || files::mount_id(&parent)? != files::mount_id(&env.directory()?)?
    {
        return Err(refuse("environment identity or mount changed"));
    }
    let activity = if uv { item.path.as_path() } else { project };
    venv::idle(activity)?;
    let locks = if cargo {
        if cargo_cache::kind(root, &item.path) != Some(item.kind) {
            return Err(refuse("Cargo cache markers changed"));
        }
        cargo_cache::lock_profile(&parent)?
    } else if uv {
        uv_cache::lock(root, item, &env)?
    } else if metadata_cache {
        if metadata_cache::kind(root, &item.path) != Some(item.kind) {
            return Err(refuse("metadata cache markers changed"));
        }
        metadata_cache::locks(item.kind, &parent)?
    } else {
        match files::open_regular(&env.directory()?, Path::new(".lock"), false) {
            Ok(lock) => {
                if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                    return Err(refuse("environment lock is busy"));
                }
                vec![lock]
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        }
    };
    let inventory = (!cache).then(|| Inventory::load(root, item)).transpose()?;
    if inventory.as_ref().is_some_and(|i| i.uses_uv_lock) && locks.is_empty() {
        return Err(refuse("missing uv environment lock"));
    }
    let held_locks = locks
        .iter()
        .map(|f| f.metadata().map(|m| (m.dev(), m.ino())))
        .collect::<io::Result<BTreeSet<_>>>()?;
    let shared_outputs = if item.kind == cargo_cache::DEPS {
        cargo_cache::shared_outputs(&env, &parent)?
    } else {
        BTreeSet::new()
    };
    let manifest = snapshot(
        &env,
        inventory.as_ref(),
        item.kind,
        &held_locks,
        &shared_outputs,
    )?;
    if uv {
        uv_cache::check_consumers(&item.path)?;
        for (rel, member) in &manifest {
            if let Some(target) = &member.target {
                uv_cache::internal_link(&item.path, rel, target)?;
            }
        }
    }
    // Keep recovery outside the Cargo target so cargo clean cannot erase it.
    let store = if cargo {
        project
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| refuse("missing cache parent"))?
    } else if metadata_cache {
        project
            .parent()
            .ok_or_else(|| refuse("missing cache parent"))?
    } else {
        project
    };
    let store_parent = root.entry(store)?;
    let store_meta = store_parent.metadata()?;
    if files::mount_id(&store_parent)? != files::mount_id(&parent)?
        || ((store_meta.uid() != unsafe { libc::geteuid() } || store_meta.mode() & 0o022 != 0)
            && !(store_meta.uid() == 0 && store_meta.mode() & libc::S_ISVTX != 0))
    {
        return Err(refuse("unprotected recovery parent"));
    }
    let split = manifest.values().any(|m| m.keep_link);
    let filename = if split {
        "private-files.tar.gz"
    } else if cache {
        "cache.tar.gz"
    } else {
        "environment.tar.gz"
    };
    let scratch = tempfile::Builder::new()
        .prefix(if cache { ".fsgc-cache-" } else { ".fsgc-venv-" })
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(files::fd_path(&store_parent))?;
    let name = files::name(scratch.path()).to_owned();
    let dir = files::open_entry(&store_parent, &name)?;
    let path = files::fd_path(&dir).join(filename);
    let archive_file = File::create_new(&path)?;
    if split {
        let mut recipe = File::create_new(files::fd_path(&dir).join("RESTORE.txt"))?;
        writeln!(
            recipe,
            "Original directory: {:?}\n\nWith the original path vacant, copy the retained directory (preserving hard links and modes) to that original path. Then extract private-files.tar.gz with tar -xpzf in the original parent {:?}. Keep both recovery components. If cleanup was interrupted before finalization, the retained directory is named staged.",
            item.path, project
        )?;
        recipe.sync_all()?;
    }
    let free = u64::try_from(root.space()?.bytes()).unwrap_or(u64::MAX);
    let limit = free
        .saturating_sub(32 << 20)
        .min(item.blocks.saturating_sub(8192));
    archive(&env, &manifest, &archive_file, limit)?;
    if archive_file.metadata()?.blocks() * 512 >= item.blocks {
        return Err(refuse("archive consumes all reclaimable bytes"));
    }
    verify_archive(&path, files::name(&item.path), &manifest)?;
    archive_file.set_permissions(fs::Permissions::from_mode(0o400))?;
    archive_file.sync_all()?;
    files::sync_directory(&dir)?;
    files::sync_directory(&store_parent)?;
    files::sync_directory(&parent)?;
    venv::idle(activity)?;
    if pinned(&item.path)
        || !root.still_at(&item.path, &parent)?
        || !files::same_inode(&item.meta, &root.entry(&item.path)?.metadata()?)
    {
        return Err(refuse("worktree changed before commit"));
    }
    let recovery = store.join(&name).join(filename);
    if split {
        attempt.begin(&format!(
            "restore retained inodes and private archive per {:?}",
            store.join(&name).join("RESTORE.txt")
        ))?;
    } else {
        attempt.begin(&format!(
            "extract {recovery:?} into {project:?} with tar -xpzf to preserve modes"
        ))?;
    }
    // Keep the verified recovery copy across interruption from this point on.
    let _retained = scratch.keep();
    files::rename(&parent, files::name(&item.path), &dir, Path::new("staged"))?;
    attempt.fatal.set(true);
    files::sync_directory(&parent)?;
    files::sync_directory(&dir)?;
    let staged = Root::open_no_symlinks(&store.join(&name).join("staged"))?;
    if !files::same_inode(&item.meta, &staged.directory()?.metadata()?) {
        return Err(refuse("staged directory identity changed"));
    }
    let validate = || -> io::Result<()> {
        if let Some(inventory) = &inventory {
            inventory.verify_sources()?;
        }
        venv::idle(if uv { &staged.path } else { project })?;
        let check = snapshot(
            &staged,
            inventory.as_ref(),
            item.kind,
            &held_locks,
            &shared_outputs,
        )?;
        if pinned(&item.path)
            || check.len() != manifest.len()
            || !manifest.iter().all(|(p, m)| {
                check.get(p).is_some_and(|c| {
                    unchanged(&m.meta, &c.meta)
                        && m.hash == c.hash
                        && m.target == c.target
                        && m.keep_link == c.keep_link
                })
            })
        {
            return Err(refuse("environment changed during archiving"));
        }
        Ok(())
    };
    if let Err(e) = validate() {
        files::rename(&dir, Path::new("staged"), &parent, files::name(&item.path))?;
        files::sync_directory(&parent)?;
        attempt.fatal.set(false);
        return Err(e);
    }
    purge(&staged, &manifest).map_err(|e| {
        refuse(format!(
            "{e}; inspect staged tree and retained archive at {recovery:?}"
        ))
    })?;
    if split {
        files::rename(&dir, Path::new("staged"), &dir, Path::new("retained"))?;
    }
    files::sync_directory(&dir)?;
    attempt.committed.set(true);
    Ok(if split { store.join(&name) } else { recovery })
}
