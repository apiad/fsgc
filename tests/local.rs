use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};
static VOLUME: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[test]
fn percentage_uses_filesystem_capacity_and_rejects_invalid_input() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let root = tempfile::tempdir().unwrap();
    let p = CString::new(root.path().as_os_str().as_bytes()).unwrap();
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(p.as_ptr(), &mut stat) }, 0);
    let expected = (u128::from(stat.f_blocks) * u128::from(stat.f_frsize)).div_ceil(10);
    let output = run(root.path(), &["--auto", "10%"]);
    assert!(
        output.contains(&format!("additional target {expected} bytes")),
        "{output}"
    );
    for bad in ["0%", "101%", "0.5%", "-1%"] {
        let result = Command::new(env!("CARGO_BIN_EXE_fsgc"))
            .args(["--auto", bad])
            .arg(root.path())
            .output()
            .unwrap();
        assert!(!result.status.success(), "{bad}");
    }
}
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
    let (_, retained) = output.split_once("Largest retained candidates").unwrap();
    assert!(retained.contains("report (2).bin") && retained.contains("contents differ"));
    assert!(!retained.contains("report (1).bin"));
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
    let source = br#"{"url":"file:///offline/demo.whl","archive_info":{}}"#;
    fs::write(info.join("direct_url.json"), source).unwrap();
    fs::write(site.join("demo.py"), &bytes).unwrap();
    let record = format!(
        "demo.py,sha256={},{}\ndemo-1.dist-info/METADATA,sha256={},{}\ndemo-1.dist-info/direct_url.json,sha256={},{}\ndemo-1.dist-info/RECORD,,\n",
        URL_SAFE_NO_PAD.encode(Sha256::digest(&bytes)),
        size,
        URL_SAFE_NO_PAD.encode(Sha256::digest(meta)),
        meta.len(),
        URL_SAFE_NO_PAD.encode(Sha256::digest(source)),
        source.len()
    );
    fs::write(info.join("RECORD"), &record).unwrap();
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
    fs::rename(old.join(".venv"), old.join("env25")).unwrap();
    let out = auto_env(b, &b.join("worktrees"));
    assert!(
        !old.join("env25").exists() && recent.join(".venv").exists(),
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
                .join("env25/lib/python3.13/site-packages/demo.py")
        )
        .unwrap(),
        vec![42u8; 2 << 20]
    );
    assert!(restore.path().join("env25/bin/python").is_symlink());
}
#[test]
fn modified_unknown_and_busy_environments_survive() {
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
    assert!(payload.exists());
}

#[test]
fn cargo_cache_keeps_unknown_files_and_restores_a_verified_build_artifact() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("detached-build");
    let profile = target.join("debug");
    let deps = profile.join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::create_dir(profile.join(".fingerprint")).unwrap();
    fs::write(profile.join(".cargo-lock"), b"").unwrap();
    fs::write(target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n").unwrap();
    let artifact = "libdemo-0123456789abcdef.rlib";
    let bytes = vec![1; 2 << 20];
    fs::write(deps.join(artifact), &bytes).unwrap();
    let alias = "libalias-0123456789abcdef.rlib";
    fs::hard_link(deps.join(artifact), deps.join(alias)).unwrap();
    fs::write(deps.join("experiment.notes"), b"retain").unwrap();
    age_tree(&target, 10);
    let output = run(tmp.path(), &["--auto", "1b"]);
    assert!(
        deps.join("experiment.notes").exists() && output.contains("outside package inventory"),
        "{output}"
    );
    fs::remove_file(deps.join("experiment.notes")).unwrap();
    let staged = deps.join("rmetaAbc123/full.rmeta");
    fs::create_dir(staged.parent().unwrap()).unwrap();
    fs::write(&staged, b"personal notes").unwrap();
    age_tree(&target, 10);
    assert!(run(tmp.path(), &["--auto", "1b"]).contains("unrecognized compiler metadata"));
    fs::write(&staged, b"rust\0\0\0\x0aartifact").unwrap();
    age_tree(&target, 10);
    let output = run(tmp.path(), &["--auto", "1b"]);
    assert!(!deps.exists() && output.contains("Removed"), "{output}");
    let archive = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .map(|e| e.path().join("cache.tar.gz"))
        .find(|p| p.is_file())
        .unwrap();
    tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(archive).unwrap(),
    ))
    .unpack(&profile)
    .unwrap();
    assert_eq!(fs::read(deps.join(artifact)).unwrap(), bytes);
    assert_eq!(fs::read(staged).unwrap(), b"rust\0\0\0\x0aartifact");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::metadata(deps.join(artifact)).unwrap().ino(),
        fs::metadata(deps.join(alias)).unwrap().ino()
    );
}

