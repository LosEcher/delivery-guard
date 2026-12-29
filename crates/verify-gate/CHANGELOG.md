# Changelog

Notable changes to `verify-gate`, newest first. Versions follow SemVer and there
is **one** version string: `Cargo.toml` (`0.3.2`), the exit-code contract in
`README.md`, and this file move together, and the release tag is `vX.Y.Z`.

Tag state: `v0.1.0` (2026-08-22) and `v0.2.0` (2026-08-23) are tagged. `0.3.0`
was bumped in `a1fbb83` (2026-10-30) but never tagged. `0.3.1` and `0.3.2` ship
from the `delivery-guard` workspace; the suite tag is `vX.Y.Z` (e.g. `v0.1.2`).

## [0.3.2] — 2026-12-29

### Changed

- `run` and `policy` now share one verdict fold (`Fold::judge`). `policy` still
  cannot produce `env_missing`/`tool_error` today (it executes no commands),
  but the fold now defines those as `inconclusive` (exit 2) — the same rule as
  `run` — instead of counting them as failures. A real violation still
  outranks "could not judge".
- `check.rs`'s documented result shape now lists the six actual per-check
  labels (`pass | fail | stalled | env_missing | tool_error | na`) and says
  the CLI three-state is the fold, not the enum.

### Tests

- `Fold::judge` unit test covers pass / all-na / fail / unjudgeable /
  fail-outranks-unjudgeable / silence ratchet / empty manifest.

## [0.3.1] — 2026-11-07

### Added

- `cmd.inconclusive_exit`: opt-in propagation of a child checker's documented
  "could not judge" exit as `result: "tool_error"` / `verdict: "inconclusive"` /
  exit **2**. The default is unchanged — a child exiting 2 without the field is
  still a failure (exit 1) — and a real pass is still exit 0. Timeouts and
  stalls stay failures even when the field is present, so the option can never
  mask a hang or a slow run.
- Manifest validation for that field: it must be **positive** and **different
  from `exit`** (`exit = 2` together with `inconclusive_exit = 2` is rejected),
  and the error names the key. A negative value is an author bug, not a way to
  declare a second success code.
- G22 acceptance gate (`test/gates.sh`) with all three arms: opted-in ⇒ exit 2,
  default ⇒ exit 1 (control), real pass ⇒ exit 0 (control).
- Unit test `manifest::tests::inconclusive_exit_is_explicit_and_not_a_success_code`
  covering the legal value and the three illegal ones.
- Miri pure-core floor: `MIRI_MIN_PASSED` 21 → 22, because the new manifest
  test joins the gated `policy:: manifest:: silence::` set.

### Changed

- `README.md`: `cmd.inconclusive_exit` documented in the manifest example and in
  "Check semantics", including "never a pass" and "does not cover timeouts or
  stalls".

## [0.3.0] — 2026-10-30

### Added

- Three-state exit contract: an `all-na` run is `inconclusive` (exit 2) instead
  of a silent pass, and a check that was judged and is now `enabled = false`
  trips the silence ratchet (exit 2) unless declared in `[meta] silence-ok`.
- `env_missing` / `tool_error` labels: a command the execution surface could not
  run (126/127/9009, "command not found") or an engine fault is `inconclusive`
  (exit 2), not product drift. `exit = 127` and `allow_missing = true` are the
  two documented escape hatches.
- `cmd.idle_secs` silence deadline: a child that goes quiet is `stalled` (a
  failure), which is a different state from `timed out`.
- Unknown manifest keys fail closed, naming the offending key — a typo cannot
  silently weaken an assertion.
- Miri gate for the syscall-free pure core under Tree Borrows, with a test floor
  so a filter that stops matching fails instead of reporting "0 passed, ok".

### Changed

- README exit-code table rewritten around the pass / fail / inconclusive split
  (`0` no violations, `1` at least one violation, `2` tool error **or**
  inconclusive), and the self-bootstrap manifest asserts the three-state
  semantics rather than one version's wording.
- Build/dist profiles and CI caching reworked (size knobs live in `[profile.dist]`,
  tagged builds ship from it).

## Earlier

`v0.1.0` (2026-08-22, first P0: declarative manifest executor) and `v0.2.0`
(2026-08-23, `policy` subcommand / policy-gate). History: `git log v0.1.0` and
`git log v0.2.0`.
