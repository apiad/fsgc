"""Run acceptance fixtures against an installed Linux fsgc."""

# Assertions are fixture checks. Commands use fixture paths and the supplied test binary.
# ruff: noqa: S101, S603

import argparse
import hashlib
import os
import subprocess
import tempfile
import time
from pathlib import Path

DAY = 86400
OLD = int(time.time()) - 181 * DAY
RECENT = int(time.time()) - 60
PRESSURE = ("--auto", "--min-free-bytes", str(2**64 - 1), "--remote-probes", "0")
PYTHON = ["/usr/bin/python3", "-I", "-S", "-B"]
COMPILE = (
    "import py_compile, sys; "
    "source, output, mode, level = sys.argv[1:]; "
    "py_compile.compile(source, cfile=output, doraise=True, "
    "invalidation_mode=py_compile.PycInvalidationMode[mode], optimize=int(level))"
)


def build_pyc(source: Path, cache: Path, mode: str, level: int, *flags: str) -> None:
    subprocess.run(
        [*PYTHON, *flags, "-c", COMPILE, source, cache, mode, str(level)], env={}, check=True
    )


def local_provider(cli: Path, base: Path) -> None:
    root = base / "project"
    cache_dir = root / "__pycache__"
    cache_dir.mkdir(parents=True)
    sentinel = base / "executed"
    trap = f"open({str(sentinel)!r}, 'a').write('executed')\nraise RuntimeError('executed')\n"
    source = root / "notes.v1.py"
    source.write_text(trap)
    stamp(source, OLD, OLD)
    tag = subprocess.check_output(
        [*PYTHON, "-c", "import sys; print(sys.implementation.cache_tag)"], text=True
    ).strip()
    modes = ("TIMESTAMP", "UNCHECKED_HASH", "CHECKED_HASH")
    eligible = {}
    for level, mode in enumerate(modes):
        suffix = f".opt-{level}" if level else ""
        cache = cache_dir / f"notes.v1.{tag}{suffix}.pyc"
        build_pyc(source, cache, mode, level)
        eligible[cache] = (source, cache.read_bytes(), mode, level)
        stamp(cache, OLD, OLD)

    imported = root / "trusted_fixture.py"
    imported.write_text("answer = 42\n")
    stamp(imported, OLD, OLD)
    subprocess.run(
        [
            "/usr/bin/python3",
            "-I",
            "-S",
            "-c",
            "import sys; sys.path.insert(0, sys.argv[1]); import trusted_fixture",
            root,
        ],
        env={},
        check=True,
    )
    import_cache = cache_dir / f"trusted_fixture.{tag}.pyc"
    eligible[import_cache] = (imported, import_cache.read_bytes(), "TIMESTAMP", 0)
    stamp(import_cache, OLD, OLD)

    def candidate(name: str, *flags: str) -> tuple[Path, Path]:
        directory = root / name
        directory.mkdir()
        module = directory / "sample.py"
        module.write_text(trap)
        stamp(module, OLD, OLD)
        cache = directory / "__pycache__" / f"sample.{tag}.pyc"
        build_pyc(module, cache, "TIMESTAMP", 0, *flags)
        stamp(cache, OLD, OLD)
        return module, cache

    _, pinned = candidate("pinned")
    pinned.parent.parent.joinpath(".fsgc-pin").touch()
    _, recent = candidate("recent")
    stamp(recent, RECENT, OLD)
    missing, orphan = candidate("orphan")
    missing.unlink()
    _, modified = candidate("modified")
    modified.write_bytes(modified.read_bytes() + b"personal data")
    stamp(modified, OLD, OLD)
    _, wrong_magic = candidate("wrong_magic")
    wrong_magic.write_bytes(b"bad!" + wrong_magic.read_bytes()[4:])
    stamp(wrong_magic, OLD, OLD)
    _, alternate = candidate("alternate", "-X", "no_debug_ranges")
    legacy = root / "notes.v1.pyc"
    custom = cache_dir / f"hand-added.{tag}.pyc"
    personal = cache_dir / "private.txt"
    for path in (legacy, custom, personal):
        payload(path)

    subprocess.run([*PYTHON, "-m", "venv", "--without-pip", root / ".venv"], check=True)
    venv = root / ".venv"
    subprocess.run([venv / "bin/python", "-I", "-S", "-c", "pass"], check=True)
    hooks = next(venv.glob("lib/python*/site-packages"))
    for hook in (root / "sitecustomize.py", hooks / "sitecustomize.py", root / "marshal.py"):
        hook.write_text(trap)
    hooks.joinpath("trap.pth").write_text("import sitecustomize\n")
    interpreter = venv / "bin/python"
    interpreter.unlink()
    interpreter.write_text(f"#!/bin/sh\necho executed >> '{sentinel}'\nexit 0\n")
    interpreter.chmod(0o755)
    build = root / "build"
    build.mkdir()
    unit = root / "unit.c"
    unit.write_text("int answer(void) { return 42; }\n")
    obj = build / "unit.o"
    subprocess.run(["/usr/bin/cc", "-c", unit, "-o", obj], check=True)
    # The retained source is deliberately insufficient to rebuild this object.
    unit.unlink()
    keep = (
        source,
        pinned,
        recent,
        orphan,
        modified,
        wrong_magic,
        alternate,
        legacy,
        custom,
        personal,
        obj,
        venv / "pyvenv.cfg",
    )

    # Use O_NOATIME so the assertions do not turn old files into recent ones.
    def contents(path: Path) -> bytes:
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOATIME), "rb") as file:
            return file.read()

    retained = {path: contents(path) for path in keep}
    env = {
        **os.environ,
        "PATH": f"{venv / 'bin'}:{os.environ['PATH']}",
        "VIRTUAL_ENV": str(venv),
        "PYTHONPATH": f"{root}:{hooks}",
        "PYTHONHOME": str(root),
        "PYTHONOPTIMIZE": "2",
        "PYTHONNODEBUGRANGES": "1",
        "PYTHONPYCACHEPREFIX": str(base / "redirected-cache"),
    }
    output = subprocess.check_output([cli, root, *PRESSURE], env=env, cwd=root, text=True)
    for path, (replay_source, original, mode, level) in eligible.items():
        row = line(output, "evicted", path)
        assert f"invalidation={mode} optimize={level}" in row, row
        assert not path.exists(), path
        # Reconstruct using retained inputs and the reported recipe. The saved
        # bytes are used only for the test comparison.
        with tempfile.TemporaryDirectory(prefix=".fsgc-replay-", dir=cache_dir) as work:
            replay = Path(work) / "rebuilt.pyc"
            build_pyc(replay_source, replay, mode, level)
            rebuilt = replay.read_bytes()
            digest = hashlib.sha256(rebuilt).hexdigest()
            assert f"sha256={digest}" in row, row
            assert rebuilt == original, path
            os.link(replay, path)
        print(row)
    for path, reason in (
        (pinned, "pin"),
        (recent, "recent access"),
        (orphan, "No such file"),
        (modified, "did not reproduce exact bytes"),
        (wrong_magic, "did not reproduce exact bytes"),
        (alternate, "did not reproduce exact bytes"),
    ):
        row = line(output, "suggest", path)
        assert reason in row, row
        print(row)
    for path, label in ((build, "C/C++ Build Output"), (venv, "Python Virtualenv")):
        candidate_row = line(output, "candidate", path)
        assert label in candidate_row, candidate_row
        row = line(output, "suggest", path)
        assert "recovery not established" in row, row
        print(candidate_row)
        print(row)
    assert {path: contents(path) for path in keep} == retained
    assert not sentinel.exists()
    assert not (base / "redirected-cache").exists()
    print(
        f"{len(eligible)} exact reconstructions, {len(keep)} preserved files, 0 execution markers"
    )


