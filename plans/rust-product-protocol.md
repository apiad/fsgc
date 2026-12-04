# Rust product protocol implementation

**Goal** — Implement the runnable pressure-driven protocol on existing Linux
filesystem trees. Issue #1 tracks the work.

**Architecture** — Share one streaming walk across the three CLI modes.
Use the Python signature catalog for candidate discovery and provider-specific
logic for proof. Rank after measuring allocated blocks. Revalidate each
destructive operation while holding file leases. Preserve the Python package.

- [x] Review scanner, signature, REVIEW and trail behavior.
- [x] Implement streaming discovery, ranking, provider proofs and pressure loop.
- [x] Exercise regular filesystem trees with CLI tests and compare emitted
  latency with Python. Record provider gaps in the Rust guide.

## Scan stage

- [x] Prioritize promising roots and validate optional hints before the fresh,
  mount-scoped streaming walk.
- [x] Bound directory descriptors and accounting state, rank measured candidates,
  and defer recovery proofs until after discovery.
- [x] Add installed-CLI acceptance fixtures for streaming order, hints, tier and
  age ranking, overlapping blocks, protections and same-device binds.

## Local provider stage

- [x] Require exact compiler output, effective-user ownership and a scoped
  source identity check during eviction.
- [x] Document the offline replay settings and add installed-binary fixtures
  for supported bytecode, protected inputs, missing tools and source races.

## Public tier

- [x] Share bounded streaming anonymous verification across crates.io and immutable Hub snapshot files.
- [x] Preserve shared cache entries and revalidate the Hub download lock and local file lease before eviction.
- [x] Exercise installed release eviction and exact restoration with the native consumers in CI.

## Git stage

- [x] Reuse GitHub discovery and live ref checks to verify a bounded independent checkout.
- [x] Gate automatic removal to quiescent linked worktrees and preserve the common repository.
- [x] Add an installed-CLI round trip with separate GitHub restoration and refusal cases.

## Downloads stage

- [x] Preserve size and recency ranking and require independently retained,
  explicitly protected bytes for automatic eviction.
- [x] Integrate the installed release CLI round trip and negative policy
  cases into CI.

## Execute stage

- [x] Apply integer filesystem pressure thresholds and retain the explicit byte override.
- [x] Serialize mutations, audit decisions and recover durable quarantines conservatively.
- [x] Verify installed release fixtures and provider round trips locally.

## Speed stage

- [x] Stream a bounded local proof during normal review and reuse it in the ranked
  report. Keep proof and executor order for automatic modes.
- [x] Exercise installed proof ordering and compiler invocation count in CI.
- [x] Compare release binaries and the Python CLI on matching ordinary trees,
  recording the inventory, proposal, proof, and process-exit milestones.

## Git worktree restart verification

- [x] Identify the race between publishing the intent filename and writing its contents.
- [x] Exercise empty intent, short write, durable intent, authorized partial removal, and completed removal on the installed release CLI.
- [x] Reproduce the empty-intent parse error on the prior release. Run the five
  deterministic crash cases twice against freshly installed release copies
  and run `make rust-check rust-test`.
