# Rust fsgc

Build with `make rust-build` on Linux. Use Cargo's `CARGO_TARGET_DIR` to place
builds on a separate volume. The executable is `rust/target/release/fsgc`
when the variable is unset. Run `fsgc ROOT` for suggestions,
`fsgc ROOT --auto --dry-run` for an explained pressure plan, or
`fsgc ROOT --auto` for permanent eviction of eligible files under pressure.
`--min-free-bytes` sets the available-space target, with a default of 5 GiB.
Available space is measured on the filesystem of ROOT before each decision
and after each eviction. A dry run uses current available bytes for every item,
so its list can exceed the space shortfall. `--remote-probes 0` disables the
network. Normal mode always uses local evidence.

## Order and evidence

Decisions are ordered by class, then by unpinned status and allocated blocks
weighted by days since the later of atime and mtime, capped at 180 days.
Missing, nonpositive or future timestamps and `noatime` mounts appear as
`use=unknown` and get no age bonus. Access times are evidence of recent use
with filesystem-dependent precision. For directories the timestamps describe
the directory entry. The Linux write lease blocks eviction of currently open
or mapped files where the filesystem supports leases. An ancestor entry named
`.fsgc-pin` blocks automatic eviction beneath it.

`estimated_bytes` is the gross estimate from regular-file `st_blocks`, excluding
pinned child subtrees from an unpinned parent's total. `incremental_bytes` is
the part of that estimate still unclaimed by earlier ranked candidates. It is
an accounting column for review, independent of the bytes verified and
reclaimed by the file-level executor. A hard-linked inode gets directory
credit once at the closest shared ancestor (and in gross totals above it) only
when every link was observed and unpinned. Individual hard-linked files remain
ineligible. Links outside the root, under excluded mounts, or behind
inaccessible paths prevent credit, as do links split across candidates with no
covering directory proposal. Directory metadata, Git metadata and nonregular
files are excluded. Compression, shared extents, incomplete walks and
concurrent changes can affect estimates.

| Priority | Candidate | Automatic recovery rule |
| --- | --- | --- |
| 1 | CPython bytecode | The system `/usr/bin/python3` must reproduce the entire cache file from an adjacent regular source within the scan root. It compiles from captured bytes in isolated mode without importing the project, validates the cache tag and invalidation header, and compares the payload and header byte-for-byte. Both inputs are capped at 2 MiB. The cache must have at least two days of inactivity. Other local build signatures stay suggest-only. |
| 2 | Public dependencies and models | A regular archive in a standard crates.io Cargo registry cache must match the anonymous HTTPS response from the canonical static crates.io endpoint byte-for-byte. Requests use no credentials, redirects or user configuration. Limit 16 MiB and eight seconds per transfer, at most four requests per scan by default across providers. The archive must have at least 60 days of inactivity. The verifier retains extracted sources and other copies. Other dependency stores and all model caches stay suggest-only. |
| 3 | GitHub code and linked worktrees | A bounded anonymous probe can compare the current branch tip at a canonical GitHub origin with local HEAD. The whole checkout stays suggest-only because equal HEADs leave working tree changes, ignored and untracked entries, local refs, Git objects, and worktree metadata unproven. Missing, stale, detached and inaccessible refs yield incomplete evidence. No checkout or worktree directory is moved. |
| 4 | Large Downloads and old archives | A large-file or age signal can justify review. The family stays suggest-only because there is no verified copy or restoration rule for the exact contents. |

The supported providers emit the matched source or artifact and SHA-256. A proof
reports content recoverability at the time checked. The public provider cannot
promise future service availability. Local builds that depend on unavailable
inputs, unrecognized formats, oversize files, xattrs, executable files, and
archives that differ from their public copies all stay suggest-only.

The destructive path handles single regular files on the scan mount. It opens
directories beneath the root without following symlinks, verifies an exclusive
cache-file lease and a shared source-file lease for bytecode, checks metadata
and pins again, and moves the entry into a private directory on the same
filesystem before confirming its identity and unlinking it. A race or lease
break aborts the operation. Restores use a no-replace rename. If interrupted
during the move or if a writer claims the original name before restore, inspect
the adjacent `.fsgc-quarantine-*/item` before moving it back. The tool does
not reclaim staged entries automatically. Dry runs use read-only descriptors
without leases and report that the real run checks them again.

## Transition from Python