def local_tool_failures(cli: Path, base: Path) -> None:
    root = base / "tools"
    root.mkdir()
    source = root / "example.py"
    source.write_text("answer = 42\n")
    stamp(source, OLD, OLD)
    subprocess.run([*PYTHON, "-m", "py_compile", source], check=True)
    cache = next(root.glob("__pycache__/*.pyc"))
    original = cache.read_bytes()
    stamp(cache, OLD, OLD)
    wrong = base / "wrong-python"
    wrong.write_text("#!/bin/sh\n/usr/bin/cat >/dev/null\nexit 0\n")
    wrong.chmod(0o755)
    empty = base / "empty-bin"
    empty.mkdir()
    for replacement, target, reason in (
        (wrong, Path(PYTHON[0]).resolve(), "did not reproduce exact bytes"),
        (empty, Path("/usr/bin"), "No such file"),
    ):
        output = subprocess.check_output(
            [
                "/usr/bin/unshare",
                "--mount",
                "--net",
                "--propagation",
                "private",
                "/bin/sh",
                "-ec",
                '/usr/bin/mount --bind "$1" "$2"\nshift 2\nexec "$@"',
                "sh",
                replacement,
                target,
                cli,
                root,
                *PRESSURE,
            ],
            text=True,
        )
        assert cache.exists(), output
        row = line(output, "suggest", cache)
        assert reason in row, row
        assert cache.read_bytes() == original
        stamp(cache, OLD, OLD)
        print(row)

    for path, reason in ((cache, "bytecode"), (source, "source")):
        # UID 65534 differs from the effective UID used by this privileged test.
        os.chown(path, 65534, -1)
        row = line(run(cli, root, *PRESSURE), "suggest", cache)
        expected = "unsupported ownership" if reason == "bytecode" else "source is owned by another user"
        assert expected in row, row
        assert cache.read_bytes() == original
        os.chown(path, os.geteuid(), -1)
        stamp(cache, OLD, OLD)
        print(row)
    replacement_source = base / "replacement.py"
    replacement_source.write_bytes(source.read_bytes())
    stamp(replacement_source, OLD, OLD)
    with subprocess.Popen(
        [
            "/usr/bin/strace",
            "-qq",
            "-e",
            "trace=renameat2",
            "-e",
            "inject=renameat2:delay_exit=2s:when=1",
            "-o",
            base / "rename.trace",
            cli,
            root,
            *PRESSURE,
        ],
        stdout=subprocess.PIPE,
        text=True,
    ) as process:
        deadline = time.monotonic() + 5
        while not list(cache.parent.glob(".fsgc-quarantine-*/item")):
            assert process.poll() is None
            assert time.monotonic() < deadline
            time.sleep(0.01)
        # Replace the retained source with identical bytes and timestamps but a
        # different inode while eviction is paused just after staging the cache.
        source.rename(base / "original.py")
        replacement_source.rename(source)
        output, _ = process.communicate(timeout=5)
        assert process.returncode == 0
    row = line(output, "suggest", cache)
    assert "item changed after staging" in row, row
    assert cache.read_bytes() == original
    assert not list(cache.parent.glob(".fsgc-quarantine-*"))
    print(row)
    print("5 refusal cases across unavailable, wrong, foreign-owned, and replaced inputs")


