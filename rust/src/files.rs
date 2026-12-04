use crate::discovery::{Item, allocated, pinned};
use std::ffi::{CStr, CString, OsString};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}
const NO_XDEV: u64 = 0x01;
const NO_SYMLINKS: u64 = 0x04;
const BENEATH: u64 = 0x08;
const F_SETLEASE: libc::c_int = 1024;
const F_GETLEASE: libc::c_int = 1025;

fn open_at(dir: RawFd, path: &Path, flags: i32, resolve: u64) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: if flags & libc::O_CREAT != 0 { 0o600 } else { 0 },
        resolve,
    };
    // openat2 rejects symlinks, including in intermediate path components.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            path.as_ptr(),
            &how,
            size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd as RawFd) })
    }
}

pub struct Root {
    pub path: PathBuf,
    file: File,
}

impl Root {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let file = open_at(
            libc::AT_FDCWD,
            &path,
            libc::O_PATH | libc::O_DIRECTORY,
            NO_SYMLINKS,
        )?;
        Ok(Self { path, file })
    }

    pub fn directory(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    pub fn entry(&self, path: &Path) -> io::Result<File> {
        let relative = path.strip_prefix(&self.path).map_err(io::Error::other)?;
        if relative.as_os_str().is_empty() {
            return self.directory();
        }
        let direct = open_entry(&self.file, relative);
        if !matches!(&direct, Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG)) {
            return direct;
        }
        let mut dir = self.directory()?;
        for component in relative.components() {
            dir = open_entry(&dir, Path::new(component.as_os_str()))?;
        }
        Ok(dir)
    }

    pub fn parent(&self, path: &Path) -> io::Result<File> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing parent"))?;
        let relative = parent.strip_prefix(&self.path).map_err(io::Error::other)?;
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        open_at(
            self.file.as_raw_fd(),
            relative,
            libc::O_PATH | libc::O_DIRECTORY,
            NO_XDEV | NO_SYMLINKS | BENEATH,
        )
    }

    pub fn still_at(&self, path: &Path, parent: &File) -> io::Result<bool> {
        let reopened = Self::open(self.path.clone())?;
        Ok(
            same_inode(&reopened.file.metadata()?, &self.file.metadata()?)
                && same_inode(&reopened.parent(path)?.metadata()?, &parent.metadata()?),
        )
    }

    fn stat(&self) -> io::Result<libc::statvfs> {
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatvfs(self.file.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stat)
    }

    pub fn free(&self) -> io::Result<u64> {
        let stat = self.stat()?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    pub fn records_access(&self) -> io::Result<bool> {
        Ok(self.stat()?.f_flag & libc::ST_NOATIME == 0)
    }
}

pub fn mount_id(file: &File) -> io::Result<u64> {
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            &mut stat,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other("kernel did not report mount identity"));
    }
    Ok(stat.stx_mnt_id)
}

pub fn lock_recovery_directory(dir: &File) -> io::Result<File> {
    let file = open_at(
        dir.as_raw_fd(),
        Path::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } < 0 {
        return Err(io::Error::other(
            "recovery directory is locked for maintenance or locking is unavailable",
        ));
    }
    Ok(file)
}

pub fn plain_inode_flags(file: &File) -> bool {
    const EXTENTS: libc::c_int = 0x0008_0000;
    const HAS_ATTR: u32 = 0x8000_0000;
    #[repr(C)]
    #[derive(Default)]
    struct FsXattr {
        flags: u32,
        extent_size: u32,
        extent_count: u32,
        project_id: u32,
        cow_extent_size: u32,
        padding: [u8; 8],
    }
    const FSGETXATTR: libc::Ioctl = libc::_IOR::<FsXattr>('X' as u32, 31);
    let fd = file.as_raw_fd();
    let mut flags: libc::c_int = 0;
    // Extent layout and the presence of xattrs are filesystem bookkeeping.
    // Reject user-settable flags, allocation hints and non-default project IDs.
    if unsafe { libc::ioctl(fd, libc::FS_IOC_GETFLAGS, &mut flags) } < 0 || flags & !EXTENTS != 0 {
        return false;
    }
    let mut fsx = FsXattr::default();
    (unsafe { libc::ioctl(fd, FSGETXATTR, &mut fsx) }) == 0
        && fsx.flags & !HAS_ATTR == 0
        && fsx.extent_size == 0
        && fsx.project_id == 0
        && fsx.cow_extent_size == 0
}

