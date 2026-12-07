use crate::{
    discovery::Item,
    files::{self, Root},
};
use std::{fs::File, io, os::fd::AsRawFd, path::Path};

pub const UV: &str = "uv registry metadata";
pub const MYPY: &str = "mypy type-checker cache";
const TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
fn numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}
pub fn kind(root: &Root, dir: &Path) -> Option<&'static str> {
    let name = dir.file_name()?.to_str()?;
    let is_uv = name.strip_prefix("simple-v").is_some_and(numeric);
    if !is_uv && !name.strip_prefix("3.").is_some_and(numeric) {
        return None;
    }
    let parent = dir.parent()?;
    let fd = root.entry(parent).ok()?;
    let marker = files::open_regular(&fd, Path::new("CACHEDIR.TAG"), false).ok()?;
    let bytes = files::bytes(&marker, 4096).ok()?;
    let mut lines = bytes.split(|b| *b == b'\n');
    if lines.next() != Some(TAG) {
        return None;
    }
    if is_uv {
        let archive = root.entry(&parent.join("archive-v0")).ok()?;
        if !archive.metadata().ok()?.is_dir()
            || !root
                .entry(&parent.join(".lock"))
                .ok()?
                .metadata()
                .ok()?
                .is_file()
        {
            return None;
        }
        Some(UV)
    } else {
        (lines.next()
            == Some(
                b"# This file is a cache directory tag automatically created by mypy.".as_slice(),
            ))
        .then_some(MYPY)
    }
}
pub fn candidate(item: &Item) -> bool {
    matches!(item.kind, UV | MYPY) && item.days > 0 && item.blocks > 0
}
pub fn generated(kind: &str, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    match kind {
        UV => {
            path.starts_with("pypi")
                && path.components().count() == 2
                && name.strip_suffix(".rkyv").is_some_and(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'))
                })
        }
        MYPY => {
            name.ends_with(".data.json")
                || name.ends_with(".meta.json")
                || path == Path::new("@plugins_snapshot.json")
        }
        _ => false,
    }
}
pub fn locks(kind: &str, parent: &File) -> io::Result<Vec<File>> {
    if kind != UV {
        return Ok(Vec::new());
    }
    let lock = files::open_regular(parent, Path::new(".lock"), false)?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("uv cache lock is busy"));
    }
    Ok(vec![lock])
}
