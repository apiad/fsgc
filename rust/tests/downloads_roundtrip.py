"""Exercise the installed release binary using disposable Downloads and recovery files."""

import fcntl
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time

MARKER = "user.fsgc.recovery"
PAYLOAD = bytes(range(256)) * 512
LARGE = 500 * 1024 * 1024
OLD = time.time_ns() - 90 * 86_400 * 10**9


def metadata(path):
    info = path.stat()
    return (stat.S_IMODE(info.st_mode), info.st_uid, info.st_gid,
            info.st_atime_ns, info.st_mtime_ns)


def write(path, data=PAYLOAD):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(0o640 if path.name == "mode.bin" else 0o600)
    os.utime(path, ns=(OLD, OLD))
    return path


def read_without_touching(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOATIME), "rb") as handle:
        return handle.read()


def exercise(cli, base):
    scope = base / "scope"
    downloads = scope / "Downloads"
    recovery = base / "protected copies"
    recovery.mkdir(mode=0o700)
    (recovery / ".fsgc-pin").touch()
    candidate = write(downloads / "image.bin")
    copy = write(recovery / candidate.name)
    os.setxattr(copy, MARKER, b"1")
    expected = metadata(candidate)

    def scan_args(*extra, store=recovery, root=scope, minimum=True):
        cmd = [cli, root, "--auto", "--min-free-bytes", str(2**64 - 1), "--remote-probes", "0"]
        if minimum:
            cmd += ["--download-min-bytes", str(len(PAYLOAD))]
        if store is not None:
            cmd += ["--download-recovery-root", store]
        return [*cmd, *extra]

    def scan(*extra, **options):
        return subprocess.check_output(scan_args(*extra, **options), text=True, timeout=30)

    def decision(output, path, action, reason):
        assert any(line.startswith(action + " ") and f'path="{path}"' in line and reason in line
                   for line in output.splitlines()), (path, action, reason, output)

    def reject(reason, **options):
        decision(scan(**options), candidate, "suggest", reason)
        assert candidate.exists()
        print(f"retained candidate: {reason}")

    decision(scan("--dry-run"), candidate, "would-evict", str(copy))
    assert candidate.exists() and candidate.stat().st_ino != copy.stat().st_ino
    reject("remote origin is suggest-only", store=None)
    nested = scope / "protected"
    nested.mkdir()
    reject("disjoint", store=nested)
    aliased = base / "aliased"
    aliased.symlink_to(recovery, target_is_directory=True)
    reject("scope unavailable", store=aliased)
    scan_alias = base / "scan-link"
    scan_alias.symlink_to(scope, target_is_directory=True)
    reject("disjoint", root=scan_alias)
    if os.environ.get("FSGC_TEST_BIND") == "1":
        bind = base / "bind"
        bind.mkdir()
        report = subprocess.check_output(
            ["sudo", "-n", "unshare", "--mount", "--propagation", "private", "/bin/sh", "-ec",
             'mount --bind "$1" "$2"\nshift 2\nexec "$@"', "sh", recovery, bind,
             "setpriv", "--reuid", str(os.getuid()), "--regid", str(os.getgid()), "--init-groups",
             *scan_args(store=bind)], text=True, timeout=30,
        )
        decision(report, candidate, "suggest", "same-device mount alias")
        assert candidate.exists()
        print("same-device recovery bind alias rejected in a private mount namespace")
    with copy.open("r+b"):
        reject("active or lease unavailable")
    lock_fd = os.open(recovery, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX)
        reject("locked for maintenance")
    finally:
        os.close(lock_fd)
    with candidate.open("rb"):
        reject("active or lease unavailable")
    (downloads / ".fsgc-pin").touch()
    reject("pinned")
    (downloads / ".fsgc-pin").unlink()
    os.utime(candidate, ns=(0, OLD))
    reject("use recency unknown")
    os.utime(candidate, None)
    reject("recent access or modification")
    write(candidate, PAYLOAD + b"!")
    reject("different size")
    write(candidate, PAYLOAD[:-1] + b"!")
    reject("differs byte for byte")
    write(candidate)
    candidate.chmod(0o644)
    reject("different ownership or metadata")
    candidate.chmod(0o600)
    origin = b"https://example.invalid/file?expires=1"
    os.setxattr(candidate, "user.xdg.origin.url", origin)
    reject("remote origin is suggest-only", store=None)
    reject("unsupported download ownership, links, allocation or metadata")
    os.removexattr(candidate, "user.xdg.origin.url")
    alias = base / "hard-link"
    os.link(candidate, alias)
    reject("unsupported download ownership, links, allocation or metadata")
    alias.unlink()
    os.link(copy, alias)
    reject("unmarked, linked, or has different ownership or metadata")
    alias.unlink()
    os.removexattr(copy, MARKER)
    reject("unmarked, linked, or has different ownership or metadata")
    os.setxattr(copy, MARKER, b"1")
    decision(scan("--dry-run"), candidate, "would-evict", str(copy))
    copy.unlink()
    reject("retained copy unavailable")
    copy.symlink_to(candidate)
    reject("retained copy unavailable")
    copy.unlink()
    write(copy, PAYLOAD[:-1] + b"!")
    os.setxattr(copy, MARKER, b"1")
    reject("differs byte for byte")
    write(copy)

    duplicates = [write(downloads / str(i) / candidate.name) for i in range(3)]
    # Distinct automatic runs, using different scan roots, contend for the same inodes.
    processes = [subprocess.Popen(scan_args(root=root), stdout=subprocess.PIPE, text=True)
                 for root in (scope, downloads, scope)]
    outputs = [process.communicate(timeout=30)[0] for process in processes]
    assert all(process.returncode == 0 for process in processes), outputs
    assert copy.exists() and read_without_touching(copy) == PAYLOAD
    for path in [candidate, *duplicates]:
        if path.exists():
            assert read_without_touching(path) == PAYLOAD and metadata(path) == expected
        else:
            decision("".join(outputs), path, "evicted", str(copy))
    # Contending opens can break a lease and abort that proof. Retry after
    # contention ends and account for each eviction exactly once.
    outputs.append(scan())
    for path in [candidate, *duplicates]:
        evictions = [line for output in outputs for line in output.splitlines()
                     if line.startswith("evicted ") and f'path="{path}"' in line]
        assert len(evictions) == 1 and str(copy) in evictions[0], (path, outputs)
        assert not path.exists()
    assert copy.exists() and read_without_touching(copy) == PAYLOAD
    assert "evicted=0" in scan()
    print("4 independent candidates evicted across concurrent runs and a retry; protected copy retained")

    # With a different scope and no retained-root option, even a provider-shaped
    # file marked for recovery stays out of automatic collection.
    reverse = base / "reverse" / "Downloads"
    crate = reverse / "registry/cache/index.crates.io-1949cf8c6b5b557f/proof-0.1.0.crate"
    retained = write(crate)
    os.setxattr(retained, MARKER, b"1")
    decision(scan(root=reverse, store=None), retained, "suggest", "extended attributes")
    assert retained.exists()

    subprocess.run(["cp", "--preserve=mode,ownership,timestamps", "--no-clobber",
                    "--", copy, candidate], check=True)
    assert metadata(candidate) == expected and read_without_touching(candidate) == PAYLOAD
    assert not os.listxattr(candidate)
    print("restored exact bytes, uid, gid, mode, atime and mtime with documented cp command")

    small = write(downloads / "one-byte-below.dat", b"")
    edge = write(downloads / "default-boundary.dat", b"")
    for path, size in [(small, LARGE - 1), (edge, LARGE)]:
        with path.open("r+b") as stream:
            stream.truncate(size)
    output = scan(store=None, minimum=False)
    assert str(small) not in output
    decision(output, edge, "suggest", "remote origin is suggest-only")
    assert edge.exists()
    print("default discovery: 524287999 bytes omitted, 524288000 bytes suggested")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fsgc-downloads-") as temp:
        exercise(Path(sys.argv[1]).resolve(), Path(temp))
