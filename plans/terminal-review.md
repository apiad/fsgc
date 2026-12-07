# Terminal review and incremental automatic cleanup

Each slice ends at the running CLI and has a measurable filesystem outcome.

The installed executable must make its decisions from filesystem evidence in Rust.
This applies to exploration, ranking, preview, interactive cleanup, automatic
cleanup and recovery. Starting an interpreter, package manager, Git, shell,
build hook or project command violates the contract. Treat recovery recipes
as evidence to inspect; never run one to authorize deletion. Verify each
runtime mode by tracing process creation and executable loading, including
an input that reaches its cleanup provider.

The existing CPython recompilation demo does not meet this contract. Its
screenshots demonstrate the terminal flow only.

1. **Explore and review a project.** Run the Rust binary in a terminal, follow the directory tree, inspect measured dependency and Python cache blocks, and choose a block for verified bytecode removal. Enter or EOF keeps every file. A pipe retains the text protocol.
2. **Find a large block early.** Probe project markers two to four levels deep, schedule promising subtrees first, and publish progressively measured, non-overlapping estimates. Measure time to first large block amid unrelated files.
3. **Reclaim an explicit byte target during discovery.** Implement `--auto 10gb` for one verified provider with bounded work batches, a recovery census, a durable transaction per commit and observed space measurements. Test early stop before an expensive sibling and restart after interruption.
4. **Recover a whole dependency directory.** Start with one package manager and immutable retained inputs. Prove a complete rebuild, preserve local changes and active environments, and expose the same evidence in both modes. Add other managers in separate slices.
5. **Extend discovery and scoring one provider at a time.** Rank by incremental allocated bytes, inactivity, and recovery cost. Cover Docker cache through the daemon, old downloads with retained copies, temporary data and stale worktrees. Test a positive and a refusal case for each.
