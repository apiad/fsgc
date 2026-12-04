# Experimental automatic dry run

On Linux, run `fsgc --auto --dry-run PATH`. The command resolves the directory
and reports the mount ID and the percentage of blocks available to an unprivileged
user (`f_bavail / f_blocks`). At 10% or above it returns before looking for jobs.
Below 10% it reports the byte deficit to 12%, rounded up to a filesystem block.

The command then inspects `PATH/.fsgc-jobs` for jobs and reports eligible output
directories and estimated allocated bytes (`st_blocks * 512`). An immediate
`PATH/target` directory on the same mount is shown for review by name alone.
This mode performs no cleanup, reads no scan cache, and asks no questions.
The existing interactive CLI remains available through `fsgc scan`.

## Producer contract (v1)

1. Use a private, current-user-owned `.fsgc-jobs` directory directly below the
   requested scope, and create a private directory for each temporary job inside
   it. Use mode 0700 and a unique job name.
2. Open the job directory and hold an exclusive Linux `flock` on that directory
   from before writing outputs until completion. Put only regenerable outputs
   in its `output` directory.
3. After successful completion, while holding the lock, publish
   `completed-v1.json` in the job directory. It contains the JSON array
   `[st_dev, st_ino, st_ctime_ns]` from a stat of the completed `output`
   directory. Write it atomically, as an owner-controlled regular file of at
   most 256 bytes. Release the lock after publication. Treat completed jobs as
   immutable and use a new directory for the next job.

The consumer verifies ownership and output identity, acquires the job lock
without waiting, and rejects jobs containing links, special files, inaccessible
entries, or nested mounts, including bind mounts with the same device ID.
`tests/test_auto.py` contains a minimal fixture producer. Its direct write is
under the job lock and serves the tests, which do not simulate a producer crash.

The report is a point-in-time observation of a cooperative local producer.
Allocated blocks are an estimate. Shared filesystem extents, snapshots and
open files can change how much space would actually be reclaimed. Discovery
is limited to the registry directly at the supplied scope.

## Try it with a real C compiler

On Linux, use the Python environment that provides the experimental installed
`fsgc` CLI and put that environment's `bin` on PATH. The example uses `cc`
and Python's standard library. Use a writable scratch parent such as `/mnt/data`
for both sources and compiler scratch.

```bash
PATH="$FSGC_ENV/bin:$PATH" "$FSGC_ENV/bin/python" examples/compiler_producer.py --scratch /mnt/data
```

The example creates a fresh private scope per run. It holds the job directory
lock before invoking `cc`, runs the executable, and atomically renames the
closed record into place while still holding the lock. A separate CLI process
finishes its dry run before the producer closes the lock. The example checks
the locked skip, the same output's candidate row after release, and its
allocated-byte estimate against the directory and executable's block counts.
It then compiles a source with an intentional compiler error under a new lock
and checks that the failed job is skipped after unlock because it has no record.

By default, the example runs the installed console script in a separate Python
process with only `os.fstatvfs` substituted there. The fixture supplies 99
available blocks out of 1,000 with a 4,096-byte fragment size. The CLI reports
9.90% available and an 86,016-byte deficit. The threshold, mount ID, directory
lock, identity checks and block counts use the existing CLI and real filesystem.
For an unchanged CLI process on a filesystem already below 10%, append
`--natural-scope-parent /tmp`. The chosen mount must permit execution. This
puts only the private registry and tiny output on that mount. Both modes use
dry-run throughout, and the example removes only the private temporary
directories it creates.

The failure case exercises a compiler error. The example verifies ordinary
record publication and lock release. Power-loss durability is outside its scope.
The report estimates allocated bytes without testing actual reclamation.

## Single-output execution fixture

Run `uv run --locked python examples/single_output.py` from the experimental
worktree on Linux with `cc` on PATH. It creates a new 0700 directory under
`/mnt/data`, compiles and runs a C executable, and writes and fsyncs a 16 MiB
payload with a verified allocation. It publishes the v1 record under the
producer lock and selects that exact output by identity. The example takes no
scope or job argument and does not consult the pressure threshold.

The executor locks the fixed job without waiting, checks the registry, job,
record, output and both expected files, then uses descriptor-relative unlink
and rmdir. It checks Linux mount IDs, including for files. This fixture has a
flat output and rejects extra entries, nested directories, links and special
files. The private directories and the producer's flock discipline are part of
the safety model. Processes with the same UID that ignore the lock, privileged
namespace changes, and filesystems that lack local flock or mount-ID semantics
are outside that model.

The example exercises refusal under lock contention, a first-unlink I/O error
followed by a successful retry, a repeated execution with no output, and refusal
of a replacement. A mid-delete failure propagates without updating the record.
Removing a child changes the output directory ctime, so a partially deleted
tree fails the v1 identity check on retry. There is no rollback or crash recovery.

The estimate sums allocated blocks for the directory and its two files. The
observed delta uses available filesystem blocks before and after the operation.
It describes the entire mount. An adjacent pre-deletion sample shows whether
the counter also moved during validation, and cannot attribute activity during
deletion. The example keeps the small fixture and replacement for inspection.
