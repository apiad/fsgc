use crate::discovery::{Item, pinned};
use crate::files::{self, Lease, Root};
use crate::providers::{
    GIT_TIP_LIMIT, PublicBudget, git_command, git_dirs, git_text, github_identity, github_live_tip,
    github_transport,
};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Census = BTreeMap<PathBuf, Metadata>;
const LIMIT: u64 = 64 * 1024 * 1024;
const PACK_LIMIT: u64 = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 1024;
const IDLE: i64 = 60 * 86400;

fn require(ok: bool, reason: &str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(reason))
    }
}

fn absent(root: &Root, path: &Path) -> bool {
    root.entry(path)
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn owned(meta: &Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() }
        && meta.gid() == unsafe { libc::getegid() }
        && meta.mode() & 0o7022 == 0
}

fn stable(a: &Metadata, b: &Metadata) -> bool {
    files::same_inode(a, b)
        && (
            a.ctime(),
            a.ctime_nsec(),
            a.mtime(),
            a.mtime_nsec(),
            a.mode(),
            a.len(),
            a.nlink(),
        ) == (
            b.ctime(),
            b.ctime_nsec(),
            b.mtime(),
            b.mtime_nsec(),
            b.mode(),
            b.len(),
            b.nlink(),
        )
}

fn same_census(a: &Census, b: &Census) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(p, m)| b.get(p).is_some_and(|n| stable(m, n)))
}

fn census(dir: &File, relative: &Path, entries: &mut Census) -> io::Result<()> {
    require(
        relative.components().count() < 32,
        "worktree exceeds proof depth",
    )?;
    let mut names = files::Entries::open(dir, 0)?;
    while let Some(name) = names.next()? {
        require(
            entries.len() < MAX_ENTRIES,
            "worktree exceeds proof entry limit",
        )?;
        let path = relative.join(&name);
        let entry = files::open_leaf(dir, Path::new(&name))?;
        let meta = entry.metadata()?;
        require(
            meta.is_dir() || (meta.is_file() && meta.nlink() == 1),
            "symlink, special or hard-linked worktree entry",
        )?;
        if path == Path::new(".git") {
            require(
                meta.is_file() && meta.mode() & 0o7777 == 0o644,
                "nonstandard Git pointer permissions",
            )?;
        }
        require(owned(&meta), "foreign ownership or writable by other users")?;
        let local = CString::new(files::fd_path(dir).join(&name).as_os_str().as_bytes())?;
        require(
            unsafe { libc::llistxattr(local.as_ptr(), std::ptr::null_mut(), 0) } == 0,
            "extended attributes or unavailable attribute state",
        )?;
        let inspect = if meta.is_dir() {
            files::open_directory(&entry)?
        } else {
            files::open_regular(dir, Path::new(&name), false)?
        };
        require(
            stable(&meta, &inspect.metadata()?) && files::plain_inode_flags(&inspect),
            "worktree entry changed or has unsupported inode flags or project metadata",
        )?;
        if meta.is_dir() {
            census(&entry, &path, entries)?;
        }
        entries.insert(path, meta);
    }
    Ok(())
}

fn inspect_tree(root: &Root, path: &Path) -> io::Result<Census> {
    let dir = root.entry(path)?;
    let meta = dir.metadata()?;
    require(
        meta.is_dir() && owned(&meta),
        "unsupported directory ownership or permissions",
    )?;
    let fd = CString::new(files::fd_path(&dir).as_os_str().as_bytes())?;
    require(
        unsafe { libc::listxattr(fd.as_ptr(), std::ptr::null_mut(), 0) } == 0,
        "directory has extended attributes or unavailable attribute state",
    )?;
    require(
        files::plain_inode_flags(&files::open_directory(&dir)?),
        "directory has unsupported inode flags or project metadata",
    )?;
    let mut entries = BTreeMap::new();
    census(&dir, Path::new(""), &mut entries)?;
    entries.insert(PathBuf::new(), meta);
    Ok(entries)
}

