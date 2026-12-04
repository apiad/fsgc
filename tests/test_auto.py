import fcntl
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from fsgc import auto
from fsgc.__main__ import run

pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux mount IDs")


@pytest.fixture
def pressure(monkeypatch):
    def set_available(available, *, total=1000):
        monkeypatch.setattr(
            auto.os,
            "fstatvfs",
            lambda _fd: SimpleNamespace(
                f_bavail=available, f_blocks=total, f_frsize=4096, f_bfree=500
            ),
        )

    set_available(99)
    return set_available


def invoke(monkeypatch, capsys, path, *flags, code=0):
    monkeypatch.setattr(sys, "argv", ["fsgc", "--auto", *flags, str(path)])
    with pytest.raises(SystemExit) as result:
        run()
    assert result.value.code == code
    return capsys.readouterr()


def produce(scope: Path, name: str, *, finished: bool = True) -> Path:
    registry = scope / ".fsgc-jobs"
    registry.mkdir(mode=0o700, exist_ok=True)
    job = registry / name
    job.mkdir(mode=0o700)
    output = job / "output"
    fd = os.open(job, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        output.mkdir()
        (output / "artifact.o").write_bytes(b"build fixture")
        if finished:
            info = output.stat()
            record = [info.st_dev, info.st_ino, info.st_ctime_ns]
            (job / "completed-v1.json").write_text(json.dumps(record), encoding="utf-8")
    finally:
        os.close(fd)
    return output


@pytest.mark.parametrize("available", [100, 101])
def test_healthy_never_inventories(pressure, tmp_path, monkeypatch, capsys, available):
    pressure(available)

    def unexpected(*_args):
        pytest.fail("healthy filesystems must skip inventory")

    monkeypatch.setattr(auto, "inventory", unexpected)
    result = invoke(monkeypatch, capsys, tmp_path, "--dry-run")
    assert "healthy (no scan)" in result.out


@pytest.mark.usefixtures("pressure")
def test_pressure_reports_only_completed_unlocked_jobs(tmp_path, monkeypatch, capsys):
    finished = produce(tmp_path, "finished")
    produce(tmp_path, "incomplete", finished=False)
    active = produce(tmp_path, "active")
    (tmp_path / "target").mkdir()
    lock = os.open(active.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        result = invoke(monkeypatch, capsys, tmp_path, "--dry-run")
    finally:
        os.close(lock)
    assert "9.90% available; pressure, 86016 bytes needed to reach 12%" in result.out
    rows = result.out.splitlines()
    candidates = [row for row in rows if row.startswith("Candidate ")]
    blocks = finished.stat().st_blocks + (finished / "artifact.o").stat().st_blocks
    assert candidates == [
        f"Candidate {str(finished)!r}: {blocks * 512} estimated bytes (completed managed build)"
    ]
    assert "no completion record" in result.out
    assert "job lock is held" in result.out
    assert f"Review only {str(tmp_path / 'target')!r}" in result.out
    assert (finished / "artifact.o").read_bytes() == b"build fixture"
    assert (active / "artifact.o").exists()


@pytest.mark.parametrize("substitution", ["symlink", "directory"])
@pytest.mark.usefixtures("pressure")
def test_substituted_output_is_skipped(tmp_path, monkeypatch, capsys, substitution):
    output = produce(tmp_path, "substituted")
    original = output.rename(output.with_name("original"))
    if substitution == "symlink":
        output.symlink_to(original, target_is_directory=True)
    else:
        output.mkdir()
    result = invoke(monkeypatch, capsys, tmp_path, "--dry-run")
    reason = "symbolic link" if substitution == "symlink" else "identity does not match"
    assert reason in result.out
    assert "Candidate " not in result.out
    assert (original / "artifact.o").exists()


@pytest.mark.usefixtures("pressure")
def test_same_device_nested_mount_is_skipped(tmp_path, monkeypatch, capsys):
    output = produce(tmp_path, "nested")
    # Emulate a bind mount at an opened entry. st_dev stays identical to the scope.
    mount_point = str(output / "artifact.o")
    real_mount_id = auto.mount_id

    def fake_mount_id(fd):
        mount = real_mount_id(fd)
        return mount + (os.readlink(f"/proc/self/fd/{fd}") == mount_point)

    assert output.stat().st_dev == os.stat(mount_point).st_dev
    monkeypatch.setattr(auto, "mount_id", fake_mount_id)
    result = invoke(monkeypatch, capsys, tmp_path, "--dry-run")
    assert "mount boundary" in result.out
    assert "Candidate " not in result.out


def test_auto_requires_explicit_dry_run(tmp_path, monkeypatch, capsys):
    result = invoke(monkeypatch, capsys, tmp_path, code=2)
    assert "--auto requires --dry-run" in result.err
