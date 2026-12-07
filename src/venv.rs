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
    linked_worktree(project)
        || project.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(".playground" | ".worktrees" | "worktrees")
            )
        })
        || project.starts_with("/tmp")
        || project.starts_with("/var/tmp")
        || ((project.starts_with("/mnt") || project.starts_with("/media"))
            && project
                .components()
                .any(|c| matches!(c.as_os_str().to_str(), Some("tmp" | "venvs" | "playground"))))
}
fn linked_worktree(project: &Path) -> bool {
    for parent in project.ancestors() {
        let marker = parent.join(".git");
        match fs::symlink_metadata(&marker) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(m) if m.is_file() && m.len() <= 4096 => {
                let Ok(pointer) = fs::read_to_string(&marker) else {
                    return false;
                };
                let Some(admin) = pointer.trim_end().strip_prefix("gitdir: ") else {
                    return false;
                };
                let admin = parent.join(admin);
                let Ok(back) = fs::read_to_string(admin.join("gitdir")) else {
                    return false;
                };
                return admin.join("commondir").is_file()
                    && fs::canonicalize(admin.join(back.trim_end())).is_ok_and(|p| p == marker);
            }
            _ => return false,
        }
    }
    false
}

fn standalone(item: &Item) -> bool {
    let path = &item.path;
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let conventional = name == ".venv"
        || name == "venv"
        || name.starts_with(".venv-")
        || name.starts_with("venv-")
        || name.ends_with("-venv");
    item.days >= 30
        && conventional
        && (path.starts_with("/mnt")
            || path.starts_with("/media")
            || home().is_ok_and(|h| path.starts_with(h)))
        && !path.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(".local" | ".cache" | ".config" | "tools" | "uv-tools" | "pipx")
            )
        })
        && [
            path.join("uv-receipt.toml"),
            parent.join("uv.lock"),
            parent.join("pyproject.toml"),
        ]
        .iter()
        .all(|p| p.try_exists().is_ok_and(|x| !x))
}

