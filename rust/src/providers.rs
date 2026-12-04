use crate::discovery::{Item, Kind, allocated, pinned};
use crate::files::{self, Lease, Root};
use sha2::{Digest, Sha256};
use std::fs::Metadata;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

const PY_LIMIT: u64 = 2 * 1024 * 1024;
const CRATE_LIMIT: u64 = 16 * 1024 * 1024;

const RECOMPILE: &str = r#"
import importlib.util
import marshal
import struct
import sys

filename, cache_filename, mtime = sys.argv[1:]
if sys.implementation.name != "cpython":
    sys.exit(1)
cache_stem = importlib.util.cache_from_source(filename, optimization="")
options = {cache_stem: 0}
for optimization in (1, 2):
    options[importlib.util.cache_from_source(filename, optimization=optimization)] = optimization
optimize = options.get(cache_filename)
blob = sys.stdin.buffer.read()
size = int.from_bytes(blob[:4], "little")
cached, source = blob[4:4+size], blob[4+size:]
if optimize is None or cached[:4] != importlib.util.MAGIC_NUMBER or len(cached) < 16:
    sys.exit(1)
flags = int.from_bytes(cached[4:8], "little")
header = importlib.util.MAGIC_NUMBER + struct.pack("<I", flags)
if flags == 0:
    header += struct.pack("<II", int(mtime) & 0xFFFFFFFF, len(source))
elif flags in (1, 3):
    header += importlib.util.source_hash(source)
else:
    sys.exit(1)
code = compile(source, filename, "exec", dont_inherit=True, optimize=optimize)
sys.stdout.buffer.write(header + marshal.dumps(code))
"#;

fn bytecode(
    path: &Path,
    cached: &[u8],
    source: &[u8],
    meta: &Metadata,
    filename: &Path,
) -> io::Result<()> {
    if cached.len() < 16 || !matches!(&cached[4..8], [0 | 1 | 3, 0, 0, 0]) {
        return Err(io::Error::other("unsupported bytecode header"));
    }
    let mut child = Command::new("/usr/bin/timeout")
        .env_clear()
        .current_dir("/")
        .args([
            "-k",
            "1",
            "4",
            "/usr/bin/python3",
            "-I",
            "-S",
            "-B",
            "-c",
            RECOMPILE,
        ])
        .arg(filename)
        .arg(path)
        .arg(meta.mtime().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let write = (|| {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&(cached.len() as u32).to_le_bytes())?;
        stdin.write_all(cached)?;
        stdin.write_all(source)
    })();
    let output = child.wait_with_output()?;
    if write.is_ok() && output.status.success() && output.stdout == cached {
        Ok(())
    } else {
        Err(io::Error::other(
            "system CPython did not reproduce exact bytes from adjacent source",
        ))
    }
}

fn source_name(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?.strip_suffix(".pyc")?;
    let name = name
        .strip_suffix(".opt-1")
        .or_else(|| name.strip_suffix(".opt-2"))
        .unwrap_or(name);
    let (module, _) = name.rsplit_once(".cpython-")?;
    if module.is_empty() {
        return None;
    }
    Some(path.parent()?.parent()?.join(format!("{module}.py")))
}

fn crate_download(name: &str, version: &str, budget: &mut usize) -> io::Result<Vec<u8>> {
    if *budget == 0 {
        return Err(io::Error::other(
            "public probe budget exhausted or disabled",
        ));
    }
    *budget -= 1;
    let url = format!("https://static.crates.io/crates/{name}/{name}-{version}.crate");
    let output = Command::new("/usr/bin/curl")
        .env_clear()
        .current_dir("/")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--proto",
            "=https",
            "--connect-timeout",
            "3",
            "--max-time",
            "8",
            "--max-filesize",
        ])
        .arg(CRATE_LIMIT.to_string())
        .args(["--write-out", "%{http_code}", "--", &url])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() || !output.stdout.ends_with(b"200") {
        return Err(io::Error::other("public crates.io archive unavailable"));
    }
    let mut bytes = output.stdout;
    bytes.truncate(bytes.len() - 3);
    Ok(bytes)
}

pub struct Proof {
    pub bytes: u64,
    pub detail: String,
}

