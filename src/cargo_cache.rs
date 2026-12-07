use crate::{
    discovery::Item,
    files::{self, Root},
};
use std::{fs::File, io, os::fd::AsRawFd, path::Path};

pub const DEPS: &str = "Cargo dependency cache";
pub const INCREMENTAL: &str = "Cargo incremental cache";

pub fn kind(root: &Root, dir: &Path) -> Option<&'static str> {
    let kind = match dir.file_name()?.to_str()? {
        "deps" => DEPS,
        "incremental" => INCREMENTAL,
        _ => return None,
    };
    let profile = dir.parent()?;
    let target = profile.parent()?;
    let target_fd = root.entry(target).ok()?;
    let tag = files::open_regular(&target_fd, Path::new("CACHEDIR.TAG"), false).ok()?;
    if !files::bytes(&tag, 4096).ok()?.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.")
        || !root.entry(&profile.join(".fingerprint")).ok()?.metadata().ok()?.is_dir()
        || !root.entry(&profile.join(".cargo-lock")).ok()?.metadata().ok()?.is_file() {
        return None;
    }
    Some(kind)
}

pub fn candidate(item: &Item) -> bool {
    matches!(item.kind, DEPS | INCREMENTAL) && item.days > 0 && item.blocks > 0
}

pub fn staged_rmeta(path: &Path) -> bool {
    path.components().count() == 2
        && path.ends_with("full.rmeta")
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("rmeta"))
            .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub fn generated(kind: &str, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if kind == DEPS {
        if staged_rmeta(path) {
            return true;
        }
        let stem = name.split('.').next().unwrap_or("");
        return path.components().count() == 1
            && stem.rsplit_once('-').is_some_and(|(prefix, hash)| {
                !prefix.is_empty()
                    && hash.len() == 16
                    && hash.bytes().all(|c| c.is_ascii_hexdigit())
            })
            && matches!(
                name.strip_prefix(stem),
                Some("" | ".d" | ".rlib" | ".rmeta" | ".so")
            );
    }
    if kind != INCREMENTAL {
        return false;
    }
    let n = path.components().count();
    (n == 2 && name.starts_with("s-") && name.ends_with(".lock"))
        || (n == 3
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|p| p.as_encoded_bytes().starts_with(b"s-"))
            && (matches!(
                name,
                "dep-graph.bin" | "query-cache.bin" | "work-products.bin"
            ) || name
                .strip_suffix(".o")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric()))))
}

pub fn lock_profile(profile: &File) -> io::Result<Vec<File>> {
    let mut locks = Vec::new();
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let f = match files::open_regular(profile, Path::new(name), false) {
            Err(e) if name != ".cargo-lock" && e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::other("Cargo profile is busy"));
        }
        locks.push(f);
    }
    Ok(locks)
}
