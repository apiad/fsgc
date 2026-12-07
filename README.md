# fsgc

Find large, locally recoverable blocks on one Linux filesystem. The executable,
build and acceptance tests are native Rust. The current milestone is 1.0 alpha.

```bash
cargo install --locked --path .
fsgc
fsgc --auto 10gb ~/Downloads
fsgc --auto 10% /mnt/data
```

With a terminal, follow directory exploration and choose a numbered candidate.
Press Enter to keep everything. Redirect output for a read-only text report.
Auto accepts a positive integer in B, KB, MB, GB, KiB, MiB or GiB and attempts
to reclaim that many additional bytes. A whole percentage from 1% to 100%
uses the total capacity of the scanned filesystem, rounded up to a byte.
The summary caps credited removals at the observed increase in available
space since the run began and reports any shortfall.

The alpha measures dependency blocks and can remove a stale, independent
numbered duplicate in Downloads when a native byte comparison confirms the
retained sibling. It also checks inactive uv and standard-library virtual environments in scratch and
linked worktrees. Within the selected scan root it checks measured environments
in descending order of whole days since modification times independently
allocated file bytes. A scan does not reset this age. Downloads are still
processed as they are discovered. See the [1.0 product
specification](docs/v1.html) for the complete eligibility rules and roadmap.

Scratch and linked-worktree environments must be at least one day old.
An owned Git checkout under the home directory or a mounted data volume with a locked project and a conventional
`.venv` becomes eligible after seven days. fsgc checks process references,
service definitions, the local base interpreter and installed RECORD hashes.
It checks installed versions against the project lock. Standard-library environments must identify their local interpreter in pyvenv.cfg. uv environments must have an available uv lock. Standalone environments
in recognized scratch directories can qualify through their installed inventory
and verified recovery archive. The archive contains the installed files, so
restoration works when the original wheel cache is empty. Fixed Git commits
and archive installs are recognized from local package metadata. Editable installs qualify when their local source directory stays inside the project, outside the environment, and its project name matches the distribution. Unknown files, local changes and restricted process visibility
keep the environment in place.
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
tar -xpzf .fsgc-venv-EXAMPLE/environment.tar.gz
```

If cleanup is interrupted after staging, preserve the archive and inspect the
adjacent `staged` directory for any changes before restoring. Automatic
scans skip these recovery directories.

fsgc recognizes Cargo's signed cache-directory tag, profile lock and fingerprint
directory, including detached target directories. It can compact inactive
`deps` and `incremental` directories after checking Cargo's profile locks and
the artifact names. Unrecognized files keep the directory in place. The
printed `cache.tar.gz` lives outside the target directory and can be extracted
into the original build profile.

Run `make check test build` to validate the CLI. Deletion requires Linux
openat2, file leases, birth timestamps, same-volume atomic rename and an
owned, protected parent directory. Unsupported candidates stay in place.

For a cache with external hard links, fsgc may print a recovery directory
instead of a tar file. Keep its three parts together: `retained/` contains
the original directory entries that already shared an inode with another
path, `private-files.tar.gz` holds the remaining files, and `RESTORE.txt`
identifies the original path. With that path vacant, copy the retained tree
there while preserving its existing links, then extract the archive in the
original parent. For example, from a project's directory:

```bash
test ! -e .venv && test ! -L .venv &&
  cp -alT -- "$recovery/retained" .venv &&
  tar -xpf "$recovery/private-files.tar.gz"
```

The retained paths continue to refer to their original inodes. Removing
an external wheel-cache name does not remove the recovery copy. Independent
files remain independent. fsgc also recognizes signed mypy type-checker
caches and uv's serialized public registry index. Unknown entries hold
the whole candidate for review. Wheel archives and their lookup links stay
in place when fsgc compacts a uv metadata index.

A detached uv cache can qualify after one idle day when its cache tag, wheel
index, archive directory and lock identify it. fsgc checks local filesystem
symlinks and mount aliases for consumers, takes the uv lock and verifies an
offline recovery archive. Configured caches, Git stores, pinned directories,
external consumers and incomplete reference surveys keep the cache in place.

Nested packages in a registered linked Git worktree inherit its scratch scope.
fsgc checks the registration backlink. A conventional standalone venv under a
home or mounted data directory can qualify after 30 days when its parent has
no project manifest or uv lock. Managed tool stores stay outside this rule.
The installed-file inventory, interpreter, activity and recovery checks still
apply. For detached uv stores, age comes from the newest remaining bucket,
file or project marker. Compacting an old index therefore does not mark its
sibling packages as recently used.

Cargo targets created by other build tools can lack CACHEDIR.TAG. In that case
fsgc requires the cached compiler identity, a matching Cargo fingerprint record
and the profile lock. For an unhashed shared library, both its dep-info record
and its existing hard link in the build profile must agree.
