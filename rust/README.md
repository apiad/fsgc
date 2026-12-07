# Rust fsgc

## Install and run

Use a current stable Rust toolchain with Rust 2024 edition support and a
system linker. Run these commands from a full source checkout on Linux 5.6
or newer with procfs and available `openat2` syscalls.

```bash
cargo install --locked --path rust
```

Cargo installs the command as `fsgc`. If you also use the Python command of
the same name, install to a scoped directory and invoke the full path.

```bash
install_root="$PWD/rust/target/installed"
cargo install --locked --path rust --root "$install_root"
cli="$install_root/bin/fsgc"
"$cli" --help
"$cli" .
"$cli" . --auto --dry-run --remote-probes 0
```

Rust accepts `fsgc [ROOT]`, with `.` as the default. The Python CLI uses
`fsgc scan`. Rust's default mode gives suggestions. `--auto --dry-run`
explains the pressure plan. `--auto` enables permanent eviction of verified
candidates under pressure. Run as the user whose data is being managed.

The bytecode and public HTTPS providers use system `/usr/bin/python3` and
GNU `/usr/bin/timeout`. The GitHub provider also needs `/usr/bin/git`.
Use the Cargo or Hugging Face client to replay their cached artifacts.
Preparing protected Downloads copies uses GNU coreutils and the `setfattr` utility to set the required
marker. Missing provider tools or
unsupported filesystem features leave affected candidates in place.
Development targets use `make`; some fixtures additionally need `uv`,
`strace`, `chattr`, `lsattr`, a C compiler, CPython's `venv` module,
and passwordless `sudo` with private namespace support.

Automatic eviction enters only when the filesystem containing ROOT has
strictly less than 10% available to an unprivileged user, using Linux
`f_bavail / f_blocks`. A real automatic run exits before inventory at or above 10%. After
entry it stops at 12% or above, with measurements before each commit and
after each provider returns and releases its file descriptors. Integer block
arithmetic determines both boundaries. An explicit `--min-free-bytes N`
retains the single byte boundary used by earlier builds. It enters below N
and stops at or above N. Zero disables entry and a large explicit value is
useful for disposable test fixtures.

Normal mode inventories and suggests at any pressure. Dry-run inventories
and explains the observed entry condition, then models an allocation budget
only for proven candidates in ranked order. `model_bytes` credits the
additional allocated estimate for that plan, separately from
`incremental_bytes`, which accounts for overlap across all reviewed
candidates. The model may select a last item larger than the remaining
budget. It is an estimate based on the opening sample. Extent sharing,
delayed reclamation and concurrent activity affect observed free space.
`--remote-probes 0` disables the network. An automatic preview can send public
artifact coordinates and GitHub URLs and refs even when free space is healthy.

Preview never opens a candidate for writing, takes file leases or maintenance
locks, creates Hub lock files, or changes the scan tree. Preview roots must be reachable without traversing symlinks. Directory and file
reads require `O_NOATIME`; directories that cannot be enumerated that way are
skipped and their contents may be missing from the preview. Git candidates with
symlinks stay suggestions without reading their targets. Mount crossings remain
excluded. Preview checks observed metadata and content, and Git checks visible
process working directories, but open-file activity, lock acquisition, fresh
pressure and lease support are checked on a real attempt. An existing lease held
by another process can reject a nonblocking proof open or receive a lease-break
notification. Other processes and remote filesystems have their own atime
semantics. The Git proof may write private scratch outside the scan tree.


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
| 1 | CPython bytecode | The system `/usr/bin/python3` must reproduce the entire cache file from an adjacent regular source within the scan root. Both files must belong to the effective user and be at most 2 MiB. The cache must have at least two days of inactivity. Other local build signatures stay suggest-only. |
| 2 | Public dependencies and models | Standard crates.io Cargo archives and regular files in immutable Hugging Face model snapshots. An anonymous live HTTPS response must match the exact local bytes. These files must have at least 60 days of inactivity. |
| 3 | GitHub code and linked worktrees | Automatic removal can verify a small, inactive, ordinary linked worktree against a fresh anonymous GitHub fetch. It requires `--git-quiescent`, space pressure, and independent recovery of the complete checkout. Standalone repositories and unsupported linked worktrees remain suggestions. |
| 4 | Large Downloads and old archives | Large Downloads can be evicted after 30 days of inactivity with an exact copy in a configured protected recovery directory. Old archives discovered by age alone remain suggestions. |

