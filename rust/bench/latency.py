"""Measure flushed CLI output on ordinary disposable filesystem trees."""

import argparse
import os
import subprocess
import tempfile
import time
from pathlib import Path

PYTHON_SCAN = """
import fsgc.__main__ as cli
cli.prompt_for_deletion = lambda groups: []
cli.run()
"""


def fixture(path: Path) -> None:
    project = path / "project"
    project.mkdir(parents=True)
    source = project / "example.py"
    source.write_text("answer = 42\n")
    old = time.time() - 181 * 86_400
    os.utime(source, (old, old))
    subprocess.run(  # noqa: S603 - fixed absolute interpreter
        ["/usr/bin/python3", "-m", "py_compile", str(source)],
        check=True,
    )
    for entry in (project / "__pycache__").iterdir():
        os.utime(entry, (old, old))
    os.utime(project / "__pycache__", (old, old))
    for number in range(400):
        directory = path / "ordinary" / str(number // 20) / str(number)
        directory.mkdir(parents=True)
        for file in range(20):
            (directory / f"{file}.txt").write_text("ordinary data\n")


def measure(command: list[str], env: dict[str, str], candidate: str) -> tuple[str, str, str]:
    start = time.perf_counter()
    first_candidate = None
    first_verified = None
    # The operator explicitly supplies both executable paths.
    with subprocess.Popen(  # noqa: S603
        command,
        stdout=subprocess.PIPE,
        text=True,
        env=env,
    ) as proc:
        if proc.stdout is None:
            raise RuntimeError("Missing benchmark stdout pipe")
        for line in proc.stdout:
            elapsed = (time.perf_counter() - start) * 1000
            if first_candidate is None and candidate in line:
                first_candidate = elapsed
            if first_verified is None and line.startswith("verified bytes="):
                first_verified = elapsed
        if proc.wait():
            raise SystemExit(f"Benchmark command failed: {command[0]}")
    if first_candidate is None:
        raise SystemExit(f"Benchmark never found a candidate: {command[0]}")
    verified = "N/A" if first_verified is None else f"{first_verified:.2f}"
    return (f"{first_candidate:.2f}", verified, f"{(time.perf_counter() - start) * 1000:.2f}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", required=True, type=Path)
    parser.add_argument("--python", required=True, type=Path)
    parser.add_argument("--scratch", required=True, type=Path)
    parser.add_argument("--trials", default=3, type=int)
    args = parser.parse_args()
    base = Path(__file__).resolve().parents[2]
    print(
        "trial,implementation,application_cache,first_candidate_ms,first_verified_bytes_ms,total_ms"
    )
    for trial in range(1, args.trials + 1):
        engines = ("Rust", "Python") if trial % 2 else ("Python", "Rust")
        for engine in engines:
            with tempfile.TemporaryDirectory(dir=args.scratch) as directory:
                work = Path(directory)
                tree = work / "tree"
                fixture(tree)
                env = os.environ | {
                    "HOME": str(work),
                    "XDG_CACHE_HOME": str(work / ".cache"),
                    "PYTHONPATH": str(base / "src"),
                    "PYTHONDONTWRITEBYTECODE": "1",
                    "NO_COLOR": "1",
                    "PYTHONUNBUFFERED": "1",
                }
                (work / ".cache/fsgc").mkdir(parents=True)
                if engine == "Rust":
                    command = [
                        str(args.rust.resolve()),
                        str(tree),
                        "--auto",
                        "--dry-run",
                        "--remote-probes",
                        "0",
                    ]
                    candidate = "candidate tier="
                else:
                    command = [
                        str(args.python.absolute()),
                        "-c",
                        PYTHON_SCAN,
                        "scan",
                        str(tree),
                        "--full",
                        "--dry-run",
                        "--no-journal",
                    ]
                    candidate = "Garbage Collection Proposal:"
                for cache in ("cold", "warm"):
                    times = measure(command, env, candidate)
                    print(",".join((str(trial), engine, cache, *times)), flush=True)


if __name__ == "__main__":
    main()
