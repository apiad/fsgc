use crate::{
    cargo_cache,
    discovery::{Item, pinned},
    executor::Attempt,
    files::{self, Lease, Root},
    metadata_cache,
    venv::{self, Inventory, refuse},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, Metadata},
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
    preserve: bool,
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
            let uv_control = inv.is_some_and(|i| i.uses_uv_lock) && path == Path::new(".lock");
            let uv_lock = uv_control
                && held_locks.contains(&(meta.dev(), meta.ino()))
                && meta.is_file()
                && meta.len() == 0
                && meta.nlink() == 1;
            if (uv_control && !uv_lock)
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
            let mut preserve = false;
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
                    },
                    |i| i.generated(&path) || i.empty_staging_copy(&path, &meta),
                ) {
                    return Err(refuse(format!("outside package inventory: {path:?}")));
                }
                if meta.file_type().is_symlink() {
                    target = Some(fs::read_link(&anchored)?);
                    preserve = inv.is_some();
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
                    if let Some(inventory) = inv {
                        let value = digest(&f)?;
                        if inventory
                            .expected
                            .get(&path)
                            .and_then(Option::as_ref)
                            .is_some_and(|want| want != &value)
                        {
                            return Err(refuse(format!("modified installed file: {path:?}")));
                        }
                        preserve = !inventory.disposable(&path, &value)?;
                        hash = Some(value);
                    }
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
                    preserve,
                },
            );
        }
    }
    Ok(manifest)
}
fn purge(stage: &Root, manifest: &Manifest) -> io::Result<()> {
    let mut after_unlink = BTreeMap::new();
    let retained: BTreeSet<&Path> = manifest
        .iter()
        .filter(|(_, m)| m.preserve)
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

pub fn clean(root: &Root, item: &Item, attempt: &Attempt<'_>) -> io::Result<Option<PathBuf>> {
    let project = item.path.parent().unwrap();
    let cargo = cargo_cache::candidate(item);
    let metadata_cache = metadata_cache::candidate(item);
    let cache = cargo || metadata_cache;
    if !(venv::candidate(item) || cache) || pinned(&item.path) {
        return Err(refuse("pinned or outside a disposable worktree"));
    }
    let parent = root.parent(&item.path)?;
    let parent_meta = parent.metadata()?;
    let sticky = parent_meta.uid() == 0 && parent_meta.mode() & libc::S_ISVTX != 0;
    if !sticky
        && (parent_meta.uid() != unsafe { libc::geteuid() } || parent_meta.mode() & 0o002 != 0)
    {
        return Err(refuse("worktree has other writers"));
    }
    let env = Root::open_no_symlinks(&item.path)?;
    if item.meta.uid() != unsafe { libc::geteuid() }
        || !files::same_inode(&item.meta, &env.directory()?.metadata()?)
        || files::mount_id(&parent)? != files::mount_id(&env.directory()?)?
    {
        return Err(refuse("environment identity or mount changed"));
    }
    let activity = &item.path;
    venv::idle(activity)?;
    let locks = if cargo {
        if cargo_cache::kind(root, &item.path) != Some(item.kind) {
            return Err(refuse("Cargo cache markers changed"));
        }
        cargo_cache::lock_profile(&parent)?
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
    let mut links = BTreeMap::new();
    let reclaimable = manifest.values().any(|m| {
        if m.preserve || !m.meta.is_file() || m.meta.blocks() == 0 {
            return false;
        }
        let seen = links.entry((m.meta.dev(), m.meta.ino())).or_insert(0_u64);
        *seen += 1;
        *seen == m.meta.nlink()
    });
    if !reclaimable {
        return Err(refuse("no independently allocated disposable file blocks"));
    }
    venv::idle(activity)?;
    if pinned(&item.path)
        || !root.still_at(&item.path, &parent)?
        || !files::same_inode(&item.meta, &root.entry(&item.path)?.metadata()?)
    {
        return Err(refuse("candidate changed before staging"));
    }
    let scratch = tempfile::Builder::new()
        .prefix(".fsgc-stage-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(files::fd_path(&parent))?
        .keep();
    let name = files::name(&scratch).to_owned();
    let dir = files::open_entry(&parent, &name)?;
    let stage_meta = dir.metadata()?;
    if stage_meta.uid() != unsafe { libc::geteuid() } || stage_meta.mode() & 0o7777 != 0o700 {
        return Err(refuse("private staging directory changed"));
    }
    let retained = project.join(&name);
    if let Some(inventory) = &inventory {
        let map: BTreeMap<_, _> = inventory
            .cached
            .iter()
            .filter(|(p, _)| manifest.get(*p).is_some_and(|m| !m.preserve))
            .collect();
        let mut receipt = fs::File::create_new(files::fd_path(&dir).join("sources.json"))?;
        serde_json::to_writer(
            &mut receipt,
            &serde_json::json!({"original": item.path, "cached_files": map, "rebuild_from_editable_project": inventory.editable_outputs}),
        )?;
        receipt.write_all(b"\n")?;
        receipt.sync_all()?;
    }
    files::sync_directory(&dir)?;
    venv::idle(activity)?;
    if pinned(&item.path)
        || !root.still_at(&item.path, &parent)?
        || !files::same_inode(&item.meta, &root.entry(&item.path)?.metadata()?)
    {
        return Err(refuse("worktree changed before commit"));
    }
    attempt.begin(&format!(
        "direct cleanup; original {:?}; staging {retained:?}",
        item.path
    ))?;
    if !files::same_inode(&stage_meta, &files::open_entry(&parent, &name)?.metadata()?) {
        return Err(refuse("staging directory moved"));
    }
    files::rename(&parent, files::name(&item.path), &dir, Path::new("staged"))?;
    attempt.fatal.set(true);
    files::sync_directory(&parent)?;
    files::sync_directory(&dir)?;
    let staged = Root::open_no_symlinks(&retained.join("staged"))?;
    if !files::same_inode(&item.meta, &staged.directory()?.metadata()?) {
        return Err(refuse("staged directory identity changed"));
    }
    let validate = || -> io::Result<()> {
        if let Some(inventory) = &inventory {
            inventory.verify_sources()?;
        }
        venv::idle(activity)?;
        venv::idle(&staged.path)?;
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
                        && m.preserve == c.preserve
                })
            })
        {
            return Err(refuse("candidate changed during verification"));
        }
        Ok(())
    };
    if let Err(e) = validate() {
        files::rename(&dir, Path::new("staged"), &parent, files::name(&item.path))?;
        files::sync_directory(&parent)?;
        if inventory.is_some() {
            fs::remove_file(files::fd_path(&dir).join("sources.json"))?;
        }
        fs::remove_dir(files::fd_path(&parent).join(&name))?;
        attempt.fatal.set(false);
        return Err(e);
    }
    purge(&staged, &manifest)
        .map_err(|e| refuse(format!("{e}; remaining files at {:?}", staged.path)))?;
    let remaining = if manifest.values().any(|m| m.preserve) {
        files::rename(&dir, Path::new("staged"), &dir, files::name(&item.path))?;
        files::sync_directory(&dir)?;
        Some(retained.join(files::name(&item.path)))
    } else if inventory.is_some() {
        Some(retained.join("sources.json"))
    } else {
        fs::remove_dir(files::fd_path(&parent).join(&name))?;
        None
    };
    files::sync_directory(&parent)?;
    attempt.committed.set(true);
    Ok(remaining)
}