pub fn candidate(item: &Item) -> bool {
    if item.kind != "Python environment" || item.blocks == 0 || item.days == 0 {
        return false;
    }
    if scope(&item.path) || standalone(item) {
        return true;
    }
    let Some(project) = item.path.parent() else {
        return false;
    };
    item.days >= 7
        && item.path.ends_with(".venv")
        && (home().is_ok_and(|h| project.starts_with(h))
            || project.starts_with("/mnt")
            || project.starts_with("/media"))
        && project.join("pyproject.toml").is_file()
        && project.join("uv.lock").is_file()
        && project.ancestors().any(|d| d.join(".git").is_dir())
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
fn packaged_source(text: &str) -> bool {
    let Ok(data) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    if data.get("dir_info").is_some() || !data["url"].is_string() {
        return false;
    }
    match (data.get("archive_info"), data.get("vcs_info")) {
        (Some(a), None) => a.is_object(),
        (None, Some(v)) => {
            v["vcs"] == "git"
                && v["commit_id"].as_str().is_some_and(|id| {
                    matches!(id.len(), 40 | 64) && id.bytes().all(|c| c.is_ascii_hexdigit())
                })
        }
        _ => false,
    }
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
    pub cached: BTreeMap<PathBuf, PathBuf>,
    present_sources: BTreeSet<PathBuf>,
    pub editable_outputs: BTreeMap<PathBuf, PathBuf>,
    editable_sources: Vec<(PathBuf, fs::Metadata)>,
    pub uses_uv_lock: bool,
}
impl Inventory {
    pub fn disposable(&self, path: &Path, installed_hash: &[u8]) -> io::Result<bool> {
        use sha2::{Digest, Sha256};
        if self.editable_outputs.contains_key(path) || path == Path::new(".lock") {
            return Ok(true);
        }
        if path.extension() == Some(OsStr::new("pyc"))
            && path.parent().is_some_and(|d| d.ends_with("__pycache__"))
        {
            let source = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|n| n.split_once(".cpython-"))
                .and_then(|(name, _)| Some(path.parent()?.parent()?.join(format!("{name}.py"))));
            if source.is_some_and(|p| self.present_sources.contains(&p)) {
                return Ok(true);
            }
        }
        let Some(copy) = self.cached.get(path) else {
            return Ok(false);
        };
        let Ok(parent) = Root::open_no_symlinks(copy.parent().unwrap()) else {
            return Ok(false);
        };
        let mut file = match files::open_regular(&parent.directory()?, files::name(copy), false) {
            Ok(f) => f,
            Err(_) => return Ok(false),
        };
        let mut sha = Sha256::new();
        io::copy(&mut file, &mut sha)?;
        Ok(sha.finalize().as_slice() == installed_hash)
    }
    pub fn verify_sources(&self) -> io::Result<()> {
        for (path, meta) in &self.editable_sources {
            if !files::same_inode(
                meta,
                &Root::open_no_symlinks(path)?.directory()?.metadata()?,
            ) {
                return Err(refuse(format!(
                    "editable source directory changed: {path:?}"
                )));
            }
        }
        Ok(())
    }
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
        let uses_uv_lock = field("uv").is_some();
        let stdlib = field("command").is_some_and(|s| s.contains(" -m venv "))
            && field("executable")
                .and_then(|s| fs::canonicalize(s).ok())
                .is_some_and(|p| fs::canonicalize(&interpreter).is_ok_and(|i| i == p));
        if !(uses_uv_lock || stdlib)
            || field("include-system-site-packages") != Some("false")
            || !base.is_absolute()
            || !fs::canonicalize(&interpreter)?.starts_with(fs::canonicalize(base)?)
            || !interpreter.is_file()
        {
            return Err(refuse(
                "unsupported environment or missing local interpreter",
            ));
        }
        let packages = match read(&project.join("uv.lock"), 32 << 20) {
            Ok(text) => {
                let lock: Lock = toml::from_str(&text).map_err(io::Error::other)?;
                Some(
                    lock.package
                        .into_iter()
                        .filter_map(|p| Some((normalized(&p.name), p.version?)))
                        .collect::<BTreeSet<_>>(),
                )
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && (scope(&item.path) || standalone(item))
                    && !project.join("pyproject.toml").try_exists()? =>
            {
                None
            }
            Err(e) => return Err(e),
        };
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
        let mut cached = BTreeMap::new();
        let mut present_sources = BTreeSet::new();
        let mut editable_outputs = BTreeMap::new();
        let cache = env::var_os("UV_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::var_os("XDG_CACHE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home().unwrap_or_default().join(".cache"))
                    .join("uv")
            });
        let archive = fs::canonicalize(cache.join("archive-v0")).ok();
        let mut editable_sources = Vec::new();
        let mut count = 0;
        for entry in fs::read_dir(site)? {
            let dir = entry?.path();
            if dir.extension() != Some(OsStr::new("dist-info")) {
                continue;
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
            let mut editable = None;
            match read(&dir.join("direct_url.json"), 256 << 10) {
                Ok(text) if !packaged_source(&text) => {
                    let data: serde_json::Value =
                        serde_json::from_str(&text).map_err(io::Error::other)?;
                    let source = data["url"]
                        .as_str()
                        .and_then(|u| u.strip_prefix("file://"))
                        .map(Path::new)
                        .filter(|s| {
                            s.is_absolute()
                                && s.starts_with(
                                    project
                                        .ancestors()
                                        .find(|p| p.join(".git").exists())
                                        .unwrap_or(project),
                                )
                                && !s.starts_with(&item.path)
                                && !s.components().any(|c| matches!(c, Component::ParentDir))
                        })
                        .ok_or_else(|| {
                            refuse(format!("external or missing editable source: {dir:?}"))
                        })?;
                    if !data["dir_info"].is_object()
                        || data.get("archive_info").is_some()
                        || data.get("vcs_info").is_some()
                    {
                        return Err(refuse(format!("unrecognized package provenance: {dir:?}")));
                    }
                    let source_meta = Root::open_no_symlinks(source)?.directory()?.metadata()?;
                    let project_metadata: toml::Value =
                        read(&source.join("pyproject.toml"), 4 << 20)?
                            .parse()
                            .map_err(io::Error::other)?;
                    if project_metadata
                        .get("project")
                        .and_then(|p| p.get("name"))
                        .and_then(toml::Value::as_str)
                        .map(normalized)
                        .as_deref()
                        != Some(&normalized(name))
                    {
                        return Err(refuse(format!(
                            "editable project identity is uncertain: {dir:?}"
                        )));
                    }
                    editable = Some(source.to_owned());
                    editable_sources.push((source.to_owned(), source_meta));
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => (),
            }
            if name.is_empty() || version.is_empty() {
                return Err(refuse("missing distribution identity"));
            }
            // A lock mismatch prevents rebuilding from the project recipe. Exact
            // local duplicates remain recoverable independently of that recipe.
            let matches_lock = packages
                .as_ref()
                .is_none_or(|p| p.contains(&(normalized(name), version.into())));
            let cache_name = normalized(name).replace('_', "-");
            let wheel = archive.as_ref().and_then(|archive| {
                if !cache_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                let index = cache.join("wheels-v6/pypi").join(cache_name);
                fs::read_dir(index).ok()?.flatten().find_map(|e| {
                    let filename = e.file_name();
                    filename
                        .to_str()?
                        .strip_prefix(version)?
                        .strip_prefix('-')?
                        .split_once('-')?;
                    let target = fs::canonicalize(e.path()).ok()?;
                    (target.parent() == Some(archive.as_path())
                        && !target.starts_with(&item.path)
                        && target.is_dir())
                    .then_some(target)
                })
            });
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
                if path.extension() == Some(OsStr::new("py")) && item.path.join(&path).is_file() {
                    present_sources.insert(path.clone());
                }
                if let (Some(wheel), Ok(relative)) = (&wheel, path.strip_prefix(site_rel)) {
                    let copy = wheel.join(relative);
                    if copy.is_file() {
                        cached.insert(path.clone(), copy);
                    }
                }
                if let (Some(source), Ok(relative)) = (&editable, path.strip_prefix(site_rel))
                    && !cached.contains_key(&path)
                    && let Some(local) = [source.join(relative), source.join("src").join(relative)]
                        .into_iter()
                        .find(|p| p.is_file() && !p.starts_with(&item.path))
                {
                    cached.insert(path.clone(), local);
                }
                let hash = if row[1].is_empty() {
                    None
                } else {
                    let digest = row[1]
                        .strip_prefix("sha256=")
                        .ok_or_else(|| refuse("unsupported RECORD digest"))?;
                    Some(URL_SAFE_NO_PAD.decode(digest).map_err(io::Error::other)?)
                };
                if let Some(source) = &editable
                    && matches_lock
                    && hash.is_some()
                    && (path.parent() == Some(dir.strip_prefix(&item.path).unwrap())
                        && matches!(
                            path.file_name().and_then(OsStr::to_str),
                            Some(
                                "METADATA"
                                    | "WHEEL"
                                    | "entry_points.txt"
                                    | "INSTALLER"
                                    | "REQUESTED"
                            )
                        )
                        || path.parent() == Some(site_rel)
                            && path.extension() == Some(OsStr::new("pth")))
                {
                    editable_outputs.insert(path.clone(), source.clone());
                }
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
            cached,
            editable_outputs,
            present_sources,
            site: site_rel.into(),
            editable_sources,
            uses_uv_lock,
        })
    }
    pub fn empty_staging_copy(&self, p: &Path, meta: &fs::Metadata) -> bool {
        let Some(dir) = p.parent() else { return false };
        let Some(suffix) = dir
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|n| n.strip_prefix(".tmp"))
        else {
            return false;
        };
        let Some(canonical) = dir
            .parent()
            .zip(p.file_name())
            .map(|(parent, name)| parent.join(name))
        else {
            return false;
        };
        meta.is_file()
            && meta.len() == 0
            && meta.nlink() == 1
            && suffix.len() == 6
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            && self.expected.get(&canonical).is_some_and(Option::is_some)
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
                    | "bin/Activate.ps1"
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_package_requires_matching_worktree_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("branch");
        let project = tree.join("apps/pkg");
        let admin = tmp.path().join("repo.git/worktrees/branch");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&admin).unwrap();
        fs::write(tree.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(
            admin.join("gitdir"),
            tree.join(".git").as_os_str().as_bytes(),
        )
        .unwrap();
        assert!(linked_worktree(&project));
        fs::write(admin.join("gitdir"), "/somewhere/else/.git\n").unwrap();
        assert!(!linked_worktree(&project));
    }
}
