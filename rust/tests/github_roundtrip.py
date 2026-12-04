"""Destructive tests use only linked worktrees created in a disposable fixture."""
import hashlib
import os
from pathlib import Path
import stat
import signal
import subprocess
import sys
import tempfile
import time

URL = "https://github.com/octocat/Hello-World.git"
BRANCH = "master"
ENV = {
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_TERMINAL_PROMPT": "0",
    "GIT_ATTR_NOSYSTEM": "1",
}


def git(*args):
    return subprocess.check_output(
        ["/usr/bin/git", "-c", "core.hooksPath=/dev/null", "-c", "credential.helper=",
         "-c", "http.followRedirects=false", "-c", "user.name=Fixture",
         "-c", "user.email=fixture@example.invalid", *map(str, args)],
        env=ENV, text=True,
    ).strip()


def age(*dirs):
    timestamp = time.time() - 90 * 86400
    for directory in dirs:
        for path in [*directory.rglob("*"), directory]:
            os.utime(path, (timestamp, timestamp), follow_symlinks=False)


def contents(directory):
    snapshot = {}
    for path in sorted(directory.rglob("*")):
        name = path.relative_to(directory)
        if name.parts[0] == ".git":
            continue
        mode = stat.S_IMODE(path.lstat().st_mode)
        if path.is_symlink():
            snapshot[str(name)] = (mode, os.readlink(path))
        elif path.is_file():
            snapshot[str(name)] = (mode, hashlib.sha256(path.read_bytes()).hexdigest())
        else:
            assert path.is_dir()
            snapshot[str(name)] = (mode, None)
    return snapshot


