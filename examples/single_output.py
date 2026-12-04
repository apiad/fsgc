"""Build and remove one output in a fresh private /mnt/data fixture."""

import errno
import fcntl
import json
import os
import shutil
import stat
import tempfile
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import patch

from compiler_producer import execute, require

from fsgc.auto import (
    JOBS,
    OUTPUT,
    RECORD,
    IneligibleError,
    completed_identity,
    entry,
    identity,
    mount_id,
    names,
    private_dir,
    scope_fd,
    verified,
)

JOB = "completed"
FILES = ["hello", "payload"]
PAYLOAD_BYTES = 16 * 1024 * 1024


def remove_output(scope: int, selected: list[int]) -> None:
    """Execute only the example's fixed manifest under the v1 job lock."""
    mount = mount_id(scope)
    private_dir(scope, mount)
    with ExitStack() as stack:
        registry = stack.enter_context(entry(scope, JOBS))
        private_dir(registry, mount)
        job = stack.enter_context(entry(registry, JOB))
        private_dir(job, mount)
        lock = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=job)
        try:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise IneligibleError("job lock is held") from None
            private_dir(lock, mount)
            with entry(scope, JOBS) as current_registry, entry(registry, JOB) as current_job:
                private_dir(current_registry, mount)
                private_dir(current_job, mount)
                if identity(os.fstat(current_registry)) != identity(os.fstat(registry)) or identity(
                    os.fstat(current_job)
                ) != identity(os.fstat(lock)):
                    raise IneligibleError("registry or job was replaced")
            expected = completed_identity(lock, mount)
            if expected != selected:
                raise IneligibleError("completion record does not match selection")
            with ExitStack() as output_stack:
                try:
                    output = output_stack.enter_context(entry(lock, OUTPUT))
                except FileNotFoundError:
                    print("No output present; no action")
                    return
                idle = os.fstatvfs(lock)
                estimate = validate_output(lock, output, mount, expected)
                before = os.fstatvfs(lock)
                # The cooperative producer leaves the tree immutable under our lock.
                for name in FILES:
                    os.unlink(name, dir_fd=output)
                os.rmdir(OUTPUT, dir_fd=lock)
            after = os.fstatvfs(lock)
            print(f"Estimated allocated bytes: {estimate}", flush=True)
            require(before.f_frsize == after.f_frsize == idle.f_frsize, "Fragment size changed")
            delta = (after.f_bavail - before.f_bavail) * before.f_frsize
            idle_delta = (before.f_bavail - idle.f_bavail) * before.f_frsize
            print(
                f"Available blocks: {before.f_bavail} -> {after.f_bavail}; "
                f"fragment size: {before.f_frsize} bytes\n"
                f"Observed volume delta: {delta} bytes; "
                f"adjacent baseline delta: {idle_delta} bytes\n"
                "Volume counters include concurrent activity; the baseline does not isolate it."
            )
        finally:
            os.close(lock)


def validate_output(job: int, output: int, mount: int, expected: list[int]) -> int:
    private_dir(output, mount)
    if identity(os.fstat(output)) != expected:
        raise IneligibleError("recorded output identity does not match")
    if names(output) != FILES:
        raise IneligibleError("unexpected output entries")

    blocks = os.fstat(output).st_blocks
    for name in FILES:
        with entry(output, name) as child:
            info = verified(child, mount)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise IneligibleError("expected a regular file with one link")
            blocks += info.st_blocks

    with entry(job, OUTPUT) as current:
        if identity(verified(current, mount)) != expected:
            raise IneligibleError("output changed during validation")

    return blocks * 512