def stamp(path: Path, atime: int, mtime: int) -> None:
    os.utime(path, (atime, mtime))


def payload(path: Path, size: int = 8192) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"x" * size)
    stamp(path, OLD, OLD)
    return path.stat().st_blocks * 512


def run(cli: Path, root: Path, *args: str) -> str:
    return subprocess.check_output([cli, root, *args], text=True)


def line(output: str, action: str, path: Path) -> str:
    return next(
        row
        for row in output.splitlines()
        if row.startswith(action + " ") and f'path="{path}"' in row
    )


def field(row: str, key: str) -> str:
    return next(word.split("=")[1] for word in row.split() if word.startswith(key + "="))


def streaming(cli: Path, base: Path) -> None:
    root = base / "stream"
    costly = root / "costly"
    costly.mkdir(parents=True)
    for i in range(4096):
        (costly / str(i)).touch()
    cache = root / "target"
    marker = cache / "CACHEDIR.TAG"
    payload(marker)
    project = root / "remote-project"
    project.mkdir()
    source = project / "sample.py"
    source.write_text("answer = 42\n")
    stamp(source, OLD, OLD)
    subprocess.run(["/usr/bin/python3", "-I", "-S", "-m", "py_compile", source], check=True)
    pyc = next((project / "__pycache__").glob("*.pyc"))
    stamp(pyc, OLD, OLD)

    trace = base / "stream.trace"
    cold = subprocess.check_output(
        [
            "/usr/bin/strace",
            "-f",
            "-qq",
            "-s",
            "512",
            "-e",
            "trace=openat2,write,execve",
            "-o",
            trace,
            cli,
            root,
        ],
        text=True,
    )
    syscalls = trace.read_text()
    assert cold.splitlines()[1] == line(cold, "candidate", cache), cold
    assert syscalls.index('write(1, "candidate ') < syscalls.index('"costly", {'), syscalls[:4096]
    assert cold.index("\nverified ") < cold.index("\ndiscovery "), cold
    assert syscalls.count('execve("/usr/bin/python3",') == 1, syscalls[:4096]
    assert cold.count("\nverified bytes=") == 1, cold

    hints = base / "previous.paths"
    # Derive the first hint from an actual candidate emitted on the cold run.
    discovered = line(cold, "candidate", pyc).split('path="', 1)[1][:-1]
    symlink = root / "alias"
    symlink.symlink_to(project, target_is_directory=True)
    hints.write_text(f"{Path(discovered).relative_to(root)}\n../outside\n{pyc}\nalias\nstale\n")
    warm = run(cli, root, "--hints", hints)
    first = line(warm, "candidate", pyc)
    assert warm.splitlines()[1] == first, warm
    assert "hints_rejected=4" in warm, warm
    assert warm.count(f'path="{pyc}"') == 3, warm
    assert warm.index("\nverified ") < warm.index("\ndiscovery "), warm
    dry = run(cli, root, "--auto", "--dry-run", "--hints", hints)
    assert dry.index("\ndiscovery ") < dry.index("\nverified "), dry
    # Change the evidence after recording the hint; create a candidate missed by preflight.
    source.write_text("answer = 43\n")
    fresh = costly / "new" / "build" / "first.o"
    payload(fresh)
    stale = run(cli, root, "--hints", hints)
    assert "verified bytes=" not in stale, stale
    assert "did not reproduce exact bytes" in stale, stale
    line(stale, "candidate", fresh.parent)
    print("cold", cold.splitlines()[1], flush=True)
    print("warm", first, flush=True)
    print("strace confirmed first candidate precedes opening costly; one compiler execution and proof before inventory")


