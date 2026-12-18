# Contributing

Thanks for helping with Vibe Router (pre-1.0).

- Build: Rust 1.85+ and a C linker. `cargo build --release`.
  On Windows under Git-Bash, `source scripts/env.sh` before any cargo
  command (cargo + MSVC linker ahead of Git's `link.exe`, Windows SDK
  `LIB`/`INCLUDE`). The script pins one machine's MSVC/SDK versions;
  edit its versioned paths to your installed Build Tools/SDK, or set
  `PATH`/`LIB`/`INCLUDE` by hand the same way.
- Gates before submitting: `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`,
  `cargo test --workspace --all-features --no-fail-fast`.
- `#![forbid(unsafe_code)]` and strictly downward crate dependencies are
  hard rules. New third-party dependencies need justification.
- Every fix needs a regression test. Wire/config changes are additive and
  backward-compatible where possible, and noted in `CHANGELOG.md`.
- Stated metadata discipline: never guess model tier/quality/price from
  names; unknown stays `null`.
