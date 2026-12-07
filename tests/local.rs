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
    let _volume = VOLUME.lock().unwrap();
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
    let _volume = VOLUME.lock().unwrap();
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
    let _volume = VOLUME.lock().unwrap();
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