Providers report the matched source or artifact. Network proofs also report SHA-256. A proof
reports content recoverability at the time checked. The public provider cannot
promise future service availability. Local builds that depend on unavailable
inputs, unrecognized formats, oversize files, and
archives that differ from their public copies all stay suggest-only. Regular
candidates require supported ownership, links, allocation, permissions and
xattrs. User-set inode flags, non-default project IDs and unavailable metadata
checks disqualify an eviction. Bytecode, Cargo and Hub require the effective
user and group and record the original mode (0600 or 0644) and GID in the
recipe. Downloads validates its candidate metadata against the retained copy.

## Serialization, audit and interruption

Run the CLI as the user whose data it manages. A real pressure run takes an
exclusive lock for that effective UID and Linux device number. Distinct
roots and bind aliases of one filesystem share the lock. The lock and
append-only audit use the same file at
`/tmp/fsgc-UID/volume-DEVICE.log`. The CLI requires a root-owned sticky
`/tmp`, a private UID-owned directory and a regular single-link private
audit file, opened without following symlinks. Keep this directory in place
while runs are active. Serialization applies to cooperating processes sharing
the same `/tmp` and device numbers. Separate UIDs, private temporary
namespaces, remote clients and arbitrary writes by the same UID require
separate coordination. A bind crossing inside the selected root remains
excluded even when Linux reports the same device number.

The audit is synced before eviction authorization. Its intent includes the
recovery recipe, and results include the decision, reason, allocated
estimate, and available bytes before and after the attempt with a signed
delta. The delta is a filesystem observation, which can include unrelated
writes or frees. The final summary reports any remaining deficit. Errors
writing the precommit audit or journal prevent eviction. An audit failure
after a successful commit stops further eviction. Earlier synced intent
records survive an interrupted output stream, subject to the lifetime of
`/tmp` and the underlying filesystem. Dry-run never creates these records.

Regular-file providers stage a candidate in a private adjacent
`.fsgc-quarantine-*` directory. They sync the intent and parent before
the no-replace rename, then sync the staging move and authorize the unlink
only with current provider evidence, location, pressure, pin and lease checks.
The containing directory must belong to the effective user and forbid group
and other writes. The filesystem must expose inode birth time for durable identity and support
directory sync and no-replace rename. On an in-scope pressure run that finds
quarantines, the executor handles restart recovery and ends that run before
trying new evictions. It restores an intact staged inode only to a vacant
original name, using no-replace rename. An authorized record with both names
absent is recorded as such. A present original and absent staged name can
be recognized as an unstarted or rolled-back transaction. Legacy directories
without a record, substitutions, collisions and malformed records are
preserved for inspection. Recovery checks the complete quarantine census
before restoring or retiring a record. Extra entries preserve the journal
and the rest of the quarantine. Before unlinking the sole journal, cleanup
syncs an adjacent `.fsgc-cleanup-recipe-*` copy and removes that copy only
after the quarantine removal is durable. A failed removal attempts to put
the copy back under the recognized journal name; if that is unsafe or fails,
look for the sibling recipe. Inspect orphaned receipts manually with the
original parent and its audit. Scans skip these receipts. Keep them in place
while a run is active. Select a root containing the original parent for
recovery. If the filesystem is now healthy, an explicit byte override can
enter the recovery path. Review the report before running eviction again.

Git uses normal `git worktree remove` with the recorded worktree and
registration identities and a durable authorization. The Git child inherits
the lock, so another run in the same scope waits even if the CLI dies first.
The restart recognizes verified journal identities before authorization and
absence of both entries after authorization. Git can remove some files
before failing or being interrupted. Any remaining checkout or registration
after an authorized interruption is preserved for manual inspection with
the recipe in the intent. The executor does not resume a partial Git removal,
prune metadata, overwrite a substituted checkout or change shared refs.
The operator's quiescence assertion covers the checkout, its ancestors and
shared Git state throughout the operation. File leases do not make directory
rename and unlink conditional on inode identity. Same-UID or privileged
processes deliberately modifying directories between checks are outside the
coordination contract. Filesystem crash durability relies on the filesystem's
sync semantics. A crash during cleanup can leave an empty quarantine and the adjacent recipe
for inspection.

