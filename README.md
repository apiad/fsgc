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
retained sibling. Other blocks are suggestions. See the [1.0 product
specification](docs/v1.html) for the complete eligibility rules and roadmap.

Run `make check test build` to validate the CLI. Deletion requires Linux
openat2, file leases, birth timestamps, same-volume atomic rename and an
owned, protected parent directory. Unsupported candidates stay in place.
