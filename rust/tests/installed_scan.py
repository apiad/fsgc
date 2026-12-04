"""Run scan-stage acceptance fixtures against an installed Linux fsgc."""

# Assertions are fixture checks. Commands use fixture paths and the supplied test binary.
# ruff: noqa: S101, S603

import argparse
import os
import subprocess
import tempfile
import time
from pathlib import Path

DAY = 86400
OLD = int(time.time()) - 181 * DAY
RECENT = int(time.time()) - 60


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
            "-qq",
            "-s",
            "512",
            "-e",
            "trace=openat2,write",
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
    assert cold.index("\ndiscovery ") < cold.index("\nverified "), cold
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
    print("strace confirmed first candidate precedes opening costly; one proof after discovery")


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
    output = run(
        cli,
        root,
        "--auto",
        "--dry-run",
        "--min-free-bytes",
        "18446744073709551615",
        "--remote-probes",
        "0",
    )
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
    assert "unsupported branch name" in line(run(cli, root, *flags), "suggest", root)
    external = base / "git-config-outside"
    config.rename(external)
    config.symlink_to(external)
    assert "origin unknown" in line(run(cli, root, *flags), "suggest", root)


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
            output = run(cli, root, "--hints", hints)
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
    parser.add_argument(
        "--mount-only", action="store_true", help="run in a private mount namespace"
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsgc-installed-", dir="/mnt/data") as tmp:
        base = Path(tmp)
        if args.mount_only:
            mount_boundary(args.cli.resolve(), base)
        else:
            streaming(args.cli.resolve(), base)
            ranking(args.cli.resolve(), base)
            deep_scan(args.cli.resolve(), base)
            ranked_limit(args.cli.resolve(), base)
            git_scope(args.cli.resolve(), base)


if __name__ == "__main__":
    main()