Run the installed release replay on a disposable 1,000-block tmpfs with
`make rust-executor-test`. It requires
Linux, passwordless sudo for a private mount namespace, and strace. The
executor itself runs under the invoking non-root UID in that test. Set
`FSGC_GIT_CRASH_TEST=1` when running `make rust-github-test` to also kill
the installed CLI at all five deterministic Git interruption boundaries.


## Public artifact recovery

- Cargo supports conventional crates.io registry cache directory names. The
  versioned archive must match the canonical `static.crates.io` response.
  Extracted sources, indexes, and alternate registry caches are outside the
  eviction unit. Run `cargo fetch --locked` in the same project with the same
  `CARGO_HOME` to restore the missing archive.
- Hugging Face supports regular files that the Hub client stores in
  `models--OWNER--REPO/snapshots/COMMIT/FILE` in its documented
  [cache without symlinks](https://huggingface.co/docs/huggingface_hub/en/guides/manage-cache).
  This layout also occurs with `HF_HUB_DISABLE_SYMLINKS=1`. Scan the Hub cache
  root or an ancestor. Restore with `hf_hub_download(repo_id, filename,
  revision=commit, cache_dir=cache, token=False)`. The client rediscovers the
  same snapshot entry and can subsequently use it with `local_files_only=True`.
  Load the model or file again after restoration if its consumer uses a local path.
- The model eviction unit is one snapshot file. Hub symlinks, shared blobs
  (including a corresponding blob for a regular snapshot file), refs, hard
  links, Xet stores, local-directory exports, unnamespaced repositories, and
  caches with alternate endpoints are outside scope. Use this provider only
  with the canonical Hub cache and pin snapshots that must stay ready for
  offline use or that have external symlinks. The scan does not search for
  arbitrary external links into regular snapshot files.
- Clear-environment system Python streams each full body over direct HTTPS
  and enforces a pinned commit in the Hub origin response. One redirect is
  allowed for a Hub model, to its same-origin model resolve-cache endpoint
  or to `cas-bridge.xethub.hf.co` or `us.aws.cdn.hf.co`. Cargo rejects redirects. The transport uses
  no credentials, cookies, proxies, or user configuration. A timeout,
  unsupported redirect, unavailable origin, or size or digest mismatch
  leaves the file in place.
- `--remote-probes` defaults to four logical probes per auto run (up to 16,
  counting GitHub evidence too). A Hub probe may issue two HTTP requests.
  `--remote-bytes` reserves each public artifact's local size before a
  request, including failed attempts. It defaults to 16 MiB total per run,
  supports up to 1 GiB, and allows one extra byte per body to detect overflow.
  The crate ceiling remains 16 MiB. Requests are bounded by an eight-second
  process timeout through 16 MiB and 90 seconds above it, plus one second
  for forced termination. Larger files require explicit bandwidth opt-in.
  Each proof transfers the whole file, including in dry-run. After replay with
  Cargo or the Hub client, verify the recorded digest and apply the recorded
  mode and group to the recovered cache file as the original effective user.
- Before eviction, fsgc acquires the Hub client's per-repo ETag download lock
  and a Linux write lease on the regular file. It hashes the file under the
  lease and rechecks the lock identity, shared-blob absence, file identity,
  pin, activity, and pressure through staging. Cargo archives use the same
  file lease and staging checks. Filesystems without usable locks or leases
  fail closed. Proof expires 30 seconds after the response completes. Availability can
  change later.

Run the installed release CLI round trip with separate disposable caches:

```bash
make rust-check rust-test rust-public-test
```

The live test downloads a 520,212-byte pinned model weight and a small
`cfg-if` crate, proves and evicts both, and checks their restored SHA-256
digests. It exercises budget exhaustion, pins, an open file, a held Hub
download lock, modified bytes, a mutable snapshot name, shared blobs and
hard links, and an inaccessible model coordinate. It uses no real user caches.
Use `FSGC_PUBLIC_MEDIUM=1` with the same command to also round-trip a
17,480,501-byte quantized ONNX weight with a 20,000,000-byte proof budget.
The HTTP boundary unit tests simulate network loss and hostile redirects.


## Recoverable GitHub worktrees

`fsgc ROOT --auto --git-quiescent --dry-run` evaluates Git candidates without
removing them. Omit `--dry-run` for pressure-driven removal. Use
`--git-quiescent` only when you can keep every other process from using or
changing the linked checkout, its ancestors, and its repository for the
duration of the run. This includes editors, background jobs, other fsgc
invocations, and Git commands from the retained main checkout. A scan root
must contain both the linked worktree and the main repository. The scan root
itself and standalone checkouts are suggestion-only.

The proof requires an attached SHA-1 HEAD at the exact tip of the same
`refs/heads/…` on a public GitHub origin. It checks the ref anonymously, asks
GitHub upload-pack for a shallow pack with no local haves, and loads and checks
the pack in a fresh object store without alternates, promisor objects, or any
repository templates. The pack must provide the commit, all trees and all blobs
for that checkout. History before the tip is outside the proof. A second
live ref check follows the byte comparison. A moved, deleted, private, or
unreachable branch yields a suggestion. The branch may move after a successful
proof. The recorded commit ID identifies the version to restore.

Each attempted proof uses one of the shared `--remote-probes` slots. It can
send at most two protocol-v2 branch-tip POSTs and one shallow-pack POST. A
review-only tip check uses one POST. Direct HTTPS uses the system Python TLS context, no Git config (including
repository-local config), credentials, proxies, or redirects. The GitHub
hostname is fixed; DNS and the system TLS trust store must be trusted. The
hostname restriction is not an IP egress policy. The same DNS and trust-store
assumptions apply to the public provider's allowlisted endpoints.

Each filtered branch-tip response reserves 256 KiB plus one overflow-detection byte from
`--remote-bytes`, and its runtime is capped at eight seconds plus one second
for forced termination. The pack response reserves up to 4 MiB plus one overflow byte
and has a twelve-second timeout plus one second for forced termination. These
limits cover HTTP response bodies read by the application, not headers,
framing, TLS overhead, kernel buffering, DNS activity or connection attempts.
Oversize advertisements, unusual framing or unsupported responses leave the
candidate in place. The restored tree is limited to 64 MiB and 1,024 entries.
The Git proof uses a private directory under `TMPDIR` (default `/tmp`). The
base must be reachable without symlinks and outside the scan tree. Same-device
mount aliases are rejected. Use a trusted scratch parent; proof files can remain after an abrupt
process kill. The bounded pack, restore, index and Git subprocesses use local
scratch even in preview. The checkout and registration must have at least
60 days since access or modification. Pressure, pins, metadata and real file
leases are checked again before removal.

The CLI compares the raw restored bytes, file modes, and
directory and entry census against the worktree, and compares a copy of the
candidate index against the independent index. Extra entries include ignored
files and empty directories. The linked worktree must have ordinary initial
registration metadata. A private ref, a changed ORIG_HEAD, or HEAD reflog
history beyond the initial registration prevents removal. The common Git
directory stays in place, including the branch, all common objects, local-only
branches, shared reflogs, and stash. Worktree-specific registration, its
initial HEAD reflog, its index, and the materialized checkout are removed.

Locks, ongoing Git operations, other linked worktrees, arbitrary repository
configuration, repository-local ignore rules, tracked `.gitignore` or
`.gitattributes`, LFS, submodules, sparse or partial checkouts, index flags or
extensions other than the ordinary v2 index and its rebuildable tree cache,
nested repositories, mount crossings, symlinks, hard links, extended attributes,
non-default inode flags or project metadata, foreign UID or GID, nonstandard
registration modes, a linked checkout’s `.git` pointer mode other than `0644`,
and special files yield suggestions. Standalone metadata can contain unique
objects even at a public branch tip. This provider never removes it. Proof Git
commands use isolated configuration, no repository hooks, and anonymous
HTTPS. The only command against the original Git repository is normal
`git worktree remove`, with hooks and global settings disabled and a checked
allowlist of repository settings.

Git can skip ignored files in its own removal check. fsgc rejects ignore rules
for this tier and inventories every entry again before asking Git to remove
the worktree. It checks for observable process working directories and uses
Linux leases to detect open regular files and block new writes to those
inodes during removal. Leases leave directory entries and paths unprotected,
and Git can read and then recursively remove a directory in multiple steps.
Neither Git nor fsgc has an atomic check-and-remove for an ordinary worktree.
A process that creates a file, renames a directory, or changes Git metadata in
that gap can defeat the checks. The caller must enforce quiescence. Leave
`--git-quiescent` off when you cannot do so.

For an independent recovery, use the URL, branch ref and commit from the
eviction record. Fetch into an empty repository over HTTPS, check that the
recorded commit is reachable and intact, then check it out. The following
example restores the disposable fixture. For another record use its exact
values. Use a new directory and an environment with no Git credentials,
configuration, or object-store overrides.

```bash
url=https://github.com/octocat/Hello-World.git
ref=refs/heads/master
commit=7fd1a60b01f91b314f59955a4e4d4e80d8edf11d
restored=$(mktemp -d)
anon_git() {
  env -i GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 \
    GIT_ATTR_NOSYSTEM=1 /usr/bin/git -c credential.helper= \
    -c core.hooksPath=/dev/null -c http.followRedirects=false "$@"
}
anon_git init --template= "$restored" &&
  anon_git -C "$restored" fetch --no-tags "$url" "$ref:refs/heads/recovery" &&
  anon_git -C "$restored" merge-base --is-ancestor "$commit" refs/heads/recovery &&
  anon_git -C "$restored" fsck --full &&
  anon_git -C "$restored" checkout --detach "$commit"
```

If GitHub no longer serves the commit, the retained main repository can still
recreate the linked checkout with `git worktree add PATH BRANCH` if its
preserved branch still points to the desired commit. The old worktree
registration and index timestamps are recreated by Git. Run recovery commands
with `umask 022` and ordinary Git permissions to recreate files and directories
with standard modes. In particular, run `git worktree add` with that umask to
recreate the `.git` pointer with mode `0644`. A tighter umask may create a
more restrictive pointer and registration.

To build and test an installed release CLI on a disposable real GitHub
checkout, run from the repository root:

```bash
FSGC_GIT_CRASH_TEST=1 make rust-github-test
```

The test ages the disposable worktree and its metadata, verifies dry-run and
actual removal, and recovers the original bytes and mode in a new repository
fetched exclusively from GitHub. It also checks that shared-only state survives
and that dirty or unsupported worktrees remain present.

## Reconstructing local bytecode offline

The local provider supports adjacent `__pycache__/module.<system-tag>.pyc`
and its `.opt-1` and `.opt-2` variants, with timestamp, unchecked hash or
checked hash headers. fsgc gives the trusted system CPython captured source
bytes and the absolute source filename, then compares its output with the
entire cache file in Rust. It runs from `/` with an empty environment and
`-I -S -B`. This compiles source without running it, loading project
configuration, processing site hooks or selecting a project interpreter.
A source read lease and a fresh mount-scoped path lookup check that the
same source is still present during eviction. A real plan or preview retains
the source of every bytecode file it selects, including a source eligible for
Downloads recovery. This protection lasts for that run only. A later run may
select the source after the bytecode is gone. Keep source separately or pin
its ancestor for as long as you need to replay older bytecode recipes.

Save the source path, cache path, `invalidation`, `optimize`, `sha256`, `mode` and `gid`
from the `evicted` line. Use the same system CPython, absolute source path,
source bytes and, for timestamp caches, source modification time. Set the
variables from the proof and run:

```bash
# Compile into a private file and verify its digest before publishing
work=$(mktemp -d -- "$(dirname -- "$cache")/.fsgc-replay-XXXXXXXX") &&
/usr/bin/env -i /usr/bin/python3 -I -S -B -c '
import py_compile, sys
source, output, mode, level = sys.argv[1:]
py_compile.compile(source, cfile=output, doraise=True,
                   invalidation_mode=py_compile.PycInvalidationMode[mode],
                   optimize=int(level))
' "$source" "$work/rebuilt.pyc" "$invalidation" "$optimize" &&
printf '%s  %s\n' "$sha256" "$work/rebuilt.pyc" | sha256sum --check &&
chgrp -- "$gid" "$work/rebuilt.pyc" &&
chmod -- "$mode" "$work/rebuilt.pyc" &&
ln -T -- "$work/rebuilt.pyc" "$cache" &&
unlink "$work/rebuilt.pyc" &&
rmdir "$work"
```

The cache directory stays in place after eviction. The final link fails if
the cache name is already occupied. A replay failure leaves the private
directory for inspection. Recovery depends on retaining the inputs and a
compatible CPython build. Proof establishes recoverability, so a manually
placed file that exactly matches the generated cache is also eligible.
Legacy adjacent `.pyc` files, redirected cache
trees, other interpreter versions, and nonstandard compilation options
(such as `-X no_debug_ranges`) are outside the recipe when their bytes
differ. Python environments and compiled build directories remain review
suggestions.

## Downloads recovery

Files below a directory named `Downloads` become ordinary ranked suggestions at
500 MiB (524288000 apparent bytes), regardless of whether a copy exists. The
ranking still uses allocated blocks and time since access or modification.
`--download-min-bytes` changes the size floor. Large-file discovery reads
metadata only and runs with the regular scan limits. URLs, browser download
records, expired links and other remote hints provide no automatic Downloads
proof. Files picked up solely by the old-archive rule remain suggestions.

To permit eviction under pressure, use `--auto --download-recovery-root DIR`.
Without this opt-in the Downloads tier only suggests. Use a dedicated directory
outside and separate from the scan tree, owned by the invoking user, without
group or other write permission. Create a regular `.fsgc-pin` in it. For each
file you want eligible, install a separately created regular copy directly in
that directory with the same basename. The file's bytes, mode, owner, group,
atime and mtime must match. This example uses GNU coreutils and `setfattr`.

```bash
# Prepare a protected copy and preview eviction
mkdir -m 700 -- "$recovery"
touch -- "$recovery/.fsgc-pin"
cp --preserve=mode,ownership,timestamps --no-clobber -- "$download" "$recovery/"
setfattr -n user.fsgc.recovery -v 1 -- "$recovery/$(basename -- "$download")"
fsgc "$scan_root" --auto --download-recovery-root "$recovery" --dry-run
```

A successful preview identifies the exact protected copy. Remove `--dry-run`
for the pressure-gated run. The download must have known access and modification
times, both at least 30 days old, and remain unpinned and inactive. Each name
is looked up directly. Size must match before proof reads begin. A streaming,
byte-for-byte comparison uses fixed buffers, with at most one comparison per
candidate. Different files with the same basename can qualify independently
only if they match that one copy. Both files need distinct, single-link inodes,
mode 0600 or 0644 and supported Linux inode flags. Other extended attributes,
including ACLs, disqualify the files. Symlinks and mount crossings inside
both trees are rejected, as are same-device roots on different mounts. Facts
that cannot be verified leave the download as a suggestion.

**Retention contract.** Keep the marked copy and its path for as long as you
need to recover the download. The current Rust providers reject marked inodes
as automatic eviction targets, including entries in recursively checked Git
worktrees. This protection follows the inode even if another run scans a
broader tree, uses another recovery directory, or omits the option. Multiple
runs can use one copy concurrently. Contending opens can abort a proof and
leave a file for a later retry. File leases guard the comparison and
quarantine commit against open writers and candidate activity, and the proof
rechecks the retained name, identity and metadata around the commit.

Linux leases do not block unlink, rename, or changes to mount topology. Use
this option only where you control the recovery directory, its ancestors and
mounts. All recovery maintenance must cooperate by taking an exclusive
`flock` on the recovery directory inode before changing paths, files or
markers. Each run holds a shared lock there, and a conflicting lock leaves
Downloads suggest-only. Keep the directory out of other cleanup tools and
maintain the pins and markers until you no longer need to restore the files.
This policy does not cover non-cooperating programs, privileged mutations,
external storage failure, or removal after eviction. Use a local Linux
filesystem with working leases, xattrs and `flock`. A copy on the same
filesystem protects against eviction, not failure of that filesystem.

Restore from the path printed in the eviction report, with the original
parent directory in place. The command preserves the supported file metadata
and leaves the retention marker on the recovery copy. The original inode,
ctime, creation time and physical allocation layout are filesystem bookkeeping
and are not recreated. Reading the retained file can update its access time.

```bash
# Restore the file without replacing an existing destination
cp --preserve=mode,ownership,timestamps --no-clobber -- "$retained_copy" "$original_path"
```

Run `TMPDIR=/path/to/scratch make rust-downloads-test` to build and install a
release binary in temporary storage and exercise the policy on disposable
fixtures. The positive test uses a lowered size floor and real allocated bytes.
The default boundary test uses sparse files to keep disk use low. Set
`FSGC_TEST_BIND=1` to also test alias rejection in a private mount namespace
on hosts with passwordless `sudo`.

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
bytes. Pass the hints file using an absolute path or a path relative to the
current directory. It must be a regular file readable with `O_NOATIME`, and
every component of its path must resolve without following symlinks.
Filenames with newlines cannot be expressed in this file. Supply this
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
deeper parent directories using Linux directory offsets. Directory enumeration requires
`O_NOATIME`. A directory that cannot be opened this way is skipped. The `discovery` line reports inaccessible entries,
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

To verify local eviction and replay with the installed release binary, run
from the repository root. The fixture uses CPython with the `venv` module
and a C compiler and creates a private tree under the system temporary
directory. Set `TMPDIR` to an existing scratch directory on a suitable local
filesystem if the system temporary filesystem lacks the needed features.

```bash
install_root="$PWD/rust/target/installed"
cargo install --locked --path rust --root "$install_root"
cli="$install_root/bin/fsgc"
python3 rust/tests/installed_scan.py "$cli" --local-only
```

For kernel-enforced offline verification, replace the last command with the
first command below. It runs the fixture as your usual user inside a fresh
network namespace. The second fixture uses private mount namespaces to test
an absent tool and a wrong tool that exits successfully. It also checks
foreign ownership and uses `strace` to replace the source between quarantine
staging and unlink. Both commands require suitable namespace privileges.

```bash
sudo -n unshare --net -- /usr/bin/setpriv --reuid "$(id -u)" --regid "$(id -g)" \
  --init-groups /usr/bin/python3 rust/tests/installed_scan.py "$cli" --local-only
sudo -n /usr/bin/python3 rust/tests/installed_scan.py "$cli" --local-tool-failures
```

On a host with `strace`, Python 3 and mount namespace support, run these
acceptance fixtures against an installed binary. The mount-only command
requires mount privileges and creates both binds in a private namespace.

```bash
python3 rust/tests/installed_scan.py "$cli"
sudo -n unshare --mount --propagation private python3 rust/tests/installed_scan.py \
  "$cli" --mount-only
```

Normal review can verify the first eligible CPython bytecode candidate during
discovery. It tries up to four local proofs in discovery order and stops early
after a success. The verified event describes the evidence at that time. The
ranked review reuses the result for the same discovered file snapshot. Automatic
runs, including dry runs, finish inventory and rank before provider checks.

The latency runner creates fresh equivalent trees for each CLI, then repeats
against that tree. The ordinary fixture includes 8,000 ordinary files and a
root bytecode cache. The wide/deep variant includes 40,000 ordinary files, a
90-level branch with sibling files, and a second bytecode cache. It checks
equality at the cache-directory level and reports native Rust counts alongside
Python proposal item counts.

```bash
scratch=$(mktemp -d)
python3 rust/bench/latency.py --rust "$cli" --python .venv/bin/python \
  --scratch "$scratch" --logs "$scratch/logs" --fixture wide-deep \
  --trials 3 > "$scratch/latency.csv"
```

Omit `--fixture` for the ordinary tree. To compare a baseline, supply its
installed executable with `--before`. Pass
`--trace-network --trials 1` for a separate syscall audit. Trace overhead affects
timings. Pass `--real-root` for review of a bounded existing path, with Python's
trail disabled and Rust hints omitted.

Timings include startup and are taken when stdout delivers the Rust candidate
event or first Python proposal row, inventory completion (`discovery` or
`Scanned`), and the Rust verified allocated-byte event. Python has no recovery
proof and exposes no equivalent skipped-entry counter. It runs its shipped full
scan and renders the proposal. The benchmark replaces the interactive selector
with a recorder that returns an empty selection. Rust runs in normal review
mode with probe and body budgets set to zero.

Cold means no hints file or prior trail. Warm supplies paths from the prior Rust
candidate stream or repeats with the same Python trail location. The Rust walk
still inventories the tree. Python's empty-selection path returns before
flushing the trail, so repeat runs can show zero trail hits. The runner reports
observed Python hit counts. Both runs use natural OS caching,
including cache effects from fixture creation. Sampled peak RSS sums the CLI and
its live descendants every 2 ms, can miss short peaks, and counts shared resident
pages in each process's RSS. Run `make rust-stream-test` for an installed release
check of event ordering and compiler invocation count.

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

## Interactive project review

Run the Rust executable as `fsgc` in a terminal to explore the current directory.
The live tree follows the scanner. The review groups virtual environments, npm
dependencies and Python caches by their outermost matching directory. Block
sizes are allocated estimates. The separate bytecode amount covers files old
enough to verify. Choose a number and confirm to remove only bytecode reproduced
from retained source by the system interpreter. Enter keeps all files.
Redirection and automatic runs use the line-oriented protocol.

![Live traversal in a project directory](docs/terminal-exploration.png)

![Dependency blocks and bytecode offered for verification](docs/terminal-review.png)
