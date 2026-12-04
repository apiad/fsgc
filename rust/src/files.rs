use crate::discovery::{Item, allocated, pinned};
use std::ffi::{CStr, CString, OsString};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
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

pub fn open_hints(path: &Path) -> io::Result<File> {
    // Nonblocking open prevents a FIFO from stalling discovery.
    let file = open_at(
        libc::AT_FDCWD,
        path,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOATIME,
        NO_SYMLINKS,
    )?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("hints must be a regular file"));
    }
    Ok(file)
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

    pub fn open_no_symlinks(path: &Path) -> io::Result<Self> {
        let mut root = Self::open(std::path::absolute(path)?)?;
        root.path = fs::read_link(fd_path(&root.file))?;
        Ok(root)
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
                && mount_id(&reopened.file)? == mount_id(&self.file)?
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

    pub fn space(&self) -> io::Result<crate::executor::Space> {
        let stat = self.stat()?;
        if stat.f_blocks == 0 || stat.f_frsize == 0 || stat.f_bavail > stat.f_blocks {
            return Err(io::Error::other("invalid filesystem capacity"));
        }
        Ok(crate::executor::Space {
            available: stat.f_bavail,
            total: stat.f_blocks,
            unit: stat.f_frsize,
        })
    }

    pub fn lock_volume(&self) -> io::Result<File> {
        let tmp = Root::open(PathBuf::from("/tmp"))?.file;
        let meta = tmp.metadata()?;
        if meta.uid() != 0 || meta.mode() & libc::S_ISVTX == 0 {
            return Err(io::Error::other("/tmp must be root-owned and sticky"));
        }
        let uid = unsafe { libc::geteuid() };
        let name = format!("fsgc-{uid}");
        let directory = fd_path(&tmp).join(&name);
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let dir = open_at(
            tmp.as_raw_fd(),
            Path::new(&name),
            libc::O_RDONLY | libc::O_DIRECTORY,
            NO_SYMLINKS | BENEATH | NO_XDEV,
        )?;
        let meta = dir.metadata()?;
        if meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
            return Err(io::Error::other("unsafe fsgc state directory"));
        }
        let name = format!("volume-{}.log", self.file.metadata()?.dev());
        let file = open_at(
            dir.as_raw_fd(),
            Path::new(&name),
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NONBLOCK,
            NO_SYMLINKS | BENEATH | NO_XDEV,
        )?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != uid
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
        {
            return Err(io::Error::other("unsafe volume audit file"));
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } < 0 {
            return Err(io::Error::last_os_error());
        }
        dir.sync_all()?;
        Ok(file)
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

pub fn open_directory(dir: &File) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        Path::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOATIME,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )
}

// A directory cookie lets the scan release its descriptors while visiting deep children.
pub struct Entries(*mut libc::DIR);

impl Entries {
    pub fn open(dir: &File, offset: libc::c_long) -> io::Result<Self> {
        let file = open_directory(dir)?;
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
        && plain_inode_flags(file)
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

pub const QUARANTINE: &str = ".fsgc-quarantine-";
pub const CLEANUP_RECIPE: &str = ".fsgc-cleanup-recipe-";

pub fn recovery_name(name: &std::ffi::OsStr) -> bool {
    name.as_bytes().starts_with(QUARANTINE.as_bytes())
        || name.as_bytes().starts_with(CLEANUP_RECIPE.as_bytes())
}

const STAGED: &str = "item";

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    birth: (i64, u32),
    uid: u32,
}

impl Identity {
    fn read(file: &File) -> io::Result<Self> {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_BTIME,
                &mut stat,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        if stat.stx_mask & libc::STATX_BTIME == 0 {
            return Err(io::Error::other(
                "filesystem does not expose durable birth identity",
            ));
        }
        let meta = file.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            uid: meta.uid(),
            birth: (stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec),
        })
    }

    fn matches(&self, file: &File) -> bool {
        Self::read(file).is_ok_and(|got| &got == self)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Intent {
    parent: Identity,
    directory: Identity,
    item: Identity,
    name: Vec<u8>,
    git_registration: Option<(Vec<u8>, Identity)>,
    file_snapshot: Option<(u64, u64, u32, i64, i64)>,
    recipe: String,
}

pub fn sync_directory(dir: &File) -> io::Result<()> {
    open_at(
        dir.as_raw_fd(),
        Path::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY,
        NO_XDEV | NO_SYMLINKS | BENEATH,
    )?
    .sync_all()
}

pub struct Quarantine<'a> {
    parent: &'a File,
    dir: File,
    name: OsString,
}