def ranking(cli: Path, base: Path) -> None:
    root = base / "rank"
    outer = root / "target"
    child = outer / "node_modules"
    outside = base / "outside"
    marker = payload(outer / "CACHEDIR.TAG")
    package = payload(child / "package.json")
    both = payload(child / "same")
    os.link(child / "same", child / "alias")
    crossed = payload(child / "crossed")
    os.link(child / "crossed", outer / "crossed")
    payload(outer / "external")
    os.link(outer / "external", outside)
    protected = outer / "protected"
    payload(protected / "data")
    (protected / ".fsgc-pin").touch()
    stamp(child, OLD, OLD)
    stamp(outer, OLD, OLD)

    small_old = root / "old" / ".ruff_cache"
    large_recent = root / "recent" / ".ruff_cache"
    payload(small_old / "data", 65536)
    payload(large_recent / "data", 1024 * 1024)
    stamp(small_old, OLD, OLD)
    stamp(large_recent, RECENT, RECENT)

    reversed_outer = root / "reverse" / "node_modules"
    reversed_child = reversed_outer / "target"
    reversed_marker = payload(reversed_child / "CACHEDIR.TAG")
    reversed_package = payload(reversed_outer / "package.json")

    # These match the bytecode naming rule but must fail before proof or eviction.
    pinned_bytecode = root / "pinned" / "__pycache__" / "sample.cpython-312.pyc"
    unknown = root / "unknown" / "__pycache__" / "sample.cpython-312.pyc"
    active = root / "active" / "__pycache__" / "sample.cpython-312.pyc"
    for path in (pinned_bytecode, unknown, active):
        payload(path)
    (pinned_bytecode.parent.parent / ".fsgc-pin").touch()
    stamp(unknown, 0, OLD)
    stamp(active, RECENT, OLD)
    hints = root / "previous.paths"
    hints.write_text("recent/.ruff_cache\n")
    stamp(hints, OLD, OLD)
    output = run(
        cli,
        root,
        "--hints",
        str(hints),
        "--auto",
        "--dry-run",
        "--min-free-bytes",
        "18446744073709551615",
        "--remote-probes",
        "0",
    )
    assert hints.stat().st_atime_ns == OLD * 10**9
    outer_row = line(output, "suggest", outer)
    child_row = line(output, "suggest", child)
    assert outer_row.startswith("suggest tier=Local")
    assert child_row.startswith("suggest tier=Public")
    assert output.index(outer_row) < output.index(child_row)
    assert int(field(outer_row, "estimated_bytes")) == marker + package + both + crossed, output
    assert field(outer_row, "estimated_bytes") == field(outer_row, "incremental_bytes"), output
    assert int(field(child_row, "estimated_bytes")) == package + both, output
    assert field(child_row, "incremental_bytes") == "0", output
    old_row = line(output, "suggest", small_old)
    recent_row = line(output, "suggest", large_recent)
    assert output.index(old_row) < output.index(recent_row), output
    reversed_child_row = line(output, "suggest", reversed_child)
    reversed_outer_row = line(output, "suggest", reversed_outer)
    assert output.index(reversed_child_row) < output.index(reversed_outer_row), output
    assert int(field(reversed_child_row, "incremental_bytes")) == reversed_marker, output
    assert int(field(reversed_outer_row, "incremental_bytes")) == reversed_package, output
    assert "use=unknown" in line(output, "suggest", unknown)
    assert "ancestor or cache pin" in line(output, "suggest", pinned_bytecode)
    assert "recent access or modification" in line(output, "suggest", active)
    assert "would-evict" not in output
    print(outer_row, child_row, line(output, "suggest", unknown), sep="\n")


