use crate::{
    discovery::Item,
    files::{self, Lease, Root},
};
use std::{
    cell::Cell,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

pub struct Space {
    pub blocks: u64,
    pub available: u64,
    pub unit: u64,
}
impl Space {
    pub fn bytes(&self) -> u128 {
        u128::from(self.available) * u128::from(self.unit)
    }
}

pub struct Attempt<'a> {
    pub audit: &'a File,
    pub path: &'a Path,
    pub estimated: u64,
    pub fatal: Cell<bool>,
    pub committed: Cell<bool>,
}
impl Attempt<'_> {
    pub fn begin(&self, recipe: &str) -> io::Result<()> {
        self.record(format_args!(
            "intent path={:?} allocated={} {recipe}",
            self.path, self.estimated
        ))?;
        Ok(())
    }
    pub fn record(&self, line: std::fmt::Arguments<'_>) -> io::Result<()> {
        let mut f = self.audit;
        writeln!(f, "{line}")?;
        f.sync_all()
    }
}

pub fn remove_copy(root: &Root, item: &Item, attempt: &Attempt<'_>) -> io::Result<()> {
    let keeper = item
        .keeper
        .as_ref()
        .ok_or_else(|| io::Error::other("no local copy"))?;
    let parent = root.parent(&item.path)?;
    let dir = parent.metadata()?;
    if dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o022 != 0 {
        return Err(io::Error::other("download directory has other writers"));
    }
    let file = files::open_regular(&parent, files::name(&item.path), true)?;
    let kept = files::open_regular(&parent, files::name(keeper), false)?;
    let before = file.metadata()?;
    let other = kept.metadata()?;
    if !files::same_snapshot(&item.meta, &before, true)
        || !root.records_access()?
        || !files::ordinary(&before, &file)
        || !files::ordinary(&other, &kept)
        || before.uid() != unsafe { libc::geteuid() }
        || before.uid() != other.uid()
        || before.gid() != other.gid()
        || before.mode() != other.mode()
        || files::same_inode(&before, &other)
        || before.len() != other.len()
        || item.days < 30
    {
        return Err(io::Error::other(
            "activity, identity or metadata prevents removal",
        ));
    }
    let writing = Lease::acquire(&file, true)?;
    let reading = Lease::acquire(&kept, false)?;
    let intact = || {
        writing.intact()
            && reading.intact()
            && root
                .entry(keeper)
                .and_then(|f| f.metadata())
                .is_ok_and(|m| files::same_snapshot(&other, &m, true))
    };
    let (mut a, mut b) = (&file, &kept);
    let (mut x, mut y) = ([0; 65536], [0; 65536]);
    let mut left = before.len();
    while left > 0 {
        let n = left.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Err(io::Error::other("contents differ"));
        }
        left -= n as u64;
    }
    if !intact() {
        return Err(io::Error::other("file changed during comparison"));
    }
    let recipe = format!(
        "copy from {keeper:?} mode={:o} mtime={}.{} atime={}.{}",
        before.mode() & 0o7777,
        before.mtime(),
        before.mtime_nsec(),
        before.atime(),
        before.atime_nsec()
    );
    files::evict(root, item, &parent, &before, attempt, &recipe, intact)
}
