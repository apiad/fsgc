# fsgc

Find large, locally recoverable blocks on one Linux filesystem. The executable,
build and acceptance tests are native Rust. The current milestone is 1.0 alpha.

```bash
cargo install --locked --path .
fsgc
fsgc --auto 10gb ~/Downloads
```

With a terminal, follow directory exploration and choose a numbered candidate.
Press Enter to keep everything. Redirect output for a read-only text report.
Auto accepts a positive integer in B, KB, MB, GB, KiB, MiB or GiB and attempts
to reclaim that many additional bytes. The summary includes the shortfall.

The alpha measures dependency blocks and can remove a stale, independent
numbered duplicate in Downloads when a native byte comparison confirms the
retained sibling. It also checks inactive uv environments in scratch and
linked worktrees. Within the selected scan root it checks measured environments
in descending order of whole days since modification times independently
allocated file bytes. A scan does not reset this age. Downloads are still
processed as they are discovered. See the [1.0 product
specification](docs/v1.html) for the complete eligibility rules and roadmap.

An eligible environment must be at least one day old. fsgc checks process
references, service definitions, the uv lock, the base interpreter, cached
packages and installed RECORD hashes. An unknown file, editable install,
missing package or restricted process view keeps the environment in place.
On hosts that restrict access to procfs, the operator can grant the scanner
process-inspection permissions for the duration of a run.

Before removing an environment, fsgc creates a private recovery directory
next to it, writes a compressed archive and reads it back to verify file
contents, modes and symlink targets. Archive writes are capped by the
expected savings and leave a 32 MiB reserve against free space measured at
the start of archiving. The target counts the observed net gain. The removal
line prints the retained archive path. With the original project directory
as your working directory and its `.venv` path vacant, restore offline:

```bash
tar -xzf .fsgc-venv-EXAMPLE/environment.tar.gz
```

If cleanup is interrupted after staging, preserve the archive and inspect the
adjacent `staged` directory for any changes before restoring. Automatic
scans skip these recovery directories.

Run `make check test build` to validate the CLI. Deletion requires Linux
openat2, file leases, birth timestamps, same-volume atomic rename and an
owned, protected parent directory. Unsupported candidates stay in place.
