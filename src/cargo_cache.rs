use crate::{
    discovery::Item,
    files::{self, Root},
};
use std::{
    collections::BTreeSet,
    fs::File,
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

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
    let marker = match files::open_regular(&target_fd, Path::new("CACHEDIR.TAG"), false) {
        Ok(f) => files::bytes(&f,4096).ok()?.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo."),
        Err(e) if e.kind()==io::ErrorKind::NotFound => compiler_identity(&target_fd) && fingerprint(root, profile),
        Err(_) => false,
    };
    if !marker
        || !root
            .entry(&profile.join(".fingerprint"))
            .ok()?
            .metadata()
            .ok()?
            .is_dir()
        || !root
            .entry(&profile.join(".cargo-lock"))
            .ok()?
            .metadata()
            .ok()?
            .is_file()
    {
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

fn compiler_identity(target: &File) -> bool {
    let get = || {
        let f = files::open_regular(target, Path::new(".rustc_info.json"), false).ok()?;
        let data: serde_json::Value =
            serde_json::from_slice(&files::bytes(&f, 256 << 10).ok()?).ok()?;
        data["rustc_fingerprint"].as_u64()?;
        Some(data["outputs"].as_object()?.values().any(|o| {
            o["success"].as_bool() == Some(true)
                && o["stdout"].as_str().is_some_and(|s| {
                    s.starts_with("rustc ") && s.contains("\nhost: ") && s.contains("\nrelease: ")
                })
        }))
    };
    get() == Some(true)
}

fn fingerprint(root: &Root, profile: &Path) -> bool {
    let inspect = || -> io::Result<bool> {
        let dir = root.entry(&profile.join(".fingerprint"))?;
        let mut crates = files::Entries::open(&dir)?;
        while let Some(name) = crates.next()? {
            let Some((_, hash)) = name.to_str().and_then(|n| n.rsplit_once('-')) else {
                continue;
            };
            if hash.len() != 16 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let entry = files::open_entry(&dir, Path::new(&name))?;
            let mut list = files::Entries::open(&entry)?;
            while let Some(n) = list.next()? {
                if !n
                    .to_str()
                    .is_some_and(|s| s.starts_with("lib-") && s.ends_with(".json"))
                {
                    continue;
                }
                let f = files::open_regular(&entry, Path::new(&n), false)?;
                let record: serde_json::Value =
                    serde_json::from_slice(&files::bytes(&f, 256 << 10)?)?;
                if record["rustc"].is_u64()
                    && record["target"].is_u64()
                    && record["deps"].is_array()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    inspect().unwrap_or(false)
}

pub fn has_compiler_profile(root: &Root, target: &Path) -> bool {
    root.entry(target).is_ok_and(|f| compiler_identity(&f))
        && ["debug", "release"].iter().any(|p| {
            root.entry(&target.join(p).join(".cargo-lock")).is_ok()
                && fingerprint(root, &target.join(p))
        })
}

// rustc also writes an unhashed dep-info file for a cdylib. Include the
// pair only when its output is already the very same file in the profile.
pub fn shared_outputs(env: &Root, profile: &File) -> io::Result<BTreeSet<PathBuf>> {
    let dir = env.directory()?;
    let mut list = files::Entries::open(&dir)?;
    let mut outputs = BTreeSet::new();
    while let Some(name) = list.next()? {
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".d")) else {
            continue;
        };
        if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let lib = PathBuf::from(format!("lib{stem}.so"));
        let Ok(peer) = files::open_regular(profile, &lib, false) else {
            continue;
        };
        let Ok(local) = files::open_regular(&dir, &lib, false) else {
            continue;
        };
        if !files::same_inode(&local.metadata()?, &peer.metadata()?) {
            continue;
        }
        let info = Path::new(&name);
        let f = files::open_regular(&dir, info, false)?;
        let bytes = files::bytes(&f, 4 << 20)?;
        let targets: BTreeSet<_> = bytes
            .split(|b| *b == b'\n')
            .filter_map(|line| line.windows(2).position(|w| w == b": ").map(|i| &line[..i]))
            .collect();
        if [info, &lib]
            .iter()
            .all(|p| targets.contains(env.path.join(p).as_os_str().as_encoded_bytes()))
        {
            outputs.insert(info.to_owned());
            outputs.insert(lib);
        }
    }
    Ok(outputs)
}