pub fn inspect(
    root: &Root,
    item: &Item,
    now: i64,
    budget: &mut usize,
    evict_at: Option<u64>,
) -> io::Result<Proof> {
    item.eligibility(now).map_err(io::Error::other)?;
    if !root.records_access()? {
        return Err(io::Error::other("use recency unknown (noatime mount)"));
    }
    if pinned(&item.path) {
        return Err(io::Error::other("ancestor pin or inaccessible pin state"));
    }

    let parent = root.parent(&item.path)?;
    let file = files::open_regular(&parent, files::name(&item.path), evict_at.is_some())?;
    let meta = file.metadata()?;
    if !files::ordinary(&meta, &file) {
        return Err(io::Error::other(
            "shared or zero blocks, extended attributes, or nonstandard permissions",
        ));
    }
    if meta.ino() != item.inode
        || (meta.ctime(), meta.ctime_nsec()) != item.change
        || meta.atime() != item.atime
        || meta.mtime() != item.mtime
    {
        return Err(io::Error::other("use or modification changed during scan"));
    }
    let local = matches!(item.kind, Kind::Bytecode);
    let cached = files::bytes(&file, if local { PY_LIMIT } else { CRATE_LIMIT })?;
    let remote = match &item.kind {
        Kind::Crate { name, version } => Some(crate_download(name, version, budget)?),
        _ => None,
    };
    // Hold leases only through local verification and the short commit phase, outside network I/O.
    let lease = evict_at.map(|_| Lease::acquire(&file, true)).transpose()?;
    let stable = || lease.as_ref().is_none_or(Lease::intact) && files::ordinary(&meta, &file);
    if !files::same_snapshot(&meta, &file.metadata()?, true) {
        return Err(io::Error::other("cache file changed before proof"));
    }

    let digest = format!("{:x}", Sha256::digest(&cached));
    let detail = match &item.kind {
        Kind::Bytecode => {
            let uid = unsafe { libc::geteuid() };
            if meta.uid() != uid {
                return Err(io::Error::other("bytecode is owned by another user"));
            }
            let path = source_name(&item.path)
                .ok_or_else(|| io::Error::other("unknown CPython cache tag"))?;
            let dir = root.parent(&path)?;
            let source = files::open_regular(&dir, files::name(&path), false)?;
            let source_meta = source.metadata()?;
            if source_meta.uid() != uid {
                return Err(io::Error::other("source is owned by another user"));
            }
            let source_lease = evict_at
                .map(|_| Lease::acquire(&source, false))
                .transpose()?;
            bytecode(
                &item.path,
                &cached,
                &files::bytes(&source, PY_LIMIT)?,
                &source_meta,
                &path,
            )?;
            let source_intact = || {
                source_lease.as_ref().is_none_or(Lease::intact)
                    && root.still_at(&path, &dir).unwrap_or(false)
                    && root
                        .entry(&path)
                        .and_then(|entry| entry.metadata())
                        .is_ok_and(|new| files::same_snapshot(&source_meta, &new, true))
            };
            if !source_intact() {
                return Err(io::Error::other("source changed during verification"));
            }
            if let Some(min_free) = evict_at {
                files::evict(root, item, &parent, &meta, min_free, || {
                    stable() && source_intact()
                })?;
            }
            let invalidation = match cached[4] {
                0 => "TIMESTAMP",
                1 => "UNCHECKED_HASH",
                3 => "CHECKED_HASH",
                _ => unreachable!("recompiled header was verified"),
            };
            let optimize = if item
                .path
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(b".opt-1.pyc")
            {
                1
            } else if item
                .path
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(b".opt-2.pyc")
            {
                2
            } else {
                0
            };
            format!(
                "isolated CPython recompiled {path:?} byte-for-byte; invalidation={invalidation} optimize={optimize} sha256={digest}"
            )
        }
        Kind::Crate { name, version } => {
            if remote.as_deref() != Some(&cached) {
                return Err(io::Error::other(
                    "local archive differs from public crates.io bytes",
                ));
            }
            if let Some(min_free) = evict_at {
                files::evict(root, item, &parent, &meta, min_free, stable)?;
            }
            format!(
                "anonymous HTTPS crates.io download {name}@{version} matched byte-for-byte; sha256={digest}"
            )
        }
        Kind::Review(_) => unreachable!("review candidates fail eligibility"),
    };
    Ok(Proof {
        bytes: allocated(&meta),
        detail,
    })
}

const GIT_METADATA_LIMIT: u64 = 4 * 1024 * 1024;

fn git_text(root: &Root, path: &Path) -> io::Result<String> {
    let dir = root.parent(path)?;
    let file = files::open_regular(&dir, files::name(path), false)?;
    String::from_utf8(files::bytes(&file, GIT_METADATA_LIMIT)?).map_err(io::Error::other)
}

fn git_path(root: &Root, base: &Path, name: &str) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    for component in base.join(name).components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    root.entry(&result)
        .ok()?
        .metadata()
        .ok()?
        .is_dir()
        .then_some(result)
}

