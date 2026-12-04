"""Offline installed Linux release regressions, using disposable data only."""

import argparse
import ctypes
import fcntl
import os
import shutil
import signal
import subprocess
import struct
import tempfile
import time
from pathlib import Path

from installed_scan import OLD, PRESSURE, PYTHON, build_pyc, line, stamp


def scan(cli, root, *options):
    return subprocess.run([cli, root, *PRESSURE, *options], text=True, capture_output=True,
                          timeout=15)


def fixture(base):
    source = base / "scope" / "Downloads" / "module.py"
    source.parent.mkdir(parents=True)
    source.write_text("value = '" + "x" * 8192 + "'\n")
    source.chmod(0o644)
    stamp(source, OLD, OLD)
    tag = subprocess.check_output([*PYTHON, "-c", "import sys; print(sys.implementation.cache_tag)"],
                                  text=True).strip()
    pyc = source.parent / "__pycache__" / f"module.{tag}.pyc"
    build_pyc(source, pyc, "TIMESTAMP", 0)
    pyc.chmod(0o644)
    stamp(source, OLD, OLD)
    stamp(pyc, OLD, OLD)
    return source, pyc


def chattr(flag, path):
    subprocess.run(["chattr", flag, path], check=True)


def flags(cli, base):
    _, pyc = fixture(base)
    chattr("+d", pyc)
    result = scan(cli, base / "scope", "--dry-run")
    assert any(row.startswith("suggest ") and f'path="{pyc}"' in row
               and "unsupported ownership" in row for row in result.stdout.splitlines()), result.stdout
    assert "d" in subprocess.check_output(["lsattr", pyc], text=True).split()[0]


def public_flags(cli, base):
    scope = base / "scope"
    paths = (scope / "registry/cache/index.crates.io-1949cf8c6b5b557f/proof-1.0.0.crate",
             scope / "models--owner--model/snapshots" / ("a" * 40) / "weights.bin")
    for path in paths:
        path.parent.mkdir(parents=True)
        path.write_bytes(b"public fixture" * 1024)
        chattr("+d", path)
        stamp(path, OLD, OLD)
    result = scan(cli, scope, "--dry-run")
    result.check_returncode()
    for path in paths:
        assert "unsupported ownership, links" in line(result.stdout, "suggest", path), result.stdout
        assert "d" in subprocess.check_output(["lsattr", path], text=True).split()[0]


def gid(cli, base):
    _, pyc = fixture(base)
    groups = set(os.getgroups()) - {os.getegid()}
    if not groups and os.geteuid() != 0:
        print("skip alternate gid: no supplementary group")
        return
    os.chown(pyc, -1, min(groups) if groups else 65534)
    result = scan(cli, base / "scope", "--dry-run")
    assert any(row.startswith("suggest ") and f'path="{pyc}"' in row
               and "unsupported ownership" in row for row in result.stdout.splitlines()), result.stdout


def cross_tier(cli, base, dry):
    source, pyc = fixture(base)
    recovery = base / "retained"
    recovery.mkdir()
    (recovery / ".fsgc-pin").touch()
    copy = recovery / source.name
    shutil.copy2(source, copy)
    stamp(source, OLD, OLD)
    stamp(copy, OLD, OLD)
    os.setxattr(copy, "user.fsgc.recovery", b"1")
    result = scan(cli, base / "scope", "--download-min-bytes", "1",
                  "--download-recovery-root", recovery, *(["--dry-run"] if dry else []))
    result.check_returncode()
    line(result.stdout, "would-evict" if dry else "evicted", pyc)
    assert source.exists()
    assert any(row.startswith("suggest ") and f'path="{source}"' in row
               and "retained source" in row for row in result.stdout.splitlines()), result.stdout
    if not dry:
        result = scan(cli, base / "scope", "--download-min-bytes", "1",
                      "--download-recovery-root", recovery, "--dry-run")
        line(result.stdout, "would-evict", source)