fn safe_config(root: &Root, common: &Path) -> io::Result<()> {
    let config = git_text(root, &common.join("config"))?;
    let mut child = git_command("2")
        .args(["config", "--file", "-", "--no-includes", "--null", "--list"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(config.as_bytes())?;
    let parsed = child.wait_with_output()?;
    require(parsed.status.success(), "invalid repository config")?;
    let parsed = String::from_utf8(parsed.stdout).map_err(io::Error::other)?;
    let mut keys = std::collections::BTreeSet::new();
    for entry in parsed.split_terminator('\0') {
        let (key, value) = entry
            .split_once('\n')
            .ok_or_else(|| io::Error::other("unsupported config entry"))?;
        let allowed = match key {
            "core.repositoryformatversion" => value == "0",
            "core.filemode" | "core.logallrefupdates" => value == "true",
            "core.bare" => value == "false",
            "remote.origin.url" => crate::providers::github_url(value).is_some(),
            "remote.origin.fetch" => value == "+refs/heads/*:refs/remotes/origin/*",
            _ if key.starts_with("branch.") && key.ends_with(".remote") => value == "origin",
            _ if key.starts_with("branch.") && key.ends_with(".merge") => {
                value.starts_with("refs/heads/")
            }
            _ => false,
        };
        require(
            allowed && keys.insert(key),
            "unsupported or duplicate repository config",
        )?;
    }
    Ok(())
}

struct Linked {
    gitdir: PathBuf,
    common: PathBuf,
    url: String,
    branch: String,
    commit: String,
}

impl Linked {
    fn open(root: &Root, path: &Path) -> io::Result<Self> {
        require(
            root.entry(&path.join(".git"))?.metadata()?.is_file(),
            "standalone checkout: shared objects, refs and metadata would be deleted",
        )?;
        require(
            path != root.path && !pinned(path),
            "scan root or pinned worktree",
        )?;
        require(
            path.ancestors().skip(1).all(|parent| {
                fs::symlink_metadata(parent.join(".git"))
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            }),
            "linked worktree overlaps an enclosing repository or inaccessible ancestor",
        )?;
        let (gitdir, common) = git_dirs(root, path).ok_or_else(|| {
            io::Error::other("Git metadata missing, unsupported or outside scan scope")
        })?;
        require(
            common.file_name().is_some_and(|n| n == ".git")
                && !common.starts_with(path)
                && gitdir.parent() == Some(common.join("worktrees").as_path()),
            "unsupported linked worktree layout",
        )?;
        require(!pinned(&gitdir), "shared Git directory is pinned")?;
        require(
            git_text(root, &path.join(".git"))? == format!("gitdir: {}\n", gitdir.display())
                && git_text(root, &gitdir.join("commondir"))? == "../..\n"
                && git_text(root, &gitdir.join("gitdir"))? == format!("{}/.git\n", path.display()),
            "worktree registration or backlink differs",
        )?;
        let mut registrations = files::Entries::open(&root.entry(&common.join("worktrees"))?, 0)?;
        require(
            registrations.next()?.as_deref() == gitdir.file_name()
                && registrations.next()?.is_none(),
            "other linked worktrees or incomplete registration",
        )?;
        for name in [
            "config.lock",
            "packed-refs.lock",
            "index.lock",
            "HEAD.lock",
            "shallow",
            "shallow.lock",
            "info/attributes",
            "objects/info/alternates",
            "objects/info/http-alternates",
            "config.worktree",
            "modules",
            "lfs",
            "refs/replace",
            "rebase-apply",
            "rebase-merge",
            "MERGE_HEAD",
            "MERGE_MSG",
            "SQUASH_MSG",
            "AUTO_MERGE",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "sequencer",
        ] {
            require(
                absent(root, &common.join(name)),
                "shared Git operation or unsupported metadata",
            )?;
        }
        match git_text(root, &common.join("info/exclude")) {
            Ok(text) => require(
                text.lines()
                    .all(|line| line.trim().is_empty() || line.starts_with('#')),
                "repository-local ignore rules",
            )?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        require(
            owned(&root.entry(&common)?.metadata()?)
                && owned(&root.entry(&common.join("config"))?.metadata()?),
            "shared Git directory or config has unsupported ownership or permissions",
        )?;
        safe_config(root, &common)?;
        let (url, branch, commit) = github_identity(root, &gitdir, &common).ok_or_else(|| {
            io::Error::other("requires an attached branch at a supported GitHub origin")
        })?;
        require(commit.len() == 40, "unsupported object format")?;
        require(
            absent(root, &common.join(format!("{branch}.lock"))),
            "branch is locked",
        )?;
        require(
            git_text(root, &common.join("HEAD"))? != format!("ref: {branch}\n"),
            "branch is also checked out in main worktree",
        )?;
        Ok(Self {
            gitdir,
            common,
            url,
            branch,
            commit,
        })
    }

    fn metadata(&self, root: &Root) -> io::Result<Census> {
        let state = inspect_tree(root, &self.gitdir)?;
        for (path, meta) in &state {
            require(
                meta.mode() & 0o7777 == if meta.is_dir() { 0o755 } else { 0o644 },
                "nonstandard Git registration permissions",
            )?;
            // Newer Git creates an empty files-backend refs directory at registration.
            // Any child is still rejected by the allowlist below.
            if path == Path::new("refs") && meta.is_dir() {
                continue;
            }
            require(
                matches!(
                    path.to_str(),
                    Some(
                        "" | "HEAD"
                            | "ORIG_HEAD"
                            | "index"
                            | "commondir"
                            | "gitdir"
                            | "logs"
                            | "logs/HEAD"
                    )
                ),
                "worktree lock, operation, private refs or unsupported metadata",
            )?;
        }
        if !absent(root, &self.gitdir.join("ORIG_HEAD")) {
            require(
                git_text(root, &self.gitdir.join("ORIG_HEAD"))? == format!("{}\n", self.commit),
                "ORIG_HEAD would discard a different commit",
            )?;
        }
        if !absent(root, &self.gitdir.join("logs/HEAD")) {
            let log = git_text(root, &self.gitdir.join("logs/HEAD"))?;
            let first = format!("{} {} ", "0".repeat(40), self.commit);
            let reset = format!("{} {} ", self.commit, self.commit);
            let mut lines = log.lines();
            require(
                lines
                    .next()
                    .is_some_and(|line| line.starts_with(&first) && !line.contains('\t'))
                    && lines.next().is_none_or(|line| {
                        line.starts_with(&reset)
                            && line
                                .split_once('\t')
                                .is_some_and(|(_, msg)| msg == "reset: moving to HEAD")
                    })
                    && lines.next().is_none(),
                "worktree reflog contains history beyond initial registration",
            )?;
        } else {
            require(
                absent(root, &self.gitdir.join("logs")),
                "unexpected empty worktree log directory",
            )?;
        }
        Ok(state)
    }
}

fn git_at(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = git_command("8");
    cmd.arg("--git-dir").arg(dir).args(args);
    cmd
}

fn isolated(proof: &Path, args: &[&str]) -> Command {
    let mut command = git_at(proof, args);
    // The compressed pack budget cannot bound decompression or Git object parsing.
    unsafe {
        command.pre_exec(|| {
            let memory = libc::rlimit {
                rlim_cur: 512 * 1024 * 1024,
                rlim_max: 512 * 1024 * 1024,
            };
            let file = libc::rlimit {
                rlim_cur: LIMIT,
                rlim_max: LIMIT,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &memory) < 0
                || libc::setrlimit(libc::RLIMIT_FSIZE, &file) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

fn output(cmd: &mut Command, reason: &str) -> io::Result<Vec<u8>> {
    let result = cmd.output()?;
    require(result.status.success(), reason)?;
    Ok(result.stdout)
}

fn independent_pack(link: &Linked, budget: &mut PublicBudget, proof: &Path) -> io::Result<()> {
    require(
        budget.probes > 0 && budget.bytes > 2 * (GIT_TIP_LIMIT + 1) + 1,
        "remote Git proof budget exhausted or disabled",
    )?;
    budget.probes -= 1;
    require(
        github_live_tip(&link.url, &link.branch, &link.commit, budget),
        "current GitHub branch does not match HEAD",
    )?;
    let cap = (budget.bytes - (GIT_TIP_LIMIT + 1) - 1).min(PACK_LIMIT);
    budget.bytes -= cap + 1;
    let pack = tempfile::tempfile_in(proof)?;
    let mut reader = pack.try_clone()?;
    output(
        github_transport("12")
            .args([&link.url, &link.commit, &cap.to_string()])
            .stdout(Stdio::from(pack))
            .stderr(Stdio::null()),
        "anonymous GitHub pack unavailable or exceeds byte budget",
    )?;
    io::Seek::rewind(&mut reader)?;
    output(
        git_command("4")
            .args(["init", "--bare", "--template="])
            .arg(proof),
        "cannot initialize independent object store",
    )?;
    fs::write(proof.join("shallow"), format!("{}\n", link.commit))?;
    output(
        isolated(
            proof,
            &["-c", "pack.threads=1", "index-pack", "--stdin", "--strict"],
        )
        .stdin(reader),
        "independent Git pack failed validation",
    )?;
    output(
        &mut isolated(proof, &["update-ref", &link.branch, &link.commit]),
        "fetched commit missing",
    )?;
    output(
        &mut isolated(
            proof,
            &[
                "fsck",
                "--full",
                "--no-reflogs",
                "--no-dangling",
                &link.commit,
            ],
        ),
        "fetched object store incomplete",
    )?;
    Ok(())
}

// Accept only an ordinary v2 index, with no extended flags or private extensions.
// Git checks the checksum when reading the independent copy below.
fn plain_index(bytes: &[u8]) -> bool {
    let Some(count) = bytes.get(8..12) else {
        return false;
    };
    if !bytes.starts_with(b"DIRC\0\0\0\x02") || bytes.len() < 32 {
        return false;
    }
    let count = u32::from_be_bytes(count.try_into().unwrap()) as usize;
    if count > MAX_ENTRIES {
        return false;
    }
    let mut data = &bytes[12..bytes.len() - 20];
    for _ in 0..count {
        let Some(flags) = data.get(60..62) else {
            return false;
        };
        if flags[0] & 0xf0 != 0 {
            return false;
        }
        let Some(nul) = data[62..].iter().position(|b| *b == 0) else {
            return false;
        };
        let Some(rest) = data.get((62 + nul + 1).next_multiple_of(8)..) else {
            return false;
        };
        data = rest;
    }
    if data.is_empty() {
        return true;
    }
    data.starts_with(b"TREE")
        && data.get(4..8).is_some_and(|size| {
            u32::from_be_bytes(size.try_into().unwrap()) as usize == data.len() - 8
        })
}

fn restore(root: &Root, link: &Linked, proof: &Path, destination: &Path) -> io::Result<()> {
    let tree = output(
        &mut isolated(proof, &["ls-tree", "-rlz", &link.commit]),
        "cannot enumerate fetched tree",
    )?;
    let mut bytes = 0u64;
    let mut count = 0;
    for line in tree.split(|b| *b == 0).filter(|line| !line.is_empty()) {
        count += 1;
        let tab = line
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| io::Error::other("invalid tree entry"))?;
        let (header, name) = (&line[..tab], &line[tab + 1..]);
        let fields: Vec<_> = std::str::from_utf8(header)
            .map_err(io::Error::other)?
            .split_whitespace()
            .collect();
        require(
            matches!(fields.as_slice(), ["100644" | "100755", "blob", _, _]),
            "submodules or unsupported Git modes",
        )?;
        require(
            !name.split(|b| *b == b'/').any(|part| {
                [
                    b".git".as_slice(),
                    b".gitignore",
                    b".gitattributes",
                    b".gitmodules",
                    b".fsgc-pin",
                ]
                .iter()
                .any(|blocked| part.eq_ignore_ascii_case(blocked))
            }),
            "tree contains nested Git, ignore rules, attributes, submodules or pins",
        )?;
        let size = fields[3].parse::<u64>().map_err(io::Error::other)?;
        bytes = bytes.saturating_add(size);
        require(
            bytes <= LIMIT && count <= MAX_ENTRIES,
            "fetched tree exceeds restore limits",
        )?;
    }
    output(
        &mut isolated(proof, &["read-tree", &link.commit]),
        "cannot build independent index",
    )?;
    let expected = output(
        &mut isolated(proof, &["ls-files", "--stage", "-z"]),
        "cannot inspect independent index",
    )?;
    let index = root.parent(&link.gitdir.join("index"))?;
    let index = files::bytes(
        &files::open_regular(&index, Path::new("index"), false)?,
        PACK_LIMIT,
    )?;
    require(
        plain_index(&index),
        "unsupported index version, flags or extensions",
    )?;
    fs::write(proof.join("candidate-index"), index)?;
    let staged = output(
        isolated(proof, &["ls-files", "--stage", "-z"])
            .env("GIT_INDEX_FILE", proof.join("candidate-index")),
        "cannot read candidate index",
    )?;
    require(
        staged == expected,
        "staged paths or modes differ from fetched commit",
    )?;
    fs::create_dir(destination)?;
    output(
        isolated(proof, &["--work-tree"])
            .arg(destination)
            .args(["checkout-index", "--all"])
            .arg(format!("--prefix={}/", destination.display())),
        "cannot restore fetched contents",
    )?;
    Ok(())
}

fn open_regular(root: &Root, path: &Path) -> io::Result<File> {
    files::open_regular(&root.parent(path)?, files::name(path), false)
}

fn compare(root: &Root, path: &Path, expected: &Root, entries: &Census) -> io::Result<()> {
    let clean = inspect_tree(expected, &expected.path)?;
    require(
        entries.len() == clean.len() + 1 && entries.contains_key(Path::new(".git")),
        "untracked, ignored, missing or extra worktree entries",
    )?;
    let mut remaining = LIMIT;
    for (name, want) in clean {
        let have = entries
            .get(&name)
            .ok_or_else(|| io::Error::other("tracked path missing or extra entry present"))?;
        let source = expected.path.join(&name);
        let local = path.join(&name);
        require(
            want.mode() == have.mode(),
            "worktree file type or mode differs",
        )?;
        if want.is_file() {
            let mut original = open_regular(root, &local)?;
            require(
                stable(have, &original.metadata()?),
                "worktree changed during comparison",
            )?;
            require(
                unsafe {
                    libc::lseek(
                        std::os::fd::AsRawFd::as_raw_fd(&original),
                        0,
                        libc::SEEK_HOLE,
                    )
                } == have.len() as i64
                    || have.len() == 0,
                "sparse file or unsupported extent query",
            )?;
            io::Seek::rewind(&mut original)?;
            let got = files::bytes(&original, remaining)?;
            let wanted = files::bytes(&open_regular(expected, &source)?, remaining)?;
            require(
                !wanted.starts_with(b"version https://git-lfs.github.com/spec/"),
                "Git LFS pointer",
            )?;
            require(
                got == wanted,
                "worktree bytes differ from independent restore",
            )?;
            remaining -= got.len() as u64;
        }
    }
    Ok(())
}

fn observable_activity(path: &Path) -> io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            for location in ["cwd", "root"] {
                if fs::read_link(entry.path().join(location)).is_ok_and(|dir| dir.starts_with(path))
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

pub fn inspect(
    root: &Root,
    item: &Item,
    now: i64,
    budget: &mut PublicBudget,
    quiescent: bool,
    evict_at: Option<&crate::executor::Attempt<'_>>,
) -> io::Result<String> {
    let path = &item.path;
    let link = Linked::open(root, path)?;
    require(
        quiescent,
        "Git removal requires --git-quiescent and exclusive access to both worktrees and shared Git state",
    )?;
    let entries = inspect_tree(root, path)?;
    let state = link.metadata(root)?;
    let dir = &entries[Path::new("")];
    require(
        item.use_known
            && item.inode == dir.ino()
            && item.change == (dir.ctime(), dir.ctime_nsec())
            && entries
                .values()
                .chain(state.values())
                .all(|meta| now.saturating_sub(meta.atime().max(meta.mtime())) >= IDLE),
        "unknown or recent worktree use, or scan identity changed",
    )?;
    require(
        !observable_activity(path)? && !observable_activity(&link.gitdir)?,
        "process is using the worktree or its metadata directory",
    )?;
    let scratch = Root::open_no_symlinks(&std::env::temp_dir())?;
    let scratch_dir = scratch.directory()?;
    let scan_dir = root.directory()?;
    require(
        !scratch.path.starts_with(&root.path)
            && (scratch_dir.metadata()?.dev() != scan_dir.metadata()?.dev()
                || files::mount_id(&scratch_dir)? == files::mount_id(&scan_dir)?),
        "Git proof requires private scratch outside the scan scope; set TMPDIR",
    )?;
    let temp = tempfile::Builder::new()
        .prefix("fsgc-git-")
        .tempdir_in(scratch.path)?;
    let proof = temp.path().join("proof.git");
    fs::create_dir(&proof)?;
    independent_pack(&link, budget, &proof)?;
    let destination = temp.path().join("restored");
    restore(root, &link, &proof, &destination)?;
    compare(root, path, &Root::open(destination)?, &entries)?;
    require(
        evict_at.is_some() || github_live_tip(&link.url, &link.branch, &link.commit, budget),
        "GitHub ref changed during verification",
    )?;
    let fresh = Linked::open(root, path)?;
    require(
        link.gitdir == fresh.gitdir
            && link.common == fresh.common
            && link.url == fresh.url
            && link.branch == fresh.branch
            && link.commit == fresh.commit
            && same_census(&state, &fresh.metadata(root)?)
            && same_census(&entries, &inspect_tree(root, path)?),
        "checkout, Git registration or metadata changed during verification",
    )?;
    let recipe = format!(
        "independent anonymous GitHub restore {} {} at {}; shared branch, objects and refs retained",
        link.url, link.branch, link.commit
    );
    if let Some(attempt) = evict_at {
        require(
            !observable_activity(path)? && !observable_activity(&link.gitdir)?,
            "process is using the worktree or its metadata directory",
        )?;
        let mut opened = vec![open_regular(root, &link.common.join("config"))?];
        for (dir, census) in [(path, &entries), (&link.gitdir, &state)] {
            for (relative, meta) in census.iter().filter(|(_, meta)| meta.is_file()) {
                let file = open_regular(root, &dir.join(relative))?;
                require(
                    stable(meta, &file.metadata()?),
                    "file changed before activity check",
                )?;
                opened.push(file);
            }
        }
        // A write lease detects existing readers, writers and mappings. Downgrade
        // after that check so Git can read its index/files during normal removal.
        let mut leases = Vec::new();
        for file in &opened {
            let mut lease = Lease::acquire(file, true)?;
            lease.allow_readers()?;
            leases.push(lease);
        }
        require(
            !pinned(path)
                && !pinned(&link.gitdir)
                && same_census(&entries, &inspect_tree(root, path)?)
                && same_census(&state, &link.metadata(root)?)
                && leases.iter().all(Lease::intact),
            "pressure, pin, content, metadata or activity changed",
        )?;
        let last = Linked::open(root, path)?;
        require(
            last.gitdir == link.gitdir
                && last.common == link.common
                && last.url == link.url
                && last.branch == link.branch
                && last.commit == link.commit
                && leases.iter().all(Lease::intact),
            "shared Git state changed before removal",
        )?;
        let parent = root.parent(path)?;
        let registration = root.entry(&link.gitdir)?;
        let registration_parent = root.parent(&link.gitdir)?;
        let common = root.entry(&link.common)?;
        let quarantine = files::Quarantine::create(
            &parent,
            files::name(path),
            Some((&link.gitdir, &registration)),
            &recipe,
        )
        .inspect_err(|error| {
            if error.raw_os_error() == Some(libc::ENOSPC) {
                attempt.fatal.set(true);
            }
        })?;
        let ready = (|| {
            attempt.begin(root, &recipe)?;
            require(
                github_live_tip(&link.url, &link.branch, &link.commit, budget)
                    && root.still_at(path, &parent)?
                    && root.still_at(&link.gitdir, &registration_parent)?
                    && quarantine.still_at()?
                    && !pinned(path)
                    && !pinned(&link.gitdir)
                    && same_census(&entries, &inspect_tree(root, path)?)
                    && same_census(&state, &link.metadata(root)?)
                    && leases.iter().all(Lease::intact),
                "Git path, pin, state, activity or live tip changed before removal",
            )?;
            quarantine.authorize()?;
            require(
                leases.iter().all(Lease::intact),
                "Git lease broke before removal",
            )?;
            attempt.remeasure(root)
        })();
        if let Err(error) = ready {
            quarantine.close()?;
            return Err(error);
        }
        let mut command = git_at(&link.common, &["worktree", "remove", "--"]);
        command.arg(path);
        attempt.hold_in(&mut command);
        (|| {
            output(
                &mut command,
                "normal Git worktree removal failed; inspect checkout and registration",
            )?;
            require(
                absent(root, path)
                    && absent(root, &link.gitdir)
                    && crate::providers::git_commit(root, &link.common, &link.branch).as_deref()
                        == Some(&link.commit),
                "Git removal postcondition failed; inspect checkout and registration",
            )?;
            attempt.committed.set(true);
            files::sync_directory(&parent)?;
            files::sync_directory(&registration_parent)?;
            files::sync_directory(&common)?;
            quarantine.close()
        })()
        .inspect_err(|_| attempt.fatal.set(true))?;
    }
    Ok(recipe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn preserves_checkout_metadata() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = Root::open(scratch.path().to_path_buf())?;
        let local = root.path.join("local");
        let restored = root.path.join("restored");
        for dir in [&local, &restored] {
            fs::create_dir(dir)?;
            fs::write(dir.join("tool"), b"plain data")?;
            fs::set_permissions(dir.join("tool"), fs::Permissions::from_mode(0o755))?;
        }
        let pointer = local.join(".git");
        fs::write(&pointer, b"registration")?;
        fs::set_permissions(pointer, fs::Permissions::from_mode(0o644))?;
        let restored = Root::open(restored)?;
        compare(&root, &local, &restored, &inspect_tree(&root, &local)?)?;
        symlink("tool", local.join("link"))?;
        assert!(
            inspect_tree(&root, &local)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );
        fs::remove_file(local.join("link"))?;
        fs::set_permissions(local.join("tool"), fs::Permissions::from_mode(0o644))?;
        assert!(
            compare(&root, &local, &restored, &inspect_tree(&root, &local)?)
                .unwrap_err()
                .to_string()
                .contains("file type or mode differs")
        );
        Ok(())
    }
}
