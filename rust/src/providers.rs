use crate::discovery::{Item, Kind, allocated, pinned};
use crate::files::{self, Lease, Root};
use sha2::{Digest, Sha256};
use std::fs::Metadata;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PY_LIMIT: u64 = 2 * 1024 * 1024;
const CRATE_LIMIT: u64 = 16 * 1024 * 1024;

const RECOMPILE: &str = r#"
import importlib.util
import marshal
import struct
import sys

filename, cache_filename, mtime = sys.argv[1:]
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
sys.exit(0 if header + marshal.dumps(code) == cached else 1)
"#;

fn bytecode(
    path: &Path,
    cached: &[u8],
    source: &[u8],
    meta: &Metadata,
    filename: &Path,
) -> io::Result<()> {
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
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let write = (|| {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&(cached.len() as u32).to_le_bytes())?;
        stdin.write_all(cached)?;
        stdin.write_all(source)
    })();
    let status = child.wait()?;
    if write.is_ok() && status.success() {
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
            let path = source_name(&item.path)
                .ok_or_else(|| io::Error::other("unknown CPython cache tag"))?;
            let dir = root.parent(&path)?;
            let source = files::open_regular(&dir, files::name(&path), false)?;
            let source_lease = evict_at
                .map(|_| Lease::acquire(&source, false))
                .transpose()?;
            let source_meta = source.metadata()?;
            bytecode(
                &item.path,
                &cached,
                &files::bytes(&source, PY_LIMIT)?,
                &source_meta,
                &path,
            )?;
            let source_intact = || {
                source_lease.as_ref().is_none_or(Lease::intact)
                    && std::fs::symlink_metadata(&path)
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
            format!(
                "isolated CPython recompiled {:?} byte-for-byte; sha256={digest}",
                path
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

fn git_local(path: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("/usr/bin/timeout")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-k", "1", "2", "/usr/bin/git", "-C"])
        .arg(path)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn github_evidence(path: &Path, budget: &mut usize) -> String {
    const UNKNOWN: &str = "worktree changes (including ignored entries), local objects and metadata recovery unverified";
    let unavailable = |reason: &str| format!("{reason}; {UNKNOWN}");
    if *budget == 0 {
        return unavailable("remote proof disabled or probe budget exhausted");
    }
    let Some(origin) = git_local(
        path,
        &[
            "config",
            "--local",
            "--no-includes",
            "--get",
            "remote.origin.url",
        ],
    ) else {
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
    let Some(branch) = git_local(path, &["symbolic-ref", "-q", "HEAD"]) else {
        return unavailable("detached or unknown HEAD");
    };
    if !branch.starts_with("refs/heads/") || !branch.split('/').all(allowed) {
        return unavailable("unsupported branch name");
    }
    let Some(commit) = git_local(path, &["rev-parse", "--verify", "HEAD"]) else {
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
            &branch,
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
