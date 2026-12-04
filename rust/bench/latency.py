"""Measure flushed CLI milestones on ordinary disposable filesystem trees."""

import argparse
import csv
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PYTHON_SCAN = """
import json
import fsgc.__main__ as cli

def report(groups):
    paths = sorted({
        str(item.path) for group in groups
        for item in group.get("nodes", group.get("matches", []))
    })
    print("benchmark selection=" + json.dumps(paths), flush=True)
    return []

cli.prompt_for_deletion = report
cli.run()
"""


def fixture(path: Path, wide: bool) -> set[str]:
    path.mkdir()
    projects = [path]
    if wide:
        deep = path.joinpath("deep", *(f"level-{i}" for i in range(90)))
        deep.mkdir(parents=True)
        projects.append(deep)
        for depth in deep.parents:
            if depth == path:
                break
            (depth / "sibling.txt").write_text("ordinary data\n")
    expected = set()
    for project in projects:
        source = project / "example.py"
        source.write_text("answer = 42\n")
        old = time.time() - 181 * 86_400
        os.utime(source, (old, old))
        subprocess.run(  # noqa: S603 - fixed absolute interpreter
            ["/usr/bin/python3", "-m", "py_compile", str(source)], check=True
        )
        cache = project / "__pycache__"
        expected.add(str(cache.relative_to(path)))
        for entry in cache.iterdir():
            entry.chmod(0o644)
            os.utime(entry, (old, old))
        os.utime(cache, (old, old))
    for number in range(2000 if wide else 400):
        directory = path / "ordinary" / str(number // 20) / str(number)
        directory.mkdir(parents=True)
        for file in range(20):
            (directory / f"{file}.txt").write_text("ordinary data\n")
    return expected


def rss_tree(pid: int) -> int:
    """Sample concurrent RSS including descendants, with shared pages counted per process."""
    proc = Path("/proc") / str(pid)
    try:
        # statm reports current resident pages, unlike ru_maxrss across waited children.
        pages = int((proc / "statm").read_text().split()[1])
        children = (proc / "task" / str(pid) / "children").read_text().split()
    except (OSError, IndexError, ValueError):
        return 0
    return pages * os.sysconf("SC_PAGE_SIZE") + sum(rss_tree(int(child)) for child in children)


def measure(
    command: list[str], env: dict[str, str], root: Path, engine: str, log: Path
) -> dict[str, str | int]:
    metrics: dict[str, str | int] = dict.fromkeys(
        (
            "first_candidate_ms",
            "first_verified_bytes_ms",
            "inventory_ms",
            "skipped",
            "python_trail_hits",
            "python_trail_lookups",
        ),
        "N/A",
    )
    items = set()
    candidates = 0
    in_proposal = False
    peak = 0
    stop = threading.Event()
    start = time.perf_counter()
    with subprocess.Popen(  # noqa: S603 - operator supplies executable paths
        command, stdout=subprocess.PIPE, text=True, env=env
    ) as proc:

        def sample() -> None:
            nonlocal peak
            while not stop.is_set():
                peak = max(peak, rss_tree(proc.pid))
                stop.wait(0.002)

        thread = threading.Thread(target=sample)
        thread.start()
        try:
            if proc.stdout is None:
                raise RuntimeError("Missing benchmark stdout pipe")
            with log.open("w") as output:
                for line in proc.stdout:
                    elapsed = f"{(time.perf_counter() - start) * 1000:.2f}"
                    output.write(f"{elapsed}\t{line}")
                    if line.startswith("candidate tier="):
                        path = Path(json.loads(line.split(" path=", 1)[1]))
                        # Compare at Python's directory granularity.
                        if 'provider="CPython bytecode"' in line:
                            path = path.parent
                        items.add(str(path.relative_to(root)))
                        candidates += 1
                    if "Garbage Collection Proposal:" in line:
                        in_proposal = True
                    proposal_row = in_proposal and re.search(
                        r"\((?:score [\d.]+|\d+ item\(s\))\)\s*$", line
                    )
                    if line.startswith("candidate tier=") or proposal_row:
                        if metrics["first_candidate_ms"] == "N/A":
                            metrics["first_candidate_ms"] = elapsed
                    if (
                        line.startswith("verified bytes=")
                        and metrics["first_verified_bytes_ms"] == "N/A"
                    ):
                        metrics["first_verified_bytes_ms"] = elapsed
                    if line.startswith(("discovery candidates=", "Scanned ")):
                        metrics["inventory_ms"] = elapsed
                    if line.startswith("Scanned ") and (
                        hits := re.search(r"cache: (\d+)/(\d+)", line)
                    ):
                        metrics["python_trail_hits"] = int(hits[1])
                        metrics["python_trail_lookups"] = int(hits[2])
                    if line.startswith("discovery candidates="):
                        metrics["skipped"] = int(re.search(r"\bskipped=(\d+)", line)[1])
                        metrics["inventory_candidates"] = int(
                            re.search(r"\bcandidates=(\d+)", line)[1]
                        )
                    if line.startswith("benchmark selection="):
                        paths = json.loads(line.split("=", 1)[1])
                        items.update(str(Path(path).relative_to(root)) for path in paths)
                        candidates = len(paths)
            if proc.wait():
                raise SystemExit(f"Benchmark command failed: {command[0]} (see {log})")
            metrics["total_ms"] = f"{(time.perf_counter() - start) * 1000:.2f}"
        finally:
            stop.set()
            thread.join()
    metrics.setdefault("inventory_candidates", "N/A")
    return metrics | {
        "candidate_events_or_proposal_items": candidates,
        "items": json.dumps(sorted(items)),
        "sampled_tree_peak_rss_kib": peak // 1024,
        "probe_budget": 0 if engine != "Python" else "N/A",
        "remote_body_budget_bytes": 0 if engine != "Python" else "N/A",
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", required=True, type=Path)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--python", required=True, type=Path)
    parser.add_argument("--scratch", required=True, type=Path)
    parser.add_argument("--logs", required=True, type=Path)
    parser.add_argument("--trials", default=3, type=int)
    parser.add_argument(
        "--real-root", type=Path, help="review a bounded existing path, cache disabled"
    )
    parser.add_argument("--fixture", choices=("ordinary", "wide-deep"), default="ordinary")
    parser.add_argument("--trace-network", action="store_true", help="audit only, perturbs timings")
    args = parser.parse_args()
    base = Path(__file__).resolve().parents[2]
    args.logs.mkdir(parents=True, exist_ok=True)
    engines = [("Rust-after", args.rust.resolve()), ("Python", args.python.absolute())]
    if args.before:
        engines.insert(0, ("Rust-before", args.before.resolve()))
    writer = None
    for trial in range(1, args.trials + 1):
        rotation = (trial - 1) % len(engines)
        for engine, executable in engines[rotation:] + engines[:rotation]:
            with tempfile.TemporaryDirectory(dir=args.scratch) as directory:
                work = Path(directory)
                tree = args.real_root.resolve() if args.real_root else work / "tree"
                expected = None if args.real_root else fixture(tree, args.fixture == "wide-deep")
                env = os.environ | {
                    "HOME": str(work),
                    "XDG_CACHE_HOME": str(work / ".cache"),
                    "XDG_CONFIG_HOME": str(work / ".config"),
                    "XDG_STATE_HOME": str(work / ".state"),
                    "PYTHONPATH": str(base / "src"),
                    "PYTHONDONTWRITEBYTECODE": "1",
                    "NO_COLOR": "1",
                    "PYTHONUNBUFFERED": "1",
                }
                (work / ".cache/fsgc").mkdir(parents=True)
                hints = work / "previous.paths"
                modes = ("disabled",) if args.real_root else ("cold", "warm")
                for cache in modes:
                    if engine == "Python":
                        command = [
                            str(executable),
                            "-c",
                            PYTHON_SCAN,
                            "scan",
                            str(tree),
                            "--full",
                            "--dry-run",
                            "--no-journal",
                        ]
                        if args.real_root:
                            command.append("--no-cache")
                    else:
                        command = [
                            str(executable),
                            str(tree),
                            "--remote-probes",
                            "0",
                            "--remote-bytes",
                            "0",
                        ]
                        if cache == "warm":
                            command += ["--hints", str(hints)]
                    log = args.logs / f"{args.fixture}-{trial}-{engine}-{cache}"
                    trace = log.with_suffix(".network")
                    if args.trace_network:
                        command = [
                            "strace",
                            "-f",
                            "-qq",
                            "-e",
                            "trace=%network",
                            "-o",
                            str(trace),
                            *command,
                        ]
                    row = {"trial": trial, "implementation": engine, "application_cache": cache}
                    row.update(measure(command, env, tree, engine, log.with_suffix(".stdout")))
                    if expected is not None and set(json.loads(row["items"])) != expected:
                        raise SystemExit(
                            f"{engine} item-set mismatch: {row['items']} expected {expected}"
                        )
                    network = trace.read_text() if args.trace_network else None
                    row["inet_socket_calls"] = (
                        len(re.findall(r"socket\(AF_INET6?\b", network))
                        if network is not None
                        else "N/A"
                    )
                    row["network_syscall_lines"] = (
                        len(network.splitlines()) if network is not None else "N/A"
                    )
                    if engine != "Python" and cache == "cold":
                        hints.write_text(
                            "".join(
                                json.loads(line.split(" path=", 1)[1]).removeprefix(str(tree) + "/")
                                + "\n"
                                for line in log.with_suffix(".stdout").read_text().splitlines()
                                if "\tcandidate tier=" in line
                            )
                        )
                    if writer is None:
                        writer = csv.DictWriter(sys.stdout, fieldnames=list(row))
                        writer.writeheader()
                    writer.writerow(row)
                    sys.stdout.flush()


if __name__ == "__main__":
    main()
