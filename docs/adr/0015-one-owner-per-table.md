# 0015. Each table has one owner, listed and checked

**Status:** accepted; in force (migration plan D12). It continues ADR 0002 ("one writer per table group").

**Context.** Python and Rust write the same SQLite database while the migration runs. Two writers on one table would need the same rules in two languages for every row, and each change would have to be made twice. A list in a document is forgotten as soon as the code changes.

**Decision.**
- `crates/ax-db/OWNERSHIP.md` lists, for every table Rust writes, its owner, the Rust files that write it, what they write, and until when.
- Every table not listed belongs to Python, and Rust only reads it.
- The owner writes. The other side reads, or hands its write to the owner. Python hands its writes of Rust's tables to a long-lived `ax-server tool serve` process, and writes itself only when the front door does not run.
- A *shared* row breaks the rule on purpose, for one user action on one row, until the phase named in the list.
- `crates/ax-db/tests/ownership.rs` reads the list and fails when Rust code writes a table from a file the list does not name for it, when a listed file no longer writes its table, or when the running app calls a library writer that is listed as not used by the app.

**Consequences.** A table moves to Rust in one change, with its list row, its writers and its hand-over together. The test keeps the list true.
