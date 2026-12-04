"""Exercise the installed executor on a private 1,000-block tmpfs as the invoking UID."""

import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

OLD = 946684800
UNIT = 4096
CLI, VOLUME, SCRATCH = map(Path, sys.argv[1:])
assert os.geteuid() != 0
assert os.statvfs(VOLUME).f_blocks == 1000
assert os.statvfs(VOLUME).f_frsize == UNIT


def run(cmd, **kwargs):
    return subprocess.run(cmd, capture_output=True, text=True, timeout=30, **kwargs)


def available():
    return os.statvfs(VOLUME).f_bavail


def set_available(blocks):
    filler = VOLUME / "fixture-allocation"
    filler.unlink(missing_ok=True)
    with filler.open("wb") as stream:
        os.posix_fallocate(stream.fileno(), 0, (available() - blocks) * UNIT)
    assert available() == blocks


def candidate(root, copy, name, blocks):
    path = root / "Downloads" / name
    path.parent.mkdir(parents=True, exist_ok=True)
    data = b"f" * (blocks * UNIT)
    path.write_bytes(data)
    retained = copy / name
    retained.write_bytes(data)
    os.setxattr(retained, "user.fsgc.recovery", b"1")
    os.utime(path, (OLD, OLD))
    os.utime(retained, (OLD, OLD))
    return path


def arguments(root, copy, *extra):
    return [CLI, root, "--auto", "--remote-probes", "0", "--download-min-bytes",
            str(UNIT), "--download-recovery-root", copy, *extra]


def check(cmd, *expected, succeeds=True):
    result = run(cmd)
    assert (result.returncode == 0) == succeeds, result
    for part in expected:
        assert part in result.stdout, (part, result)
    print(result.stdout.strip(), flush=True)
    return result.stdout


def pause(cmd, trace, syscall, condition):
    process = subprocess.Popen(
        ["strace", "-D", "-qq", "-e", f"inject={syscall}:delay_exit=7s:when=1",
         "-o", trace, *cmd], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    deadline = time.monotonic() + 5
    while not condition():
        if process.poll() is not None or time.monotonic() > deadline:
            if process.poll() is None:
                process.kill()
            raise AssertionError(process.communicate())
        time.sleep(0.01)
    return process


with tempfile.TemporaryDirectory(dir=SCRATCH) as scratch:
    scratch = Path(scratch)
    copies = scratch / "copies"
    copies.mkdir(mode=0o700)
    (copies / ".fsgc-pin").touch()
    first_root = VOLUME / "first"
    second_root = VOLUME / "second"
    first = candidate(first_root, copies, "first.bin", 21)
    second = candidate(first_root, copies, "second.bin", 4)
    other = candidate(second_root, copies, "other.bin", 4)
    args = arguments(first_root, copies)

    for blocks in (100, 110, 120):
        set_available(blocks)
        output = check(args + ["--hints", scratch / "missing-hints"], f"available_blocks={blocks}", "entered=false", "skipped_inventory=true")
        assert "candidate " not in output
        assert first.exists()
    check([CLI, first_root, "--download-min-bytes", str(UNIT)], "candidate ", "suggest ")
    set_available(99)
    output = check(args + ["--dry-run"], "entered=true", "modeled_deficit_bytes=0",
                   "model_bytes=86016", "estimated budget covered")
    assert output.count("\nwould-evict ") == 1
    assert first.exists() and available() == 99

    check(args, "observed_delta_bytes=+", "remaining_deficit_bytes=0", "evicted=1")
    assert not first.exists() and second.exists() and available() == 120
    set_available(99)
    check(args, "evicted=1", "remaining_deficit_bytes=69632")
    assert not second.exists() and available() == 103

    first = candidate(first_root, copies, "concurrent.bin", 24)
    set_available(97)
    alias = SCRATCH / "alias"
    assert alias.is_dir()
    def staged():
        return list(first.parent.glob(".fsgc-quarantine-*/item"))
    process = pause(arguments(alias, copies), scratch / "concurrent.trace", "renameat2", staged)
    with subprocess.Popen(arguments(second_root, copies), stdout=subprocess.PIPE, text=True) as concurrent:
        time.sleep(0.25)
        assert concurrent.poll() is None
        stdout, stderr = process.communicate(timeout=20)
        assert process.returncode == 0 and "evicted=1" in stdout, (stdout, stderr)
        output, _ = concurrent.communicate(timeout=20)
        assert concurrent.returncode == 0 and "skipped_inventory=true" in output, output
        assert other.exists()
        print(output.strip())

    first = candidate(first_root, copies, "interrupted.bin", 7)
    set_available(90)
    for syscall, state, expected in (
        ("renameat2", staged, "restored staged file"),
        ("unlink", lambda: not first.exists() and not staged()
         and list(first.parent.glob(".fsgc-quarantine-*/authorized")), "both names absent"),
    ):
        process = pause(args, scratch / f"{syscall}.trace", syscall, state)
        os.kill(process.pid, signal.SIGKILL)
        process.communicate(timeout=20)
        assert process.returncode == -signal.SIGKILL
        check(args, expected, "restart recovery only")
        assert not list(first.parent.glob(".fsgc-quarantine-*"))
        if syscall == "renameat2":
            assert first.exists()
    assert not first.exists()

    first = candidate(first_root, copies, "substitute.bin", 7)
    set_available(90)
    process = pause(args, scratch / "substitute.trace", "renameat2", staged)
    os.kill(process.pid, signal.SIGKILL)
    process.communicate(timeout=20)
    first.write_bytes(b"replacement")
    for _ in range(2):
        check(args, "identity or destination ambiguous", "unresolved=1", succeeds=False)
    assert first.read_bytes() == b"replacement" and staged()[0].stat().st_size == 7 * UNIT

    first.unlink()
    replacement = first.parent / "staged-replacement"
    replacement.write_bytes(b"substituted quarantine data")
    replacement.replace(staged()[0])
    check(args, "identity or destination ambiguous", "unresolved=1", succeeds=False)
    assert not first.exists() and staged()[0].read_bytes() == b"substituted quarantine data"

    # Replace the audit entry only inside the private /tmp mount.
    audit = next(Path(f"/tmp/fsgc-{os.geteuid()}").glob("volume-*.log"))
    audit.rename(audit.with_suffix(".saved"))
    untouched = scratch / "audit-link-target"
    untouched.write_bytes(b"unchanged")
    audit.symlink_to(untouched)
    check(arguments(second_root, copies), succeeds=False)
    assert other.exists() and untouched.read_bytes() == b"unchanged"
    audit.unlink()
    audit.with_suffix(".saved").rename(audit)

    def limited_audit():
        import resource

        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        size = audit.stat().st_size
        resource.setrlimit(resource.RLIMIT_FSIZE, (size, size))

    check_result = run(arguments(second_root, copies), preexec_fn=limited_audit)
    assert check_result.returncode != 0, check_result
    assert other.exists() and not list(other.parent.glob(".fsgc-quarantine-*"))
    print("Unsafe audit path and audit write failure preserved the candidate")

    set_available(0)
    out = check(arguments(second_root, copies), "No space left on device", succeeds=False)
    assert other.exists() and "evicted tier=" not in out
    print("Selected-volume ENOSPC prevented eviction")

print("Installed executor scenarios passed on a private 1,000-block filesystem")
