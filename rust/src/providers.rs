use crate::discovery::{Item, Kind, allocated, pinned};
use crate::files::{self, Lease, Root};
use sha2::{Digest, Sha256};
use std::fs::Metadata;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

pub struct PublicBudget {
    pub probes: usize,
    pub bytes: u64,
}

fn public_download(
    url: &str,
    revision: &str,
    size: u64,
    budget: &mut PublicBudget,
) -> io::Result<(String, String)> {
    if budget.probes == 0 || size > budget.bytes {
        return Err(io::Error::other(
            "public probe or byte budget exhausted or disabled",
        ));
    }
    budget.probes -= 1;
    budget.bytes -= size;
    let limit = if size <= CRATE_LIMIT { "8" } else { "90" };
    let output = Command::new("/usr/bin/timeout")
        .env_clear()
        .current_dir("/")
        .args(["-k", "1", limit, "/usr/bin/python3", "-I", "-S", "-B", "-c"])
        .arg(include_str!("public_fetch.py"))
        .args([url, revision, &size.to_string()])
        .stderr(Stdio::null())
        .output()?;
    if output.status.success()
        && let Ok(proof) = std::str::from_utf8(&output.stdout)
        && let Some((digest, etag)) = proof.trim_end().split_once(' ')
    {
        return Ok((digest.into(), etag.into()));
    }
    Err(io::Error::other(
        "anonymous public origin unavailable or response unsupported",
    ))
}

fn public_proof(
    root: &Root,
    item: &Item,
    file: &std::fs::File,
    parent: &std::fs::File,
    meta: &Metadata,
    budget: &mut PublicBudget,
    evict_at: Option<&crate::executor::Attempt<'_>>,
) -> io::Result<String> {
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other(
            "public cache file is owned by another user",
        ));
    }
    let (url, revision, hub) = match &item.kind {
        Kind::Crate { name, version } => {
            if meta.len() > CRATE_LIMIT {
                return Err(io::Error::other("crate exceeds 16 MiB proof size limit"));
            }
            (
                format!("https://static.crates.io/crates/{name}/{name}-{version}.crate"),
                "",
                None,
            )
        }
        Kind::Hub {
            cache,
            model,
            revision,
            filename,
        } => {
            if !cache.starts_with(&root.path) {
                return Err(io::Error::other("scan must include the Hub cache root"));
            }
            (
                format!("https://huggingface.co/{model}/resolve/{revision}/{filename}"),
                revision.as_str(),
                Some((cache, format!("models--{}", model.replace('/', "--")))),
            )
        }
        _ => unreachable!("public candidate has no public provider"),
    };
    let (expected, etag) = public_download(&url, revision, meta.len(), budget)?;
    let proved_at = Instant::now();
    let blob = hub
        .as_ref()
        .map(|(cache, repo)| cache.join(repo).join("blobs").join(&etag));
    let unshared = || {
        blob.as_ref().is_none_or(|blob| {
            root.entry(blob)
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        })
    };
    let lock = if let (Some((cache, repo)), Some(_)) = (hub, evict_at) {
        let path = cache.join(".locks").join(repo).join(format!("{etag}.lock"));
        let file = files::download_lock(&root.parent(&path)?, files::name(&path))?;
        Some((path, file))
    } else {
        None
    };
    let cache_intact = || {
        unshared()
            && lock.as_ref().is_none_or(|(path, lock)| {
                root.entry(path)
                    .and_then(|entry| Ok(files::same_inode(&entry.metadata()?, &lock.metadata()?)))
                    .unwrap_or(false)
            })
    };
    if !cache_intact() {
        return Err(io::Error::other("shared Hub blob or changed cache lock"));
    }
    let lease = evict_at.map(|_| Lease::acquire(file, true)).transpose()?;
    if !files::same_snapshot(meta, &file.metadata()?, true) {
        return Err(io::Error::other("cache file changed before proof"));
    }
    let mut sha = Sha256::new();
    let count = io::copy(&mut file.take(meta.len() + 1), &mut sha)?;
    let digest = format!("{:x}", sha.finalize());
    if count != meta.len() || digest != expected {
        return Err(io::Error::other(
            "local file differs from anonymous public bytes",
        ));
    }
    if !files::same_snapshot(meta, &file.metadata()?, true) {
        return Err(io::Error::other("cache file changed during proof"));
    }
    let detail = format!(
        "anonymous HTTPS {url} matched byte-for-byte; sha256={digest}; restore mode={:04o} gid={}",
        meta.mode() & 0o7777,
        meta.gid()
    );
    if let Some(attempt) = evict_at {
        files::evict(root, item, parent, meta, attempt, &detail, || {
            proved_at.elapsed() <= Duration::from_secs(30)
                && lease.as_ref().is_some_and(Lease::intact)
                && files::ordinary(meta, file)
                && cache_intact()
        })?;
    }
    Ok(detail)
}

pub struct Proof {
    pub source: Option<PathBuf>,
    pub bytes: u64,
    pub detail: String,
}

