use crate::{
    discovery::Item,
    files::{self, Root},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

pub fn refuse(reason: impl Into<String>) -> io::Error {
    io::Error::other(reason.into())
}

pub fn scope(path: &Path) -> bool {
    let Some(project) = path.parent() else {
        return false;
    };
    fs::read_to_string(project.join(".git")).is_ok_and(|s| {
        s.strip_prefix("gitdir: ")
            .is_some_and(|p| project.join(p.trim()).is_dir())
    }) || project.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".playground" | ".worktrees" | "worktrees")
        )
    }) || (project.starts_with("/tmp") && project.join(".git").is_dir())
}
pub fn candidate(item: &Item) -> bool {
    item.kind == "Python environment" && scope(&item.path) && item.blocks > 0 && item.days > 0
}
pub fn project_time(env: &Path) -> i64 {
    let dir = env.parent().unwrap();
    [
        dir.join("pyproject.toml"),
        dir.join("uv.lock"),
        env.join("pyvenv.cfg"),
        dir.join(".git/index"),
        dir.join(".git/HEAD"),
    ]
    .iter()
    .filter_map(|p| fs::symlink_metadata(p).ok())
    .map(|m| m.mtime())
    .max()
    .unwrap_or(0)
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|x| x == needle)
}
fn service_refs(dir: &Path, project: &Path, depth: u8) -> io::Result<()> {
    if depth == 0 {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in entries {
        let p = e?.path();
        let m = fs::symlink_metadata(&p)?;
        if m.is_dir() {
            service_refs(&p, project, depth - 1)?;
        } else if (m.is_file() || m.is_symlink())
            && fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() < 2 * 1024 * 1024)
            && fs::read(&p).is_ok_and(|b| contains(&b, project.as_os_str().as_bytes()))
        {
            return Err(refuse(format!(
                "service or schedule references worktree: {p:?}"
            )));
        }
    }
    Ok(())
}
pub fn idle(project: &Path) -> io::Result<()> {
    let needle = project.as_os_str().as_bytes();
    for proc in fs::read_dir("/proc")? {
        let p = proc?.path();
        let Some(pid) = p
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let in_use = || refuse(format!("process {pid} references the worktree"));
        for name in ["cwd", "exe", "root"] {
            if fs::read_link(p.join(name)).is_ok_and(|v| v.starts_with(project)) {
                return Err(in_use());
            }
        }
        for name in ["cmdline", "environ", "maps"] {
            match fs::read(p.join(name)) {
                Ok(v) if contains(&v, needle) => return Err(in_use()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(refuse(format!("cannot inspect process {pid}")));
                }
                _ => (),
            }
        }
        if let Ok(fds) = fs::read_dir(p.join("fd")) {
            for fd in fds.flatten() {
                if fs::read_link(fd.path()).is_ok_and(|v| v.starts_with(project)) {
                    return Err(in_use());
                }
            }
        }
    }
    for dir in [
        PathBuf::from("/etc/systemd/system"),
        PathBuf::from("/etc/cron.d"),
        home()?.join(".config/systemd/user"),
    ] {
        service_refs(&dir, project, 3)?;
    }
    for dir in [home()?.join(".local/bin"), PathBuf::from("/usr/local/bin")] {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.path().is_symlink()
                    && fs::canonicalize(e.path()).is_ok_and(|p| p.starts_with(project))
                {
                    return Err(refuse(format!("installed launcher {:?}", e.path())));
                }
            }
        }
    }
    Ok(())
}
fn home() -> io::Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| refuse("home directory unknown"))
}

