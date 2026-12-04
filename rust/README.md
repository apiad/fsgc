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
Missing timestamps appear as unknown without an age bonus. Access times are
evidence of recent use with filesystem-dependent precision. Files on a mount
with `noatime` stay suggest-only. The Linux write lease blocks eviction of
currently open or mapped candidates where the filesystem supports leases.
An ancestor entry named `.fsgc-pin` blocks automatic eviction beneath it.
Allocated bytes come from `st_blocks`. Hard links contribute zero and
directory totals can overlap. Compression, shared extents and other writers
can make the measured change in free space differ from the estimate.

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

Python's trail can skip an unchanged directory based on its own mtime and
link count. That fingerprint cannot detect every edit to nested contents, and
the warm trail does not preserve all stale-file matches. Rust does a fresh
walk on every run. Discovery streams preliminary matches before final ranking,
does a bounded number of early local checks, and handles final proofs one at a
time. It retains candidate records for ranking and bounds open-directory depth
at 128. It skips inaccessible entries, symlinks and other device IDs. Git
metadata is excluded from allocated byte estimates. This preview has no
persistent scan index, resumable scan, automatic mount selection or equivalent
to Python's wall-clock scan budget.

## Tests and latency

`make rust-check rust-test` runs formatting, Clippy, and CLI tests on disposable
fixtures. To include a real crates.io round trip, run:

```bash
cargo test --locked --manifest-path rust/Cargo.toml --test protocol -- --include-ignored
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

### Measured latency

Three trials per implementation on one Linux 6.8 host, release Rust binary,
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
