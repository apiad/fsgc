use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};
static VOLUME: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn run(root: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fsgc"))
        .args(args)
        .arg(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn old(path: &Path) {
    let t = SystemTime::now() - Duration::from_secs(40 * 86400);
    fs::File::open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_accessed(t).set_modified(t))
        .unwrap();
}
#[test]
fn offline_project_review_and_verified_downloads() {
    let _volume = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("Downloads");
    fs::create_dir(&dir).unwrap();
    let project = root.path().join("site");
    fs::create_dir_all(project.join("node_modules")).unwrap();
    fs::write(project.join("package.json"), "{}").unwrap();
    fs::write(project.join("node_modules/payload"), b"example").unwrap();
    let data = vec![42u8; 2 << 20];
    let keeper = dir.join("report.bin");
    let copy = dir.join("report (1).bin");
    let unique = dir.join("report (2).bin");
    for p in [&keeper, &copy, &unique] {
        fs::write(p, &data).unwrap();
    }
    use std::os::unix::fs::FileExt;
    fs::OpenOptions::new()
        .write(true)
        .open(&unique)
        .unwrap()
        .write_at(&[0], 1000)
        .unwrap();
    old(&copy);
    old(&unique);
    let output = run(root.path(), &[]);
    assert!(
        output.contains("Node dependencies") && output.contains("verify local copy"),
        "{output}"
    );
    assert!(copy.exists());
    let output = run(root.path(), &["--auto", "10gb"]);
    assert!(
        !copy.exists() && keeper.exists() && unique.exists(),
        "{output}"
    );
    assert_eq!(fs::read(keeper).unwrap(), data);
    assert!(
        output.contains("contents differ") && output.contains("remaining"),
        "{output}"
    );
}
#[test]
fn recent_and_linked_copies_survive() {
    let _volume = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let d = root.path().join("Downloads");
    fs::create_dir(&d).unwrap();
    let original = d.join("archive");
    fs::write(&original, vec![1u8; 1 << 20]).unwrap();
    let linked = d.join("archive (1)");
    fs::hard_link(&original, &linked).unwrap();
    let recent = d.join("archive (2)");
    fs::copy(&original, &recent).unwrap();
    run(root.path(), &["--auto", "1mb"]);
    assert!(linked.exists() && recent.exists());
}

#[test]
fn positive_target_stops_before_unrelated_subtree() {
    let _volume = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("Downloads");
    fs::create_dir(&dir).unwrap();
    let project = root.path().join("unrelated");
    fs::create_dir_all(project.join("node_modules")).unwrap();
    fs::write(project.join("package.json"), "{}").unwrap();
    let original = dir.join("sample.bin");
    let copy = dir.join("sample (1).bin");
    fs::write(&original, vec![4u8; 2 << 20]).unwrap();
    fs::copy(&original, &copy).unwrap();
    old(&copy);
    let output = run(root.path(), &["--auto", "1b"]);
    assert!(!copy.exists() && original.exists(), "{output}");
    assert!(
        output.contains("remaining 0 B") && !output.contains("Node dependencies"),
        "{output}"
    );
}

fn age_tree(p: &Path, days: u64) {
    if p.is_symlink() {
        return;
    }
    if p.is_dir() {
        for e in fs::read_dir(p).unwrap() {
            age_tree(&e.unwrap().path(), days);
        }
    }
    let t = SystemTime::now() - Duration::from_secs(days * 86400);
    fs::File::open(p)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(t))
        .unwrap();
}
fn environment(base: &Path, name: &str, days: u64, size: usize) -> std::path::PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{PermissionsExt, symlink};
    let project = base.join("worktrees").join(name);
    let env = project.join(".venv");
    let site = env.join("lib/python3.13/site-packages");
    let info = site.join("demo-1.dist-info");
    let base_bin = base.join("interpreter/bin");
    fs::create_dir_all(&base_bin).unwrap();
    fs::write(base_bin.join("python"), "local interpreter fixture").unwrap();
    fs::create_dir_all(&info).unwrap();
    fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(env.join("bin")).unwrap();
    symlink(base_bin.join("python"), env.join("bin/python")).unwrap();
    fs::write(env.join(".lock"), "").unwrap();
    fs::set_permissions(env.join(".lock"), fs::Permissions::from_mode(0o666)).unwrap();
    fs::write(
        env.join("pyvenv.cfg"),
        format!(
            "home = {}\nuv = 1\ninclude-system-site-packages = false\n",
            base_bin.display()
        ),
    )
    .unwrap();
    fs::write(
        project.join("pyproject.toml"),
        "[project]\nname='fixture'\n",
    )
    .unwrap();
    fs::write(
        project.join("uv.lock"),
        "[[package]]\nname='demo'\nversion='1'\n",
    )
    .unwrap();
    let meta = b"Name: demo\nVersion: 1\n";
    fs::write(info.join("METADATA"), meta).unwrap();
    let bytes = vec![42u8; size];
    fs::write(site.join("demo.py"), &bytes).unwrap();
    let record = format!(
        "demo.py,sha256={},{}\ndemo-1.dist-info/METADATA,sha256={},{}\ndemo-1.dist-info/RECORD,,\n",
        URL_SAFE_NO_PAD.encode(Sha256::digest(&bytes)),
        size,
        URL_SAFE_NO_PAD.encode(Sha256::digest(meta)),
        meta.len()
    );
    fs::write(info.join("RECORD"), &record).unwrap();
    let cached = base.join("cache/archive-v0/example");
    fs::create_dir_all(cached.join("demo-1.dist-info")).unwrap();
    fs::write(cached.join("demo-1.dist-info/RECORD"), record).unwrap();
    fs::write(cached.join("demo-1.dist-info/METADATA"), meta).unwrap();
    fs::write(cached.join("demo.py"), bytes).unwrap();
    age_tree(&project, days);
    project
}
fn auto_env(base: &Path, root: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fsgc"))
        .args(["--auto", "1b"])
        .arg(root)
        .env("UV_CACHE_DIR", base.join("cache"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    text.into()
}
#[test]
fn older_weighted_environment_is_removed_and_restorable() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let b = temp.path();
    let old = environment(b, "old", 40, 2 << 20);
    let recent = environment(b, "new", 3, 3 << 20);
    let out = auto_env(b, &b.join("worktrees"));
    assert!(
        !old.join(".venv").exists() && recent.join(".venv").exists(),
        "{out}"
    );
    let recovery = fs::read_dir(&old)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("environment.tar.gz"))
        .find(|p| p.is_file())
        .unwrap();
    let restore = tempfile::tempdir().unwrap();
    tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(recovery).unwrap(),
    ))
    .unpack(restore.path())
    .unwrap();
    assert_eq!(
        fs::read(
            restore
                .path()
                .join(".venv/lib/python3.13/site-packages/demo.py")
        )
        .unwrap(),
        vec![42u8; 2 << 20]
    );
    assert!(restore.path().join(".venv/bin/python").is_symlink());
}
#[test]
fn modified_unknown_busy_and_uncached_environments_survive() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let b = temp.path();
    let project = environment(b, "protected", 30, 1 << 20);
    let env = project.join(".venv");
    let extra = env.join("evidence.txt");
    fs::write(&extra, "keep").unwrap();
    age_tree(&project, 30);
    let out = auto_env(b, &project);
    assert!(out.contains("outside package inventory"), "{out}");
    fs::remove_file(extra).unwrap();
    let payload = env.join("lib/python3.13/site-packages/demo.py");
    fs::write(&payload, b"changed").unwrap();
    age_tree(&project, 30);
    let out = auto_env(b, &project);
    assert!(out.contains("modified installed file"), "{out}");
    let child = Command::new("sleep")
        .arg("60")
        .current_dir(&project)
        .spawn()
        .unwrap();
    let mut child = child;
    let out = auto_env(b, &project);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(out.contains("references the worktree"), "{out}");
    fs::rename(
        b.join("cache/archive-v0/example/demo-1.dist-info"),
        b.join("absent"),
    )
    .unwrap();
    let out = auto_env(b, &project);
    assert!(out.contains("missing cached package"), "{out}");
    assert!(payload.exists());
}
