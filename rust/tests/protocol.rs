use std::fs::{self, File, FileTimes};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn fixture() -> TempDir {
    tempfile::tempdir().unwrap()
}

fn run(root: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fsgc"))
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout).unwrap()
}

fn age(path: &Path) {
    let time = SystemTime::now() - Duration::from_secs(181 * 86_400);
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(time).set_modified(time))
        .unwrap();
}

fn compile(root: &Path, module: &str) -> (PathBuf, PathBuf) {
    let source = root.join(format!("{module}.py"));
    fs::create_dir_all(root).unwrap();
    fs::write(
        &source,
        "raise RuntimeError('must never import the source')\nanswer = 42\n",
    )
    .unwrap();
    age(&source);
    let status = Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-m", "py_compile"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let cache = fs::read_dir(root.join("__pycache__"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{module}.cpython-"))
        })
        .unwrap();
    age(&cache);
    (source, cache)
}

const PRESSURE: &str = "18446744073709551615";

#[test]
fn suggests_and_explains_without_changing_tree() {
    let root = fixture();
    let (source, cache) = compile(root.path(), "sample");
    let plain = run(root.path(), &[]);
    assert!(plain.contains("candidate tier=Local"));
    assert!(plain.contains("verified bytes="));
    assert!(!plain.contains("would-evict"));
    let dry = run(
        root.path(),
        &["--auto", "--dry-run", "--min-free-bytes", PRESSURE],
    );
    assert!(dry.contains("would-evict tier=Local"), "{dry}");
    assert!(dry.contains("sha256="));
    assert!(source.exists() && cache.exists());
}

#[test]
fn evicts_only_under_pressure_and_remeasures() {
    let root = fixture();
    let (source, cache) = compile(root.path(), "sample");
    let other = cache.parent().unwrap().join("unique-note");
    fs::write(&other, "keep").unwrap();
    let before = run(root.path(), &["--auto", "--min-free-bytes", "0"]);
    assert!(before.contains("free-space target met"));
    assert!(cache.exists());
    let after = run(root.path(), &["--auto", "--min-free-bytes", PRESSURE]);
    assert!(after.contains("evicted tier=Local"), "{after}");
    assert!(after.contains("available_bytes_after="));
    assert!(!cache.exists());
    assert!(source.exists() && other.exists());
    assert_eq!(fs::read_dir(other.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn preserves_active_pinned_unknown_modified_and_shared_files() {
    let root = fixture();
    let (_, active) = compile(&root.path().join("active"), "sample");
    let (_, pinned) = compile(&root.path().join("pinned"), "sample");
    fs::write(root.path().join("pinned/.fsgc-pin"), "").unwrap();
    let (changed, invalid) = compile(&root.path().join("changed"), "sample");
    fs::write(&changed, "answer = 43\n").unwrap();
    age(&changed);
    let (gone, orphan) = compile(&root.path().join("orphan"), "sample");
    fs::remove_file(gone).unwrap();
    let (_, shared) = compile(&root.path().join("shared"), "sample");
    fs::hard_link(&shared, root.path().join("other-link")).unwrap();
    let (_, recent) = compile(&root.path().join("recent"), "sample");
    File::open(&recent)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(SystemTime::now()))
        .unwrap();
    let held = File::open(&active).unwrap();

    let result = run(root.path(), &["--auto", "--min-free-bytes", PRESSURE]);
    assert!(result.contains("active or lease unavailable"), "{result}");
    assert!(result.contains("ancestor or cache pin"), "{result}");
    assert!(result.contains("did not reproduce exact bytes"), "{result}");
    assert!(result.contains("unsupported ownership, links"), "{result}");
    assert!(result.contains("recent access or modification"), "{result}");
    drop(held);
    for file in [active, pinned, invalid, orphan, shared, recent] {
        assert!(file.exists(), "{file:?}");
    }
}

#[test]
fn ranks_classes_and_keeps_review_only_data() {
    let root = fixture();
    let (source, cache) = compile(root.path(), "sample");
    let target = root.path().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("CACHEDIR.TAG"), "marker").unwrap();
    let deps = root.path().join("node_modules");
    fs::create_dir_all(&deps).unwrap();
    fs::write(deps.join("package.json"), "{}").unwrap();
    let linked = root.path().join("linked");
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join(".git"), "gitdir: missing").unwrap();
    fs::write(linked.join(".ignored"), "unique").unwrap();
    let dl = root.path().join("Downloads");
    fs::create_dir_all(&dl).unwrap();
    let download = dl.join("large.dat");
    File::create(&download)
        .unwrap()
        .set_len(600 * 1024 * 1024)
        .unwrap();
    symlink(&source, cache.with_file_name("link.cpython-312.pyc")).unwrap();
    let output = run(
        root.path(),
        &[
            "--auto",
            "--dry-run",
            "--min-free-bytes",
            PRESSURE,
            "--remote-probes",
            "0",
        ],
    );
    let agenda: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("suggest tier=") || line.starts_with("would-evict tier="))
        .collect();
    let idx = |tier| agenda.iter().position(|line| line.contains(tier)).unwrap();
    assert!(idx("tier=Local") < idx("tier=Public"));
    assert!(idx("tier=Public") < idx("tier=GitHub"));
    assert!(idx("tier=GitHub") < idx("tier=Downloads"));
    assert!(!output.contains("link.cpython"));
    assert!(agenda[idx("tier=Downloads")].contains("estimated_bytes=0"));
    let result = run(
        root.path(),
        &[
            "--auto",
            "--min-free-bytes",
            PRESSURE,
            "--remote-probes",
            "0",
        ],
    );
    assert!(result.contains("evicted tier=Local"), "{result}");
    assert!(
        target.exists() && deps.exists() && linked.join(".ignored").exists() && download.exists()
    );
}

#[test]
#[ignore = "requires anonymous network access to static.crates.io"]
fn public_archive_matches_and_cannot_authorize_modified_payload() {
    let root = fixture();
    let cache = root
        .path()
        .join(".cargo/registry/cache/index.crates.io-1949cf8c6b5b557f");
    fs::create_dir_all(&cache).unwrap();
    let archive = cache.join("cfg-if-1.0.0.crate");
    let origin = "https://static.crates.io/crates/cfg-if/cfg-if-1.0.0.crate";
    let download = Command::new("/usr/bin/curl")
        .env_clear()
        .args(["-qfsS", "--max-time", "8", origin])
        .output()
        .unwrap();
    assert!(download.status.success());
    fs::write(&archive, &download.stdout).unwrap();
    age(&archive);
    let dry = run(
        root.path(),
        &["--auto", "--dry-run", "--min-free-bytes", PRESSURE],
    );
    assert!(dry.contains("would-evict tier=Public"), "{dry}");
    let mut modified = download.stdout.clone();
    modified[0] ^= 1;
    fs::write(&archive, &modified).unwrap();
    age(&archive);
    let result = run(root.path(), &["--auto", "--min-free-bytes", PRESSURE]);
    assert!(result.contains("local file differs"), "{result}");
    assert_eq!(fs::read(&archive).unwrap(), modified);
    fs::write(&archive, &download.stdout).unwrap();
    age(&archive);
    let result = run(root.path(), &["--auto", "--min-free-bytes", PRESSURE]);
    assert!(result.contains("evicted tier=Public"), "{result}");
    assert!(!archive.exists());
}
