"""Compile one disposable executable and verify the v1 registry with fsgc."""

import argparse
import fcntl
import json
import os
import shlex
import shutil
import subprocess  # noqa: S404
import sys
import tempfile
from pathlib import Path

# Execute the installed console script in a separate interpreter. Substitute
# just the capacity probe in that process, as in tests/test_auto.py.
PRESSURE_FIXTURE = """
import os
import runpy
import sys
from types import SimpleNamespace
from unittest.mock import patch

sys.argv = sys.argv[1:]
with patch.object(os, "fstatvfs", return_value=SimpleNamespace(
    f_bavail=99, f_blocks=1000, f_frsize=4096,
)):
    runpy.run_path(sys.argv[0], run_name="__main__")
"""


def execute(command: list[str], work: Path) -> subprocess.CompletedProcess[str]:
    print(f"$ {shlex.join(command)}", flush=True)
    env = {**os.environ, "TMPDIR": str(work)}
    result = subprocess.run(  # noqa: S603
        command,
        cwd=work,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=30,
        check=False,
    )
    print(result.stdout, end="", flush=True)
    print(f"exit {result.returncode}", flush=True)
    return result


def require(condition: bool, message: str) -> None:
    if not condition:
        raise SystemExit(message)


def dry_run(cli: str, scope: Path, work: Path, *, simulated: bool) -> list[str]:
    command = [cli, "--auto", "--dry-run", str(scope)]
    if simulated:
        print(f"$ {shlex.join(command)} (test-only fstatvfs fixture)", flush=True)
        command = [sys.executable, "-c", PRESSURE_FIXTURE, *command]
    result = execute(command, work)
    require(result.returncode == 0, "fsgc failed")
    require("; pressure, " in result.stdout, "Filesystem did not report pressure")
    if simulated:
        require(
            "9.90% available; pressure, 86016 bytes needed to reach 12%" in result.stdout,
            "Unexpected synthetic pressure report",
        )
    return result.stdout.splitlines()


def build(
    job: Path, source: Path, cc: str, cli: str, scope: Path, *, simulated: bool, fail: bool
) -> Path:
    job.mkdir(mode=0o700)
    output = job / "output"
    binary = output / "hello"
    lock = os.open(job, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        output.mkdir(mode=0o700)
        result = execute([cc, str(source), "-o", str(binary)], source.parent)
        if fail:
            require(result.returncode > 0, "Expected a normal compiler failure")
            return output

        require(result.returncode == 0, "Compilation failed")
        result = execute([str(binary)], source.parent)
        require(
            result.returncode == 0 and result.stdout == "hello from cc\n",
            "The compiled program did not produce the expected output",
        )
        info = output.stat()
        temporary_record = job / ".completion.tmp"
        # This job is private and unique, so an exclusive create is sufficient.
        with temporary_record.open("x", encoding="utf-8") as record:
            record.write(json.dumps([info.st_dev, info.st_ino, info.st_ctime_ns]))
        temporary_record.replace(job / "completed-v1.json")

        # Wait for the child CLI to finish before closing the directory fd.
        print("\nBefore release (completion record published)", flush=True)
        rows = dry_run(cli, scope, source.parent, simulated=simulated)
        require(f"Skipped {ascii(str(output))} (job lock is held)" in rows, "Lock was not observed")
        require(not any(row.startswith("Candidate ") for row in rows), "Live job became eligible")
        return output
    finally:
        os.close(lock)


def demonstrate(work: Path, scope: Path, cli: str, cc: str, *, simulated: bool) -> None:
    source = work / "hello.c"
    source.write_text('#include <stdio.h>\nint main(void) { puts("hello from cc"); }\n')
    broken = work / "broken.c"
    broken.write_text("#error intentional compiler failure\n")
    registry = scope / ".fsgc-jobs"
    registry.mkdir(mode=0o700)
    output = build(registry / "completed", source, cc, cli, scope, simulated=simulated, fail=False)

    print("\nAfter release (same output)", flush=True)
    rows = dry_run(cli, scope, work, simulated=simulated)
    binary = output / "hello"
    size = (output.stat().st_blocks + binary.stat().st_blocks) * 512
    candidate = f"Candidate {ascii(str(output))}: {size} estimated bytes (completed managed build)"
    require(size > 0 and candidate in rows, "Candidate or allocated byte estimate is wrong")
    print(f"Verified {size} allocated bytes from the directory and executable", flush=True)

    print("\nFailed compilation", flush=True)
    failed = build(registry / "failed", broken, cc, cli, scope, simulated=simulated, fail=True)
    rows = dry_run(cli, scope, work, simulated=simulated)
    require(f"Skipped {ascii(str(failed))} (no completion record)" in rows, "Missing failed job")
    require(
        [row for row in rows if row.startswith("Candidate ")] == [candidate], "Wrong candidates"
    )
    require(binary.is_file(), "Dry run removed the executable")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--scratch", type=Path, required=True, help="Parent for sources and scratch"
    )
    parser.add_argument(
        "--natural-scope-parent", type=Path, help="Use actual pressure on this mount"
    )
    args = parser.parse_args()
    # Do not resolve the CLI symlink, which may be the environment's entry point.
    cli = shutil.which("fsgc")
    cc = shutil.which("cc")
    if cli is None or cc is None:
        parser.error("put the experimental fsgc and cc on PATH")
    with (
        tempfile.TemporaryDirectory(dir=args.scratch.resolve(), prefix="fsgc-build-") as work,
        tempfile.TemporaryDirectory(
            dir=(args.natural_scope_parent or args.scratch).resolve(), prefix="fsgc-scope-"
        ) as scope,
    ):
        demonstrate(
            Path(work),
            Path(scope),
            str(Path(cli).absolute()),
            str(Path(cc).absolute()),
            simulated=args.natural_scope_parent is None,
        )


if __name__ == "__main__":
    main()