def deep_scan(cli: Path, base: Path) -> None:
    root = base / "deep"
    branch = root
    for _ in range(140):
        branch /= "branch"
        payload(branch / ".pytest_cache" / "data")
    deepest = branch / "__pycache__" / "deep.cpython-312.pyc"
    payload(deepest)
    out = run(cli, root)
    line(out, "candidate", deepest)
    assert "candidates=142 skipped=0" in out, out
    print("deep scan emitted 142 candidates with zero skipped entries")


def ranked_limit(cli: Path, base: Path) -> None:
    root = base / "wide"
    cache = root / "__pycache__"
    cache.mkdir(parents=True)
    for i in range(16_381):
        (cache / f"module{i}.pyc").touch()
    sources = [root / f"recoverable{i}.py" for i in range(4)]
    for source in sources:
        source.write_text("answer = 42\n")
        stamp(source, OLD, OLD)
    subprocess.run(["/usr/bin/python3", "-I", "-S", "-m", "py_compile", *sources], check=True)
    for path in cache.glob("recoverable*.pyc"):
        stamp(path, OLD, OLD)
    output = run(cli, root, "--auto", "--dry-run", "--min-free-bytes", "18446744073709551615")
    assert output.count("\ncandidate ") == 16_386, output
    assert "candidates=16386 skipped=0 mount_boundaries=0 unranked=2" in output, output
    assert "would-evict" not in output
    assert "\nverified bytes=" in output, output
    assert "automatic selection disabled" in output, output
    print("wide scan streamed 16386 candidates and reported 2 beyond the ranking limit")


