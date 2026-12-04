use crate::discovery::{Item, pinned};
use crate::files::{self, Lease, Root};
use crate::providers::Proof;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const RETENTION_ATTR: &[u8] = b"user.fsgc.recovery\0";

fn require(condition: bool, reason: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(reason))
    }
}

pub struct Recovery {
    root: Root,
    _maintenance_lock: Option<File>,
}

impl Recovery {
    pub fn open(
        scan: &Root,
        requested_scan: &Path,
        path: &Path,
        writable: bool,
    ) -> io::Result<Self> {
        let absolute = std::path::absolute(path)?;
        require(
            std::path::absolute(requested_scan)? == scan.path
                && !absolute.components().any(|c| c == Component::ParentDir)
                && !absolute.starts_with(&scan.path)
                && !scan.path.starts_with(&absolute),
            "require disjoint scan and recovery paths without aliases",
        )?;
        let root = Root::open(absolute)?;
        let dir = root.directory()?;
        let scan_dir = scan.directory()?;
        require(
            dir.metadata()?.dev() != scan_dir.metadata()?.dev()
                || files::mount_id(&dir)? == files::mount_id(&scan_dir)?,
            "same-device mount alias or unsupported mount layout",
        )?;
        let lock = writable
            .then(|| files::lock_recovery_directory(&dir))
            .transpose()?;
        check_directory(&dir)?;
        Ok(Self {
            root,
            _maintenance_lock: lock,
        })
    }

    pub fn inspect(
        &self,
        scan: &Root,
        item: &Item,
        now: i64,
        evict_at: Option<&crate::executor::Attempt<'_>>,
    ) -> io::Result<Proof> {
        item.eligibility(now).map_err(io::Error::other)?;
        require(
            scan.records_access()?,
            "use recency unknown (noatime mount)",
        )?;
        require(
            !pinned(&item.path),
            "ancestor pin or inaccessible pin state",
        )?;

        let name = files::name(&item.path);
        let parent = scan.parent(&item.path)?;
        let candidate = files::open_regular(&parent, name, evict_at.is_some())?;
        let before = candidate.metadata()?;
        require(
            before.ino() == item.inode
                && (before.ctime(), before.ctime_nsec()) == item.change
                && before.atime() == item.atime
                && before.mtime() == item.mtime,
            "use or modification changed during scan",
        )?;
        require(
            candidate_ok(&before, &candidate),
            "unsupported download ownership, links, allocation or metadata",
        )?;

        require(
            restorable_group(before.gid())?,
            "download group cannot be restored by the invoking user",
        )?;

        let copy_path = self.root.path.join(name);
        let recovery_dir = self.root.directory()?;
        let copy = files::open_regular(&recovery_dir, name, false)
            .map_err(|error| io::Error::other(format!("retained copy unavailable ({error})")))?;
        let copy_before = copy.metadata()?;
        require(
            before.len() == copy_before.len(),
            "retained copy has different size",
        )?;
        require(
            !files::same_inode(&before, &copy_before)
                && copy_before.nlink() == 1
                && copy_before.uid() == before.uid()
                && copy_before.gid() == before.gid()
                && copy_before.mode() == before.mode()
                && (copy_before.atime(), copy_before.atime_nsec())
                    == (before.atime(), before.atime_nsec())
                && (copy_before.mtime(), copy_before.mtime_nsec())
                    == (before.mtime(), before.mtime_nsec())
                && marked(&copy)
                && files::plain_inode_flags(&copy),
            "retained copy is unmarked, linked, or has different ownership or metadata",
        )?;
        let candidate_lease = evict_at
            .map(|_| Lease::acquire(&candidate, true))
            .transpose()?;
        let copy_lease = evict_at.map(|_| Lease::acquire(&copy, false)).transpose()?;
        let source_intact = || {
            copy_lease.as_ref().is_none_or(Lease::intact)
                && self
                    .root
                    .still_at(&copy_path, &recovery_dir)
                    .unwrap_or(false)
                && check_directory(&recovery_dir).is_ok()
                && self
                    .root
                    .entry(&copy_path)
                    .and_then(|entry| entry.metadata())
                    .is_ok_and(|meta| files::same_snapshot(&copy_before, &meta, true))
                && marked(&copy)
                && files::plain_inode_flags(&copy)
        };
        require(
            files::same_snapshot(&before, &candidate.metadata()?, true) && source_intact(),
            "download or retained copy changed before comparison",
        )?;
        require(
            equal_bytes(&candidate, &copy, before.len())?,
            "retained copy differs byte for byte",
        )?;
        require(
            candidate_lease.as_ref().is_none_or(Lease::intact)
                && files::same_snapshot(&before, &candidate.metadata()?, true)
                && source_intact(),
            "download or retained copy changed during comparison",
        )?;
        let detail = format!("exact protected local copy at {copy_path:?}");
        if let Some(attempt) = evict_at {
            files::evict(scan, item, &parent, &before, attempt, &detail, || {
                candidate_lease.as_ref().is_none_or(Lease::intact)
                    && candidate_ok(&before, &candidate)
                    && source_intact()
            })?;
        }
        Ok(Proof {
            source: None,
            bytes: before.len(),
            detail,
        })
    }
}

fn check_directory(dir: &File) -> io::Result<()> {
    let meta = dir.metadata()?;
    require(
        meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o022 == 0
            && files::open_entry(dir, Path::new(".fsgc-pin"))?
                .metadata()?
                .is_file(),
        "recovery root must be owned by the invoking user, protected from other writers, and pinned",
    )
}

fn candidate_ok(meta: &Metadata, file: &File) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && files::ordinary(meta, file)
}

fn restorable_group(gid: libc::gid_t) -> io::Result<bool> {
    if unsafe { libc::geteuid() == 0 || libc::getegid() == gid } {
        return Ok(true);
    }
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut groups = vec![0; count as usize];
    let read = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(groups[..read as usize].contains(&gid))
}

fn marked(file: &File) -> bool {
    let mut keys = [0u8; RETENTION_ATTR.len()];
    // Every other xattr, including ACLs and origin URLs, disqualifies this copy.
    let len = unsafe { libc::flistxattr(file.as_raw_fd(), keys.as_mut_ptr().cast(), keys.len()) };
    len == keys.len() as isize && keys == RETENTION_ATTR[..]
}

fn equal_bytes(mut a: &File, mut b: &File, mut remaining: u64) -> io::Result<bool> {
    let mut left = [0; 64 * 1024];
    let mut right = [0; 64 * 1024];
    while remaining > 0 {
        let n = remaining.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..n])?;
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    Ok(true)
}