impl<'a> Quarantine<'a> {
    pub fn create(
        parent: &'a File,
        filename: &Path,
        registration: Option<(&Path, &File)>,
        recipe: &str,
    ) -> io::Result<Self> {
        use std::io::Write;
        let parent_meta = parent.metadata()?;
        if parent_meta.uid() != unsafe { libc::geteuid() } || parent_meta.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "eviction parent must be owned by the invoking user and protected from other writers",
            ));
        }
        let entry = open_entry(parent, filename)?;
        let item = Identity::read(&entry)?;
        let file_snapshot = if registration.is_none() {
            Some(recovery_snapshot(&entry.metadata()?))
        } else {
            None
        };
        let parent_id = Identity::read(parent)?;
        if item.uid != unsafe { libc::geteuid() } {
            return Err(io::Error::other("eviction item is owned by another user"));
        }
        let temp = tempfile::Builder::new()
            .prefix(QUARANTINE)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(fd_path(parent))?
            .keep();
        let name = name(&temp).as_os_str().to_owned();
        let dir = open_entry(parent, Path::new(&name))?;
        let directory = Identity::read(&dir)?;
        let metadata = dir.metadata()?;
        if !metadata.is_dir() || metadata.uid() != item.uid || metadata.mode() & 0o7777 != 0o700 {
            return Err(io::Error::other(
                "quarantine directory changed during creation",
            ));
        }
        let intent = Intent {
            parent: parent_id,
            directory,
            item,
            name: filename.as_os_str().as_bytes().to_vec(),
            git_registration: registration
                .map(|(p, file)| {
                    Ok::<_, io::Error>((p.as_os_str().as_bytes().to_vec(), Identity::read(file)?))
                })
                .transpose()?,
            file_snapshot,
            recipe: recipe.into(),
        };
        let record = serde_yaml::to_string(&intent).map_err(io::Error::other)?;
        let mut journal = open_at(
            dir.as_raw_fd(),
            Path::new("intent"),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            NO_XDEV | NO_SYMLINKS | BENEATH,
        )?;
        journal.write_all(record.as_bytes())?;
        journal.sync_all()?;
        sync_directory(&dir)?;
        sync_directory(parent)?;
        Ok(Self { parent, dir, name })
    }

    pub fn authorize(&self) -> io::Result<()> {
        rename(
            &self.dir,
            Path::new("intent"),
            &self.dir,
            Path::new("authorized"),
        )?;
        sync_directory(&self.dir)
    }

    pub fn still_at(&self) -> io::Result<bool> {
        Ok(same_inode(
            &open_entry(self.parent, Path::new(&self.name))?.metadata()?,
            &self.dir.metadata()?,
        ))
    }

    pub fn close(self) -> io::Result<()> {
        use std::io::Write;
        if !self.still_at()? {
            return Err(io::Error::other("quarantine path was substituted"));
        }
        let path = Path::new(&self.name);
        let (record, journal) = quarantine_record(&self.dir)?;
        quarantine_contents(&self.dir, record, false)?;
        let snapshot = journal.metadata()?;
        let data = bytes(&journal, 32 * 1024)?;
        // rmdir and unlink cannot be atomic. Keep an independently durable
        // sibling copy before removing the recognized journal.
        let mut backup = tempfile::Builder::new()
            .prefix(CLEANUP_RECIPE)
            .tempfile_in(fd_path(self.parent))?;
        backup.write_all(&data)?;
        backup.as_file().sync_all()?;
        let (_, receipt) = backup.keep().map_err(|error| error.error)?;
        sync_directory(self.parent)?;
        if !self.still_at()? {
            return Err(io::Error::other(
                "quarantine path was substituted; recipe retained",
            ));
        }
        quarantine_contents(&self.dir, record, false)?;
        if !same_snapshot(
            &snapshot,
            &open_entry(&self.dir, Path::new(record))?.metadata()?,
            true,
        ) {
            return Err(io::Error::other(
                "quarantine record changed; recipe retained",
            ));
        }
        fs::remove_file(fd_path(&self.dir).join(record))?;
        if let Err(error) = fs::remove_dir(fd_path(self.parent).join(path)) {
            if self.still_at().unwrap_or(false)
                && rename(self.parent, name(&receipt), &self.dir, Path::new(record)).is_ok()
            {
                sync_directory(&self.dir)?;
                sync_directory(self.parent)?;
            }
            return Err(error);
        }
        sync_directory(self.parent)?;
        fs::remove_file(receipt)?;
        sync_directory(self.parent)
    }

    fn restore(&self, filename: &Path) -> io::Result<()> {
        if !self.still_at()? {
            return Err(io::Error::other("quarantine path was substituted"));
        }
        rename(&self.dir, Path::new(STAGED), self.parent, filename)?;
        sync_directory(self.parent)?;
        sync_directory(&self.dir)
    }
}

