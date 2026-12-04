"""Experimental Linux pressure check and read-only managed job inventory."""

import fcntl
import json
import os
import stat
from collections.abc import Iterator
from contextlib import ExitStack, contextmanager
from pathlib import Path

JOBS = ".fsgc-jobs"
OUTPUT = "output"
RECORD = "completed-v1.json"


class IneligibleError(ValueError):
    """The job or one of its entries failed verification."""


@contextmanager
def entry(parent: int, name: str) -> Iterator[int]:
    fd = os.open(name, os.O_PATH | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def mount_id(fd: int) -> int:
    # st_dev alone cannot detect a bind mount of the same filesystem.
    with open(f"/proc/self/fdinfo/{fd}", encoding="ascii") as info:
        for line in info:
            if line.startswith("mnt_id:"):
                return int(line.split()[1])
    raise OSError("Linux mount ID unavailable")


@contextmanager
def scope_fd(path: Path) -> Iterator[int]:
    with ExitStack() as stack:
        fd = os.open("/", os.O_PATH | os.O_DIRECTORY)
        stack.callback(os.close, fd)
        for part in path.parts[1:]:
            fd = stack.enter_context(entry(fd, part))
            if not stat.S_ISDIR(os.fstat(fd).st_mode):
                raise OSError("scope is no longer a directory")
        yield fd


def names(fd: int) -> list[str]:
    handle = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=fd)
    try:
        return sorted(os.listdir(handle))
    finally:
        os.close(handle)


def verified(fd: int, mount: int) -> os.stat_result:
    info = os.fstat(fd)
    if mount_id(fd) != mount:
        raise IneligibleError("mount boundary")
    if info.st_uid != os.geteuid():
        raise IneligibleError("different owner")
    if stat.S_ISLNK(info.st_mode):
        raise IneligibleError("symbolic link")
    return info


def private_dir(fd: int, mount: int) -> None:
    mode = verified(fd, mount).st_mode
    if not stat.S_ISDIR(mode) or mode & 0o077:
        raise IneligibleError("expected a private, owner-only directory")


def identity(info: os.stat_result) -> list[int]:
    return [info.st_dev, info.st_ino, info.st_ctime_ns]


def allocated(fd: int, mount: int) -> int:
    info = verified(fd, mount)
    blocks = info.st_blocks
    if stat.S_ISDIR(info.st_mode):
        for name in names(fd):
            with entry(fd, name) as child:
                blocks += allocated(child, mount)
        if identity(info) != identity(os.fstat(fd)):
            raise IneligibleError("directory changed during the scan")
    elif not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise IneligibleError("special file or hard link")
    return blocks


def completed_identity(job: int, mount: int) -> list[int]:
    try:
        with entry(job, RECORD) as record:
            info = verified(record, mount)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_nlink != 1
                or info.st_mode & 0o022
                or info.st_size > 256
            ):
                raise IneligibleError("invalid completion record")
            with open(f"/proc/self/fd/{record}", "rb") as source:
                try:
                    expected = json.loads(source.read(257))
                except ValueError:
                    raise IneligibleError("invalid completion record") from None
    except FileNotFoundError:
        raise IneligibleError("no completion record") from None
    if (
        not isinstance(expected, list)
        or len(expected) != 3
        or any(type(value) is not int for value in expected)
    ):
        raise IneligibleError("invalid completion record")
    return expected


def candidate(job: int, mount: int) -> int:
    private_dir(job, mount)
    lock = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=job)
    try:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise IneligibleError("job lock is held") from None
        expected = completed_identity(job, mount)
        with entry(job, OUTPUT) as output:
            info = verified(output, mount)
            if not stat.S_ISDIR(info.st_mode) or identity(info) != expected:
                raise IneligibleError("recorded output identity does not match")
            size = allocated(output, mount) * 512
        with entry(job, OUTPUT) as current:
            if identity(verified(current, mount)) != expected:
                raise IneligibleError("output changed during the scan")
        return size
    finally:
        os.close(lock)


def inventory(scope: int, path: Path, mount: int) -> Iterator[str]:
    try:
        with entry(scope, "target") as historical:
            if mount_id(historical) == mount and stat.S_ISDIR(os.fstat(historical).st_mode):
                yield f"Review only {ascii(str(path / 'target'))} (historical target name)"
    except FileNotFoundError:
        pass

    try:
        with entry(scope, JOBS) as registry:
            private_dir(registry, mount)
            for name in names(registry):
                label = ascii(str(path / JOBS / name / OUTPUT))
                try:
                    with entry(registry, name) as job:
                        size = candidate(job, mount)
                        with entry(registry, name) as current:
                            if identity(verified(current, mount)) != identity(os.fstat(job)):
                                raise IneligibleError("job changed during the scan")
                except IneligibleError as error:
                    yield f"Skipped {label} ({error})"
                except (OSError, RecursionError):
                    yield f"Skipped {label} (could not verify the entire job)"
                else:
                    yield f"Candidate {label}: {size} estimated bytes (completed managed build)"
    except FileNotFoundError:
        pass
    except IneligibleError as error:
        yield f"Skipped {ascii(str(path / JOBS))} ({error})"


def report(path: Path) -> Iterator[str]:
    path = path.resolve(strict=True)
    with scope_fd(path) as scope:
        mount = mount_id(scope)
        usage = os.fstatvfs(scope)
        if usage.f_blocks <= 0 or usage.f_frsize <= 0:
            raise OSError("filesystem capacity unavailable")
        available = max(0, usage.f_bavail)
        prefix = (
            f"Dry run for {ascii(str(path))} (mount ID {mount}): "
            f"{100 * available / usage.f_blocks:.2f}% available"
        )
        if available * 10 >= usage.f_blocks:
            yield f"{prefix}; healthy (no scan)"
            return

        target = (12 * usage.f_blocks + 99) // 100
        deficit = (target - available) * usage.f_frsize
        yield f"{prefix}; pressure, {deficit} bytes needed to reach 12%"
        found = False
        for line in inventory(scope, path, mount):
            found |= line.startswith("Candidate ")
            yield line
        if not found:
            yield "No eligible managed outputs found."