def preview_contention(cli, base):
    recovery = base / "retained"
    downloads = base / "scope" / "Downloads"
    for path in (recovery, downloads):
        path.mkdir(parents=True)
    (recovery / ".fsgc-pin").touch()
    candidate, copy = downloads / "asset.bin", recovery / "asset.bin"
    for path in (candidate, copy):
        path.write_bytes(b"data" * 4096)
        stamp(path, OLD, OLD)
    os.setxattr(copy, "user.fsgc.recovery", b"1")
    paths = (candidate, copy, recovery, downloads, downloads.parent)
    for path in paths:
        stamp(path, OLD, OLD)

    def snapshot():
        return [(s.st_mode, s.st_uid, s.st_gid, s.st_atime_ns, s.st_mtime_ns, s.st_ctime_ns)
                for s in map(Path.stat, paths)]

    before = snapshot()
    trace = base / "lease.trace"
    cmd = [cli, base / "scope", *PRESSURE, "--download-min-bytes", "1",
           "--download-recovery-root", recovery]
    with os.fdopen(os.open(candidate, os.O_RDONLY | os.O_NOATIME), "rb"):
        output = subprocess.check_output(["strace", "-f", "-e", "trace=fcntl", "-o", trace,
                                          *cmd, "--dry-run"], text=True, timeout=15)
        assert "F_SETLEASE" not in trace.read_text(), output
        line(output, "would-evict", candidate)
        active = subprocess.check_output(cmd, text=True, timeout=15)
        assert "active or lease unavailable" in line(active, "suggest", candidate)
    assert snapshot() == before


def foreign_directory(cli, base):
    base.chmod(0o755)
    scope = base / "scope"
    foreign = scope / "foreign"
    foreign.mkdir(parents=True)
    (foreign / "file").touch()
    # The fixture user owns the foreign child and the scan UID owns the root.
    switch = ["sudo", "-n"] if os.geteuid() != 0 else []
    subprocess.run([*switch, "chown", "65534:65534", scope], check=True)
    stamp(foreign, OLD, OLD)
    before = foreign.stat().st_atime_ns
    try:
        subprocess.run([*switch, "setpriv", "--reuid=65534", "--regid=65534", "--clear-groups",
                        cli, scope, *PRESSURE, "--dry-run"], check=True, capture_output=True)
        assert foreign.stat().st_atime_ns == before
    finally:
        subprocess.run([*switch, "chown", f"{os.geteuid()}:{os.getegid()}", scope], check=True)


def symlink_root(cli, base):
    root = base / "scope"
    root.mkdir()
    alias = root / "alias"
    alias.symlink_to(root)
    os.utime(alias, (OLD, OLD), follow_symlinks=False)
    before = alias.lstat().st_atime_ns
    result = scan(cli, alias, "--dry-run")
    assert result.returncode != 0 and alias.lstat().st_atime_ns == before, result