def git_scope(cli: Path, base: Path) -> None:
    root = base / "git-review"
    metadata = root / ".git"
    metadata.mkdir(parents=True)
    (metadata / "HEAD").write_text("ref: refs/heads/no+network\n")
    config = metadata / "config"
    config.write_text('[remote "origin"]\n  url = https://github.com/example/example.git\n')
    flags = ("--auto", "--dry-run", "--remote-probes", "1")
    report = line(run(cli, root, *flags), "suggest", root)
    assert "standalone checkout" in report and "live anonymous" not in report, report
    external = base / "git-config-outside"
    config.rename(external)
    config.symlink_to(external)
    report = line(run(cli, root, *flags), "suggest", root)
    assert "standalone checkout" in report and "live anonymous" not in report, report


def mount_boundary(cli: Path, base: Path) -> None:
    root = base / "mount"
    mountpoint = root / "node_modules"
    mountpoint.mkdir(parents=True)
    source = base / "source"
    payload(source / "package.json")
    source_cache = source / "__pycache__" / "foreign.cpython-312.pyc"
    payload(source_cache)
    binding = root / "__pycache__" / "file.cpython-312.pyc"
    payload(binding)
    hints = base / "mount.paths"
    hints.write_text(f"node_modules\nnode_modules/__pycache__\n{binding.relative_to(root)}\n")
    subprocess.run(["/usr/bin/mount", "--bind", source, mountpoint], check=True)
    try:
        subprocess.run(["/usr/bin/mount", "--bind", source_cache, binding], check=True)
        try:
            assert root.stat().st_dev == mountpoint.stat().st_dev == binding.stat().st_dev
            for path in (source, source_cache, source_cache.parent):
                stamp(path, OLD, OLD)
            before = [path.stat() for path in (source, source_cache, source_cache.parent)]
            output = run(cli, root, "--hints", hints, *PRESSURE, "--dry-run")
            for path, state in zip((source, source_cache, source_cache.parent), before, strict=True):
                assert path.stat() == state
            assert "mount_boundaries=2" in output, output
            assert "hints_rejected=3" in output, output
            assert "foreign.cpython" not in output, output
            assert "file.cpython" not in output, output
            assert "Node Dependencies" not in output, output
            subprocess.run(["/usr/bin/mount", "-o", "remount,bind,noatime", mountpoint], check=True)
            selected = run(cli, mountpoint)
            selected_cache = mountpoint / source_cache.relative_to(source)
            line(selected, "candidate", selected_cache)
            assert "use=unknown" in line(selected, "suggest", selected_cache), selected
            print(next(row for row in output.splitlines() if row.startswith("discovery ")))
        finally:
            subprocess.run(["/usr/bin/umount", binding], check=True)
    finally:
        subprocess.run(["/usr/bin/umount", mountpoint], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--stream-only", action="store_true", help="verify streaming proof order")
    modes.add_argument("--mount-only", action="store_true", help="run in a private mount namespace")
    modes.add_argument("--local-only", action="store_true", help="verify offline local recovery")
    modes.add_argument(
        "--local-tool-failures", action="store_true", help="requires root and mount namespaces"
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsgc-installed-") as tmp:
        base = Path(tmp)
        if args.stream_only:
            streaming(args.cli.resolve(), base)
        elif args.mount_only:
            mount_boundary(args.cli.resolve(), base)
        elif args.local_only:
            local_provider(args.cli.resolve(), base)
        elif args.local_tool_failures:
            local_tool_failures(args.cli.resolve(), base)
        else:
            streaming(args.cli.resolve(), base)
            ranking(args.cli.resolve(), base)
            deep_scan(args.cli.resolve(), base)
            ranked_limit(args.cli.resolve(), base)
            git_scope(args.cli.resolve(), base)


if __name__ == "__main__":
    main()