#[derive(Deserialize)]
struct Lock {
    package: Vec<Package>,
}
#[derive(Deserialize)]
struct Package {
    name: String,
    version: Option<String>,
}
fn normalized(name: &str) -> String {
    name.to_ascii_lowercase().replace(['-', '.'], "_")
}
fn cache_index() -> io::Result<BTreeMap<String, Vec<PathBuf>>> {
    let cache = env::var_os("UV_CACHE_DIR").map(PathBuf::from).unwrap_or(
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or(home()?.join(".cache"))
            .join("uv"),
    );
    let mut index = BTreeMap::<String, Vec<PathBuf>>::new();
    for dir in
        fs::read_dir(&cache).map_err(|_| refuse(format!("uv cache unavailable: {cache:?}")))?
    {
        let dir = dir?;
        if !dir.file_name().as_encoded_bytes().starts_with(b"archive-v") {
            continue;
        }
        for archive in fs::read_dir(dir.path())? {
            for member in fs::read_dir(archive?.path())? {
                let member = member?;
                if member
                    .file_name()
                    .as_encoded_bytes()
                    .ends_with(b".dist-info")
                    && member.path().join("RECORD").is_file()
                {
                    index
                        .entry(member.file_name().to_string_lossy().into_owned())
                        .or_default()
                        .push(member.path());
                }
            }
        }
    }
    Ok(index)
}
fn cached_payload(info: &Path) -> bool {
    let Some(base) = info.parent() else {
        return false;
    };
    let Ok(f) = fs::File::open(info.join("RECORD")) else {
        return false;
    };
    if !info.join("METADATA").is_file() {
        return false;
    }
    let mut count = 0;
    for row in csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(f)
        .records()
    {
        let Ok(row) = row else {
            return false;
        };
        if row.len() != 3
            || row[0].is_empty()
            || Path::new(&row[0])
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(base.join(&row[0])) else {
            return false;
        };
        if !meta.is_file() || (!row[2].is_empty() && row[2].parse::<u64>().ok() != Some(meta.len()))
        {
            return false;
        }
        count += 1;
    }
    count > 0
}
fn record_path(site: &Path, name: &str) -> io::Result<PathBuf> {
    let mut out = site.to_owned();
    for c in Path::new(name).components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => (),
            Component::ParentDir if out.pop() => (),
            _ => return Err(refuse("RECORD escapes environment")),
        }
    }
    Ok(out)
}