def produce(job: Path, source: Path, cc: str) -> list[int]:
    output = job / OUTPUT
    with scope_fd(job) as directory:
        lock = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=directory)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX)
            output.mkdir(mode=0o700)
            binary = output / "hello"
            require(
                execute([cc, str(source), "-o", str(binary)], source.parent).returncode == 0,
                "Compilation failed",
            )
            result = execute([str(binary)], source.parent)
            require(result.returncode == 0 and result.stdout == "hello from cc\n", "Build failed")
            with (output / "payload").open("xb") as payload:
                for _ in range(16):
                    payload.write(os.urandom(PAYLOAD_BYTES // 16))
                payload.flush()
                os.fsync(payload.fileno())
                require(
                    os.fstat(payload.fileno()).st_blocks * 512 >= PAYLOAD_BYTES,
                    "Payload did not allocate the requested blocks",
                )
            selected = identity(output.stat())
            temporary_record = job / ".completion.tmp"
            with temporary_record.open("x", encoding="utf-8") as record:
                json.dump(selected, record)
            temporary_record.replace(job / RECORD)
            return selected
        finally:
            os.close(lock)


def expect_refusal(scope: int, selected: list[int], reason: str) -> None:
    try:
        remove_output(scope, selected)
    except IneligibleError as error:
        require(str(error) == reason, f"Unexpected refusal: {error}")
        print(f"Refused: {error}")
    else:
        raise SystemExit(f"Expected refusal: {reason}")


def demonstrate(root: Path, cc: str) -> None:
    source = root / "hello.c"
    source.write_text('#include <stdio.h>\nint main(void) { puts("hello from cc"); }\n')
    registry = root / JOBS
    job = registry / JOB
    neighbor = registry / "other-job"
    historical = root / "target"
    for directory in (registry, job, neighbor, neighbor / OUTPUT, historical):
        directory.mkdir(mode=0o700)
    sentinels = [
        root / "sentinel",
        job / "sentinel",
        neighbor / OUTPUT / "keep",
        historical / "keep",
    ]
    for sentinel in sentinels:
        sentinel.write_text("keep\n")

    selected = produce(job, source, cc)
    output = job / OUTPUT
    print(f"Selected {output}: {selected}")
    # Snapshot all fixture entries outside the selected subtree. Directory
    # timestamps may change when output is removed from the job.
    preserved = sorted(path for path in root.rglob("*") if not path.is_relative_to(output))
    contents = {path: path.read_bytes() for path in preserved if path.is_file()}
    with scope_fd(root) as scope, scope_fd(job) as directory:
        lock = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=directory)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX)
            expect_refusal(scope, selected, "job lock is held")
        finally:
            os.close(lock)

        with patch.object(os, "unlink", side_effect=OSError(errno.EIO, "injected first unlink")):
            try:
                remove_output(scope, selected)
            except OSError as error:
                require(error.errno == errno.EIO, f"Unexpected failure: {error}")
                print(f"Retryable failure: {error}")
            else:
                raise SystemExit("Expected the first unlink to fail")
        require(identity(output.stat()) == selected, "Failed attempt changed the output")

        remove_output(scope, selected)
        require(not output.exists(), "Selected output still exists")
        with patch.object(os, "unlink", side_effect=AssertionError("unexpected unlink")):
            with patch.object(os, "rmdir", side_effect=AssertionError("unexpected rmdir")):
                remove_output(scope, selected)
        require(sorted(root.rglob("*")) == preserved, "Unexpected fixture entries changed")
        require(
            all(path.read_bytes() == data for path, data in contents.items()), "Contents changed"
        )
        print(f"Verified {len(preserved)} preserved entries and {len(contents)} file contents")

        output.mkdir(mode=0o700)
        replacement = output / "keep"
        replacement.write_text("replacement\n")
        expect_refusal(scope, selected, "recorded output identity does not match")
        require(replacement.read_text() == "replacement\n", "Replacement was changed")


if __name__ == "__main__":
    cc = shutil.which("cc")
    if cc is None:
        raise SystemExit("Put cc on PATH")
    root = Path(tempfile.mkdtemp(dir="/mnt/data", prefix="fsgc-single-output-"))
    print(f"Private fixture retained at {root}", flush=True)
    demonstrate(root, cc)
