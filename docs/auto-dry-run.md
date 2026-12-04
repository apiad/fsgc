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