#[test]
fn editable_package_requires_retained_project_identity_and_preserves_source() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let project = environment(tmp.path(), "editable", 20, 2 << 20);
    let env = project.join(".venv");
    let info = env.join("lib/python3.13/site-packages/demo-1.dist-info");
    let source = project.join("src-package");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("source.py"), "local-only work").unwrap();
    fs::write(
        source.join("pyproject.toml"),
        "[project]\nname='different'\n",
    )
    .unwrap();
    let provenance = serde_json::json!({"url": format!("file://{}",source.display()),"dir_info":{"editable":true}}).to_string();
    fs::write(info.join("direct_url.json"), &provenance).unwrap();
    let record = fs::read_to_string(info.join("RECORD")).unwrap();
    let record = record
        .lines()
        .map(|line| {
            if line.starts_with("demo-1.dist-info/direct_url.json,") {
                format!(
                    "demo-1.dist-info/direct_url.json,sha256={},{}",
                    URL_SAFE_NO_PAD.encode(Sha256::digest(provenance.as_bytes())),
                    provenance.len()
                )
            } else {
                line.into()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(info.join("RECORD"), record).unwrap();
    age_tree(&project, 20);
    let refused = auto_env(tmp.path(), &project);
    assert!(
        refused.contains("editable project identity is uncertain") && env.is_dir(),
        "{refused}"
    );
    fs::write(source.join("pyproject.toml"), "[project]\nname='demo'\n").unwrap();
    let removed = auto_env(tmp.path(), &project);
    assert!(removed.contains("Removed") && !env.exists(), "{removed}");
    assert_eq!(
        fs::read_to_string(source.join("source.py")).unwrap(),
        "local-only work"
    );
}

#[test]
fn stdlib_environment_requires_its_local_base_interpreter() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let project = environment(tmp.path(), "stdlib", 15, 2 << 20);
    let env = project.join(".venv");
    fs::remove_file(env.join(".lock")).unwrap();
    let base = tmp.path().join("interpreter/bin");
    for (name, expected) in [("absent", false), ("python", true)] {
        let cfg = format!(
            "home = {}\ninclude-system-site-packages = false\nexecutable = {}\ncommand = {} -m venv {}\n",
            base.display(),
            base.join(name).display(),
            base.join("python").display(),
            env.display()
        );
        fs::write(env.join("pyvenv.cfg"), cfg).unwrap();
        age_tree(&project, 15);
        let output = auto_env(tmp.path(), &project);
        assert_eq!(output.contains("Removed"), expected, "{output}");
        assert_eq!(env.exists(), !expected, "{output}");
    }
}

#[test]
fn metadata_caches_keep_unknown_entries_and_restore_their_generated_data() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    for mypy in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("cache");
        let (unit, entry, tag) = if mypy {
            (
                "3.12",
                "pkg/sample.meta.json",
                "\n# This file is a cache directory tag automatically created by mypy.",
            )
        } else {
            ("simple-v21", "pypi/demo.rkyv", "")
        };
        let dir = base.join(unit);
        let file = dir.join(entry);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            base.join("CACHEDIR.TAG"),
            format!("Signature: 8a477f597d28d172789f06886806bc55{tag}\n"),
        )
        .unwrap();
        if !mypy {
            fs::create_dir(base.join("archive-v0")).unwrap();
            fs::write(base.join(".lock"), b"").unwrap();
        }
        let bytes = vec![3; 2 << 20];
        fs::write(&file, &bytes).unwrap();
        fs::write(dir.join("notes.txt"), b"experiment").unwrap();
        age_tree(&base, 10);
        let kept = run(tmp.path(), &["--auto", "1b"]);
        assert!(
            dir.join("notes.txt").exists() && kept.contains("outside package inventory"),
            "{kept}"
        );
        fs::remove_file(dir.join("notes.txt")).unwrap();
        age_tree(&base, 10);
        let result = run(tmp.path(), &["--auto", "1b"]);
        assert!(!dir.exists() && result.contains("Removed"), "{result}");
        let a = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .map(|e| e.path().join("cache.tar.gz"))
            .find(|p| p.is_file())
            .unwrap();
        tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(a).unwrap()))
            .unpack(&base)
            .unwrap();
        assert_eq!(fs::read(file).unwrap(), bytes);
        if !mypy {
            assert!(base.join("archive-v0").is_dir());
        }
    }
}

#[test]
fn shared_payload_survives_eviction_of_its_external_cache_name() {
    use std::os::unix::fs::MetadataExt;
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let project = environment(tmp.path(), "shared", 20, 4 << 20);
    let env = project.join(".venv");
    let payload = Path::new("lib/python3.13/site-packages/demo.py");
    let external = tmp.path().join("cached-package-file");
    fs::hard_link(env.join(payload), &external).unwrap();
    let inode = fs::metadata(&external).unwrap().ino();
    fs::write(env.join("bin/activate"), vec![7; 1 << 20]).unwrap();
    age_tree(&project, 20);
    let output = auto_env(tmp.path(), &project);
    assert!(!env.exists() && output.contains("Removed"), "{output}");
    let recovery = fs::read_dir(&project)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("private-files.tar.gz").is_file())
        .unwrap();
    assert!(recovery.join("RESTORE.txt").is_file());
    assert_eq!(
        fs::metadata(recovery.join("retained").join(payload))
            .unwrap()
            .ino(),
        inode
    );
    fs::remove_file(external).unwrap();
    // Restore into a vacant original location, then overlay the private files.
    fs::rename(recovery.join("retained"), &env).unwrap();
    tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(recovery.join("private-files.tar.gz")).unwrap(),
    ))
    .unpack(&project)
    .unwrap();
    assert_eq!(fs::metadata(env.join(payload)).unwrap().ino(), inode);
    assert_eq!(fs::read(env.join(payload)).unwrap(), vec![42; 4 << 20]);
    assert_eq!(
        fs::read(env.join("bin/activate")).unwrap(),
        vec![7; 1 << 20]
    );
}

