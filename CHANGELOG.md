# Changelog

## 0.1.1 — 2026-12-29

Expanded the release binary matrix and install paths.

- Release assets now cover 7 platforms × 4 tools = 28 binaries:
  `linux-x86_64`, `linux-aarch64`, `linux-x86_64-musl`, `linux-aarch64-musl`,
  `macos-aarch64`, `macos-x86_64`, `windows-x86_64`.
- `scripts/install.sh` detects all published platforms (including musl Linux).
- Added a Homebrew tap (`LosEcher/tap`) with formulas for all four tools.
- `verify-gate` 0.3.1 is now published on crates.io.

## 0.1.0 — 2026-12-29

Initial public release of the **delivery-guard** suite: a free, MIT-licensed
guard suite for AI coding agents.

- `sandbox-run` 0.1.3 — isolated verification execution
- `fmtguard` 0.4.2 — scoped, gated Rust formatting
- `verify-gate` 0.3.1 — declarative verification manifest executor
- `unirun` 0.5.0 — cross-platform command execution normalization
- Unified workspace, quickstart, agent template, end-to-end demo and
  cross-platform GitHub Release builds.