fn recovery_snapshot(meta: &Metadata) -> (u64, u64, u32, i64, i64) {
    (
        meta.len(),
        meta.nlink(),
        meta.mode(),
        meta.mtime(),
        meta.mtime_nsec(),
    )
}

fn missing(entry: &io::Result<File>) -> bool {
    entry
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn quarantine_record(dir: &File) -> io::Result<(&'static str, File)> {
    let intent = open_regular(dir, Path::new("intent"), false);
    let authorized = open_regular(dir, Path::new("authorized"), false);
    match (intent, authorized) {
        (Ok(file), other) if missing(&other) => Ok(("intent", file)),
        (other, Ok(file)) if missing(&other) => Ok(("authorized", file)),
        _ => Err(io::Error::other(
            "missing or ambiguous durable quarantine record",
        )),
    }
}

fn quarantine_contents(dir: &File, record: &str, allow_staged: bool) -> io::Result<()> {
    let mut entries = Entries::open(dir, 0)?;
    while let Some(entry) = entries.next()? {
        if entry != record && (!allow_staged || entry != STAGED) {
            return Err(io::Error::other(
                "unexpected quarantine contents; journal retained",
            ));
        }
    }
    Ok(())
}

pub fn recover(root: &Root, path: &Path) -> io::Result<&'static str> {
    let parent = root.parent(path)?;
    let dir = open_entry(&parent, name(path))?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
        return Err(io::Error::other("untrusted quarantine directory"));
    }
    let (record, journal) = quarantine_record(&dir)?;
    let authorized = record == "authorized";
    let journal_meta = journal.metadata()?;
    if journal_meta.uid() != meta.uid()
        || journal_meta.nlink() != 1
        || journal_meta.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::other("untrusted quarantine intent"));
    }
    let intent: Intent = serde_yaml::from_slice(&bytes(&journal, 32 * 1024)?).map_err(|error| {
        io::Error::other(format!("invalid quarantine record; preserved: {error}"))
    })?;
    // Diagnose an interrupted journal write before inspecting adjacent entries.
    quarantine_contents(&dir, record, true)?;
    let name = OsString::from_vec(intent.name);
    let filename = Path::new(&name);
    if !matches!(
        filename.components().next(),
        Some(std::path::Component::Normal(_))
    ) || filename.components().count() != 1
        || filename.as_os_str().as_bytes().contains(&b'/')
        || !intent.parent.matches(&parent)
        || !intent.directory.matches(&dir)
        || !root.still_at(path, &parent)?
    {
        return Err(io::Error::other(
            "quarantine parent or directory identity changed",
        ));
    }
    let original = open_entry(&parent, filename);
    let staged = open_entry(&dir, Path::new(STAGED));
    let matches_item = |file: &File| {
        intent.item.matches(file)
            && intent.file_snapshot.is_none_or(|snapshot| {
                file.metadata()
                    .is_ok_and(|meta| recovery_snapshot(&meta) == snapshot)
            })
    };
    let status;
    let quarantine = Quarantine {
        parent: &parent,
        dir,
        name: self::name(path).as_os_str().to_owned(),
    };
    if let Some((registration, registration_id)) = intent.git_registration {
        let registration = PathBuf::from(OsString::from_vec(registration));
        let registration = root.entry(&registration);
        if !authorized
            && original.as_ref().is_ok_and(matches_item)
            && registration
                .as_ref()
                .is_ok_and(|entry| registration_id.matches(entry))
            && missing(&staged)
        {
            status = "Git removal had no durable authorization";
        } else if authorized && missing(&original) && missing(&registration) && missing(&staged) {
            status = "Git checkout and registration absent";
        } else {
            return Err(io::Error::other(
                "interrupted Git removal; inspect checkout and registration with the recorded recipe",
            ));
        }
    } else if staged.as_ref().is_ok_and(matches_item) && missing(&original) {
        quarantine.restore(filename)?;
        status = "restored staged file";
    } else if missing(&staged) && original.as_ref().is_ok_and(matches_item) {
        status = "original file present";
    } else if authorized && missing(&staged) && missing(&original) {
        status = "both names absent; no file changed during restart";
    } else {
        return Err(io::Error::other(
            "quarantine identity or destination ambiguous; preserved",
        ));
    }
    quarantine.close()?;
    Ok(status)
}

