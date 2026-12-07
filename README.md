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

## Direct cleanup

Run fsgc as the owner of the files. It checks accessible process references,
service definitions, filesystem locks and pins. A visible process using the
candidate keeps it in place. Inaccessible process details are skipped.

Cargo dependency and incremental artifacts, mypy results and uv registry
metadata can be discarded directly after checking their producer markers,
age, locks and inventory. Unknown entries protect the candidate. Wheel and
source stores stay available. Earlier fsgc recovery directories are excluded.

Scratch and registered worktree virtual environments qualify after one day.
A conventional locked checkout under the home or a data mount qualifies at
seven days. Standalone environments in those locations qualify at thirty
days. fsgc reads the interpreter configuration, package metadata and RECORD
in Rust. A recorded file can already be missing. A modified installed file
or an unrecognized file protects the environment. Editable source directories
must exist separately and match the distribution's project name.

For an eligible environment fsgc discards installed files that match uv's
local wheel store or the source checkout. It can remove recognized bytecode
when its source is available, and installer metadata generated from a
matching local project. A package version outside the current lock may
still have independent local duplicates. It stages the directory by renaming it on the same
volume. Regular files without a verified equivalent and environment symlinks
remain under the printed retained path. A sibling `sources.json` records the
original location and local source paths. Removing the external package cache
can invalidate those paths. fsgc creates no compressed copy and never invokes
Python, a package installer or a network lookup. A registry URL alone cannot
prove offline recovery. An interrupted deletion leaves its unprocessed entries
inside the private `.fsgc-stage-*` directory recorded in the audit.

Run `make check test build` to validate the CLI with ordinary user permissions.