pub struct Inventory {
    pub expected: BTreeMap<PathBuf, Option<Vec<u8>>>,
    site: PathBuf,
}
impl Inventory {
    pub fn load(root: &Root, item: &Item) -> io::Result<Self> {
        let project = item.path.parent().unwrap();
        let read = |path: &Path, limit: u64| -> io::Result<String> {
            let file = files::open_regular(&root.parent(path)?, files::name(path), false)?;
            String::from_utf8(files::bytes(&file, limit)?).map_err(io::Error::other)
        };
        let cfg = read(&item.path.join("pyvenv.cfg"), 65536)?;
        let field = |key: &str| {
            cfg.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim())
        };
        let interpreter = item.path.join("bin/python");
        let base = field("home")
            .map(PathBuf::from)
            .ok_or_else(|| refuse("interpreter home missing"))?;
        if field("uv").is_none()
            || field("include-system-site-packages") != Some("false")
            || !base.is_absolute()
            || !fs::canonicalize(&interpreter)?.starts_with(fs::canonicalize(base)?)
            || !interpreter.is_file()
        {
            return Err(refuse(
                "unsupported environment or missing local interpreter",
            ));
        }
        read(&project.join("pyproject.toml"), 4 << 20)?;
        let lock: Lock =
            toml::from_str(&read(&project.join("uv.lock"), 32 << 20)?).map_err(io::Error::other)?;
        let packages: BTreeSet<_> = lock
            .package
            .into_iter()
            .filter_map(|p| Some((normalized(&p.name), p.version?)))
            .collect();
        let cached = cache_index()?;
        let mut sites = Vec::new();
        for entry in fs::read_dir(item.path.join("lib"))? {
            let p = entry?.path().join("site-packages");
            if root.entry(&p).is_ok() {
                sites.push(p);
            }
        }
        if sites.len() != 1 {
            return Err(refuse("expected one site-packages directory"));
        }
        let site = &sites[0];
        let site_rel = site.strip_prefix(&item.path).unwrap();
        let mut expected = BTreeMap::new();
        let mut count = 0;
        for entry in fs::read_dir(site)? {
            let dir = entry?.path();
            if dir.extension() != Some(OsStr::new("dist-info")) {
                continue;
            }
            if dir.join("direct_url.json").exists() {
                return Err(refuse(format!(
                    "local or editable source requires review: {dir:?}"
                )));
            }
            let meta = read(&dir.join("METADATA"), 4 << 20)?;
            let name = meta
                .lines()
                .find_map(|l| l.strip_prefix("Name: "))
                .unwrap_or("");
            let version = meta
                .lines()
                .find_map(|l| l.strip_prefix("Version: "))
                .unwrap_or("");
            if !packages.contains(&(normalized(name), version.into())) {
                return Err(refuse(format!("outside project lock: {name} {version}")));
            }
            if !cached
                .get(dir.file_name().unwrap().to_string_lossy().as_ref())
                .is_some_and(|archives| archives.iter().any(|p| cached_payload(p)))
            {
                return Err(refuse(format!("missing cached package: {name} {version}")));
            }
            let record = read(&dir.join("RECORD"), 16 << 20)?;
            for row in csv::ReaderBuilder::new()
                .has_headers(false)
                .from_reader(record.as_bytes())
                .records()
            {
                let row = row.map_err(io::Error::other)?;
                if row.len() != 3 {
                    return Err(refuse("invalid RECORD row"));
                }
                let path = record_path(site_rel, &row[0])?;
                let hash = if row[1].is_empty() {
                    None
                } else {
                    let digest = row[1]
                        .strip_prefix("sha256=")
                        .ok_or_else(|| refuse("unsupported RECORD digest"))?;
                    Some(URL_SAFE_NO_PAD.decode(digest).map_err(io::Error::other)?)
                };
                if hash.is_none()
                    && !path.ends_with(dir.strip_prefix(&item.path).unwrap().join("RECORD"))
                    && path.extension() != Some(OsStr::new("pyc"))
                {
                    return Err(refuse(format!("unsigned package file: {path:?}")));
                }
                if let Some(prior) = expected.insert(path.clone(), hash.clone())
                    && prior != hash
                {
                    return Err(refuse(format!("conflicting package records: {path:?}")));
                }
            }
            count += 1;
        }
        if count == 0 {
            return Err(refuse("no installed distribution inventory"));
        }
        Ok(Self {
            expected,
            site: site_rel.into(),
        })
    }
    pub fn generated(&self, p: &Path) -> bool {
        if self.expected.contains_key(p) {
            return true;
        }
        if p.parent().is_some_and(|d| d.ends_with("__pycache__"))
            && p.extension() == Some(OsStr::new("pyc"))
        {
            let module = p
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|n| n.split_once(".cpython-"))
                .map(|(n, _)| format!("{n}.py"));
            return module.is_some_and(|name| {
                let src = p
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap_or(Path::new(""))
                    .join(name);
                self.expected.contains_key(&src) || src == self.site.join("_virtualenv.py")
            });
        }
        matches!(
            p.to_str(),
            Some(
                ".gitignore"
                    | ".lock"
                    | "CACHEDIR.TAG"
                    | "pyvenv.cfg"
                    | "lib64"
                    | "bin/activate"
                    | "bin/activate.bat"
                    | "bin/activate.csh"
                    | "bin/activate.fish"
                    | "bin/activate.nu"
                    | "bin/activate.ps1"
                    | "bin/activate_this.py"
                    | "bin/deactivate.bat"
                    | "bin/pydoc.bat"
            )
        ) || (p.parent() == Some(Path::new("bin"))
            && p.file_name()
                .and_then(OsStr::to_str)
                .and_then(|n| n.strip_prefix("python"))
                .is_some_and(|s| {
                    s.chars()
                        .all(|c| c.is_ascii_digit() || c == '.' || c == 't')
                }))
            || (p.parent() == Some(&self.site)
                && matches!(
                    p.file_name().and_then(OsStr::to_str),
                    Some("_virtualenv.py" | "_virtualenv.pth")
                ))
    }
}