def interrupt(cli, root, pyc, base, stage):
    # Pause the parent at the next rename after creation, or after authorization.
    trace = base / "interrupt.trace"
    cmd = ["strace", "-qq", "-o", trace, "-e", "trace=renameat2",
           "-e", "inject=renameat2:delay_enter=4s:when=1",
           cli, root, *PRESSURE]
    if stage == "authorized":
        cmd[7] = "inject=renameat2:delay_exit=4s:when=2"
    process = subprocess.Popen(cmd, start_new_session=True, stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            records = list(pyc.parent.glob(f".fsgc-quarantine-*/{stage}"))
            if records and records[0].stat().st_size:
                return records[0]
            assert process.poll() is None
            time.sleep(0.01)
        raise AssertionError("quarantine record did not appear")
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
        process.wait(timeout=5)


def precommit_flags(cli, base):
    _, pyc = fixture(base)
    root = base / "scope"
    with subprocess.Popen(["strace", "-D", "-qq", "-o", base / "stage.trace", "-e", "trace=renameat2",
                           "-e", "inject=renameat2:delay_exit=2s:when=1", cli, root, *PRESSURE],
                          stdout=subprocess.PIPE, text=True) as process:
        deadline = time.monotonic() + 25
        staged = []
        while not staged:
            assert process.poll() is None and time.monotonic() < deadline
            staged = list(pyc.parent.glob(".fsgc-quarantine-*/item"))
            time.sleep(0.01)
        # Dup the existing open description instead of asking the kernel for a
        # competing open. This models a flag change while the lease stays intact.
        descriptor, = (int(fd.name) for fd in Path(f"/proc/{process.pid}/fd").iterdir()
                       if os.readlink(fd) == str(staged[0]))
        pidfd = os.pidfd_open(process.pid)
        try:
            libc = ctypes.CDLL(None, use_errno=True)
            fd = libc.syscall(438, pidfd, descriptor, 0)  # Linux pidfd_getfd
            if fd < 0:
                raise OSError(ctypes.get_errno(), "duplicate fixture descriptor")
            try:
                ioctl_size = struct.calcsize("@l") << 16
                getflags = 0x80006601 | ioctl_size
                setflags = 0x40006602 | ioctl_size
                flags, = struct.unpack("@l", fcntl.ioctl(fd, getflags, bytes(struct.calcsize("@l"))))
                fcntl.ioctl(fd, setflags, struct.pack("@l", flags | 0x40))  # FS_NODUMP_FL
            finally:
                os.close(fd)
        finally:
            os.close(pidfd)
        output, _ = process.communicate(timeout=10)
        assert process.returncode == 0, output
    assert pyc.exists(), output
    assert "d" in subprocess.check_output(["lsattr", pyc], text=True).split()[0]
    assert "item changed after staging" in line(output, "suggest", pyc)


def quarantine(cli, base, variant):
    _, pyc = fixture(base)
    root = base / "scope"
    if variant == "pre-intent":
        directory = pyc.parent / ".fsgc-quarantine-preintent"
        directory.mkdir(mode=0o700)
        result = scan(cli, root)
        assert result.returncode != 0 and pyc.exists() and directory.is_dir(), result
        assert not list(directory.iterdir())
        return
    journal = interrupt(cli, root, pyc, base, "intent" if variant == "intent" else "authorized")
    data = journal.read_bytes()
    stamp(journal, OLD, OLD)
    assert b"sha256=" in data
    if variant != "intent":
        (journal.parent / "item").unlink()
    if variant == "extra":
        (journal.parent / "unknown").touch()
        result = scan(cli, root)
        assert result.returncode != 0 and journal.read_bytes() == data, result
        assert (journal.parent / "unknown").exists()
    elif variant == "rmdir":
        result = subprocess.run(["strace", "-e", "trace=rmdir", "-e",
                                 "inject=rmdir:error=EIO:when=1", cli, root, *PRESSURE],
                                capture_output=True, text=True, timeout=15)
        assert "INJECTED" in result.stderr, result
        assert result.returncode != 0 and journal.read_bytes() == data, result
        scan(cli, root).check_returncode()
        assert not journal.parent.exists()
    elif variant == "race":
        with subprocess.Popen(["strace", "-e", "trace=rmdir", "-e",
                               "inject=rmdir:delay_enter=2s:when=1", cli, root, *PRESSURE],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
            deadline = time.monotonic() + 25
            while journal.exists():
                assert process.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            (journal.parent / "racing-entry").touch()
            output, error = process.communicate(timeout=10)
            assert process.returncode != 0 and "ENOTEMPTY" in error, (output, error)
        assert journal.read_bytes() == data and (journal.parent / "racing-entry").exists()
    else:
        assert pyc.exists() and not (journal.parent / "item").exists()
        scan(cli, root).check_returncode()
        assert pyc.exists() and not journal.parent.exists()


def cleanup_receipt(cli, base):
    scope = base / "scope"
    receipt = scope / "Downloads" / ".fsgc-cleanup-recipe-orphan"
    receipt.parent.mkdir(parents=True)
    receipt.write_text("recovery recipe fixture\n")
    stamp(receipt, OLD, OLD)
    hints = base / "paths"
    hints.write_text(f"{receipt.relative_to(scope)}\n")
    result = scan(cli, scope, "--dry-run", "--download-min-bytes", "1", "--hints", hints)
    result.check_returncode()
    assert str(receipt) not in result.stdout and "hints_rejected=1" in result.stdout, result


def git_scope(cli, base, variant):
    scope = base / "scope"
    main, linked = scope / "main", scope / "linked"
    main.mkdir(parents=True)

    def git(*args):
        subprocess.run(["git", "-C", main, "-c", "user.name=Fixture",
                        "-c", "user.email=fixture@example.invalid", *args],
                       env={"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}, check=True)

    git("init", "-q", "--template=", "-b", "main")
    (main / "tracked").write_text("checkout fixture\n")
    git("add", "tracked")
    if variant == "symlink":
        (main / "link").symlink_to("tracked")
        git("add", "link")
    git("commit", "-qm", "fixture")
    git("remote", "add", "origin", "https://github.com/octocat/Hello-World.git")
    git("worktree", "add", "-qb", "review-fixture", linked)
    registration = main / ".git" / "worktrees" / "linked"
    os.chmod(registration / "gitdir", 0o644)
    if variant == "flags":
        chattr("+d", registration / "gitdir")
    if variant == "gid":
        groups = set(os.getgroups()) - {os.getegid()}
        if not groups and os.geteuid() != 0:
            print("skip alternate gid: no supplementary group")
            return
        os.chown(linked / "tracked", -1, min(groups) if groups else 65534)
    for path in [*linked.rglob("*"), linked, *registration.rglob("*"), registration]:
        os.utime(path, (OLD, OLD), follow_symlinks=False)
    env = {**os.environ, "TMPDIR": str(scope if variant == "scratch" else base)}
    if variant == "transport-budget":
        trace = base / "transport.trace"
        args = [cli, scope, "--auto", "--dry-run", "--remote-probes", "1", "--remote-bytes", "1"]
        subprocess.run(["strace", "-f", "-e", "trace=execve,connect", "-o", trace, *args],
                       check=True, capture_output=True, timeout=15, env=env)
        calls = trace.read_text()
        assert "ls-remote" not in calls and "connect(" not in calls, calls
        return
    cmd = [cli, scope, *PRESSURE, "--dry-run", "--git-quiescent"]
    output = subprocess.check_output(cmd, text=True, env=env, timeout=15)
    reason = {"flags": "unsupported inode flags", "gid": "foreign ownership",
              "scratch": "private scratch outside", "symlink": "symlink, special or hard-linked"}[variant]
    assert reason in line(output, "suggest", linked), output
    assert not list(scope.glob("fsgc-git-*"))
    if variant == "symlink":
        assert (linked / "link").lstat().st_atime_ns == OLD * 10**9


def hints_symlink(cli, base, ancestor):
    scope = base / "scope"
    ordinary = scope / "ordinary"
    ordinary.mkdir(parents=True)
    target = ordinary / "previous.paths"
    target.write_text("ordinary\n")
    component = ordinary if ancestor else target
    retained = component.with_name(component.name + ".retained")
    retained_target = retained / target.name if ancestor else retained
    for extra in ([], ["--auto", "--dry-run", "--remote-probes", "0"]):
        stamp(target, OLD, OLD)
        for supplied in (target, target.relative_to(base)):
            run = subprocess.run([cli, scope, "--hints", supplied, *extra],
                                 cwd=base, capture_output=True, text=True, timeout=15)
            run.check_returncode()
            assert target.stat().st_atime_ns == OLD * 10**9
        component.rename(retained)
        component.symlink_to(retained.name)
        os.utime(component, (OLD, OLD), follow_symlinks=False)
        before = (component.lstat().st_atime_ns, retained_target.stat().st_atime_ns)
        for supplied in (target, target.relative_to(base)):
            run = subprocess.run([cli, scope, "--hints", supplied, *extra],
                                 cwd=base, capture_output=True, text=True, timeout=15)
            after = (component.lstat().st_atime_ns, retained_target.stat().st_atime_ns)
            assert after == before, run
            assert run.returncode != 0 and "Too many levels of symbolic links" in run.stderr, run
        component.unlink()
        retained.rename(component)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("cli", type=Path)
    parser.add_argument("cases", nargs="*")
    args = parser.parse_args()
    cases = {"flags": flags, "gid": gid, "foreign": foreign_directory,
             "contention": preview_contention, "precommit-flags": precommit_flags,
             "public-flags": public_flags, "symlink-root": symlink_root, "cleanup-receipt": cleanup_receipt}
    cases.update({f"cross-{mode}": lambda cli, base, mode=mode: cross_tier(cli, base, mode == "dry")
                  for mode in ("dry", "real")})
    cases.update({f"quarantine-{mode}": lambda cli, base, mode=mode: quarantine(cli, base, mode)
                  for mode in ("extra", "rmdir", "intent", "pre-intent", "race")})
    cases.update({f"git-{mode}": lambda cli, base, mode=mode: git_scope(cli, base, mode)
                  for mode in ("flags", "gid", "scratch", "symlink", "transport-budget")})
    cases.update({"hints-final-symlink": lambda cli, base: hints_symlink(cli, base, False),
                  "hints-ancestor-symlink": lambda cli, base: hints_symlink(cli, base, True)})
    for key in args.cases or cases:
        with tempfile.TemporaryDirectory(prefix=f"fsgc-{key}-") as tmp:
            cases[key](args.cli.resolve(), Path(tmp))
        print(f"passed {key}")


if __name__ == "__main__":
    main()