pub fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub fn name(path: &Path) -> &Path {
    Path::new(path.file_name().expect("item always has a filename"))
}

pub fn open_entry(dir: &File, name: &Path) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_PATH,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )
}

pub fn open_leaf(dir: &File, name: &Path) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_PATH | libc::O_NOFOLLOW,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )
}

// A directory cookie lets the scan release its descriptors while visiting deep children.
pub struct Entries(*mut libc::DIR);

impl Entries {
    pub fn open(dir: &File, offset: libc::c_long) -> io::Result<Self> {
        let open = |flags| open_at(dir.as_raw_fd(), Path::new("."), flags, NO_XDEV | BENEATH);
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let file = open(flags | libc::O_NOATIME).or_else(|e| {
            if e.raw_os_error() == Some(libc::EPERM) {
                open(flags)
            } else {
                Err(e)
            }
        })?;
        let stream = unsafe { libc::fdopendir(file.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(file);
        if offset != 0 {
            unsafe { libc::seekdir(stream, offset) };
        }
        Ok(Self(stream))
    }

    pub fn next(&mut self) -> io::Result<Option<OsString>> {
        loop {
            let name = unsafe {
                *libc::__errno_location() = 0;
                let entry = libc::readdir(self.0);
                if entry.is_null() {
                    let e = io::Error::last_os_error();
                    return if e.raw_os_error() == Some(0) {
                        Ok(None)
                    } else {
                        Err(e)
                    };
                }
                CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes()
            };
            if name != b"." && name != b".." {
                return Ok(Some(OsString::from_vec(name.to_vec())));
            }
        }
    }

    pub fn offset(&self) -> io::Result<libc::c_long> {
        let offset = unsafe { libc::telldir(self.0) };
        if offset == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(offset)
        }
    }
}

impl Drop for Entries {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

pub fn open_regular(parent: &File, name: &Path, write: bool) -> io::Result<File> {
    let access = if write { libc::O_RDWR } else { libc::O_RDONLY };
    let file = open_at(
        parent.as_raw_fd(),
        name,
        access | libc::O_NOATIME | libc::O_NONBLOCK,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

pub fn download_lock(parent: &File, name: &Path) -> io::Result<File> {
    let file = open_at(
        parent.as_raw_fd(),
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0
    {
        return Err(io::Error::other("Hub download lock active or unavailable"));
    }
    Ok(file)
}

pub fn bytes(file: &File, cap: u64) -> io::Result<Vec<u8>> {
    let before = file.metadata()?;
    if before.len() > cap {
        return Err(io::Error::other("file exceeds proof size limit"));
    }
    let mut buffer = Vec::new();
    file.take(cap + 1).read_to_end(&mut buffer)?;
    if buffer.len() as u64 != before.len() || !same_snapshot(&before, &file.metadata()?, true) {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(buffer)
}

pub fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

pub fn same_snapshot(a: &Metadata, b: &Metadata, ctime: bool) -> bool {
    same_inode(a, b)
        && a.atime() == b.atime()
        && a.atime_nsec() == b.atime_nsec()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && (!ctime || (a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()))
        && a.len() == b.len()
        && a.mode() == b.mode()
        && a.nlink() == b.nlink()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
}

pub fn ordinary(meta: &Metadata, file: &File) -> bool {
    let attrs = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    allocated(meta) > 0
        && meta.nlink() == 1
        && matches!(meta.mode() & 0o7777, 0o644 | 0o600)
        && attrs == 0
}

pub fn ignore_lease_signal() {
    // A competing open requests a break with SIGIO. F_GETLEASE detects it.
    unsafe { libc::signal(libc::SIGIO, libc::SIG_IGN) };
}

pub struct Lease<'a> {
    file: &'a File,
    kind: libc::c_int,
}

impl<'a> Lease<'a> {
    pub fn acquire(file: &'a File, write: bool) -> io::Result<Self> {
        let kind = if write { libc::F_WRLCK } else { libc::F_RDLCK };
        if unsafe { libc::fcntl(file.as_raw_fd(), F_SETLEASE, kind) } < 0 {
            return Err(io::Error::other(format!(
                "active or lease unavailable ({})",
                io::Error::last_os_error()
            )));
        }
        Ok(Self { file, kind })
    }

    pub fn allow_readers(&mut self) -> io::Result<()> {
        if !self.intact()
            || unsafe { libc::fcntl(self.file.as_raw_fd(), F_SETLEASE, libc::F_RDLCK) } < 0
        {
            return Err(io::Error::other(
                "file activity changed during lease downgrade",
            ));
        }
        self.kind = libc::F_RDLCK;
        Ok(())
    }

    pub fn intact(&self) -> bool {
        (unsafe { libc::fcntl(self.file.as_raw_fd(), F_GETLEASE) }) == self.kind
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        unsafe { libc::fcntl(self.file.as_raw_fd(), F_SETLEASE, libc::F_UNLCK) };
    }
}

fn rename(from: &File, old: &Path, to: &File, new: &Path) -> io::Result<()> {
    let old = CString::new(old.as_os_str().as_bytes())?;
    let new = CString::new(new.as_os_str().as_bytes())?;
    if unsafe {
        libc::renameat2(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn evict(
    root: &Root,
    item: &Item,
    parent: &File,
    before: &Metadata,
    min_free: u64,
    intact: impl Fn() -> bool,
) -> io::Result<()> {
    let filename = name(&item.path);
    let unchanged = || {
        Ok::<bool, io::Error>(
            intact()
                && !pinned(&item.path)
                && root.free()? < min_free
                && root.still_at(&item.path, parent)?,
        )
    };
    if !unchanged()?
        || !same_snapshot(
            before,
            &fs::symlink_metadata(fd_path(parent).join(filename))?,
            true,
        )
    {
        return Err(io::Error::other(
            "item, activity, pin, location or pressure changed",
        ));
    }

    let dir = tempfile::Builder::new()
        .prefix(".fsgc-quarantine-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(fd_path(parent))?;
    let quarantine = open_at(
        parent.as_raw_fd(),
        name(dir.path()),
        libc::O_PATH | libc::O_DIRECTORY,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )?;
    // From here cleanup must never recursively remove a substituted entry.
    let quarantine_name = name(&dir.keep()).to_owned();
    let staged = Path::new("item");
    let staged_proc = fd_path(&quarantine).join(staged);
    let cleanup = || {
        let _ = fs::remove_dir(fd_path(parent).join(&quarantine_name));
    };
    if let Err(e) = rename(parent, filename, &quarantine, staged) {
        cleanup();
        return Err(e);
    }
    let result = (|| {
        if unchanged()?
            && same_snapshot(before, &fs::symlink_metadata(&staged_proc)?, false)
            && intact()
        {
            fs::remove_file(&staged_proc)
        } else {
            Err(io::Error::other("item changed after staging"))
        }
    })();
    if let Err(error) = result {
        if let Err(restore) = rename(&quarantine, staged, parent, filename) {
            return Err(io::Error::other(format!(
                "{error}; restore failed ({restore}); retained staged entry in {:?} beside item",
                quarantine_name.join(staged)
            )));
        }
        cleanup();
        return Err(error);
    }
    cleanup();
    Ok(())
}