def run(cli, base, crash_library, pointer_only=False):
    scope = base / "scope"
    scope.mkdir()
    main, linked = scope / "main", scope / "linked"
    store = main / ".git"
    metadata = store / "worktrees" / "linked"
    git("clone", "--quiet", "--template=", "--branch", BRANCH, URL, main)
    git("-C", main, "switch", "--quiet", "--detach")
    commit = git("-C", main, "rev-parse", BRANCH)

    def add():
        git("-C", main, "worktree", "add", "--quiet", linked, BRANCH)

    def discard():
        # Force is intentionally confined to cleanup of the disposable test fixture.
        git("-C", main, "worktree", "remove", "--force", linked)

    def scan(*options, quiescent=True):
        args = ["--git-quiescent"] if quiescent else []
        report = subprocess.check_output(
            [cli, scope, "--auto", "--min-free-bytes", "18446744073709551615",
             *args, *options], env={**ENV, "TMPDIR": str(base)}, text=True,
        )
        decision = next(line for line in report.splitlines()
                        if line.startswith(("evicted ", "suggest ", "would-evict "))
                        and f'path="{linked}"' in line)
        print(decision, flush=True)
        assert any("standalone checkout" in line for line in report.splitlines()
                   if line.startswith("suggest ") and f'path="{main}"' in line), report
        return decision

    def reject(name, change, reason, undo=lambda: None):
        add()
        change()
        age(linked, metadata)
        decision = scan()
        assert decision.startswith("suggest ") and reason in decision, (name, decision)
        assert linked.is_dir() and metadata.is_dir(), name
        undo()
        discard()

    add()
    pointer = linked / ".git"

    def pointer_snapshot():
        with os.fdopen(os.open(pointer, os.O_RDONLY | os.O_NOATIME), "rb") as file:
            info = os.fstat(file.fileno())
            return file.read(), info, info.st_atime_ns, info.st_mtime_ns, info.st_ctime_ns

    for mode in (0o600, 0o400, 0o640, 0o700):
        pointer.chmod(mode)
        age(linked, metadata)
        before = pointer_snapshot()
        for options in (("--dry-run",), ()):
            decision = scan(*options)
            assert decision.startswith("suggest ") and "nonstandard Git pointer permissions" in decision, decision
            assert pointer_snapshot() == before and metadata.is_dir(), decision
    pointer.chmod(0o644)
    age(linked, metadata)
    if pointer_only:
        return

    (metadata / "refs").mkdir(exist_ok=True)
    expected = contents(linked)
    age(linked, metadata)
    assert "requires --git-quiescent" in scan(quiescent=False)
    assert "budget exhausted" in scan("--remote-probes", "0")
    assert "budget exhausted" in scan("--remote-bytes", "0")
    assert "budget exhausted" in scan("--remote-bytes", "2")
    assert scan("--dry-run").startswith("would-evict ")
    assert linked.exists() and metadata.exists()
    # Preserve a shared-only ref, stash slot and object, including its non-remote commit.
    unique = subprocess.check_output(
        ["/usr/bin/git", "-C", main, "-c", "user.name=Fixture",
         "-c", "user.email=fixture@example.invalid", "commit-tree", "HEAD^{tree}", "-p", commit],
        input=b"local only\n", env=ENV,
    ).decode().strip()
    git("-C", main, "update-ref", "refs/heads/local-only", unique)
    git("-C", main, "update-ref", "--create-reflog", "refs/stash", unique)
    stash_log = (store / "logs/refs/stash").read_bytes()
    with (linked / "README").open("rb") as held:
        assert "active or lease unavailable" in scan()
        assert not held.closed
    age(linked, metadata)
    assert scan().startswith("evicted ")
    assert not linked.exists() and not metadata.exists()
    assert git("-C", main, "rev-parse", f"refs/heads/{BRANCH}") == commit
    assert git("-C", main, "rev-parse", "refs/heads/local-only") == unique
    assert git("-C", main, "rev-parse", "refs/stash") == unique
    assert (store / "logs/refs/stash").read_bytes() == stash_log
    assert git("-C", main, "cat-file", "-t", unique) == "commit"

    if crash_library:
        args = [cli, scope, "--auto", "--min-free-bytes", "18446744073709551615",
                "--git-quiescent"]
        env = {**ENV, "TMPDIR": str(base)}
        for phase, record, absent, message in (
            ("empty-intent", "intent", False, "invalid quarantine record; preserved: missing field `parent`"),
            ("short-intent", "intent", False, "invalid quarantine record; preserved"),
            ("durable-intent", "intent", False, "Git removal had no durable authorization"),
            ("authorized", "authorized", False, "interrupted Git removal"),
            ("removed", "authorized", True, "Git checkout and registration absent"),
        ):
            add()
            age(linked, metadata)
            crashed = subprocess.run(
                args, env={**env, "LD_PRELOAD": str(crash_library),
                           "FSGC_TEST_SCOPE": str(scope), "FSGC_TEST_CRASH": phase},
                timeout=60, text=True, capture_output=True,
            )
            assert crashed.returncode == -signal.SIGKILL, (phase, crashed)
            journal, = scope.glob(".fsgc-quarantine-*")
            record_path = journal / record
            record_bytes = record_path.read_bytes()
            incomplete = phase in {"empty-intent", "short-intent"}
            if incomplete:
                assert record_bytes == (b"" if phase == "empty-intent" else b"paren"), phase
            else:
                assert record_bytes, phase
            assert linked.exists() != absent and metadata.exists() != absent, phase
            if not absent:
                assert contents(linked) == expected, phase
                registration = contents(metadata)

            unresolved = incomplete or phase == "authorized"
            if incomplete:
                # A quarantine without a usable record may contain unknown data.
                (journal / "unknown").write_bytes(b"keep this")
            if phase == "authorized":
                # The authorization boundary precedes Git. Model Git having
                # unlinked only one file and left the registration in place.
                (linked / "README").unlink()
            restart = subprocess.run(args, env=env, text=True, timeout=15, capture_output=True)
            assert (restart.returncode != 0) == unresolved, (phase, restart)
            assert message in restart.stdout and "restart recovery only" in restart.stdout, restart
            assert f"evicted=0 quarantines=1 unresolved={int(unresolved)} " in restart.stdout, restart
            assert linked.exists() != absent and metadata.exists() != absent, phase
            if not absent:
                remaining = dict(expected)
                if phase == "authorized":
                    del remaining["README"]
                assert contents(linked) == remaining and contents(metadata) == registration, phase
            journals = list(scope.glob(".fsgc-quarantine-*"))
            if unresolved:
                assert journals == [journal] and record_path.read_bytes() == record_bytes, phase
                if incomplete:
                    assert (journal / "unknown").read_bytes() == b"keep this"
                journal.rename(base / f"retained-{phase}-journal")
            else:
                assert not journals, phase
            assert git("-C", main, "rev-parse", f"refs/heads/{BRANCH}") == commit
            assert git("-C", main, "rev-parse", "refs/heads/local-only") == unique
            assert git("-C", main, "rev-parse", "refs/stash") == unique
            assert (store / "logs/refs/stash").read_bytes() == stash_log
            assert git("-C", main, "cat-file", "-t", unique) == "commit"
            print(f"Git restart {phase}: {message}; shared refs retained", flush=True)
            if not absent:
                discard()

    # No local clone, alternates or copied metadata. Fetch the named public ref.
    restored = base / "restored"
    git("init", "--quiet", "--template=", restored)
    git("-C", restored, "fetch", "--quiet", "--depth=1", "--no-tags",
        URL, f"refs/heads/{BRANCH}:refs/heads/recovery")
    git("-C", restored, "checkout", "--quiet", "--detach", commit)
    git("-C", restored, "fsck", "--full")
    assert not (restored / ".git/objects/info/alternates").exists()
    assert contents(restored) == expected
    add()
    assert stat.S_IMODE(pointer.stat().st_mode) == 0o644
    assert contents(linked) == expected
    discard()
    print(f"Restored {commit} from {URL}: {expected}", flush=True)

    readme = linked / "README"
    reject("untracked", lambda: (linked / "untracked").write_bytes(b"keep"), "untracked, ignored")
    exclude = store / "info/exclude"

    def ignored():
        exclude.parent.mkdir(exist_ok=True)
        exclude.write_text("ignored\n")
        (linked / "ignored").write_bytes(b"keep")

    reject("ignored", ignored, "repository-local ignore rules", exclude.unlink)
    reject("modified", lambda: readme.write_bytes(b"changed"), "worktree bytes differ")
    reject("mode", lambda: readme.chmod(0o755), "file type or mode differs")

    def sparse():
        with readme.open("wb") as file:
            file.truncate(8192)

    reject("sparse file", sparse, "sparse file or unsupported extent query")

    def stage():
        readme.write_bytes(b"staged")
        git("-C", linked, "add", "README")

    reject("staged", stage, "staged paths or modes differ")
    reject("assume unchanged", lambda: git("-C", linked, "update-index", "--assume-unchanged", "README"),
           "unsupported index")
    reject("skip worktree", lambda: git("-C", linked, "update-index", "--skip-worktree", "README"),
           "unsupported index")
    reject("nested repo", lambda: git("init", "--quiet", "--template=", linked / "nested"),
           "untracked, ignored")
    reject("special file", lambda: os.mkfifo(linked / "fifo"), "special or hard-linked")
    reject("in-progress", lambda: (metadata / "MERGE_HEAD").write_text(commit + "\n"),
           "operation, private refs or unsupported")
    def private_ref():
        ref = metadata / "refs/worktree/private"
        ref.parent.mkdir(parents=True, exist_ok=True)
        ref.write_text(unique + "\n")

    reject("private ref", private_ref, "operation, private refs or unsupported")
    reject("private reflog", lambda: (metadata / "logs/HEAD").write_text(f"{commit} {unique} local\n"),
           "worktree reflog")
    reject("lock", lambda: git("-C", main, "worktree", "lock", linked),
           "worktree lock", lambda: git("-C", main, "worktree", "unlock", linked))
    reject("pin", lambda: (linked / ".fsgc-pin").touch(), "pinned worktree")
    reject("other worktree", lambda: git("-C", main, "worktree", "add", "--quiet", "--detach", scope / "other"),
           "other linked worktrees", lambda: git("-C", main, "worktree", "remove", scope / "other"))
    git("-C", main, "update-ref", f"refs/heads/{BRANCH}", unique)
    reject("local branch tip", lambda: None, "current GitHub branch does not match HEAD")
    git("-C", main, "update-ref", f"refs/heads/{BRANCH}", commit)
    marker = base / "executed"
    script = base / "fsmonitor"
    script.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
    script.chmod(0o755)
    reject("unsafe config", lambda: git("-C", main, "config", "core.fsmonitor", script),
           "unsupported or duplicate repository config",
           lambda: git("-C", main, "config", "--unset", "core.fsmonitor"))
    assert not marker.exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fsgc-github-") as directory:
        os.umask(0o022)
        option = sys.argv[2] if len(sys.argv) > 2 else None
        pointer_only = option == "--pointer-only"
        crash_library = Path(option).resolve(strict=True) if option and not pointer_only else None
        run(Path(sys.argv[1]).resolve(), Path(directory).resolve(), crash_library, pointer_only)