The Python scanner uses MCTS priors, then groups signature matches using age
and recovery caps. Sentinel rules and Behavioral REVIEW rules indicate where
to look. Rust reuses the shipped signature YAML for suggestions and incorporates
the stale-code, old-archive and large-model signals alongside large Downloads.
Rust reports Git checkouts of any age and scopes the Downloads rule to files of
at least 500 MiB. It does not import user YAML overrides or replicate the Python
interactive review and trash flow. Linked checkout HEAD age can be unknown.

Rust makes a bounded preliminary pass over known cache and build paths near
ROOT and, when it is below ROOT, the current user's home. Use
`fsgc ROOT --hints previous.paths` to preview prior paths first. Put one path
relative to ROOT per line in priority order, using the filesystem's path
bytes. Filenames with newlines cannot be expressed in this file. Supply this
list from a prior run or choose promising directories manually. The CLI
accepts up to 128 hints from the first 64 KiB, checks each path within the
selected mount without symlinks, and previews at most 32 immediate entries
per priority directory. It walks the tree afresh in every mode. A hint only
changes when a preliminary candidate can appear. Exact sentinel checks use
scoped lookups, and wildcard sentinel checks run as entries are encountered
during traversal.

The walk opens entries below ROOT without following symlinks or crossing
mounts, including same-device binds. Selecting a bind mount as ROOT scans
that mount. The directory stream keeps at most 16 active frames and resumes
deeper parent directories using Linux directory offsets. It prefers
`O_NOATIME` and falls back to ordinary directory reads when the caller
lacks that permission. The `discovery` line reports inaccessible entries,
mount boundaries, and incomplete ranking or hardlink tracking. After
16,384 candidate records the scan continues streaming matches, reports the
remaining count as `unranked`, and disables automatic selection. After
16,384 tracked hard-linked inodes, untracked shared inodes receive zero
credit. Ranked output and proof checks begin after traversal and accounting.
Git review reads in-scope loose and packed refs, with a 4 MiB limit per metadata
file. It reports incomplete evidence for out-of-scope metadata, unsupported ref
backends or alternate ref forms.

## Tests and latency

`make rust-check rust-test` runs formatting, Clippy, and CLI tests on disposable
fixtures. To include a real crates.io round trip, run:

```bash
cargo test --locked --manifest-path rust/Cargo.toml --test protocol -- --include-ignored
```

On a host with `strace`, Python 3 and mount namespace support, run these
acceptance fixtures against an installed binary. The mount-only command
requires mount privileges and creates both binds in a private namespace.

```bash
export CARGO_TARGET_DIR=/mnt/data/fsgc-scan-target TMPDIR=/mnt/data
cargo install --locked --debug --path rust --root /mnt/data/fsgc-scan-installed
python3 rust/tests/installed_scan.py /mnt/data/fsgc-scan-installed/bin/fsgc
sudo -n unshare --mount --propagation private python3 rust/tests/installed_scan.py \
  /mnt/data/fsgc-scan-installed/bin/fsgc --mount-only
```

The latency runner uses equivalent fresh local trees with 8,000 ordinary files
and old CPython bytecode, then repeats against the same tree. Pass a Python
interpreter with the repo's Python requirements installed.

```bash
python3 rust/bench/latency.py --rust /mnt/data/fsgc-build/release/fsgc \
  --python /path/to/venv/bin/python --scratch /mnt/data
```

Timings include startup and are taken when stdout delivers the first candidate
(Rust discovery event or Python proposal header) and the first verified
allocated bytes. Python runs its shipped full scan and only replaces the
interactive selector with an empty selection. Python has no recovery-proof
event. Cold and warm refer to application trail state and repeat reads. The
runner does not flush the kernel page cache.

### Previous implementation measurements

Before priority previews and deferred proof verification, three trials per
implementation on one Linux 6.8 host used a release Rust binary,
CPython 3.13 for the Python CLI, and system CPython 3.12 for the bytecode
provider. Medians in milliseconds:

| CLI | First candidate, cold / warm | First verified bytes, cold / warm |
| --- | ---: | ---: |
| Rust | 224 / 229 | 261 / 281 |
| Python | 3,679 / 3,556 | unavailable |

Rust's first event is preliminary. Python emits its first proposal after
scanning and aggregation. These numbers compare time to visible output on
this fixture. They do not measure equivalent internal scanner checkpoints or
establish a throughput speedup on other trees.
