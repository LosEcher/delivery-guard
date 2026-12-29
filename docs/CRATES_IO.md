# crates.io publishing

## Current status (2026-12-29)

| Crate (package name) | Version in this workspace | Latest on crates.io | Status |
|---|---|---|---|
| `sandbox-run-cli` (binary `sandbox-run`) | 0.1.3 | 0.1.3 | published |
| `fmtguard` | 0.4.2 | 0.4.2 | published |
| `unirun` | 0.5.0 | 0.5.0 | published |
| `verify-gate` | 0.3.1 | 0.2.0 | **pending — needs maintainer token** |

`verify-gate` 0.3.1 exists in this repository (tests pass) but has not been
uploaded to crates.io because no `CARGO_REGISTRY_TOKEN` was available during the
launch. Until it is published, install it from git or the workspace:

```sh
cargo install --git https://github.com/LosEcher/delivery-guard --path crates/verify-gate
```

## Publishing a new version

crates.io uploads are irreversible for a version (only yank is possible), so
the script defaults to dry-run:

```sh
# 1. Verify packaging and payload hygiene for all four crates
bash scripts/publish-crates.sh

# 2. With a maintainer token in the environment, publish for real
export CARGO_REGISTRY_TOKEN=...   # never commit this value
bash scripts/publish-crates.sh --publish
```

Notes:

- `sandbox-run` is published as `sandbox-run-cli` because the bare name
  `sandbox-run` on crates.io belongs to an unrelated crate; the installed
  binary is still `sandbox-run`.
- Each crate declares `license = "MIT"` and `repository =
  "https://github.com/LosEcher/delivery-guard"`.
- Bump the crate version and add a `CHANGELOG.md` entry before publishing; tags
  are cut from the same commit.
