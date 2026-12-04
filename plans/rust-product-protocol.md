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