pub fn evict(
    root: &Root,
    item: &Item,
    parent: &File,
    before: &Metadata,
    attempt: &crate::executor::Attempt<'_>,
    recipe: &str,
    intact: impl Fn() -> bool,
) -> io::Result<()> {
    let filename = name(&item.path);
    let unchanged = || {
        Ok::<bool, io::Error>(intact() && !pinned(&item.path) && root.still_at(&item.path, parent)?)
    };
    let original = fd_path(parent).join(filename);
    if !unchanged()? || !same_snapshot(before, &fs::symlink_metadata(&original)?, true) {
        return Err(io::Error::other("item, activity, pin or location changed"));
    }
    let quarantine = Quarantine::create(parent, filename, None, recipe).inspect_err(|error| {
        if error.raw_os_error() == Some(libc::ENOSPC) {
            attempt.fatal.set(true);
        }
    })?;
    let staged = fd_path(&quarantine.dir).join(STAGED);
    let result = (|| {
        if !unchanged()? || !same_snapshot(before, &fs::symlink_metadata(&original)?, true) {
            return Err(io::Error::other("item changed before staging"));
        }
        rename(parent, filename, &quarantine.dir, Path::new(STAGED))
    })();
    if let Err(error) = result {
        quarantine.close()?;
        return Err(error);
    }
    let result = (|| {
        sync_directory(parent)?;
        sync_directory(&quarantine.dir)?;
        let ready = || {
            Ok::<_, io::Error>(
                unchanged()?
                    && quarantine.still_at()?
                    && same_snapshot(
                        before,
                        &open_entry(&quarantine.dir, Path::new(STAGED))?.metadata()?,
                        false,
                    )
                    && intact(),
            )
        };
        if !ready()? {
            return Err(io::Error::other("item changed after staging"));
        }
        attempt.begin(root, recipe)?;
        quarantine.authorize()?;
        if !ready()? {
            return Err(io::Error::other("item changed after staging"));
        }
        attempt.remeasure(root)?;
        fs::remove_file(&staged)?;
        attempt.committed.set(true);
        Ok(())
    })();
    if let Err(error) = result {
        if !open_entry(&quarantine.dir, Path::new(STAGED))
            .and_then(|file| file.metadata())
            .is_ok_and(|meta| same_snapshot(before, &meta, false))
        {
            attempt.fatal.set(true);
            return Err(io::Error::other(format!(
                "{error}; staged identity changed; quarantine retained"
            )));
        }
        if !root.still_at(&item.path, parent).unwrap_or(false) {
            attempt.fatal.set(true);
            return Err(io::Error::other(format!(
                "{error}; parent identity changed; quarantine retained"
            )));
        }
        quarantine
            .restore(filename)
            .and_then(|()| quarantine.close())
            .inspect_err(|_| attempt.fatal.set(true))?;
        return Err(error);
    }
    sync_directory(&quarantine.dir)
        .and_then(|()| quarantine.close())
        .inspect_err(|_| attempt.fatal.set(true))
}