#[test]
fn old_standalone_environment_needs_a_conventional_path_and_no_tool_receipt() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    let original = environment(tmp.path(), "scratch", 35, 2 << 20);
    let project = tmp.path().join("experiment");
    fs::rename(original, &project).unwrap();
    for marker in ["pyproject.toml", "uv.lock"] {
        fs::remove_file(project.join(marker)).unwrap();
    }
    let venv = project.join(".venv");
    age_tree(&project, 29);
    let young = auto_env(tmp.path(), &project);
    assert!(venv.is_dir() && !young.contains("Removed"), "{young}");
    fs::write(venv.join("uv-receipt.toml"), "managed tool").unwrap();
    age_tree(&project, 35);
    let managed = auto_env(tmp.path(), &project);
    assert!(venv.is_dir() && !managed.contains("Removed"), "{managed}");
    fs::remove_file(venv.join("uv-receipt.toml")).unwrap();
    age_tree(&project, 35);
    let old = auto_env(tmp.path(), &project);
    assert!(!venv.exists() && old.contains("Removed"), "{old}");
}

#[test]
fn empty_installer_staging_entry_needs_a_signed_sibling() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let project = environment(tmp.path(), "installer", 30, 2 << 20);
    let staging = project.join(".venv/lib/python3.13/site-packages/.tmpAb123C");
    fs::create_dir(&staging).unwrap();
    let unknown = staging.join("notes");
    fs::write(&unknown, b"").unwrap();
    age_tree(&project, 30);
    assert!(auto_env(tmp.path(), &project).contains("outside package inventory"));
    fs::remove_file(unknown).unwrap();
    let partial = staging.join("demo.py");
    fs::write(&partial, b"changed").unwrap();
    age_tree(&project, 30);
    assert!(auto_env(tmp.path(), &project).contains("outside package inventory"));
    fs::write(&partial, b"").unwrap();
    age_tree(&project, 30);
    assert!(auto_env(tmp.path(), &project).contains("Removed"));
}

#[test]
fn untagged_cargo_requires_compiler_profile_and_matching_library() {
    let _guard = VOLUME.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    let profile = target.join("release");
    let fp = profile.join(".fingerprint/demo-0123456789abcdef");
    let deps = profile.join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::create_dir_all(&fp).unwrap();
    fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='demo'").unwrap();
    fs::write(profile.join(".cargo-lock"), b"").unwrap();
    fs::write(deps.join("libdemo-0123456789abcdef.rlib"), vec![7; 2 << 20]).unwrap();
    fs::write(target.join(".rustc_info.json"), br#"{"rustc_fingerprint":1,"outputs":{"1":{"success":true,"stdout":"rustc 1.90\nhost: x86_64-unknown-linux-gnu\nrelease: 1.90\n"}}}"#).unwrap();
    fs::write(fp.join("lib-demo.json"), b"{}").unwrap();
    age_tree(&target, 10);
    assert!(!run(tmp.path(), &["--auto", "1b"]).contains("Removed"));
    fs::write(
        fp.join("lib-demo.json"),
        br#"{"rustc":1,"target":2,"deps":[]}"#,
    )
    .unwrap();
    fs::write(profile.join("libdemo.so"), b"retained binary").unwrap();
    fs::write(deps.join("libdemo.so"), b"retained binary").unwrap();
    fs::write(
        deps.join("demo.d"),
        format!(
            "{}: src/lib.rs\n{}: src/lib.rs\n",
            deps.join("demo.d").display(),
            deps.join("libdemo.so").display()
        ),
    )
    .unwrap();
    age_tree(&target, 10);
    assert!(run(tmp.path(), &["--auto", "1b"]).contains("outside package inventory"));
    fs::remove_file(deps.join("libdemo.so")).unwrap();
    fs::hard_link(profile.join("libdemo.so"), deps.join("libdemo.so")).unwrap();
    age_tree(&target, 10);
    let output = run(tmp.path(), &["--auto", "1b"]);
    assert!(!deps.exists() && output.contains("Removed"), "{output}");
    assert_eq!(
        fs::read(profile.join("libdemo.so")).unwrap(),
        b"retained binary"
    );
}