fn git_dirs(root: &Root, path: &Path) -> Option<(PathBuf, PathBuf)> {
    let dotgit = path.join(".git");
    let gitdir = if root.entry(&dotgit).ok()?.metadata().ok()?.is_dir() {
        dotgit
    } else {
        let pointer = git_text(root, &dotgit).ok()?;
        git_path(root, path, pointer.trim().strip_prefix("gitdir: ")?)?
    };
    let common = match git_text(root, &gitdir.join("commondir")) {
        Ok(pointer) => git_path(root, &gitdir, pointer.trim())?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => gitdir.clone(),
        Err(_) => return None,
    };
    Some((gitdir, common))
}

pub fn github_head_age(root: &Root, path: &Path, now: i64) -> Option<i64> {
    let (gitdir, _) = git_dirs(root, path)?;
    let meta = root.entry(&gitdir.join("HEAD")).ok()?.metadata().ok()?;
    meta.is_file()
        .then(|| now.saturating_sub(meta.mtime()) / 86400)
}

fn git_origin(config: &str) -> Option<String> {
    let mut child = Command::new("/usr/bin/timeout")
        .env_clear()
        .current_dir("/")
        .args([
            "-k",
            "1",
            "2",
            "/usr/bin/git",
            "config",
            "--file",
            "-",
            "--no-includes",
            "--get",
            "remote.origin.url",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let written = child.stdin.take()?.write_all(config.as_bytes());
    let output = child.wait_with_output().ok()?;
    (written.is_ok() && output.status.success())
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_commit(root: &Root, common: &Path, branch: &str) -> Option<String> {
    let commit = match git_text(root, &common.join(branch)) {
        Ok(loose) => loose.trim().to_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let packed = git_text(root, &common.join("packed-refs")).ok()?;
            packed.lines().find_map(|line| {
                let (commit, name) = line.split_once(' ')?;
                (name == branch).then_some(commit.to_owned())
            })?
        }
        Err(_) => return None,
    };
    (matches!(commit.len(), 40 | 64) && commit.bytes().all(|c| c.is_ascii_hexdigit()))
        .then_some(commit)
}

pub fn github_evidence(root: &Root, path: &Path, budget: &mut usize) -> String {
    const UNKNOWN: &str = "worktree changes (including ignored entries), local objects and metadata recovery unverified";
    let unavailable = |reason: &str| format!("{reason}; {UNKNOWN}");
    if *budget == 0 {
        return unavailable("remote proof disabled or probe budget exhausted");
    }
    let Some((gitdir, common)) = git_dirs(root, path) else {
        return unavailable("Git metadata missing, unsupported or outside scan scope");
    };
    let Some(origin) = git_text(root, &common.join("config"))
        .ok()
        .and_then(|config| git_origin(&config))
    else {
        return unavailable("origin unknown");
    };
    let Some(repo) = origin
        .strip_prefix("https://github.com/")
        .or_else(|| origin.strip_prefix("git@github.com:"))
        .or_else(|| origin.strip_prefix("ssh://git@github.com/"))
    else {
        return unavailable("origin outside supported GitHub URL forms");
    };
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let allowed = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    };
    if !repo
        .split_once('/')
        .is_some_and(|(owner, name)| allowed(owner) && allowed(name))
    {
        return unavailable("unsupported GitHub origin path");
    }
    let Some(head) = git_text(root, &gitdir.join("HEAD")).ok() else {
        return unavailable("detached or unknown HEAD");
    };
    let Some(branch) = head.trim().strip_prefix("ref: ") else {
        return unavailable("detached or unknown HEAD");
    };
    if !branch.starts_with("refs/heads/") || !branch.split('/').all(allowed) {
        return unavailable("unsupported branch name");
    }
    let Some(commit) = git_commit(root, &common, branch) else {
        return unavailable("HEAD commit unknown");
    };
    *budget -= 1;
    let url = format!("https://github.com/{repo}.git");
    let output = Command::new("/usr/bin/timeout")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir("/")
        .args([
            "-k",
            "1",
            "8",
            "/usr/bin/git",
            "-c",
            "http.followRedirects=false",
            "ls-remote",
            "--refs",
            "--exit-code",
            &url,
            branch,
        ])
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(result)
            if result.status.success()
                && result.stdout == format!("{commit}\t{branch}\n").as_bytes() =>
        {
            format!("live anonymous GitHub ref {repo} {branch} matches HEAD {commit}; {UNKNOWN}")
        }
        Ok(result) if result.status.success() => {
            unavailable("live GitHub branch differs from HEAD")
        }
        _ => unavailable("live GitHub branch missing or unavailable"),
    }
}
