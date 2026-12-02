# Rust Review

Focus on error handling, type safety, portability, and maintainable APIs.

## Check

- No `unwrap`, `expect`, `panic`, or `unreachable` in non-test recoverable
  paths without a documented invariant.
- Errors retain useful context and do not discard SQLite, serialization, I/O,
  adapter, or validation failures.
- Serde representations are stable and explicit; fingerprints and record ids
  are strings rather than lossy JSON numbers.
- Match statements make new lifecycle variants visible instead of hiding them
  behind broad wildcard arms.
- Avoid needless cloning on large report bodies/canonical bytes.
- Thread-shared state uses appropriate synchronization and never holds a lock
  around an external side effect.
- Public APIs express invalid states through types where practical.
- Paths, newlines, and executable behavior work on Windows, macOS, and Linux.
- **Absolute ban on file hashing (`source_id` only):** Report as High/Medium,
  for removal or rewrite, any Rust code that hashes files or executables on disk
  (for example, hashing `std::env::current_exe()` in `build_identity.rs` or any
  binary/workspace file on disk). Only `source_id` is allowed; default answer is
  no — escalate to the developer (Greg) for any exception (Greg, 2026-11-30).
  Sole Greg-approved exception (2026-12-01): recording the SHA-256 of a SQLite
  backup artifact at capture and verifying it against its manifest digest during
  explicit `engram backup` (`push`, `status --check-target`, `fetch`, `restore`)
  and `engram restore` operations (never source/build/workspace inputs,
  executables, or ordinary files).
- **Absolute ban on executable stamping:** Report as High/Medium, for removal or
  rewrite, any compile-time `build.rs` stamping, post-build binary patching, or
  runtime executable stamping (default answer is no — escalate to Greg for any
  exception, Greg, 2026-11-30).

Do not flag small, clear clones or test-only `unwrap` calls.