pub fn inspect(
    root: &Root,
    item: &Item,
    now: i64,
    budget: &mut PublicBudget,
    evict_at: Option<&crate::executor::Attempt<'_>>,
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
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.gid() != unsafe { libc::getegid() }
        || !files::ordinary(&meta, &file)
    {
        return Err(io::Error::other(
            "unsupported ownership, links, allocation, extended attributes, permissions, or inode metadata",
        ));
    }
    if meta.ino() != item.inode
        || (meta.ctime(), meta.ctime_nsec()) != item.change
        || meta.atime() != item.atime
        || meta.mtime() != item.mtime
    {
        return Err(io::Error::other("use or modification changed during scan"));
    }
    if !matches!(item.kind, Kind::Bytecode) {
        return Ok(Proof {
            source: None,
            bytes: allocated(&meta),
            detail: public_proof(root, item, &file, &parent, &meta, budget, evict_at)?,
        });
    }
    let cached = files::bytes(&file, PY_LIMIT)?;
    // Hold leases only through local verification and the short commit phase, outside network I/O.
    let lease = evict_at.map(|_| Lease::acquire(&file, true)).transpose()?;
    let stable = || lease.as_ref().is_none_or(Lease::intact) && files::ordinary(&meta, &file);
    if !files::same_snapshot(&meta, &file.metadata()?, true) {
        return Err(io::Error::other("cache file changed before proof"));
    }

    let digest = format!("{:x}", Sha256::digest(&cached));
    let (detail, source) = match &item.kind {
        Kind::Bytecode => {
            let uid = unsafe { libc::geteuid() };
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
            let detail = format!(
                "isolated CPython recompiled {path:?} byte-for-byte; invalidation={invalidation} optimize={optimize} sha256={digest}; restore mode={:04o} gid={}",
                meta.mode() & 0o7777,
                meta.gid()
            );
            if let Some(attempt) = evict_at {
                files::evict(root, item, &parent, &meta, attempt, &detail, || {
                    stable() && source_intact()
                })?;
            }
            (detail, path)
        }
        _ => unreachable!("public and review candidates handled before bytecode proof"),
    };
    Ok(Proof {
        source: Some(source),
        bytes: allocated(&meta),
        detail,
    })
}

pub(crate) const GIT_TIP_LIMIT: u64 = 256 * 1024;
const GIT_METADATA_LIMIT: u64 = 4 * 1024 * 1024;

pub(crate) fn git_text(root: &Root, path: &Path) -> io::Result<String> {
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

pub(crate) fn git_dirs(root: &Root, path: &Path) -> Option<(PathBuf, PathBuf)> {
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
    let mut child = git_command("2")
        .args([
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

pub(crate) fn git_commit(root: &Root, common: &Path, branch: &str) -> Option<String> {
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

pub(crate) fn github_url(origin: &str) -> Option<String> {
    let repo = origin
        .strip_prefix("https://github.com/")
        .or_else(|| origin.strip_prefix("git@github.com:"))
        .or_else(|| origin.strip_prefix("ssh://git@github.com/"))?;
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
        return None;
    }
    Some(format!("https://github.com/{repo}.git"))
}

pub(crate) fn github_identity(
    root: &Root,
    gitdir: &Path,
    common: &Path,
) -> Option<(String, String, String)> {
    let config = git_text(root, &common.join("config")).ok()?;
    let url = github_url(&git_origin(&config)?)?;
    let head = git_text(root, &gitdir.join("HEAD")).ok()?;
    let branch = head.strip_suffix('\n')?.strip_prefix("ref: ")?;
    if !branch.starts_with("refs/heads/")
        || !branch.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.ends_with(".lock")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
    {
        return None;
    }
    Some((url, branch.into(), git_commit(root, common, branch)?))
}

pub(crate) fn git_command(seconds: &str) -> Command {
    let mut command = Command::new("/usr/bin/timeout");
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .current_dir("/")
        .args([
            "-k",
            "1",
            seconds,
            "/usr/bin/git",
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.excludesFile=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "credential.helper=",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(crate) fn github_transport(seconds: &str) -> Command {
    let mut command = Command::new("/usr/bin/timeout");
    command
        .env_clear()
        .current_dir("/")
        .args([
            "-k",
            "1",
            seconds,
            "/usr/bin/python3",
            "-I",
            "-S",
            "-B",
            "-c",
        ])
        .arg(include_str!("github_pack.py"))
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(crate) fn github_live_tip(
    url: &str,
    branch: &str,
    commit: &str,
    budget: &mut PublicBudget,
) -> bool {
    let cap = GIT_TIP_LIMIT;
    if budget.bytes <= cap {
        return false;
    }
    budget.bytes -= cap + 1;
    github_transport("8")
        .args([url, commit, &cap.to_string(), branch])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(crate) fn github_review_tip(
    root: &Root,
    path: &Path,
    budget: &mut PublicBudget,
) -> Option<String> {
    if budget.probes == 0 {
        return None;
    }
    let (gitdir, common) = git_dirs(root, path)?;
    let (url, branch, commit) = github_identity(root, &gitdir, &common)?;
    budget.probes -= 1;
    Some(if github_live_tip(&url, &branch, &commit, budget) {
        format!("live anonymous GitHub ref {url} {branch} matches HEAD {commit}")
    } else {
        "live anonymous GitHub branch missing, changed or unavailable".into()
    })
}
